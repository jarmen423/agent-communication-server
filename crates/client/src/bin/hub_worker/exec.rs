//! Running the `--execute` command for one task (split out of hub_worker.rs).
//!
//! The command runs as its own process tree ([`Tree`]: a process group on
//! Unix, a Job Object on Windows). The prompt is streamed to its stdin while
//! stdout/stderr are drained concurrently (no pipe deadlock). A timeout or a
//! cancel (refocus-iteration-2.md §4.2) kills the whole tree and reaps the
//! child before returning. If the future is dropped mid-run (the worker is
//! stopping: SIGTERM / Ctrl-C), the tree is killed too, so no grandchild
//! outlives the worker.

use super::tree::Tree;
use anyhow::{Context, Result};
use std::future::Future;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tracing::debug;

/// Max chars of stderr quoted in an error result.
const STDERR_TAIL: usize = 2000;

/// How one execution ended.
#[derive(Debug, PartialEq, Eq)]
pub enum ExecOutcome {
    /// Exit status 0; carries stdout.
    Done(String),
    /// Spawn failure, non-zero exit or timeout; carries the error message.
    Error(String),
    /// `cancel` resolved first; the process tree was killed.
    Cancelled,
}

/// Execute `command`, streaming `prompt` to stdin. Kills the process tree
/// when `timeout` elapses or `cancel` resolves.
pub async fn execute_command(
    command: &str,
    prompt: &str,
    timeout: Option<Duration>,
    cancel: impl Future<Output = ()>,
) -> ExecOutcome {
    match run(command, prompt, timeout, cancel).await {
        Ok(outcome) => outcome,
        Err(e) => ExecOutcome::Error(format!("{e:#}")),
    }
}

async fn run(
    command: &str,
    prompt: &str,
    timeout: Option<Duration>,
    cancel: impl Future<Output = ()>,
) -> Result<ExecOutcome> {
    debug!(%command, prompt_len = prompt.len(), "executing command");

    // Parse the command into program + args (simple split on whitespace)
    let parts: Vec<&str> = command.split_whitespace().collect();
    let Some((program, rest)) = parts.split_first() else {
        anyhow::bail!("empty execute command");
    };

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(rest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Tree::prepare(&mut cmd);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn command: {command}"))?;
    // Declared after `child`, so on drop it runs first: the leader is not
    // reaped yet and its pid still names the group.
    let mut tree = Tree::of(&child);

    enum Ended {
        Finished(Result<(ExitStatus, Vec<u8>, Vec<u8>)>),
        TimedOut(Duration),
        Cancelled,
    }
    let ended = {
        let collect = collect_output(&mut child, prompt.as_bytes().to_vec());
        let limited = async {
            match timeout {
                None => Ended::Finished(collect.await),
                Some(limit) => match tokio::time::timeout(limit, collect).await {
                    Ok(res) => Ended::Finished(res),
                    Err(_) => Ended::TimedOut(limit),
                },
            }
        };
        tokio::select! {
            ended = limited => ended,
            () = cancel => Ended::Cancelled,
        }
    };

    let (status, stdout, stderr) = match ended {
        Ended::Finished(res) => {
            tree.disarm();
            res?
        }
        Ended::TimedOut(limit) => {
            kill_tree(&mut child, &mut tree).await;
            anyhow::bail!("command timed out after {}s: {command}", limit.as_secs());
        }
        Ended::Cancelled => {
            kill_tree(&mut child, &mut tree).await;
            return Ok(ExecOutcome::Cancelled);
        }
    };

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let stderr = stderr.trim();
        let tail_start = stderr
            .char_indices()
            .rev()
            .nth(STDERR_TAIL)
            .map_or(0, |(i, _)| i);
        anyhow::bail!("command exited with {status}: {}", &stderr[tail_start..]);
    }
    Ok(ExecOutcome::Done(
        String::from_utf8_lossy(&stdout).into_owned(),
    ))
}

/// Write stdin, read stdout + stderr, and wait — all concurrently.
async fn collect_output(
    child: &mut Child,
    input: Vec<u8>,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut stdin = child.stdin.take().context("child stdin not piped")?;
    let mut stdout = child.stdout.take().context("child stdout not piped")?;
    let mut stderr = child.stderr.take().context("child stderr not piped")?;

    let write = async move {
        let res = stdin.write_all(&input).await;
        drop(stdin); // close → EOF for the child
        match res {
            // The child may exit without consuming all input; not our error.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        }
    };
    let read_out = async {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).await.map(|_| buf)
    };
    let read_err = async {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).await.map(|_| buf)
    };

    let (w, out, err) = tokio::join!(write, read_out, read_err);
    w.context("writing prompt to stdin")?;
    let out = out.context("reading stdout")?;
    let err = err.context("reading stderr")?;
    let status = child.wait().await.context("waiting for command")?;
    Ok((status, out, err))
}

