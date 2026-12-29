//! The TypeScript config runtime: an embedded V8 isolate (RustyScript /
//! deno_core) on its own thread, running `tools/decoration-runtime.ts` and the
//! user's `index.tsx`. This is the runtime the default `shoji_wm` binary
//! ships with; it is one [`ConfigRuntime`] among possible others. The
//! compositor itself lives in `shojiwm_lib`.

mod embedded_runtime;
pub mod evaluator;
pub mod paths;
pub mod user_config;

use tracing::{info, warn};

use shojiwm_lib::{
    runtime_api::{
        ConfigRuntime, DecorationRequest, EffectRequest, GpuRequest, InputRequest, LaunchContext,
        RuntimeError, RuntimeEvent, RuntimeLauncher, RuntimeReply, RuntimeRequest, WindowRequest,
        WorkspaceRequest,
        cli::{ArgSpec, CommonArgs},
    },
    ssd::{DecorationEvaluator, WindowDecorationDecisionSnapshot},
};

pub use evaluator::EmbeddedDecorationEvaluator;
mod process_run;

#[derive(Debug, Clone, Copy, Default)]
pub struct TypeScriptLauncher;

const EXTRA_ARGS: &[ArgSpec] = &[ArgSpec {
    name: paths::DECORATION_RUNTIME_ARG,
    env: Some("SHOJI_DECORATION_RUNTIME"),
    value_name: "PATH",
    help: "Entry script of the TypeScript runtime",
}];

impl RuntimeLauncher for TypeScriptLauncher {
    fn name(&self) -> &'static str {
        "typescript"
    }

    fn default_config_path(&self, dev: bool) -> Option<std::path::PathBuf> {
        Some(paths::default_config_path(dev))
    }

    fn extra_args(&self) -> &'static [ArgSpec] {
        EXTRA_ARGS
    }

    fn init_config(&self, args: &CommonArgs) -> Result<String, Box<dyn std::error::Error>> {
        let dir = paths::user_config_dir().ok_or("HOME is not set")?;
        let runtime_dir = paths::installed_runtime_dir(args.runtime_dir.as_deref());
        let created = user_config::create_if_missing(&dir, &runtime_dir)?;
        user_config::update_editor_support(&dir, &runtime_dir)?;
        Ok(if created {
            format!("created the ShojiWM config at {}", dir.display())
        } else {
            format!("keeping the ShojiWM config at {}", dir.display())
        })
    }

    fn launch(&self, context: LaunchContext) -> Box<dyn ConfigRuntime> {
        prepare_user_config(&context);
        let paths = paths::decoration_runtime_paths(&context);
        let evaluator =
            EmbeddedDecorationEvaluator::for_paths(paths.script_path, paths.config_path)
                .with_working_dir(paths.working_dir)
                .with_host(context.host);
        Box::new(TypeScriptRuntime { evaluator })
    }
}

/// On the first start there is no config yet: begin with the default one. A failure is only
/// logged; ShojiWM then reports the config it could not load.
fn prepare_user_config(context: &LaunchContext) {
    let Some(dir) = paths::user_config_dir() else {
        return;
    };
    // Not for `--dev`, `--config` or the directory of early versions.
    if context.dev || context.config_path != Some(dir.join(user_config::ENTRY)) {
        return;
    }
    let runtime_dir = paths::installed_runtime_dir(context.runtime_dir.as_deref());
    match user_config::create_if_missing(&dir, &runtime_dir) {
        Ok(true) => info!(dir = %dir.display(), "created the default config"),
        Ok(false) => {}
        Err(error) => {
            warn!(dir = %dir.display(), %error, "failed to create the default config");
            return;
        }
    }
    // A config managed by another tool may be read-only, and works without these.
    if let Err(error) = user_config::update_editor_support(&dir, &runtime_dir) {
        info!(dir = %dir.display(), %error, "did not update the config's files for editors");
    }
}

pub struct TypeScriptRuntime {
    evaluator: EmbeddedDecorationEvaluator,
}

impl TypeScriptRuntime {
    pub fn new(evaluator: EmbeddedDecorationEvaluator) -> Self {
        Self { evaluator }
    }
}

impl ConfigRuntime for TypeScriptRuntime {
    fn preload(&mut self) -> Result<(), RuntimeError> {
        self.evaluator.preload()
    }

    fn enable(&mut self) -> Result<(), RuntimeError> {
        self.evaluator.lifecycle_enable("initial", None).map(|_| ())
    }

