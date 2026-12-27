use std::io::IsTerminal;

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
    init_logging();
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

fn init_logging() {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
}
