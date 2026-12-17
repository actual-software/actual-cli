//! Run a child process with a time limit. `actual plugin update` and
//! `actual update --auto` run the package manager's and the coding agents'
//! commands, any of which can stall on a slow network; one that passes its
//! limit is stopped and reported by name, never waited on with no end.
//!
//! Only the child itself is stopped. A command that started children of its
//! own (`brew update` runs git) may leave them to finish on their own; they no
//! longer hold anything actual waits for.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// How a command run with a limit ended.
#[derive(Debug)]
pub(crate) enum Ended<T> {
    /// It finished within the limit.
    Done(T),
    /// It was still running at the limit, and was stopped.
    TimedOut,
}

const POLL: Duration = Duration::from_millis(50);
/// How long a command asked to stop at its limit has to exit on its own
/// before it's killed, so `brew upgrade` or `claude plugin update` can finish
/// the file it's writing.
const GRACE: Duration = Duration::from_secs(5);

/// Run `command` as [`Command::status`] does, stopping it at `limit`.
pub(crate) fn status_within(
    command: &mut Command,
    limit: Duration,
) -> std::io::Result<Ended<ExitStatus>> {
    let mut child = command.spawn()?;
    Ok(match wait_within(&mut child, limit)? {
        Some(status) => Ended::Done(status),
        None => Ended::TimedOut,
    })
}

/// Run `command` with its stdout captured, stopping it at `limit`. Its
/// stderr goes where the command already sends it, and the [`Output`] has
/// none.
pub(crate) fn output_within(
    command: &mut Command,
    limit: Duration,
) -> std::io::Result<Ended<Output>> {
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut stdout = child.stdout.take().expect("stdout was piped");
    // Read on a thread, so a command whose output fills the pipe can still
    // finish. A reader a stopped command's own child keeps blocked is left,
    // never joined.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    let Some(status) = wait_within(&mut child, limit)? else {
        return Ok(Ended::TimedOut);
    };
    let stdout = receiver
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();
    Ok(Ended::Done(Output {
        status,
        stdout,
        stderr: Vec::new(),
    }))
}

/// Wait for `child` until `limit`; at the limit, stop it, reap it, and
/// return `None`.
fn wait_within(child: &mut Child, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
    if let Some(status) = poll_until(child, Instant::now() + limit)? {
        return Ok(Some(status));
    }
    // Ask it to stop first, and kill it only when it's still running after
    // the grace period.
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill(2) only sends a signal. The child isn't reaped yet, so
        // its pid still names it.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if poll_until(child, Instant::now() + GRACE)?.is_some() {
            return Ok(None);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(None)
}

/// The status of `child` once it exits, or `None` when it's still running
/// at `deadline`.
fn poll_until(child: &mut Child, deadline: Instant) -> std::io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

/// A limit as a person reads it: "10 minutes", "1 minute", "90 seconds".
pub(crate) fn shown_limit(limit: Duration) -> String {
    let secs = limit.as_secs();
    match secs {
        60 => "1 minute".to_string(),
        s if s >= 60 && s % 60 == 0 => format!("{} minutes", s / 60),
        1 => "1 second".to_string(),
        s => format!("{s} seconds"),
    }
}

/// Time waited so far, compactly: "45s", "2m 05s".
pub(crate) fn shown_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::null());
        command
    }

    #[test]
    fn a_command_that_finishes_in_time_reports_its_status_and_output() {
        match status_within(&mut sh("exit 3"), Duration::from_secs(10)).unwrap() {
            Ended::Done(status) => assert_eq!(status.code(), Some(3)),
            Ended::TimedOut => panic!("timed out"),
        }
        match output_within(&mut sh("echo hello"), Duration::from_secs(10)).unwrap() {
            Ended::Done(output) => {
                assert!(output.status.success());
                assert_eq!(output.stdout, b"hello\n");
            }
            Ended::TimedOut => panic!("timed out"),
        }
    }

    #[test]
    fn a_command_past_its_limit_is_stopped_without_waiting_for_it() {
        let started = Instant::now();
        let ended = status_within(&mut sh("sleep 30"), Duration::from_millis(200)).unwrap();
        assert!(matches!(ended, Ended::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));

        let started = Instant::now();
        let ended = output_within(
            &mut sh("echo partial; sleep 30"),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(matches!(ended, Ended::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_limit_is_asked_to_stop_before_it_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let cleaned = dir.path().join("cleaned");
        let script = format!(
            "trap 'echo done > \"{}\"; exit 0' TERM; while :; do sleep 0.1; done",
            cleaned.display()
        );
        let ended = status_within(&mut sh(&script), Duration::from_millis(300)).unwrap();
        assert!(matches!(ended, Ended::TimedOut));
        assert_eq!(std::fs::read_to_string(&cleaned).unwrap(), "done\n");

        // One that ignores the request is killed once the grace period ends.
        let started = Instant::now();
        let ended = status_within(
            &mut sh("trap '' TERM; while :; do sleep 0.1; done"),
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(matches!(ended, Ended::TimedOut));
        let waited = started.elapsed();
        assert!(waited >= GRACE, "{waited:?}");
        assert!(waited < GRACE + Duration::from_secs(10), "{waited:?}");
    }

    #[test]
    fn output_that_fills_the_pipe_does_not_stall_the_command() {
        // More than a pipe buffer holds, so a caller that only read after the
        // exit would never see it.
        let ended = output_within(
            &mut sh("head -c 1000000 /dev/zero"),
            Duration::from_secs(20),
        )
        .unwrap();
        match ended {
            Ended::Done(output) => assert_eq!(output.stdout.len(), 1_000_000),
            Ended::TimedOut => panic!("timed out"),
        }
    }

    #[test]
    fn limits_and_waits_read_as_a_person_says_them() {
        assert_eq!(shown_limit(Duration::from_secs(600)), "10 minutes");
        assert_eq!(shown_limit(Duration::from_secs(60)), "1 minute");
        assert_eq!(shown_limit(Duration::from_secs(90)), "90 seconds");
        assert_eq!(shown_limit(Duration::from_secs(1)), "1 second");
        assert_eq!(shown_elapsed(Duration::from_secs(45)), "45s");
        assert_eq!(shown_elapsed(Duration::from_secs(125)), "2m 05s");
    }
}
