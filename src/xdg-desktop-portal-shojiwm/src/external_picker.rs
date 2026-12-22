//! Source picker provided by an external program.
//!
//! If `SHOJIWM_PORTAL_PICKER` is set and non-empty when the portal starts,
//! every pick runs that command through `sh -c` (so it may carry arguments)
//! instead of opening the built-in iced window. This lets a desktop built on
//! ShojiWM show a chooser that matches the rest of its UI.
//!
//! Protocol:
//! - The portal writes one JSON object to the child's stdin, then closes it:
//!
//!   ```json
//!   {
//!     "app_id": "<requesting app id, may be empty>",
//!     "prefer": "window" | "screen",
//!     "sources": [
//!       {"id": "DP-1", "kind": "output", "name": "DP-1", "description": "...",
//!        "x": 0, "y": 0, "width": 2560, "height": 1440, "refresh_mhz": 144000},
//!       {"id": "<toplevel identifier>", "kind": "window", "title": "...", "app_id": "...",
//!        "toplevel_identifier": "<the same>"}
//!     ]
//!   }
//!   ```
//!
//! - The child prints the id of the chosen source on the first line of
//!   stdout and exits with status 0.
//! - Any other outcome (non-zero exit, empty output, unknown id) cancels the
//!   request. If the session closes while the child runs, the child and
//!   everything it started (its process group) are killed.
//! - The child gets no thumbnails, so none are captured for it.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use tokio::sync::watch;

use crate::picker::PickResult;
use crate::sources::{SourceInfo, SourceKind};

pub const ENV_VAR: &str = "SHOJIWM_PORTAL_PICKER";

/// The longest answer read: a source id is far shorter.
const MAX_ANSWER_BYTES: u64 = 4096;

/// How long the answer may still arrive once the shell has exited.
const EXIT_READ_GRACE: Duration = Duration::from_millis(200);

/// Reads the command once at startup, so a picker cannot be swapped in later
/// through the environment of a running portal.
pub fn command_from_env() -> Option<String> {
    std::env::var(ENV_VAR)
        .ok()
        .filter(|cmd| !cmd.trim().is_empty())
}

// `/bin/sh`, not `sh`: a systemd user service can run with a minimal PATH that
// does not include a shell.
fn shell_command(command: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command);
    cmd
}

/// Kills the picker's process group when dropped. `kill_on_drop` stops only
/// the shell; the commands it started (`a | b`, `a; b`) would stay on screen.
struct GroupKill(Option<rustix::process::Pid>);

impl GroupKill {
    /// The child leads its own group (`process_group(0)`), so its pid names it.
    fn new(pid: Option<u32>) -> Self {
        Self(pid.and_then(|pid| rustix::process::Pid::from_raw(pid as i32)))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
}

/// The first line of the picker's stdout, without waiting for the rest.
async fn read_first_line(stdout: Option<ChildStdout>) -> String {
    let Some(stdout) = stdout else {
        return String::new();
    };
    let mut line = Vec::new();
    if let Err(e) = BufReader::new(stdout.take(MAX_ANSWER_BYTES))
        .read_until(b'\n', &mut line)
        .await
    {
        tracing::debug!("external picker: reading the answer failed: {e}");
    }
    String::from_utf8_lossy(&line).into_owned()
}

pub async fn pick(
    command: &str,
    app_id: &str,
    sources: Vec<SourceInfo>,
    mut cancelled: watch::Receiver<bool>,
    prefer_windows: bool,
) -> PickResult {
    let request = request_json(app_id, &sources, prefer_windows);

    // kill_on_drop: SelectSources drops this future when the session closes,
    // and an orphaned chooser left on screen would answer nobody. Its own
    // process group, so `GroupKill` stops what the shell started as well.
    let mut child = match shell_command(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!(command, "external picker: spawn failed: {e}");
            return PickResult::Cancelled;
        }
    };
    let mut group = GroupKill::new(child.id());

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    // Write concurrently with waiting: a request larger than the pipe buffer
    // would otherwise deadlock against a child that reads lazily.
    let write = async move {
        // Dropping stdin at the end closes it, so the child sees end of input.
        if let Some(mut stdin) = stdin
            && let Err(e) = stdin.write_all(&request).await
        {
            // The child may exit without reading its input; that is its
            // choice, the exit status still decides the result.
            tracing::debug!("external picker: writing request failed: {e}");
        }
    };
    let run = async {
        let read = read_first_line(stdout);
        let exited = async {
            let ((), status) = tokio::join!(write, child.wait());
            status
        };
        tokio::pin!(read, exited);
        tokio::select! {
            line = &mut read => (line, exited.await),
            status = &mut exited => {
                // The shell is gone. A process it left in the background may
                // hold stdout open; it must not keep the answer back.
                let line = tokio::time::timeout(EXIT_READ_GRACE, read).await.unwrap_or_default();
                (line, status)
            }
        }
    };

    let (line, status) = tokio::select! {
        biased;
        _ = cancelled.wait_for(|closed| *closed) => {
            // Leaving this arm drops `run`, the child and `group`: all killed.
            tracing::info!("external picker: session cancelled; killing picker");
            return PickResult::Cancelled;
        }
        output = run => output,
    };
    // The shell exited on its own; what it left running is the picker's business.
    group.disarm();

