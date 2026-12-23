//! Source picks answered by the ShojiWM config (`COMPOSITOR.portal.onSourcePick`).
//!
//! Asked over the compositor's control socket (`SHOJIWM_SOCKET`) before
//! `SHOJIWM_PORTAL_PICKER` and the built-in window:
//!
//! ```text
//! portal -> compositor   "source-picker\n"        is there a config picker?
//! compositor -> portal   "ok\n" | "error: ...\n"
//! portal -> compositor   "pick-source <json>\n"
//! compositor -> portal   "source <id>\n" | "cancelled\n" | "unhandled\n" | "error: ...\n"
//! ```
//!
//! Closing the connection withdraws the pick. Anything that goes wrong (no
//! compositor, an older one, a config without a handler) is `Unhandled`, so
//! the portal's own pickers ask instead.

use std::path::PathBuf;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::pacing::MaxFps;
use crate::sources::{SourceInfo, SourceKind};

/// What the source is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickPurpose {
    Screencast,
    Screenshot,
}

impl PickPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Screencast => "screencast",
            Self::Screenshot => "screenshot",
        }
    }
}

#[derive(Debug)]
pub enum CompositorPick {
    Source(SourceInfo),
    Cancelled,
    Unhandled,
}

fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SHOJIWM_SOCKET").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
    let display = std::env::var_os("WAYLAND_DISPLAY").filter(|display| !display.is_empty())?;
    let mut name = std::ffi::OsString::from("shojiwm.");
    name.push(display);
    name.push(".sock");
    Some(PathBuf::from(runtime_dir).join(name))
}

async fn connect(path: Option<PathBuf>) -> Option<UnixStream> {
    let path = path?;
    match UnixStream::connect(&path).await {
        Ok(stream) => Some(stream),
        Err(e) => {
            tracing::debug!(path = %path.display(), "compositor picker: cannot connect: {e}");
            None
        }
    }
}

/// Whether the config answers picks. Thumbnails are captured only for the
/// built-in window, so this is asked before they start.
pub async fn available() -> bool {
    available_at(socket_path()).await
}

/// `COMPOSITOR.portal.screencast`'s `maxFps`. Asked for every screencast, so a
/// reloaded config applies to the next one. Without an answer (another or an
/// older compositor) it is the default.
pub async fn screencast_max_fps() -> MaxFps {
    screencast_max_fps_at(socket_path()).await
}

async fn screencast_max_fps_at(path: Option<PathBuf>) -> MaxFps {
    match ask(path, b"screencast-max-fps\n").await.as_deref() {
        Some("max-fps max") => MaxFps::Max,
        _ => MaxFps::Auto,
    }
}

async fn available_at(path: Option<PathBuf>) -> bool {
    ask(path, b"source-picker\n").await.as_deref() == Some("ok")
}

/// The compositor's one-line answer to `question`, if it gives one soon.
async fn ask(path: Option<PathBuf>, question: &[u8]) -> Option<String> {
    let (reader, mut writer) = connect(path).await?.into_split();
    writer.write_all(question).await.ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(reader);
    let read = reader.read_line(&mut line);
    match tokio::time::timeout(std::time::Duration::from_secs(2), read).await {
        Ok(Ok(_)) => Some(line.trim().to_string()),
        _ => None,
    }
}

pub async fn pick(
    purpose: PickPurpose,
    app_id: &str,
    sources: &[SourceInfo],
    cancelled: watch::Receiver<bool>,
    prefer_windows: bool,
) -> CompositorPick {
    pick_at(
        socket_path(),
        purpose,
        app_id,
        sources,
        cancelled,
        prefer_windows,
    )
    .await
}

