//! Compositor control socket behind `shoji_wm --quit` / `--reload`.
//!
//! The same two escape hatches as `Super+Shift+Q` / `Super+Shift+R`, reachable
//! from a terminal, a status bar's click handler or a config keybinding that
//! spawns the command. It belongs to the compositor rather than the config
//! runtime on purpose: reloading is how a broken config gets fixed, so it has
//! to work while the config is the thing that is failing.
//!
//! The socket is `$XDG_RUNTIME_DIR/shojiwm.<WAYLAND_DISPLAY>.sock`, exported as
//! `SHOJIWM_SOCKET`. The wire format is one command per connection:
//!
//! ```text
//! client -> server   "quit\n" | "reload\n" | "key <chord> [<hold-ms>]\n"
//! server -> client   "ok\n" | "error: <message>\n"
//! ```
//!
//! `key Super+Return` presses and releases the chord on a virtual keyboard
//! that goes through the compositor's input path, so it reaches the config's
//! key binds (see [`crate::virtual_input`]). `key XF86AudioRaiseVolume 800`
//! holds it for 800 ms before the release, long enough for key repeat. The
//! answer comes once the event loop has pressed the chord.
//!
//! The screen-sharing portal asks the config which source to share (see
//! [`crate::source_pick`]):
//!
//! ```text
//! client -> server   "source-picker\n"            is there a config picker?
//! server -> client   "ok\n" | "error: <message>\n"
//! client -> server   "pick-source <json>\n"       a PortalPickRequest
//! server -> client   "source <id>\n" | "cancelled\n" | "unhandled\n" | "error: <message>\n"
//! client -> server   "screencast-max-fps\n"       `COMPOSITOR.portal.screencast`
//! server -> client   "max-fps auto\n" | "max-fps max\n"
//! ```
//!
//! A pick is answered whenever the user has chosen, so it has a thread of its
//! own; closing the connection first withdraws it.

use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    time::Duration,
};

use smithay::reexports::calloop::{
    LoopHandle,
    channel::{Event as ChannelEvent, Sender, channel},
};
use std::sync::mpsc;
use tracing::{info, warn};

use crate::state::ShojiWM;

pub const SOCKET_ENV: &str = "SHOJIWM_SOCKET";

/// How long a connection may take to send its command line. Only a client
/// that connects and then says nothing ever waits this long.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Quit,
    Reload,
    /// Press a chord such as `Super+Shift+Return`, and release it
    /// `hold_ms` later.
    Key {
        chord: String,
        hold_ms: u32,
    },
    /// `ok` if the config answers source picks (`COMPOSITOR.portal.onSourcePick`).
    SourcePicker,
    /// `max-fps <value>`: how often a screencast captures
    /// (`COMPOSITOR.portal.screencast`).
    ScreencastMaxFps,
}

/// What a connection asks for.
#[derive(Debug, Clone, PartialEq)]
enum Line {
    Command(Command),
    PickSource(crate::source_pick::PortalPickRequest),
}

impl Line {
    fn parse(line: &str) -> Result<Self, String> {
        if let Some(json) = line.trim().strip_prefix("pick-source ") {
            return serde_json::from_str(json)
                .map(Self::PickSource)
                .map_err(|error| format!("bad source pick request: {error}"));
        }
        Command::parse(line)
            .map(Self::Command)
            .ok_or_else(|| format!("unknown command {:?}", line.trim()))
    }
}