    fn reload(&mut self) -> Result<(), RuntimeError> {
        // `onDisable` hands back the state the config wants to keep; the fresh
        // isolate receives it in `onEnable`.
        let persisted = match self.evaluator.lifecycle_disable("reload") {
            Ok(state) => state,
            Err(error) => {
                warn!(?error, "failed to collect runtime reload state");
                serde_json::Value::Object(Default::default())
            }
        };
        self.evaluator = self.evaluator.fresh_like();
        self.evaluator
            .lifecycle_enable("reload", Some(&persisted))
            .map(|_| ())
    }

    fn request(
        &mut self,
        now_ms: f64,
        request: RuntimeRequest<'_>,
    ) -> Result<RuntimeReply, RuntimeError> {
        let evaluator = &self.evaluator;
        let now = now_ms as u64;
        let reply = match request {
            RuntimeRequest::Decoration(request) => match request {
                DecorationRequest::Evaluate { window, preview } => {
                    let result = if preview {
                        evaluator.evaluate_window_preview(window, now)?
                    } else {
                        evaluator.evaluate_window(window, now)?
                    };
                    RuntimeReply::Evaluation(Box::new(result))
                }
                DecorationRequest::EvaluateCached {
                    window_id,
                    window,
                    force_full,
                } => RuntimeReply::CachedEvaluation(Box::new(
                    evaluator.evaluate_cached_window(window_id, window, now, force_full)?,
                )),
                DecorationRequest::Policy { window, context } => RuntimeReply::DecorationPolicy(
                    evaluator.window_decoration_policy(window, context)?,
                ),
                DecorationRequest::KdeDefaultMode { client } => {
                    match evaluator.kde_default_decoration_mode(client)? {
                        Some(mode) => {
                            RuntimeReply::DecorationPolicy(WindowDecorationDecisionSnapshot {
                                mode,
                            })
                        }
                        None => RuntimeReply::Unhandled,
                    }
                }
                DecorationRequest::InvokeHandler {
                    window_id,
                    handler_id,
                } => RuntimeReply::Handler(Box::new(
                    evaluator.invoke_handler(window_id, handler_id, now)?,
                )),
                DecorationRequest::StartClose { window_id } => {
                    RuntimeReply::Handler(Box::new(evaluator.start_close(window_id, now)?))
                }
                DecorationRequest::Closed { window_id } => {
                    evaluator.window_closed(window_id)?;
                    RuntimeReply::Done
                }
            },
            RuntimeRequest::SchedulerTick(tick) => RuntimeReply::SchedulerTick(
                evaluator.scheduler_tick(now_ms, tick.output, tick.frame_outputs)?,
            ),
            RuntimeRequest::Window(request) => match request {
                WindowRequest::Resize { window_id, event } => {
                    RuntimeReply::WindowResize(evaluator.window_resize(window_id, event, now)?)
                }
                WindowRequest::Move { window_id, event } => {
                    RuntimeReply::WindowMove(evaluator.window_move(window_id, event, now)?)
                }
                WindowRequest::Maximize { window, event } => RuntimeReply::WindowStateRequest(
                    evaluator.window_maximize_request(window, event, now)?,
                ),
                WindowRequest::Minimize { window, event } => RuntimeReply::WindowStateRequest(
                    evaluator.window_minimize_request(window, event, now)?,
                ),
                WindowRequest::Fullscreen { window, event } => RuntimeReply::WindowStateRequest(
                    evaluator.window_fullscreen_request(window, event, now)?,
                ),
                WindowRequest::Activate { window, event } => RuntimeReply::WindowStateRequest(
                    evaluator.window_activate_request(window, event, now)?,
                ),
            },
            RuntimeRequest::Input(request) => match request {
                InputRequest::KeyBinding { binding_id } => {
                    RuntimeReply::KeyBinding(evaluator.invoke_key_binding(binding_id, now)?)
                }
                InputRequest::PointerMove(event) => {
                    RuntimeReply::PointerHook(evaluator.pointer_move(event, now)?)
                }
                InputRequest::GestureSwipe(event) => {
                    RuntimeReply::PointerHook(evaluator.gesture_swipe(event, now)?)
                }
                InputRequest::GesturePinch(event) => {
                    RuntimeReply::PointerHook(evaluator.gesture_pinch(event, now)?)
                }
                InputRequest::PointerRegion(event) => {
                    RuntimeReply::PointerHook(evaluator.pointer_region(event, now)?)
                }
                InputRequest::InputGrab { grab_id, event } => {
                    RuntimeReply::PointerHook(evaluator.input_grab_event(grab_id, event, now)?)
                }
                InputRequest::Dnd(event) => {
                    RuntimeReply::PointerHook(evaluator.dnd_event(event, now)?)
                }
            },
            RuntimeRequest::Effect(request) => match request {
                EffectRequest::Background => {
                    RuntimeReply::BackgroundEffect(evaluator.background_effect_config()?)
                }
                EffectRequest::Layers {
                    output_name,
                    layers,
                } => RuntimeReply::LayerEffects(evaluator.evaluate_layer_effects(
                    output_name,
                    layers,
                    now,
                )?),
                EffectRequest::Popups {
                    output_name,
                    popups,
                } => RuntimeReply::PopupEffects(evaluator.evaluate_popup_effects(
                    output_name,
                    popups,
                    now,
                )?),
            },
            RuntimeRequest::Workspace(WorkspaceRequest::Activate(event)) => {
                RuntimeReply::Handler(Box::new(evaluator.workspace_activate(event, now)?))
            }
            RuntimeRequest::Gpu(GpuRequest::SelectRender { gpus }) => {
                RuntimeReply::RenderGpu(evaluator.select_render_gpu(gpus)?)
            }
        };
        evaluator.forward_published_state();
        Ok(reply)
    }