async fn pick_at(
    path: Option<PathBuf>,
    purpose: PickPurpose,
    app_id: &str,
    sources: &[SourceInfo],
    mut cancelled: watch::Receiver<bool>,
    prefer_windows: bool,
) -> CompositorPick {
    let Some(stream) = connect(path).await else {
        return CompositorPick::Unhandled;
    };
    let mut request =
        serde_json::to_string(&request_json(purpose, app_id, sources, prefer_windows))
            .expect("a JSON value always serializes");
    request.insert_str(0, "pick-source ");
    request.push('\n');

    let (reader, mut writer) = stream.into_split();
    if let Err(e) = writer.write_all(request.as_bytes()).await {
        tracing::debug!("compositor picker: sending the request failed: {e}");
        return CompositorPick::Unhandled;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(reader);
    let read = tokio::select! {
        biased;
        _ = cancelled.wait_for(|closed| *closed) => {
            // Dropping the connection withdraws the pick.
            tracing::info!("compositor picker: session cancelled; withdrawing the pick");
            return CompositorPick::Cancelled;
        }
        read = reader.read_line(&mut line) => read,
    };
    if let Err(e) = read {
        tracing::warn!("compositor picker: reading the answer failed: {e}");
        return CompositorPick::Unhandled;
    }
    let answer = line.trim_end_matches(['\r', '\n']);
    match answer {
        "cancelled" => CompositorPick::Cancelled,
        "unhandled" | "" => CompositorPick::Unhandled,
        _ => match answer.strip_prefix("source ") {
            Some(id) => match sources.iter().find(|source| source.id() == id) {
                Some(source) => CompositorPick::Source(source.clone()),
                None => {
                    tracing::warn!(id, "compositor picker: answered an unknown source");
                    CompositorPick::Cancelled
                }
            },
            None => {
                // An older compositor without `pick-source`, or a bad request.
                tracing::info!(answer, "compositor picker: not answered");
                CompositorPick::Unhandled
            }
        },
    }
}

fn request_json(
    purpose: PickPurpose,
    app_id: &str,
    sources: &[SourceInfo],
    prefer_windows: bool,
) -> serde_json::Value {
    let mut outputs = Vec::new();
    let mut windows = Vec::new();
    for source in sources {
        match &source.kind {
            SourceKind::Output(o) => outputs.push(json!({
                "name": o.name,
                "description": o.description,
                "x": o.position.0,
                "y": o.position.1,
                "width": o.width,
                "height": o.height,
                "refresh_mhz": o.refresh_mhz,
            })),
            SourceKind::Toplevel(t) => windows.push(json!({
                "identifier": t.identifier,
                "title": t.title,
                "app_id": t.app_id,
            })),
        }
    }
    json!({
        "kind": purpose.as_str(),
        "app_id": app_id,
        "prefer_windows": prefer_windows,
        "outputs": outputs,
        "windows": windows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{OutputInfo, ToplevelInfo};
    use std::time::Duration;
    use tokio::net::UnixListener;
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

    /// A compositor that answers each connection's line with `answer(line)`;
    /// `None` keeps the connection open without answering, and reports when
    /// the portal hangs up.
    fn fake_compositor(
        name: &str,
        answer: impl Fn(&str) -> Option<String> + Copy + Send + 'static,
    ) -> (PathBuf, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let dir = std::env::temp_dir().join(format!(
            "shojiwm-portal-compositor-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen_tx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut reader = BufReader::new(reader);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.is_err() {
                        return;
                    }
                    let _ = seen.send(line.clone());
                    match answer(&line) {
                        Some(reply) => {
                            let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
                        }
                        None => {
                            let mut rest = String::new();
                            let _ = reader.read_line(&mut rest).await;
                            let _ = seen.send("hung up".into());
                        }
                    }
                });
            }
        });
        (path, seen_rx)
    }

    fn open() -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        std::mem::forget(tx);
        rx
    }

    #[tokio::test]
    async fn the_config_s_choice_selects_its_source() {
        let (path, mut seen) = fake_compositor("choice", |line| {
            Some(
                if line == "source-picker\n" {
                    "ok"
                } else {
                    "source win-1"
                }
                .into(),
            )
        });
        assert!(available_at(Some(path.clone())).await);
        assert_eq!(seen.recv().await.unwrap(), "source-picker\n");

        let picked = pick_at(
            Some(path),
            PickPurpose::Screencast,
            "obs",
            &sources(),
            open(),
            false,
        )
        .await;
        let CompositorPick::Source(source) = picked else {
            panic!("expected the window, got {picked:?}");
        };
        assert_eq!(source.id(), "win-1");
        let request = seen.recv().await.unwrap();
        let json: serde_json::Value =
            serde_json::from_str(request.strip_prefix("pick-source ").unwrap().trim()).unwrap();
        assert_eq!(json["kind"], "screencast");
        assert_eq!(json["app_id"], "obs");
        assert_eq!(json["windows"][0]["identifier"], "win-1");
        assert_eq!(json["outputs"][0]["name"], "DP-1");
    }

    #[tokio::test]
    async fn anything_but_an_answer_leaves_the_pick_to_the_portal() {
        // An older compositor knows no `pick-source`.
        let (path, _seen) = fake_compositor("old", |_| Some("error: unknown command".into()));
        assert!(!available_at(Some(path.clone())).await);
        assert!(matches!(
            pick_at(
                Some(path),
                PickPurpose::Screenshot,
                "",
                &sources(),
                open(),
                false
            )
            .await,
            CompositorPick::Unhandled
        ));
        // No compositor at all.
        let missing = std::env::temp_dir().join("shojiwm-portal-compositor-missing.sock");
        assert!(matches!(
            pick_at(
                Some(missing),
                PickPurpose::Screenshot,
                "",
                &sources(),
                open(),
                false
            )
            .await,
            CompositorPick::Unhandled
        ));
    }

    #[tokio::test]
    async fn the_config_sets_how_often_screencasts_capture() {
        for (name, answer, expected) in [
            ("fps-max", "max-fps max", MaxFps::Max),
            ("fps-auto", "max-fps auto", MaxFps::Auto),
            // An older compositor.
            ("fps-old", "error: unknown command", MaxFps::Auto),
        ] {
            let (path, mut seen) = fake_compositor(name, move |_| Some(answer.into()));
            assert_eq!(screencast_max_fps_at(Some(path)).await, expected, "{name}");
            assert_eq!(seen.recv().await.unwrap(), "screencast-max-fps\n");
        }
        assert_eq!(screencast_max_fps_at(None).await, MaxFps::Auto);
    }

    #[tokio::test]
    async fn a_closed_session_withdraws_the_pick() {
        let (path, mut seen) = fake_compositor("withdraw", |_| None);
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = tx.send(true);
        });
        let picked = tokio::time::timeout(
            Duration::from_secs(5),
            pick_at(
                Some(path),
                PickPurpose::Screencast,
                "obs",
                &sources(),
                rx,
                false,
            ),
        )
        .await
        .expect("the pick ends with the session");
        assert!(matches!(picked, CompositorPick::Cancelled));
        assert!(seen.recv().await.unwrap().starts_with("pick-source "));
        assert_eq!(seen.recv().await.unwrap(), "hung up");
    }
}
