//! `COMPOSITOR.process.run`: run a command, feed it stdin, and collect its
//! exit status and output.
//!
//! The command is built like every other config process
//! ([`runtime_process_command`]): an array runs as is, a string through
//! `/bin/sh -lc`, with the session's environment. It leads a process group of
//! its own, so `kill()`, and an isolate going away (a reload) with the run
//! still going, stop everything it started rather than only the shell.

use std::{
    collections::BTreeMap,
    ffi::CStr,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rustyscript::deno_core::{GarbageCollected, op2, v8};
use serde::{Deserialize, Serialize};
use shojiwm_lib::runtime_process::{RuntimeProcessLaunch, runtime_process_command};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// Output past this much is dropped; the process still runs to its end.
const MAX_OUTPUT_BYTES: usize = 16 << 20;

#[derive(Debug, Deserialize)]
pub struct ProcessRunSpec {
    #[serde(flatten)]
    launch: RuntimeProcessLaunch,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Written to the process's stdin, which is then closed. Without it,
    /// stdin is `/dev/null`.
    #[serde(default)]
    stdin: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ProcessRunOutput {
    /// The exit code; `None` when a signal ended the process.
    status: Option<i32>,
    /// The signal that ended it, `kill()`'s included.
    signal: Option<i32>,
    stdout: String,
    stderr: String,
}

pub struct ShojiProcessRun {
    inner: Arc<ProcessRunInner>,
}

struct ProcessRunInner {
    started: tokio::sync::Mutex<Option<(tokio::process::Child, Option<String>)>>,
    /// The process group the command leads.
    pgid: Option<i32>,
    finished: AtomicBool,
}

impl ProcessRunInner {
    fn kill_group(&self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: killpg takes no pointers. The group outlives its leader
            // only while one of its processes lives, and `finished` keeps a
            // reaped group from being signalled.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for ProcessRunInner {
    fn drop(&mut self) {
        // Never awaited, or the isolate is going away mid-run.
        if !self.finished.load(Ordering::Acquire) {
            self.kill_group();
        }
    }
}

unsafe impl GarbageCollected for ShojiProcessRun {
    fn trace(&self, _visitor: &mut v8::cppgc::Visitor) {}

    fn get_name(&self) -> &'static CStr {
        c"ShojiProcessRun"
    }
}

#[op2]
#[cppgc]
pub fn op_shoji_process_run(
    #[serde] spec: ProcessRunSpec,
) -> Result<ShojiProcessRun, std::io::Error> {
    if !spec.launch.is_valid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process command must not be empty",
        ));
    }
    let mut command = runtime_process_command(&spec.launch, spec.cwd.as_deref(), &spec.env)?;
    command.process_group(0);
    command.stdin(if spec.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let child = command.spawn()?;
    let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
    Ok(ShojiProcessRun {
        inner: Arc::new(ProcessRunInner {
            started: tokio::sync::Mutex::new(Some((child, spec.stdin))),
            pgid,
            finished: AtomicBool::new(false),
        }),
    })
}

#[op2]
impl ShojiProcessRun {
    // Resolves once the process has exited and closed its stdout and stderr.
    #[async_method]
    #[serde]
    async fn wait(&self) -> Result<ProcessRunOutput, std::io::Error> {
        let inner = Arc::clone(&self.inner);
        let Some((mut child, stdin_data)) = inner.started.lock().await.take() else {
            return Err(std::io::Error::other("the process was already waited for"));
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Concurrently: a request larger than the pipe buffer would otherwise
        // deadlock against a child that reads lazily.
        let write = async move {
            if let (Some(mut stdin), Some(data)) = (stdin, stdin_data) {
                // The child may exit without reading; its status still counts.
                let _ = stdin.write_all(data.as_bytes()).await;
            }
        };
        let ((), stdout, stderr, status) = tokio::join!(
            write,
            read_capped(stdout),
            read_capped(stderr),
            child.wait()
        );
        let status = status?;
        inner.finished.store(true, Ordering::Release);
        Ok(ProcessRunOutput {
            status: status.code(),
            signal: status.signal(),
            stdout,
            stderr,
        })
    }

    // Stops the process and everything it started.
    #[fast]
    fn kill(&self) {
        if !self.inner.finished.load(Ordering::Acquire) {
            self.inner.kill_group();
        }
    }
}

async fn read_capped(reader: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut reader) = reader else {
        return String::new();
    };
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = MAX_OUTPUT_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}
