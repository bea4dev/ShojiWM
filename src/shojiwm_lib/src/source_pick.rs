//! Screen-sharing source picks answered by the config
//! (`COMPOSITOR.portal.onSourcePick`).
//!
//! The xdg-desktop-portal backend asks which output or window to share. Before
//! it falls back to `SHOJIWM_PORTAL_PICKER` or its own window, it asks the
//! compositor over the control socket (`pick-source <json>`); the compositor
//! hands the request to the config runtime as [`RuntimeEvent::SourcePick`] and
//! answers the portal once the runtime sends
//! [`HostMessage::SourcePickResult`].
//!
//! The portal names windows by their `ext-foreign-toplevel-list-v1`
//! identifier. The config gets ShojiWM's own window ids instead, the ones its
//! window snapshots carry, and the compositor maps the answer back.
//!
//! [`RuntimeEvent::SourcePick`]: crate::runtime_api::RuntimeEvent::SourcePick
//! [`HostMessage::SourcePickResult`]: crate::runtime_api::HostMessage::SourcePickResult

use std::{collections::HashMap, sync::mpsc};

use serde::{Deserialize, Serialize};
use smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle;
use tracing::{debug, info};

use crate::state::ShojiWM;

/// What the portal is picking a source for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourcePickKind {
    Screencast,
    Screenshot,
}

/// How often the portal captures for a screencast
/// (`COMPOSITOR.portal.screencast`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreencastMaxFps {
    /// The rate the app asks for, or every refresh if it names none.
    #[default]
    Auto,
    /// Every refresh of the output.
    Max,
}

impl ScreencastMaxFps {
    /// As the control socket's `screencast-max-fps` answers.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Max => "max",
        }
    }
}

/// An output the portal offers, as the portal sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalPickOutput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub refresh_mhz: i32,
}

/// A window the portal offers, named by its foreign-toplevel identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalPickWindow {
    pub identifier: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub app_id: String,
}

/// The portal's question, one JSON line after `pick-source `.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalPickRequest {
    pub kind: SourcePickKind,
    #[serde(default)]
    pub app_id: String,
    /// The app asked for windows only, not outputs.
    #[serde(default)]
    pub prefer_windows: bool,
    #[serde(default)]
    pub outputs: Vec<PortalPickOutput>,
    #[serde(default)]
    pub windows: Vec<PortalPickWindow>,
}

/// An output, as the config sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePickOutputSnapshot {
    pub name: String,
    pub description: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
}

/// A window, as the config sees it: `id` is ShojiWM's window id.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePickWindowSnapshot {
    pub id: String,
    pub title: String,
    pub app_id: String,
    /// What `ext-foreign-toplevel-list-v1` calls it, for a picker that
    /// shows thumbnails through `ext-image-copy-capture-v1`.
    pub toplevel_identifier: String,
}

/// A pick the config is asked to answer ([`RuntimeEvent::SourcePick`]).
///
/// [`RuntimeEvent::SourcePick`]: crate::runtime_api::RuntimeEvent::SourcePick
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePickRequestSnapshot {
    /// Names the pick in the answer and in a cancellation.
    pub id: u64,
    pub kind: SourcePickKind,
    pub app_id: String,
    pub prefer_windows: bool,
    pub outputs: Vec<SourcePickOutputSnapshot>,
    pub windows: Vec<SourcePickWindowSnapshot>,
}

impl SourcePickRequestSnapshot {
    /// The request as a `SHOJIWM_PORTAL_PICKER` program reads it on stdin,
    /// one JSON object and a newline, with ShojiWM's window ids. A picker
    /// written for the portal thus works here as is: the id it prints is one
    /// of these.
    pub fn picker_json(&self) -> String {
        let sources = self
            .outputs
            .iter()
            .map(|output| {
                serde_json::json!({
                    "id": output.name,
                    "kind": "output",
                    "name": output.name,
                    "description": output.description,
                    "x": output.x,
                    "y": output.y,
                    "width": output.width,
                    "height": output.height,
                    "refresh_mhz": output.refresh_mhz,
                })
            })
            .chain(self.windows.iter().map(|window| {
                serde_json::json!({
                    "id": window.id,
                    "kind": "window",
                    "title": window.title,
                    "app_id": window.app_id,
                    "toplevel_identifier": window.toplevel_identifier,
                })
            }))
            .collect::<Vec<_>>();
        let mut json = serde_json::json!({
            "app_id": self.app_id,
            "prefer": if self.prefer_windows { "window" } else { "screen" },
            "sources": sources,
        })
        .to_string();
        json.push('\n');
        json
    }
}

/// The config's answer to a pick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "lowercase")]
pub enum SourcePickAnswer {
    /// An output name or a window id from the request.
    Source(String),
    /// Share nothing: the request is turned down.
    Cancelled,
    /// The config leaves this pick to the portal's own pickers.
    Unhandled,
}

