//! Strict mode: only a person overrides a rule on this computer, and turning
//! that off takes an administrator.
//!
//! It is one file that only an administrator can create or remove. That it
//! exists is all that is read, so nothing in it can be malformed. An agent
//! runs as the user, so whatever the user could undo without being asked, it
//! could too; that is why turning strict mode on asks as well.
//!
//! **What it holds.** Agent overrides are off (see `agent_override`), and
//! Actual's own switches can't turn the checks off (see [`ignores`]), wherever
//! they are set: the environment, the agent app's settings or the config.
//!
//! **What it can't.** The hooks run inside the user's agent app, on files the
//! user owns. Removing the plugin or switching hooks off in the app, replacing
//! this program or the judge, and editing the session's files all get past it.
//! So does an agent that hides its shell's markers and sends the CLI what the
//! app sends when the user overrides.

#[cfg(unix)]
use std::path::Path;

use crate::cli::args::{StrictArgs, StrictState, DEFAULT_MAX_ROUNDS};
use crate::cli::commands::check_engine::running_under_agent_host;
use crate::cli::commands::impl_check::SCRATCH_OBJECTS;
use crate::cli::commands::write_stdout;
use crate::error::ActualError;
use crate::runner::subprocess::SUBPROCESS_MARKER_ENV;

#[cfg(unix)]
const FILE: &str = "/etc/actual/strict-mode";

/// Whether strict mode is on.
pub fn on() -> bool {
    #[cfg(unix)]
    return on_at(Path::new(FILE));
    #[cfg(not(unix))]
    false
}

/// Only a missing file means off: one that can't be looked at does not.
#[cfg(unix)]
fn on_at(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Whether strict mode ignores the variable or plugin setting `name` at
/// `value`, because it would switch a check off.
pub fn ignores(name: &str, value: &str) -> bool {
    ignored(name, value, on, super::hook::started_by_actual)
}

fn ignored(
    name: &str,
    value: &str,
    on: impl FnOnce() -> bool,
    started_by_actual: impl FnOnce() -> bool,
) -> bool {
    turns_checks_off(name, value)
        && on()
        // Actual marks a judge it starts, to keep that judge's own turn from
        // being judged in turn, and gives `actual mcp`'s checks a scratch
        // store. Set by anyone else, each is one more off switch.
        && (!matches!(name, SUBPROCESS_MARKER_ENV | SCRATCH_OBJECTS) || !started_by_actual())
}

fn turns_checks_off(name: &str, value: &str) -> bool {
    match name {
        "ACTUAL_HOOKS" | "ACTUAL_PLAN_GATE" | "ACTUAL_PLAN_CHECK" | "ACTUAL_IMPL_CHECK" => {
            value == "off"
        }
        "CLAUDE_PLUGIN_OPTION_ALLHOOKS"
        | "CLAUDE_PLUGIN_OPTION_PLANCHECK"
        | "CLAUDE_PLUGIN_OPTION_IMPLCHECK" => value == "false",
        SUBPROCESS_MARKER_ENV => value == "1",
        SCRATCH_OBJECTS => true,
        _ => false,
    }
}

/// How many times a rule blocks before it is let through: `asked`, which
/// strict mode doesn't let go below the default.
pub fn max_rounds(asked: u32) -> u32 {
    rounds(asked, on())
}

fn rounds(asked: u32, strict: bool) -> u32 {
    if strict {
        asked.max(DEFAULT_MAX_ROUNDS)
    } else {
        asked
    }
}

/// An older plugin reads the off switches itself, before this program runs.
const PLUGIN: &str =
    "It needs Actual's plugin 4.0.0 or later. To update it, run `actual plugin update`.\n";

pub fn exec(args: &StrictArgs) -> Result<(), ActualError> {
    match args.state {
        Some(StrictState::On) => {
            admin::set(true)?;
            write_stdout(format_args!(
                "Strict mode is on. Only you can override a rule on this computer, and turning \
                 this off takes the administrator's password: `actual strict off`.\n{PLUGIN}{}",
                warning()
            ))
        }
        Some(StrictState::Off) => {
            if on() && running_under_agent_host() {
                return Err(ActualError::NotInteractive(
                    "Run `actual strict off` in a separate terminal window, not inside your \
                     agent or a terminal it opened. Strict mode is still on."
                        .to_string(),
                ));
            }
            admin::set(false)?;
            write_stdout(format_args!(
                "Strict mode is off. Your agent may override a rule where \
                 `hooks.agent_overrides` allows it, and tells you each time.\n"
            ))
        }
        None if on() => write_stdout(format_args!("Strict mode is on.\n{PLUGIN}{}", warning())),
        None => write_stdout(format_args!(
            "Strict mode is off. To let only a person override a rule, run `actual strict on`.\n"
        )),
    }
}

/// What to say when nothing would ask before strict mode is turned off.
fn warning() -> &'static str {
    if admin::asks() {
        ""
    } else {
        "\nWarning: this computer runs administrator commands without asking for a password, so \
         your agent can turn strict mode off. To make it hold, have sudo ask: remove NOPASSWD \
         for your account from the sudo settings, and don't run your agent as root.\n"
    }
}