impl Command {
    fn to_line(&self) -> String {
        match self {
            Self::Quit => "quit".into(),
            Self::Reload => "reload".into(),
            Self::Key { chord, hold_ms: 0 } => format!("key {chord}"),
            Self::Key { chord, hold_ms } => format!("key {chord} {hold_ms}"),
            Self::SourcePicker => "source-picker".into(),
            Self::ScreencastMaxFps => "screencast-max-fps".into(),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        match line {
            "quit" => Some(Self::Quit),
            "reload" => Some(Self::Reload),
            "source-picker" => Some(Self::SourcePicker),
            "screencast-max-fps" => Some(Self::ScreencastMaxFps),
            _ => {
                let mut words = line.strip_prefix("key ")?.split_whitespace();
                let chord = words.next()?.to_string();
                let hold_ms = match words.next() {
                    Some(hold) => hold.parse().ok()?,
                    None => 0,
                };
                words
                    .next()
                    .is_none()
                    .then_some(Self::Key { chord, hold_ms })
            }
        }
    }
}

/// How long a client waits for the event loop to run its command.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a pick's thread checks whether the portal hung up.
const PICK_POLL: Duration = Duration::from_millis(100);

enum Request {
    /// The reply is the line the client gets.
    Command(Command, mpsc::Sender<Result<String, String>>),
    PickSource {
        id: u64,
        request: crate::source_pick::PortalPickRequest,
        reply: mpsc::Sender<crate::source_pick::SourcePickAnswer>,
    },
    PickWithdrawn(u64),
}

/// Where the compositor on `wayland_display` listens.
pub fn socket_path(wayland_display: &OsStr) -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
    let mut name = std::ffi::OsString::from("shojiwm.");
    name.push(wayland_display);
    name.push(".sock");
    Some(Path::new(&runtime_dir).join(name))
}

/// Removes the socket file when the compositor exits.
pub struct ControlSocket {
    path: PathBuf,
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bind the control socket for `wayland_display` and export its path. Failing
/// to bind only costs the CLI commands, so it is logged rather than fatal.
pub fn start(
    loop_handle: &LoopHandle<'static, ShojiWM>,
    wayland_display: &OsStr,
) -> Option<ControlSocket> {
    let Some(path) = socket_path(wayland_display) else {
        warn!("XDG_RUNTIME_DIR is not set; shoji_wm --quit/--reload will not work");
        return None;
    };
    // The path is namespaced by the Wayland display, which this process owns
    // now, so anything already there was left behind by a crashed instance.
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(path = %path.display(), %error, "failed to bind the control socket");
            return None;
        }
    };

    let (sender, receiver) = channel::<Request>();
    if let Err(error) = loop_handle.insert_source(receiver, |event, _, state| {
        let ChannelEvent::Msg(request) = event else {
            return;
        };
        match request {
            Request::Command(command, reply) => {
                info!(command = command.to_line(), "control socket command");
                let result = match command {
                    Command::Quit => {
                        state.shutdown();
                        Ok("ok".into())
                    }
                    Command::Reload => {
                        state.reload_decoration_runtime();
                        Ok("ok".into())
                    }
                    Command::Key { chord, hold_ms } => state
                        .inject_key_chord(&chord, hold_ms)
                        .map(|()| "ok".into()),
                    Command::SourcePicker => {
                        if state.runtime_source_pick_enabled {
                            Ok("ok".into())
                        } else {
                            Err("the config does not pick sources".into())
                        }
                    }
                    Command::ScreencastMaxFps => Ok(format!(
                        "max-fps {}",
                        state.runtime_screencast_max_fps.as_str()
                    )),
                };
                let _ = reply.send(result);
            }
            Request::PickSource { id, request, reply } => {
                state.begin_source_pick(id, request, reply);
            }
            Request::PickWithdrawn(id) => state.cancel_source_pick(id),
        }
    }) {
        warn!(%error, "failed to register the control socket channel");
        let _ = std::fs::remove_file(&path);
        return None;
    }

    let spawned = std::thread::Builder::new()
        .name("shojiwm-control".into())
        .spawn(move || serve(listener, sender));
    if let Err(error) = spawned {
        warn!(%error, "failed to start the control socket thread");
        let _ = std::fs::remove_file(&path);
        return None;
    }

    crate::process_env::set_var(SOCKET_ENV, &path);
    info!(path = %path.display(), "control socket listening");
    Some(ControlSocket { path })
}