impl SourcePickAnswer {
    /// The control socket's answer line, without the newline.
    pub fn to_line(&self) -> String {
        match self {
            Self::Source(id) => format!("source {id}"),
            Self::Cancelled => "cancelled".into(),
            Self::Unhandled => "unhandled".into(),
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim_end_matches(['\r', '\n']);
        match line {
            "cancelled" => Some(Self::Cancelled),
            "unhandled" => Some(Self::Unhandled),
            _ => line
                .strip_prefix("source ")
                .filter(|id| !id.is_empty())
                .map(|id| Self::Source(id.to_owned())),
        }
    }
}

/// A pick the config has not answered yet.
#[derive(Debug)]
pub struct PendingSourcePick {
    reply: mpsc::Sender<SourcePickAnswer>,
    /// ShojiWM window id → the portal's identifier for it.
    windows: HashMap<String, String>,
    outputs: Vec<String>,
}

impl ShojiWM {
    /// The portal asks; the config answers through `reply`, or `Unhandled`
    /// right away if it has no `onSourcePick`.
    pub fn begin_source_pick(
        &mut self,
        id: u64,
        request: PortalPickRequest,
        reply: mpsc::Sender<SourcePickAnswer>,
    ) {
        if !self.runtime_source_pick_enabled {
            let _ = reply.send(SourcePickAnswer::Unhandled);
            return;
        }

        let mut window_ids = HashMap::new();
        let windows = request
            .windows
            .iter()
            .filter_map(|portal_window| {
                let window = self.space.elements().find(|window| {
                    window
                        .user_data()
                        .get::<ForeignToplevelHandle>()
                        .is_some_and(|handle| handle.identifier() == portal_window.identifier)
                })?;
                let window_id = self.window_decorations.get(window)?.snapshot.id.clone();
                window_ids.insert(window_id.clone(), portal_window.identifier.clone());
                Some(SourcePickWindowSnapshot {
                    id: window_id,
                    title: portal_window.title.clone(),
                    app_id: portal_window.app_id.clone(),
                    toplevel_identifier: portal_window.identifier.clone(),
                })
            })
            .collect();
        let outputs: Vec<SourcePickOutputSnapshot> = request
            .outputs
            .iter()
            .map(|output| SourcePickOutputSnapshot {
                name: output.name.clone(),
                description: output.description.clone(),
                x: output.x,
                y: output.y,
                width: output.width,
                height: output.height,
                refresh_mhz: output.refresh_mhz,
            })
            .collect();
        let snapshot = SourcePickRequestSnapshot {
            id,
            kind: request.kind,
            app_id: request.app_id,
            prefer_windows: request.prefer_windows,
            outputs: outputs.clone(),
            windows,
        };
        info!(
            id,
            app_id = %snapshot.app_id,
            kind = ?snapshot.kind,
            outputs = snapshot.outputs.len(),
            windows = snapshot.windows.len(),
            "source pick handed to the config"
        );
        self.pending_source_picks.insert(
            id,
            PendingSourcePick {
                reply,
                windows: window_ids,
                outputs: outputs.into_iter().map(|output| output.name).collect(),
            },
        );
        self.config_runtime.post_source_pick(snapshot);
        self.config_runtime.host().wake();
    }

    /// The config answered pick `id` (`HostMessage::SourcePickResult`).
    pub fn finish_source_pick(&mut self, id: u64, answer: SourcePickAnswer) {
        let Some(pending) = self.pending_source_picks.remove(&id) else {
            debug!(id, "answer for a source pick that is gone");
            return;
        };
        let answer = match answer {
            SourcePickAnswer::Source(source) => {
                if let Some(identifier) = pending.windows.get(&source) {
                    SourcePickAnswer::Source(identifier.clone())
                } else if pending.outputs.contains(&source) {
                    SourcePickAnswer::Source(source)
                } else {
                    tracing::warn!(id, %source, "the config picked a source it was not offered");
                    SourcePickAnswer::Cancelled
                }
            }
            other => other,
        };
        info!(id, answer = %answer.to_line(), "source pick answered");
        let _ = pending.reply.send(answer);
    }

    /// The portal stopped waiting for pick `id` (the app closed the session).
    pub fn cancel_source_pick(&mut self, id: u64) {
        if self.pending_source_picks.remove(&id).is_some() {
            info!(id, "source pick withdrawn");
            self.config_runtime.post_source_pick_cancelled(id);
            self.config_runtime.host().wake();
        }
    }

    /// The runtime that was asked is gone (reload, crash): its picks go back
    /// to the portal's own pickers.
    pub fn abandon_source_picks(&mut self) {
        for (id, pending) in self.pending_source_picks.drain() {
            info!(
                id,
                "source pick returned to the portal: the config went away"
            );
            let _ = pending.reply.send(SourcePickAnswer::Unhandled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_round_trip_through_their_line() {
        for answer in [
            SourcePickAnswer::Source("DP-1".into()),
            SourcePickAnswer::Source("window with spaces".into()),
            SourcePickAnswer::Cancelled,
            SourcePickAnswer::Unhandled,
        ] {
            assert_eq!(
                SourcePickAnswer::parse(&format!("{}\n", answer.to_line())),
                Some(answer)
            );
        }
        assert_eq!(SourcePickAnswer::parse("source "), None);
        assert_eq!(SourcePickAnswer::parse("ok"), None);
    }

    #[test]
    fn portal_requests_parse_with_defaults() {
        let request: PortalPickRequest =
            serde_json::from_str(r#"{"kind":"screenshot","outputs":[{"name":"DP-1"}]}"#).unwrap();
        assert_eq!(request.kind, SourcePickKind::Screenshot);
        assert_eq!(request.outputs[0].name, "DP-1");
        assert!(request.windows.is_empty());
    }

    #[test]
    fn picker_json_names_windows_by_both_ids() {
        let request = SourcePickRequestSnapshot {
            id: 1,
            kind: SourcePickKind::Screencast,
            app_id: "obs".into(),
            prefer_windows: true,
            outputs: Vec::new(),
            windows: vec![SourcePickWindowSnapshot {
                id: "w-1".into(),
                title: "Notes".into(),
                app_id: "foot".into(),
                toplevel_identifier: "ext-1".into(),
            }],
        };
        let json: serde_json::Value = serde_json::from_str(&request.picker_json()).unwrap();
        let window = &json["sources"][0];
        assert_eq!(window["id"], "w-1");
        assert_eq!(window["kind"], "window");
        assert_eq!(window["toplevel_identifier"], "ext-1");
        assert_eq!(json["prefer"], "window");
    }
}