#[cfg(not(unix))]
mod admin {
    use crate::error::ActualError;

    pub fn asks() -> bool {
        true
    }

    pub fn set(on: bool) -> Result<(), ActualError> {
        if !on {
            return Ok(());
        }
        Err(ActualError::NotInteractive(
            "Strict mode isn't available on Windows yet. Nothing was changed. `actual config set \
             hooks.agent_overrides never` stops your agent overriding rules, but your agent can \
             change that setting."
                .to_string(),
        ))
    }
}

#[cfg(unix)]
mod admin {
    use std::io::IsTerminal;
    use std::process::{Command, Stdio};

    use crate::error::ActualError;

    /// Only the system's own tools run as the administrator, on fixed text:
    /// the user can replace the `actual` binary, so it never does.
    const ON: &str = "umask 022 && /bin/mkdir -p /etc/actual && echo 'Actual strict mode is on. To turn it off, run: actual strict off' > /etc/actual/strict-mode";
    const OFF: &str = "/bin/rm -f /etc/actual/strict-mode";

    fn root() -> bool {
        // SAFETY: `geteuid` takes nothing, can't fail and touches no memory.
        unsafe { libc::geteuid() == 0 }
    }

    /// `sudo` running a shell on fixed text. `-k` ignores a password typed a
    /// moment ago for something else.
    fn sudo(flags: &[&str], script: &str) -> Command {
        let mut sudo = Command::new("/usr/bin/sudo");
        sudo.arg("-k")
            .args(flags)
            .args(["-p", "Password for %p, to change Actual's strict mode: "])
            .args(["/bin/sh", "-c", script]);
        sudo
    }

    /// Whether changing strict mode asks for a password, a fingerprint or
    /// whatever else sudo is set up with.
    pub fn asks() -> bool {
        !root()
            && !sudo(&["-n"], ":")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    }

    pub fn set(on: bool) -> Result<(), ActualError> {
        if super::on() == on {
            return Ok(());
        }
        let script = if on { ON } else { OFF };
        let word = if on { "on" } else { "off" };
        let mut command = if root() {
            let mut sh = Command::new("/bin/sh");
            sh.args(["-c", script]);
            sh
        } else if std::io::stdin().is_terminal() {
            sudo(&[], script)
        } else {
            return Err(ActualError::NotInteractive(format!(
                "Run `actual strict {word}` in a terminal: it asks for this computer's \
                 administrator password. Nothing was changed."
            )));
        };
        let status = command.status();
        if !status.is_ok_and(|status| status.success()) || super::on() != on {
            return Err(ActualError::NotInteractive(format!(
                "Strict mode is still {}. It takes the password of an account that can run sudo \
                 on this computer.",
                if on { "off" } else { "on" }
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a missing file means off.
    #[cfg(unix)]
    #[test]
    fn test_only_a_missing_file_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strict");
        assert!(!on_at(&path));
        std::os::unix::fs::symlink("/nonexistent", &path).unwrap();
        assert!(on_at(&path), "a dangling link");
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(on_at(&file), "an empty file");
        assert!(on_at(&file.join("x")), "one that can't be looked at");
    }

    /// Every way to switch a check off is held, and nothing else is: a
    /// person's choice of briefing, runner or unattended mode still counts.
    #[test]
    fn test_what_turns_checks_off() {
        for (name, value) in [
            ("ACTUAL_HOOKS", "off"),
            ("ACTUAL_PLAN_GATE", "off"),
            ("ACTUAL_PLAN_CHECK", "off"),
            ("ACTUAL_IMPL_CHECK", "off"),
            ("CLAUDE_PLUGIN_OPTION_ALLHOOKS", "false"),
            ("CLAUDE_PLUGIN_OPTION_PLANCHECK", "false"),
            ("CLAUDE_PLUGIN_OPTION_IMPLCHECK", "false"),
            ("ACTUAL_CLI_SUBPROCESS", "1"),
            ("ACTUAL_GIT_OBJECT_DIRECTORY", "/tmp/x"),
        ] {
            assert!(ignored(name, value, || true, || false), "{name}");
            assert!(!ignored(name, value, || false, || false), "{name}");
            // Only what Actual itself sets depends on who set it.
            let ours = matches!(
                name,
                "ACTUAL_CLI_SUBPROCESS" | "ACTUAL_GIT_OBJECT_DIRECTORY"
            );
            assert_eq!(ignored(name, value, || true, || true), !ours, "{name}");
        }
        assert_eq!([rounds(1, true), rounds(9, true)], [DEFAULT_MAX_ROUNDS, 9]);
        assert_eq!(rounds(1, false), 1);
        for (name, value) in [
            ("ACTUAL_HOOKS", "on"),
            ("ACTUAL_RULES_BRIEF", "off"),
            ("ACTUAL_UNATTENDED", "on"),
            ("CLAUDE_PLUGIN_OPTION_ALLHOOKS", "true"),
        ] {
            assert!(!ignored(name, value, || true, || false), "{name}={value}");
        }
    }
}