    fn post(&mut self, now_ms: f64, event: RuntimeEvent) {
        let now = now_ms as u64;
        match event {
            RuntimeEvent::DisplayState(state) => self.evaluator.set_display_state(state),
            RuntimeEvent::InputState(state) => self.evaluator.set_input_state(state),
            RuntimeEvent::KeyboardLayout(layout) => {
                self.evaluator.set_keyboard_layout(layout);
            }
            RuntimeEvent::LidSwitch(lid) => self.evaluator.set_lid_switch(lid),
            RuntimeEvent::PowerState(state) => self.evaluator.set_power_state(state),
            RuntimeEvent::GpuState(gpus) => self.evaluator.set_gpu_state(gpus),
            RuntimeEvent::Resume(resume) => self.evaluator.push_resume(resume),
            RuntimeEvent::KeyboardFocus(focus) => self.evaluator.set_keyboard_focus(focus),
            // The TypeScript API has no lock key state.
            RuntimeEvent::KeyboardLocks(_) => {}
            RuntimeEvent::PointerMove(event) => self.evaluator.pointer_move_async(event, now),
            RuntimeEvent::GestureSwipe(event) => self.evaluator.gesture_swipe_async(event, now),
            // The TypeScript API takes pinches synchronously (`InputRequest::GesturePinch`).
            RuntimeEvent::GesturePinch(_) => {}
            RuntimeEvent::SourcePick(request) => self.evaluator.push_source_pick(request),
            RuntimeEvent::SourcePickCancelled { id } => {
                self.evaluator.push_source_pick_cancelled(id);
            }
        }
    }

