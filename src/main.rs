use std::io::IsTerminal;
use std::path::PathBuf;

use actual_cli::{handle_result, run, update_check, version_gate, Cli, Command};
use clap::Parser;

fn main() {
    // Before any connection: every TLS client here (reqwest, and self-update's
    // ureq) takes the process default, and aws-lc-rs offers the hybrid
    // post-quantum key exchange X25519MLKEM768 first. Without it they fall back
    // to ring, which has no ML-KEM.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("nothing installs a TLS provider before main");
    let cli = Cli::parse();
    init_logging(&cli);
    actual_cli::cli::commands::auto_update::for_older_plugins(&cli.command);
    let verdict = version_gate::check(&cli.command);
    let stdin = std::io::stdin();
    let mut input: Box<dyn std::io::Read> = if stdin.is_terminal() {
        Box::new(std::io::empty())
    } else {
        Box::new(stdin.lock())
    };
    if let Some(code) = version_gate::apply(
        &verdict,
        &cli.command,
        &mut input,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ) {
        std::process::exit(code);
    }
    drop(input);
    #[cfg(feature = "telemetry")]
    if actual_cli::telemetry::notice::shows_in_terminal(&cli.command) {
        actual_cli::telemetry::notice::show_in_terminal(&mut std::io::stderr());
    }
    let update_notice = update_check::should_run_after(&cli.command);
    // `actual plugin` prints what a check found itself.
    let plugin_notice = update_notice && !matches!(cli.command, Command::Plugin(_));
    let exit_code = handle_result(run(cli));
    if plugin_notice && exit_code == 0 {
        actual_cli::plugin_verify::after_command();
    }
    if update_notice && exit_code == 0 {
        update_check::after_command();
    }
    std::process::exit(exit_code);
}

/// Initialize the tracing subscriber.
///
/// In TUI mode (`actual adr-bot` without `--no-tui`), traces are written to a log
/// file (`~/.actual/logs/actual-cli.log`) so they do not interfere with the
/// alternate-screen terminal UI.  In plain/non-TUI mode, traces go to stderr.
///
/// The default filter level is WARN; override with the `RUST_LOG` environment
/// variable (e.g. `RUST_LOG=debug actual adr-bot`).
fn init_logging(cli: &Cli) {
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,tokei=error"));

    // Detect TUI mode: adr-bot command with --no-tui not set.
    let is_tui = matches!(&cli.command, Command::AdrBot(a) if !a.no_tui);

    if is_tui {
        // In TUI mode, write to a log file so tracing output does not appear
        // on the normal screen buffer when the alternate screen exits.
        if let Some(log_path) = tui_log_path() {
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_writer(std::sync::Mutex::new(file))
                    .with_ansi(false)
                    .init();
                return;
            }
        }
    }

    // Non-TUI mode (or log file creation failed): write to stderr.
    // Disable ANSI escape codes so tracing output does not interleave raw
    // escape sequences with the pipeline's own plain-mode `eprintln!` output.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
}

/// Resolve the path for the TUI-mode tracing log file.
///
/// Creates the log directory if it does not exist.  Returns `None` if the
/// home directory cannot be determined or the directory cannot be created.
fn tui_log_path() -> Option<PathBuf> {
    let log_dir = dirs::home_dir()?.join(".actual").join("logs");
    std::fs::create_dir_all(&log_dir).ok()?;
    Some(log_dir.join("actual-cli.log"))
}
