//! Running another program to its end, or until it is no longer wanted.

use std::io::{ErrorKind, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crossbeam_channel::{Receiver, bounded, never, select};

pub enum Finished {
    Exited {
        success: bool,
        stdout: String,
        stderr: String,
    },
    /// There is no such program.
    Missing,
    /// It was cancelled, or took longer than its limit.
    Stopped { timed_out: bool },
}

/// Runs `command` with `input`, stopping it after `limit` or once `cancelled` disconnects.
pub fn run(
    mut command: Command,
    input: String,
    limit: Duration,
    cancelled: Option<&Receiver<()>>,
) -> std::io::Result<Finished> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A wrapper script's children are stopped with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Finished::Missing),
        Err(error) => return Err(error),
    };
    let (mut stdin, stdout, stderr) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take());
    std::thread::spawn(move || {
        // A program that ends without reading its input closes the pipe, which is its business.
        let _ = stdin
            .as_mut()
            .map(|stdin| stdin.write_all(input.as_bytes()));
    });
    let stdout = collect(stdout);
    let stderr = collect(stderr);

    let uncancelled = never();
    let timed_out = select! {
        recv(stdout) -> text => {
            let status = child.wait()?;
            return Ok(Finished::Exited {
                success: status.success(),
                stdout: text.unwrap_or_default(),
                // Something it left running can hold this open; its output is not worth a wait.
                stderr: stderr.recv_timeout(Duration::from_millis(100)).unwrap_or_default(),
            });
        }
        recv(cancelled.unwrap_or(&uncancelled)) -> _ => false,
        default(limit) => true,
    };
    stop(&mut child);
    Ok(Finished::Stopped { timed_out })
}

fn collect(pipe: Option<impl Read + Send + 'static>) -> Receiver<String> {
    let (sender, receiver) = bounded(1);
    std::thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut output);
        }
        let _ = sender.send(String::from_utf8_lossy(&output).into_owned());
    });
    receiver
}

/// These programs only read, so they are killed outright, and waited for so none is left a zombie.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    if let Some(group) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn input_and_output_larger_than_a_pipe_pass_through() {
        let input = "x".repeat(1 << 20);
        let finished = run(sh("cat"), input.clone(), Duration::from_secs(20), None).unwrap();
        assert!(
            matches!(finished, Finished::Exited { success: true, stdout, .. } if stdout == input)
        );
    }

    #[test]
    fn a_program_past_its_limit_is_stopped_with_its_children() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join("survived");
        let script = format!("(sleep 1; touch '{}') & wait", marker.display());
        let finished = run(sh(&script), String::new(), Duration::from_millis(100), None).unwrap();
        assert!(matches!(finished, Finished::Stopped { timed_out: true }));
        std::thread::sleep(Duration::from_millis(1300));
        assert!(!marker.exists(), "the child of a stopped program ran on");
    }

    #[test]
    fn dropping_the_sender_cancels() {
        let (sender, cancelled) = bounded(0);
        drop(sender);
        let finished = run(
            sh("sleep 20"),
            String::new(),
            Duration::from_secs(20),
            Some(&cancelled),
        )
        .unwrap();
        assert!(matches!(finished, Finished::Stopped { timed_out: false }));
    }

    #[test]
    fn a_missing_program_is_told_from_a_failing_one() {
        let run = |command| run(command, String::new(), Duration::from_secs(20), None).unwrap();
        assert!(matches!(
            run(Command::new("/no/such/program")),
            Finished::Missing
        ));
        assert!(matches!(
            run(sh("exit 3")),
            Finished::Exited { success: false, .. }
        ));
    }
}