    fn shutdown(&mut self) {
        self.evaluator.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use shojiwm_lib::runtime_api::{
        HostMessage, NullRuntime, ReloadPreparation, RuntimeHandle, RuntimeHost, cli::CommonArgs,
    };

    fn key_binding_ids(host: &RuntimeHost) -> Option<Vec<String>> {
        std::iter::from_fn(|| host.pop())
            .filter_map(|message| match message {
                HostMessage::KeyBindings(update) => Some(
                    update
                        .entries
                        .into_iter()
                        .map(|entry| entry.id)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .last()
    }

    /// The whole lifecycle through the trait the compositor uses: config deltas
    /// reach the host, requests are answered, and `reload` swaps the config.
    #[test]
    fn typescript_runtime_runs_through_the_runtime_api() {
        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir =
            std::env::temp_dir().join(format!("shojiwm-runtime-api-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        let write_config = |extra_binding: bool| {
            let extra = if extra_binding {
                r#"COMPOSITOR.key.bind("second", "Super+Y", () => {});"#
            } else {
                ""
            };
            std::fs::write(
                &config_path,
                format!(
                    r#"
import {{ COMPOSITOR, Label }} from "shoji_wm";
COMPOSITOR.key.bind("first", "Super+T", () => {{}});
{extra}
COMPOSITOR.window.composition = (window) => <Label text={{window.title}} />;
"#
                ),
            )
            .expect("test config should be written");
        };

        write_config(false);
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let host = RuntimeHost::detached();
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(host.clone());
        assert_eq!(runtime.name(), "typescript");

        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");
        assert_eq!(key_binding_ids(&host), Some(vec!["first".to_string()]));

        let window = shojiwm_lib::ssd::WaylandWindowSnapshot {
            pid: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            tag: None,
            content_type: None,
            id: "w1".into(),
            title: "hello".into(),
            app_id: Some("test".into()),
            position: Default::default(),
            rect: Default::default(),
            is_focused: true,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
        };
        let evaluation = runtime
            .evaluate_window(&window, 1)
            .expect("window should evaluate");
        assert!(matches!(
            evaluation.node.kind,
            shojiwm_lib::ssd::DecorationNodeKind::Label(ref label) if label.text == "hello"
        ));
        runtime.scheduler_tick(2.0).expect("scheduler should tick");

        write_config(true);
        assert_eq!(
            runtime.prepare_reload().expect("reload should prepare"),
            ReloadPreparation::Ready
        );
        runtime.reload().expect("config should hot reload");
        assert_eq!(
            key_binding_ids(&host),
            Some(vec!["first".to_string(), "second".to_string()])
        );

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// A window's `ext-foreign-toplevel-list-v1` identifier reaches the config
    /// once the compositor has one.
    #[test]
    fn typescript_runtime_exposes_foreign_toplevel_id() {
        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir = std::env::temp_dir().join(format!(
            "shojiwm-foreign-toplevel-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Label, computed } from "shoji_wm";
COMPOSITOR.window.composition = (window) => (
  <Label text={computed(() => window.foreignToplevelId.value ?? "unmapped")} />
);
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(RuntimeHost::detached());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let mut window = shojiwm_lib::ssd::WaylandWindowSnapshot {
            tag: None,
            content_type: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            pid: None,
            id: "w1".into(),
            title: "hello".into(),
            app_id: Some("test".into()),
            position: Default::default(),
            rect: Default::default(),
            is_focused: true,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
        };
        let label = |runtime: &mut shojiwm_lib::runtime_api::RuntimeHandle,
                     window: &shojiwm_lib::ssd::WaylandWindowSnapshot,
                     now: u64| {
            match runtime
                .evaluate_window(window, now)
                .expect("window should evaluate")
                .node
                .kind
            {
                shojiwm_lib::ssd::DecorationNodeKind::Label(label) => label.text,
                other => panic!("expected a label, got {other:?}"),
            }
        };
        assert_eq!(label(&mut runtime, &window, 1), "unmapped");
        window.foreign_toplevel_id = Some("Zq3f8Kx0".into());
        assert_eq!(label(&mut runtime, &window, 2), "Zq3f8Kx0");

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn typescript_runtime_exposes_client_pid() {
        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir =
            std::env::temp_dir().join(format!("shojiwm-client-pid-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Label } from "shoji_wm";
COMPOSITOR.window.composition = (window) => (
  <Label text={String(window.pid ?? "unknown")} />
);
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(RuntimeHost::detached());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let window = shojiwm_lib::ssd::WaylandWindowSnapshot {
            pid: Some(4242),
            tag: None,
            content_type: None,
            foreign_toplevel_id: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            id: "w1".into(),
            title: "hello".into(),
            app_id: Some("test".into()),
            position: Default::default(),
            rect: Default::default(),
            is_focused: true,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
        };
        let label = |runtime: &mut shojiwm_lib::runtime_api::RuntimeHandle,
                     window: &shojiwm_lib::ssd::WaylandWindowSnapshot,
                     now: u64| {
            match runtime
                .evaluate_window(window, now)
                .expect("window should evaluate")
                .node
                .kind
            {
                shojiwm_lib::ssd::DecorationNodeKind::Label(label) => label.text,
                other => panic!("expected a label, got {other:?}"),
            }
        };
        assert_eq!(label(&mut runtime, &window, 1), "4242");

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// `COMPOSITOR.key.builtin`, `quit()` and `reload()` reach the compositor, and a config
    /// that fails to load cannot turn the built-in shortcuts off.
    #[test]
    fn typescript_runtime_sends_builtin_shortcuts_quit_and_reload() {
        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir =
            std::env::temp_dir().join(format!("shojiwm-builtin-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let launch = |name: &str, extra: &str| {
            let config_path = test_dir.join(name);
            std::fs::write(
                &config_path,
                format!(
                    r#"
import {{ COMPOSITOR, Label }} from "shoji_wm";
COMPOSITOR.key.builtin = {{ quit: false }};
COMPOSITOR.key.bind("quit", "F8", () => COMPOSITOR.quit());
COMPOSITOR.key.bind("reload", "F7", () => COMPOSITOR.reload());
COMPOSITOR.window.composition = (window) => <Label text={{window.title}} />;
{extra}
"#
                ),
            )
            .expect("test config should be written");
            let args = CommonArgs::parse(
                &[
                    "--dev".to_string(),
                    "--config".to_string(),
                    config_path.display().to_string(),
                    "--runtime-dir".to_string(),
                    repository_root.display().to_string(),
                ],
                TypeScriptLauncher.extra_args(),
            );
            let host = RuntimeHost::detached();
            let runtime =
                shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                    .launch(host.clone());
            (host, runtime)
        };
        let builtin = |host: &RuntimeHost| {
            std::iter::from_fn(|| host.pop())
                .filter_map(|message| match message {
                    HostMessage::KeyBindings(update) => {
                        Some((update.builtin.quit, update.builtin.reload))
                    }
                    _ => None,
                })
                .last()
        };

        let (host, mut runtime) = launch("config.tsx", "");
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");
        assert_eq!(builtin(&host), Some((false, true)));
        for (binding, quits) in [("reload", false), ("quit", true)] {
            assert!(runtime.invoke_key_binding(binding, 1).unwrap().invoked);
            let asked = std::iter::from_fn(|| host.pop())
                .filter_map(|message| match message {
                    HostMessage::Quit => Some(true),
                    HostMessage::Reload => Some(false),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(asked, [quits], "{binding}");
        }

        for (name, extra) in [
            ("throws.tsx", r#"throw new Error("broken");"#),
            ("quits.tsx", "COMPOSITOR.quit();"),
            ("reloads.tsx", "COMPOSITOR.reload();"),
        ] {
            let (host, mut runtime) = launch(name, extra);
            let failed = runtime.preload().is_err() | runtime.enable().is_err();
            assert!(failed, "{name}");
            let _ = runtime.scheduler_tick(1.0);
            assert!(
                std::iter::from_fn(|| host.pop()).all(|message| match message {
                    HostMessage::Quit | HostMessage::Reload => false,
                    HostMessage::KeyBindings(update) => update.builtin == Default::default(),
                    _ => true,
                }),
                "{name}"
            );
        }

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// `locked`, `repeat`, `transparent`, `nonConsuming` and `inhibited` reach the compositor
    /// with the binding, and are left off when not asked for.
    #[test]
    fn typescript_runtime_sends_key_binding_options() {
        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir =
            std::env::temp_dir().join(format!("shojiwm-key-options-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Label } from "shoji_wm";
COMPOSITOR.key.bind("louder", "XF86AudioRaiseVolume", () => {}, { locked: true, repeat: true });
COMPOSITOR.key.bind("plain", "Super+T", () => {});
COMPOSITOR.key.bind("commit", "Alt", () => {}, { on: "release", transparent: true });
COMPOSITOR.key.bind("peek", "MouseLeft", () => {}, { nonConsuming: true });
COMPOSITOR.key.bind("escape", "Super+Escape", () => {}, { inhibited: true });
COMPOSITOR.window.composition = (window) => <Label text={window.title} />;
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let host = RuntimeHost::detached();
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(host.clone());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let entries = std::iter::from_fn(|| host.pop())
            .filter_map(|message| match message {
                HostMessage::KeyBindings(update) => Some(update.entries),
                _ => None,
            })
            .last()
            .expect("key bindings should be sent");
        let flags = entries
            .iter()
            .map(|entry| {
                (
                    entry.id.as_str(),
                    entry.locked,
                    entry.repeat,
                    entry.transparent,
                    entry.non_consuming,
                    entry.inhibited,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            flags,
            [
                ("commit", false, false, true, false, false),
                ("escape", false, false, false, false, true),
                ("louder", true, true, false, false, false),
                ("peek", false, false, false, true, false),
                ("plain", false, false, false, false, false),
            ]
        );

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// `defineRegion` / `bindHotCorner` reach the compositor as pointer config,
    /// and region events reach `onPointerRegion` and the hot corner handler.
    #[test]
    fn typescript_runtime_delivers_pointer_regions() {
        use shojiwm_lib::runtime_pointer_region::{
            PointerRegionAnchor, PointerRegionEventSnapshot, PointerRegionPhase,
        };

        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir = std::env::temp_dir().join(format!(
            "shojiwm-pointer-region-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Label } from "shoji_wm";
COMPOSITOR.pointer.defineRegion("strip", {
  anchor: "top",
  size: { width: 10, height: 2 },
  pressure: 5,
});
COMPOSITOR.pointer.bindHotCorner("corner", "bottom-right", (event) => {
  COMPOSITOR.key.bind(`corner-${event.phase}`, "Super+F1", () => {});
});
COMPOSITOR.event.onPointerRegion((event) => {
  if (event.id === "strip") {
    COMPOSITOR.key.bind(`strip-${event.phase}-${event.outputName}`, "Super+F2", () => {});
  }
});
COMPOSITOR.window.composition = (window) => <Label text={window.title} />;
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let host = RuntimeHost::detached();
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(host.clone());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let regions = std::iter::from_fn(|| host.pop())
            .filter_map(|message| match message {
                HostMessage::Pointer(update) => Some(update.regions),
                _ => None,
            })
            .last()
            .expect("pointer config should be published");
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].id, "strip");
        assert_eq!(regions[0].anchor, PointerRegionAnchor::Top);
        assert_eq!(regions[0].pressure, Some(5.0));
        assert!(!regions[0].outer_edges_only);
        assert_eq!(regions[1].id, "hot-corner:corner");
        assert_eq!(regions[1].anchor, PointerRegionAnchor::BottomRight);
        assert!(regions[1].outer_edges_only);
        assert!(regions[1].ignore_when_fullscreen);
        assert_eq!(regions[1].leave_margin, 8.0);

        let event = |id: &str, phase| PointerRegionEventSnapshot {
            id: id.into(),
            phase,
            output_name: "eDP-1".into(),
            position: shojiwm_lib::ssd::PointerMovePointSnapshot { x: 0.0, y: 0.0 },
            modifiers: shojiwm_lib::ssd::PointerModifierStateSnapshot {
                logo: false,
                alt: false,
                ctrl: false,
                shift: false,
            },
            timestamp: 0,
        };
        assert!(
            runtime
                .pointer_region(&event("strip", PointerRegionPhase::Pressure), 1)
                .expect("region event should be delivered")
                .invoked
        );
        assert!(
            runtime
                .pointer_region(&event("hot-corner:corner", PointerRegionPhase::Enter), 2)
                .expect("hot corner event should be delivered")
                .invoked
        );
        let ids = key_binding_ids(&host).expect("handlers should bind keys");
        assert!(ids.contains(&"strip-pressure-eDP-1".to_string()), "{ids:?}");
        assert!(ids.contains(&"corner-enter".to_string()), "{ids:?}");

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// `COMPOSITOR.cursor`: setPosition and setTransform reach the host at
    /// once, getPosition reads what the compositor published, the app lock
    /// settings ride the pointer config, and a tap's `within` reaches the key
    /// binding entry.
    #[test]
    fn typescript_runtime_controls_the_cursor() {
        use shojiwm_lib::cursor::{
            CursorPositionSnapshot, CursorTransform, RuntimeCursorPositionTarget,
        };
        use shojiwm_lib::runtime_pointer_region::PointerRegionAnchor;

        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir = std::env::temp_dir().join(format!(
            "shojiwm-cursor-control-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Label } from "shoji_wm";
COMPOSITOR.cursor.bindAppLockIgnoreModifier("Super");
COMPOSITOR.key.bind("tap", "Super", () => {}, { on: "release", within: 250 });
COMPOSITOR.key.bind("warp", "Super+W", () => {
  const position = COMPOSITOR.cursor.getPosition();
  COMPOSITOR.key.bind(
    `seen-${position?.x}-${position?.y}-${position?.outputName}`,
    "Super+F3",
    () => {},
  );
  COMPOSITOR.cursor.setPosition({ output: "eDP-1", anchor: "bottom-right", offset: { x: -10 } });
  COMPOSITOR.cursor.setPosition({ x: 5, y: 6 });
  COMPOSITOR.cursor.setAppLockIgnored(true);
  COMPOSITOR.cursor.setTransform({ rotate: 90, scaleX: 2, scaleAxis: 45 });
  COMPOSITOR.cursor.setTransform(null);
});
COMPOSITOR.window.composition = (window) => <Label text={window.title} />;
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let host = RuntimeHost::detached();
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(host.clone());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let mut pointer = None;
        let mut tap_within = None;
        while let Some(message) = host.pop() {
            match message {
                HostMessage::Pointer(update) => pointer = Some(update),
                HostMessage::KeyBindings(update) => {
                    tap_within = update
                        .entries
                        .iter()
                        .find(|entry| entry.id == "tap")
                        .map(|entry| entry.within);
                }
                _ => {}
            }
        }
        let pointer = pointer.expect("pointer config should be published");
        assert_eq!(pointer.app_lock_ignore_modifier.as_deref(), Some("Super"));
        assert!(!pointer.app_lock_ignored);
        assert_eq!(tap_within, Some(Some(250)));

        host.set_cursor_position(CursorPositionSnapshot {
            x: 12.0,
            y: 34.0,
            output_name: Some("eDP-1".into()),
        });
        assert!(
            runtime
                .invoke_key_binding("warp", 1)
                .expect("key binding should run")
                .invoked
        );
        let mut targets = Vec::new();
        let mut ids = Vec::new();
        let mut ignored = None;
        let mut transforms = Vec::new();
        while let Some(message) = host.pop() {
            match message {
                HostMessage::CursorPosition(target) => targets.push(target),
                HostMessage::CursorTransform(transform) => transforms.push(transform),
                HostMessage::KeyBindings(update) => {
                    ids = update.entries.into_iter().map(|entry| entry.id).collect();
                }
                HostMessage::Pointer(update) => ignored = Some(update.app_lock_ignored),
                _ => {}
            }
        }
        assert!(ids.contains(&"seen-12-34-eDP-1".to_string()), "{ids:?}");
        assert_eq!(
            targets,
            vec![
                RuntimeCursorPositionTarget::Output {
                    output: "eDP-1".into(),
                    anchor: PointerRegionAnchor::BottomRight,
                    offset: shojiwm_lib::runtime_pointer_region::PointerRegionOffset {
                        x: -10.0,
                        y: 0.0,
                    },
                },
                RuntimeCursorPositionTarget::Global { x: 5.0, y: 6.0 },
            ]
        );
        assert_eq!(ignored, Some(true));
        assert_eq!(
            transforms,
            vec![
                Some(CursorTransform {
                    rotate: 90.0,
                    scale_x: 2.0,
                    scale_y: 1.0,
                    scale_axis: 45.0,
                }),
                None,
            ]
        );

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    /// `COMPOSITOR.dnd` and `COMPOSITOR.cursor.overrideKind`: a drag reaches
    /// the config, its view and content reach the compositor, the content
    /// follows the drag's signals, and the view goes when the config disposes
    /// of it.
    #[test]
    fn typescript_runtime_draws_drag_views() {
        use shojiwm_lib::cursor::CursorOverride;
        use shojiwm_lib::dnd::{
            DndEventSnapshot, DragAction, DragActions, DragDevice, DragEndKind, DragIconSnapshot,
            DragPoint, DragSnapshot, DragViewAnchor, DragViewCommand,
        };
        use shojiwm_lib::ssd::{DecorationNode, DecorationNodeKind};

        fn find(node: &DecorationNode, matches: &dyn Fn(&DecorationNode) -> bool) -> bool {
            matches(node) || node.children.iter().any(|child| find(child, matches))
        }
        fn label(node: &DecorationNode, text: &str) -> bool {
            find(
                node,
                &|node| matches!(&node.kind, DecorationNodeKind::Label(label) if label.text == text),
            )
        }
        fn slot(node: &DecorationNode) -> bool {
            find(node, &|node| {
                matches!(node.kind, DecorationNodeKind::WindowSlot)
            })
        }

        let repository_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repository root should exist");
        let test_dir =
            std::env::temp_dir().join(format!("shojiwm-drag-view-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_dir).expect("test directory should be created");
        let config_path = test_dir.join("config.tsx");
        std::fs::write(
            &config_path,
            r#"
import { COMPOSITOR, Box, DragIcon, Label, animationVariable } from "shoji_wm";
const fade = animationVariable("fade");
COMPOSITOR.cursor.overrideKind("grabbing");
COMPOSITOR.dnd.event.onStart((drag) => {
  const view = drag.show({
    x: 4,
    opacity: drag.animation.variable(fade)((value) => 1 - value),
    content: () => (
      <Box style={{ padding: 2 }}>
        <DragIcon><Label text="no icon" /></DragIcon>
        {drag.action.value === "copy" ? <Label text={`copy ${drag.mimeTypes[0]}`} /> : null}
      </Box>
    ),
  });
  drag.onEnd((end) => {
    COMPOSITOR.cursor.overrideKind(null);
    if (!end.accepted) view.dispose();
  });
});
COMPOSITOR.window.composition = (window) => <Label text={window.title} />;
"#,
        )
        .expect("test config should be written");
        let args = CommonArgs::parse(
            &[
                "--dev".to_string(),
                "--config".to_string(),
                config_path.display().to_string(),
                "--runtime-dir".to_string(),
                repository_root.display().to_string(),
            ],
            TypeScriptLauncher.extra_args(),
        );
        let host = RuntimeHost::detached();
        let mut runtime =
            shojiwm_lib::runtime_api::RuntimeBoot::new(Box::new(TypeScriptLauncher), &args)
                .launch(host.clone());
        runtime.preload().expect("config should preload");
        runtime.enable().expect("config should enable");

        let mut listens = None;
        let mut overrides = Vec::new();
        while let Some(message) = host.pop() {
            match message {
                HostMessage::EventFilter(update) => listens = Some(update.dnd),
                HostMessage::CursorOverride(kind) => overrides.push(kind),
                _ => {}
            }
        }
        assert_eq!(listens, Some(true), "the config listens to drags");
        assert_eq!(
            overrides,
            vec![Some(CursorOverride::parse("grabbing").unwrap())]
        );

        let commands = |host: &RuntimeHost| {
            std::iter::from_fn(|| host.pop())
                .filter_map(|message| match message {
                    HostMessage::DragView(command) => Some(command),
                    HostMessage::CursorOverride(kind) => {
                        assert_eq!(kind, None, "the override is lifted at the end");
                        None
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let start = DndEventSnapshot::Start {
            drag: DragSnapshot {
                id: 9,
                mime_types: vec!["text/uri-list".into()],
                actions: DragActions {
                    copy: true,
                    move_: true,
                    ask: false,
                },
                action: DragAction::None,
                source_window_id: None,
                target_window_id: None,
                device: DragDevice::Pointer,
                origin: DragPoint { x: 1.0, y: 2.0 },
                icon: Some(DragIconSnapshot {
                    width: 10,
                    height: 10,
                    offset_x: -5,
                    offset_y: -5,
                }),
            },
        };
        assert!(
            runtime
                .dnd_event(&start, 1)
                .expect("start should be delivered")
                .invoked
        );
        let shown = commands(&host);
        let view_id = match shown.first() {
            Some(DragViewCommand::Show {
                view_id,
                drag_id: 9,
                max_linger_ms: Some(5000),
            }) => *view_id,
            other => panic!("expected the view to be shown first: {other:?}"),
        };
        assert!(shown.iter().any(|command| matches!(
            command,
            DragViewCommand::Props { view_id: id, props }
                if *id == view_id
                    && props.anchor == DragViewAnchor::Pointer
                    && props.x == 4.0
                    && props.opacity == 1.0
        )));
        let content = shown
            .iter()
            .find_map(|command| match command {
                DragViewCommand::Content {
                    content: Some(node),
                    ..
                } => Some(node.clone()),
                _ => None,
            })
            .expect("the content should be sent");
        assert!(slot(&content), "the icon goes in a window slot");
        assert!(
            !label(&content, "no icon"),
            "the fallback is not drawn with an icon"
        );

        let update = DndEventSnapshot::Update {
            drag_id: 9,
            action: DragAction::Copy,
            target_window_id: None,
            icon: Some(DragIconSnapshot {
                width: 10,
                height: 10,
                offset_x: -5,
                offset_y: -5,
            }),
        };
        runtime
            .dnd_event(&update, 2)
            .expect("update should be delivered");
        let updated = commands(&host);
        assert!(updated.iter().any(|command| matches!(
            command,
            DragViewCommand::Content { content: Some(node), .. } if label(node, "copy text/uri-list")
        )), "{updated:?}");

        let end = DndEventSnapshot::End {
            drag_id: 9,
            kind: DragEndKind::Dropped,
            accepted: false,
            target_window_id: None,
            position: DragPoint { x: 3.0, y: 4.0 },
        };
        runtime.dnd_event(&end, 3).expect("end should be delivered");
        let ended = commands(&host);
        assert!(
            ended
                .iter()
                .any(|command| matches!(command, DragViewCommand::Dispose { view_id: id } if *id == view_id)),
            "{ended:?}"
        );

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn unhandled_requests_fall_back_to_built_in_behavior() {
        let mut runtime =
            RuntimeHandle::new("none", Box::new(NullRuntime), RuntimeHost::detached());
        let window = shojiwm_lib::ssd::WaylandWindowSnapshot {
            pid: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            tag: None,
            content_type: None,
            id: "w1".into(),
            title: "hello".into(),
            app_id: None,
            position: Default::default(),
            rect: Default::default(),
            is_focused: false,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
        };
        runtime
            .evaluate_window(&window, 0)
            .expect("static decoration should be used");
        assert!(
            runtime
                .scheduler_tick(0.0)
                .unwrap()
                .next_poll_in_ms
                .is_none()
        );
        assert!(!runtime.invoke_key_binding("any", 0).unwrap().invoked);
        assert!(matches!(
            runtime.reload(),
            Err(RuntimeError::Unsupported(_))
        ));
    }
}