/// Kill the command's tree, then the command itself, and reap it.
async fn kill_tree(child: &mut Child, tree: &mut Tree) {
    tree.kill();
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    // A command that copies a line from stdin to stdout and one that only
    // waits, taken from what every installation of the platform has.
    #[cfg(unix)]
    const ECHO: &str = "cat";
    #[cfg(unix)]
    const WAIT: &str = "sleep 30";
    #[cfg(windows)]
    const ECHO: &str = "cmd /V:ON /C set /p line=&echo !line!";
    #[cfg(windows)]
    const WAIT: &str = "ping -n 30 127.0.0.1";

    #[tokio::test]
    async fn done_timeout_and_cancel() {
        let never = std::future::pending::<()>;
        let done = execute_command(ECHO, "hi\n", None, never()).await;
        // `cmd` ends the line it echoes its own way.
        let expected = if cfg!(windows) { "hi\r\n" } else { "hi\n" };
        assert_eq!(done, ExecOutcome::Done(expected.into()));
        let timed = execute_command(WAIT, "", Some(Duration::from_millis(200)), never());
        assert!(matches!(timed.await, ExecOutcome::Error(e) if e.contains("timed out")));
        let started = std::time::Instant::now();
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        assert_eq!(
            execute_command(WAIT, "", None, cancel).await,
            ExecOutcome::Cancelled
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Windows: a cancel, and a dropped run (worker shutdown), end what the
    /// command started as well.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_grandchild_dies_on_cancel_and_on_drop() {
        tokio::join!(grandchild_dies(false), grandchild_dies(true));
    }

    /// The command is a `cmd` that starts a second `cmd`, and that one adds a
    /// line to a file every second for as long as it lives. Once the run is
    /// over, the file must stop growing.
    #[cfg(windows)]
    async fn grandchild_dies(abandon: bool) {
        use std::time::Instant;
        let dir =
            std::env::temp_dir().join(format!("hub-worker-tree-{}-{abandon}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("beat.cmd");
        std::fs::write(
            &script,
            "@echo off\r\nfor /L %%i in (1,1,60) do (\r\n  echo beat>>\"%~dp0beat.log\"\r\n  \
             ping -n 2 127.0.0.1 >NUL\r\n)\r\n",
        )
        .unwrap();
        let log = dir.join("beat.log");
        let size = || std::fs::metadata(&log).map_or(0, |m| m.len());
        let command = format!("cmd /C cmd /C {}", script.display());
        assert_eq!(command.split_whitespace().count(), 5, "{command}");

        let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
        let mut run = Box::pin(execute_command(&command, "", None, async {
            let _ = cancelled.await;
        }));
        let beating = async {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut seen = 0;
            // Two more beats: the inner `cmd` is in its loop.
            for _ in 0..2 {
                while size() == seen {
                    assert!(Instant::now() < deadline, "no beat after {seen} bytes");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                seen = size();
            }
        };
        tokio::select! {
            outcome = &mut run => panic!("command finished early: {outcome:?}"),
            () = beating => {}
        }
        if abandon {
            drop(run);
        } else {
            cancel.send(()).unwrap();
            assert_eq!(run.await, ExecOutcome::Cancelled);
        }
        // Termination is asynchronous: give it a moment, then watch for
        // longer than the pause between two beats.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let settled = size();
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert_eq!(
            size(),
            settled,
            "the inner cmd survived (abandoned: {abandon})"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dropping a running execution (worker shutdown) kills the whole group.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_run_kills_the_group() {
        let dir = std::env::temp_dir().join(format!("hub-worker-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("grandchild.pid");
        let script = dir.join("spawn.sh");
        std::fs::write(
            &script,
            format!("sleep 60 &\necho $! > {}\nwait\n", pidfile.display()),
        )
        .unwrap();
        let cmd = format!("sh {}", script.display());
        let never = std::future::pending::<()>();
        let run = execute_command(&cmd, "", None, never);
        let pid: i32 = tokio::select! {
            _ = run => panic!("command finished early"),
            pid = async {
                loop {
                    if let Ok(t) = std::fs::read_to_string(&pidfile) {
                        if let Ok(pid) = t.trim().parse() {
                            break pid;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            } => pid,
        }; // `run` is dropped here
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // SAFETY: kill(pid, 0) only probes for existence.
        while unsafe { libc::kill(pid, 0) } == 0 && !is_zombie(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild {pid} survived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn is_zombie(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| {
                s.rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z')
            })
            .unwrap_or(false)
    }
}