    let status = match status {
        Ok(status) => status,
        Err(e) => {
            tracing::warn!("external picker: waiting for the child failed: {e}");
            return PickResult::Cancelled;
        }
    };
    if !status.success() {
        tracing::info!(%status, "external picker: cancelled");
        return PickResult::Cancelled;
    }
    let chosen = line.trim();
    if chosen.is_empty() {
        return PickResult::Cancelled;
    }
    match sources.into_iter().find(|source| source.id() == chosen) {
        Some(source) => PickResult::Source(source),
        None => {
            tracing::warn!(chosen, "external picker: returned an unknown source id");
            PickResult::Cancelled
        }
    }
}

fn request_json(app_id: &str, sources: &[SourceInfo], prefer_windows: bool) -> Vec<u8> {
    let sources: Vec<Value> = sources
        .iter()
        .map(|source| match &source.kind {
            SourceKind::Output(o) => json!({
                "id": source.id(),
                "kind": "output",
                "name": o.name,
                "description": o.description,
                "x": o.position.0,
                "y": o.position.1,
                "width": o.width,
                "height": o.height,
                "refresh_mhz": o.refresh_mhz,
            }),
            SourceKind::Toplevel(t) => json!({
                "id": source.id(),
                "kind": "window",
                "title": t.title,
                "app_id": t.app_id,
                "toplevel_identifier": source.id(),
            }),
        })
        .collect();
    let request = json!({
        "app_id": app_id,
        "prefer": if prefer_windows { "window" } else { "screen" },
        "sources": sources,
    });
    let mut bytes = serde_json::to_vec(&request).expect("a JSON value always serializes");
    // A trailing newline lets line-based readers (shell `read`) take the request.
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{OutputInfo, ToplevelInfo};
    use std::time::Duration;
    use wayland_client::protocol::wl_output;

    fn sources() -> Vec<SourceInfo> {
        vec![
            SourceInfo {
                kind: SourceKind::Output(OutputInfo {
                    name: "DP-1".into(),
                    description: "Screen".into(),
                    position: (0, 0),
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60000,
                    transform: wl_output::Transform::Normal,
                }),
                thumbnail: None,
            },
            SourceInfo {
                kind: SourceKind::Toplevel(ToplevelInfo {
                    identifier: "win-1".into(),
                    title: "Notes".into(),
                    app_id: "foot".into(),
                }),
                thumbnail: None,
            },
        ]
    }

    async fn run(command: &str, cancel: bool) -> PickResult {
        let (tx, rx) = watch::channel(false);
        if cancel {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = tx.send(true);
            });
        } else {
            // Keep the sender alive: a dropped one is not a cancellation.
            std::mem::forget(tx);
        }
        // Bounded: a picker the portal fails to stop would hang the test.
        tokio::time::timeout(
            Duration::from_secs(10),
            pick(command, "org.example.App", sources(), rx, true),
        )
        .await
        .expect("the pick finishes")
    }

    #[tokio::test]
    async fn the_chosen_id_selects_its_source() {
        // The request reaches the child whole: it answers from what it read.
        let command = r#"read -r request; case "$request" in *'"prefer":"window"'*'"app_id":"foot"'*) echo win-1;; *) exit 3;; esac"#;
        match run(command, false).await {
            PickResult::Source(source) => assert_eq!(source.id(), "win-1"),
            PickResult::Cancelled => panic!("expected the window"),
        }
    }

    #[tokio::test]
    async fn a_failed_exit_cancels() {
        assert!(matches!(
            run("echo DP-1; exit 1", false).await,
            PickResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn an_unknown_id_cancels() {
        assert!(matches!(
            run("echo nothing-like-it", false).await,
            PickResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn a_cancelled_session_stops_the_picker() {
        assert!(matches!(
            run("exec sleep 30", true).await,
            PickResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn a_cancelled_session_stops_what_the_shell_started() {
        // A pipeline keeps the shell as the parent of its commands: killing the
        // shell alone would leave them running, the way a chooser stays up.
        let marker =
            std::env::temp_dir().join(format!("shojiwm-picker-survivor-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let command = format!("(sleep 0.5; touch '{}') | cat", marker.display());
        assert!(matches!(run(&command, true).await, PickResult::Cancelled));
        tokio::time::sleep(Duration::from_millis(800)).await;
        let survived = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(
            !survived,
            "a command the picker's shell started outlived the cancel"
        );
    }

    #[tokio::test]
    async fn a_background_process_holding_stdout_does_not_delay_the_answer() {
        // `sleep` inherits stdout and keeps it open after the shell exits.
        let start = std::time::Instant::now();
        match run("echo DP-1; sleep 3 &", false).await {
            PickResult::Source(source) => assert_eq!(source.id(), "DP-1"),
            PickResult::Cancelled => panic!("expected the output"),
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the answer waited {:?} for stdout to close",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn shell_command_runs_without_path() {
        let output = shell_command("echo DP-1")
            .env_remove("PATH")
            .output()
            .await
            .expect("/bin/sh spawns even with no PATH");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "DP-1");
    }
}