fn serve(listener: UnixListener, sender: Sender<Request>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let reply = match read_line(&stream) {
            Ok(Line::Command(command)) => {
                let (reply_sender, reply_receiver) = mpsc::channel();
                if sender
                    .send(Request::Command(command, reply_sender))
                    .is_err()
                {
                    // The event loop is gone: the compositor is shutting down.
                    return;
                }
                match reply_receiver.recv_timeout(REPLY_TIMEOUT) {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(error)) => format!("error: {error}"),
                    Err(_) => "error: the compositor did not run the command".to_string(),
                }
            }
            Ok(Line::PickSource(request)) => {
                // Answered once the user has chosen: off this loop, so quit and
                // reload keep working meanwhile.
                let sender = sender.clone();
                let spawned = std::thread::Builder::new()
                    .name("shojiwm-source-pick".into())
                    .spawn(move || serve_source_pick(stream, request, sender));
                if let Err(error) = spawned {
                    warn!(%error, "failed to start a source pick thread");
                }
                continue;
            }
            Err(error) => format!("error: {error}"),
        };
        let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
    }
}

fn serve_source_pick(
    stream: UnixStream,
    request: crate::source_pick::PortalPickRequest,
    sender: Sender<Request>,
) {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (reply_sender, reply_receiver) = mpsc::channel();
    if sender
        .send(Request::PickSource {
            id,
            request,
            reply: reply_sender,
        })
        .is_err()
    {
        return;
    }
    if stream.set_nonblocking(true).is_err() {
        let _ = sender.send(Request::PickWithdrawn(id));
        return;
    }
    let answer = loop {
        match reply_receiver.recv_timeout(PICK_POLL) {
            Ok(answer) => break answer.to_line(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break "error: the compositor dropped the pick".to_string();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if peer_closed(&stream) {
            let _ = sender.send(Request::PickWithdrawn(id));
            return;
        }
    };
    let _ = stream.set_nonblocking(false);
    let _ = (&stream).write_all(format!("{answer}\n").as_bytes());
}

/// Whether the other end hung up. Anything it sends after its request is
/// read and dropped. `stream` is non-blocking.
fn peer_closed(stream: &UnixStream) -> bool {
    let mut buffer = [0u8; 64];
    loop {
        match (&*stream).read(&mut buffer) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return false,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
}

fn read_line(stream: &UnixStream) -> Result<Line, String> {
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|error| error.to_string())?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    Line::parse(&line)
}

/// Client side: send `command` to the running compositor.
///
/// The socket comes from `SHOJIWM_SOCKET`, or failing that from
/// `WAYLAND_DISPLAY`, so a shell started inside the session finds it either way.
pub fn send(command: Command) -> Result<(), String> {
    let path = std::env::var_os(SOCKET_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("WAYLAND_DISPLAY")
                .filter(|display| !display.is_empty())
                .and_then(|display| socket_path(&display))
        })
        .ok_or_else(|| {
            format!("no running ShojiWM found ({SOCKET_ENV} and WAYLAND_DISPLAY are unset)")
        })?;
    let mut stream = UnixStream::connect(&path)
        .map_err(|error| format!("cannot connect to {}: {error}", path.display()))?;
    stream
        .write_all(format!("{}\n", command.to_line()).as_bytes())
        .map_err(|error| error.to_string())?;
    let mut reply = String::new();
    BufReader::new(&stream)
        .read_line(&mut reply)
        .map_err(|error| error.to_string())?;
    match reply.trim() {
        "ok" => Ok(()),
        "" => Err("the compositor closed the connection without answering".to_string()),
        other => Err(other.strip_prefix("error: ").unwrap_or(other).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Line};

    #[test]
    fn commands_round_trip_through_their_line() {
        for command in [
            Command::Quit,
            Command::Reload,
            Command::Key {
                chord: "Super+Shift+Return".into(),
                hold_ms: 0,
            },
            Command::Key {
                chord: "XF86AudioRaiseVolume".into(),
                hold_ms: 800,
            },
            Command::SourcePicker,
            Command::ScreencastMaxFps,
        ] {
            assert_eq!(
                Command::parse(&format!("{}\n", command.to_line())),
                Some(command)
            );
        }
    }

    #[test]
    fn key_needs_a_chord() {
        assert_eq!(Command::parse("key"), None);
        assert_eq!(Command::parse("key   "), None);
        assert_eq!(
            Command::parse(" key  ctrl+c \n"),
            Some(Command::Key {
                chord: "ctrl+c".into(),
                hold_ms: 0
            })
        );
        assert_eq!(Command::parse("press a"), None);
    }

    #[test]
    fn key_hold_is_a_number_of_milliseconds() {
        assert_eq!(
            Command::parse("key a 250"),
            Some(Command::Key {
                chord: "a".into(),
                hold_ms: 250
            })
        );
        assert_eq!(Command::parse("key a long"), None);
        assert_eq!(Command::parse("key a 250 b"), None);
    }

    #[test]
    fn a_source_pick_carries_its_request() {
        let Ok(Line::PickSource(request)) = Line::parse(
            r#"pick-source {"kind":"screencast","app_id":"obs","windows":[{"identifier":"w1"}]}"#,
        ) else {
            panic!("not a pick");
        };
        assert_eq!(request.app_id, "obs");
        assert_eq!(request.windows[0].identifier, "w1");
        assert!(Line::parse("pick-source {").is_err());
        assert_eq!(
            Line::parse("source-picker\n"),
            Ok(Line::Command(Command::SourcePicker))
        );
    }

    /// Runs `serve_source_pick` on one end of a socket pair and collects what
    /// it asks of the event loop.
    struct PickHarness {
        event_loop: smithay::reexports::calloop::EventLoop<'static, Vec<super::Request>>,
        requests: Vec<super::Request>,
        client: std::os::unix::net::UnixStream,
    }

    impl PickHarness {
        fn start() -> Self {
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let event_loop = smithay::reexports::calloop::EventLoop::try_new().unwrap();
            let (sender, receiver) = super::channel::<super::Request>();
            event_loop
                .handle()
                .insert_source(receiver, |event, _, requests: &mut Vec<super::Request>| {
                    if let super::ChannelEvent::Msg(request) = event {
                        requests.push(request);
                    }
                })
                .unwrap();
            let request = crate::source_pick::PortalPickRequest {
                kind: crate::source_pick::SourcePickKind::Screencast,
                app_id: "obs".into(),
                prefer_windows: false,
                outputs: Vec::new(),
                windows: Vec::new(),
            };
            std::thread::spawn(move || super::serve_source_pick(server, request, sender));
            Self {
                event_loop,
                requests: Vec::new(),
                client,
            }
        }

        /// Dispatches until a request arrives.
        fn next(&mut self) -> super::Request {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.requests.is_empty() {
                assert!(std::time::Instant::now() < deadline, "no request came");
                self.event_loop
                    .dispatch(
                        Some(std::time::Duration::from_millis(20)),
                        &mut self.requests,
                    )
                    .unwrap();
            }
            self.requests.remove(0)
        }
    }

    #[test]
    fn a_source_pick_is_answered_on_its_connection() {
        use std::io::BufRead;
        let mut harness = PickHarness::start();
        let super::Request::PickSource { request, reply, .. } = harness.next() else {
            panic!("expected the pick");
        };
        assert_eq!(request.app_id, "obs");
        reply
            .send(crate::source_pick::SourcePickAnswer::Source("w-1".into()))
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&harness.client)
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "source w-1\n");
    }

    #[test]
    fn hanging_up_withdraws_the_pick() {
        let mut harness = PickHarness::start();
        let super::Request::PickSource { id, reply, .. } = harness.next() else {
            panic!("expected the pick");
        };
        harness.client.shutdown(std::net::Shutdown::Both).unwrap();
        let super::Request::PickWithdrawn(withdrawn) = harness.next() else {
            panic!("expected the withdrawal");
        };
        assert_eq!(withdrawn, id);
        drop(reply);
    }
}
