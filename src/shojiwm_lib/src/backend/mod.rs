pub mod async_assets;
pub mod clipped_memory;
pub mod clipped_surface;
pub mod composition;
pub mod composition_caches;
pub mod composition_presentation_tests;
pub mod cursor_transform;
pub mod damage;
pub mod damage_blink;
pub mod decoration;
pub mod dnd;
pub mod exact_texture;
pub mod fps_counter;
pub mod hdr_cursor;
pub mod hdr_pipeline;
pub mod icon;
pub mod image_copy_capture_render;
pub mod lock_scene;
pub mod overlay;
pub mod paint;
pub mod scene3d;
pub mod screencopy_render;
pub mod shader_effect;
mod shader_sampling;
pub mod signature;
pub mod snapshot;
pub mod text;
pub mod transform_probe_tests;
pub mod tty;
pub mod visual;
pub mod window;
pub mod winit;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        drm::DrmNode,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    reexports::{calloop::EventLoop, input::Libinput, wayland_server::Display},
};
use tracing::{error, info, trace, warn};

use crate::{
    activation_environment::publish_activation_environment,
    backend::tty::{
        device_added, device_changed, device_removed, pause_tty_session, render_if_needed,
        resume_tty_session, try_fast_cursor_move,
    },
    config::tty_output_names_match,
    state::ShojiWM,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShojiWMBackend {
    WInit,
    TTY,
}

impl ShojiWMBackend {
    pub fn run(
        &self,
        runtime: crate::runtime_api::RuntimeBoot,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            ShojiWMBackend::WInit => run_winit(runtime),
            ShojiWMBackend::TTY => run_tty_udev(runtime),
        }
    }
}

/// Takes a window's close snapshot from what it shows now, with whichever backend is
/// running. Called right before a close can take that content away: a close request, the
/// client's unmap (a null buffer commit) and the toplevel's destruction.
pub(crate) fn capture_live_snapshot_for_close(
    state: &mut ShojiWM,
    window: &smithay::desktop::Window,
) -> Result<bool, smithay::backend::renderer::gles::GlesError> {
    if state.winit_backend.is_some() {
        winit::capture_live_snapshot_for_close(state, window)
    } else {
        tty::capture_live_snapshot_for_close(state, window)
    }
}

fn tty_maintenance_debug_enabled() -> bool {
    std::env::var_os("SHOJI_TTY_MAINTENANCE_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn run_winit(runtime: crate::runtime_api::RuntimeBoot) -> Result<(), Box<dyn std::error::Error>> {
    crate::activation_environment::disable_by_default();
    let mut event_loop: EventLoop<ShojiWM> = EventLoop::try_new()?;
    let display: Display<ShojiWM> = Display::new()?;
    let mut state = ShojiWM::new(&mut event_loop, display, &runtime);
    publish_activation_environment("winit-wayland-display-pre-init");

    info!("initializing winit backend");
    winit::init_winit(&mut event_loop, &mut state)?;

    crate::process_env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    let _control_socket = crate::control_socket::start(&event_loop.handle(), &state.socket_name);
    publish_activation_environment("winit-wayland-display");

    state.start_xwayland(&event_loop);
    state.enable_initial_decoration_runtime();
    state.warp_cursor_to_initial_output_center();
    state.warmup_decoration_runtime();

    let mut last_idle_maintenance_at = std::time::Instant::now();
    event_loop.run(None, &mut state, |state| {
        winit::after_dispatch(state, &mut last_idle_maintenance_at)
    })?;
    Ok(())
}

pub fn run_tty_udev(
    runtime: crate::runtime_api::RuntimeBoot,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop: EventLoop<ShojiWM> = EventLoop::try_new()?;
    let display: Display<ShojiWM> = Display::new()?;
    let mut state = ShojiWM::new(&mut event_loop, display, &runtime);
    crate::process_env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    let _control_socket = crate::control_socket::start(&event_loop.handle(), &state.socket_name);
    publish_activation_environment("tty-wayland-display");
    state.start_xwayland(&event_loop);

    let (mut session, session_notifier) = LibSeatSession::new()?;
    let seat_name = session.seat();
    info!(seat = %seat_name, "initialized tty session");
    state.tty_session = Some(session.clone());

    let udev = UdevBackend::new(&seat_name)?;
    crate::backlight::start_monitor(&event_loop.handle());
    crate::power::start(&mut state, &event_loop.handle());

    let mut libinput =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    libinput.udev_assign_seat(&seat_name).map_err(|_| "")?;
    let libinput_backend = LibinputInputBackend::new(libinput.clone());

    event_loop
        .handle()
        .insert_source(libinput_backend, |event, _, state| {
            if !state.tty_session_active {
                return;
            }
            state.record_event_source_wake("libinput");
            state.request_tty_maintenance("libinput");
            state.handle_libinput_input_event(&event);
            state.process_input_event(event);
        })?;

    event_loop.handle().insert_source(
        session_notifier,
        move |event, &mut (), state| match event {
            SessionEvent::PauseSession => {
                info!("pausing tty session");
                state.tty_session_active = false;
                state.stop_key_binding_repeat();
                libinput.suspend();
                pause_tty_session(state);
            }
            SessionEvent::ActivateSession => {
                info!("resuming tty session");
                state.tty_session_active = true;
                // Keys and buttons let go on another VT sent us no release.
                state.modifier_tap.reset();
                state.consumed_pointer_buttons.clear();
                if let Err(err) = libinput.resume() {
                    warn!(?err, "failed to resume libinput context");
                }
                resume_tty_session(state);
                state.reapply_gamma();
            }
        },
    )?;

    let primary_node = primary_gpu(session.seat())?
        .as_ref()
        .map(DrmNode::from_path)
        .transpose()?;
    if let Some(primary_node) = primary_node {
        info!(?primary_node, "selected primary drm node");
    } else {
        warn!("no primary drm node reported by smithay");
    }

    let candidates = udev
        .device_list()
        .map(|(dev_id, path)| {
            let node = DrmNode::from_dev_id(dev_id)?;
            Ok(TtyDeviceCandidate {
                node,
                path: path.to_path_buf(),
                connected_connectors: connected_drm_connectors(path),
                is_primary: primary_node.is_some_and(|primary| primary == node),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;

    if candidates.is_empty() {
        return Err("no drm devices found for tty backend".into());
    }

    for candidate in &candidates {
        if candidate.connected_connectors.is_empty() {
            info!(
                ?candidate.node,
                path = ?candidate.path,
                is_primary = candidate.is_primary,
                "discovered drm device without connected connectors"
            );
        } else {
            info!(
                ?candidate.node,
                path = ?candidate.path,
                is_primary = candidate.is_primary,
                connectors = ?candidate.connected_connectors,
                "discovered drm device with connected connectors"
            );
        }
    }

    let selected_devices = select_tty_devices(&candidates)?;
    state.tty_gpu_paths = candidates
        .iter()
        .map(|candidate| (candidate.node, candidate.path.clone()))
        .collect();
    let mut render_gpu_error = None;
    let selected_devices = choose_render_gpu(
        &mut state,
        &candidates,
        selected_devices,
        &mut render_gpu_error,
    );
    state.tty_device_paths = selected_devices
        .iter()
        .map(|candidate| (candidate.node, candidate.path.clone()))
        .collect();
    info!(
        selected = ?selected_devices
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>(),
        "selected tty drm devices"
    );

    for candidate in selected_devices {
        let outputs_before = state.space.outputs().count();
        info!(
            ?candidate.node,
            path = ?candidate.path,
            connectors = ?candidate.connected_connectors,
            "initializing drm device"
        );
        let added = device_added(
            &mut state,
            &event_loop.handle(),
            &mut session,
            candidate.node,
            &candidate.path,
        );
        match added {
            Ok(()) => {}
            // The first GPU that comes up composites everything (see `tty::device_added`).
            // One that fails before that leaves the job to the next one.
            Err(err) if state.dmabuf_global.is_none() => {
                warn!(
                    ?candidate.node,
                    path = ?candidate.path,
                    ?err,
                    "failed to initialize the gpu meant to composite; trying the next one"
                );
                if state.tty_backends.contains_key(&candidate.node) {
                    device_removed(&mut state, candidate.node);
                }
                continue;
            }
            // It became the render GPU and failed after that: no session without it.
            Err(err) if state.tty_render_node == Some(candidate.node) => return Err(err),
            Err(err) => {
                warn!(
                    ?candidate.node,
                    path = ?candidate.path,
                    ?err,
                    "failed to initialize drm device; its outputs stay dark"
                );
                if state.tty_backends.contains_key(&candidate.node) {
                    device_removed(&mut state, candidate.node);
                }
                continue;
            }
        }

        let outputs_after = state.space.outputs().count();
        if outputs_after == outputs_before {
            warn!(
                ?candidate.node,
                path = ?candidate.path,
                "drm device initialized but did not add any outputs"
            );
        }
    }

    if state.dmabuf_global.is_none() {
        return Err("no gpu could be initialized to composite on".into());
    }
    state.refresh_gpus();

    let udev_loop_handle = event_loop.handle();
    let mut udev_session = session.clone();
    event_loop
        .handle()
        .insert_source(udev, move |event, _, state| {
            state.record_event_source_wake("udev");
            'event: {
            match event {
                UdevEvent::Added { device_id, path } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, ?path, "failed to resolve added drm node");
                        break 'event;
                    };
                    state.tty_gpu_paths.insert(node, path.clone());
                    if state.tty_backends.contains_key(&node) {
                        break 'event;
                    }
                    info!(?node, ?path, "udev added drm device");
                    if std::env::var_os("SHOJI_TTY_DRM_DEVICE").is_none() {
                        state.tty_device_paths.insert(node, path.clone());
                    }
                    if let Err(err) =
                        device_added(state, &udev_loop_handle, &mut udev_session, node, &path)
                    {
                        warn!(?node, ?path, ?err, "failed to initialize added drm device");
                        if state.tty_backends.contains_key(&node) {
                            device_removed(state, node);
                        }
                    }
                    state.notify_runtime_outputs_changed();
                }
                UdevEvent::Changed { device_id } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, "failed to resolve changed drm node");
                        break 'event;
                    };
                    info!(?node, "udev drm device changed");
                    if !state.tty_session_active {
                        // Scanning connectors on a paused device half-applies
                        // the change: the scanner records the new topology but
                        // CRTC setup fails with DeviceInactive, and the first
                        // post-resume commit then fails its atomic test
                        // against the stale state. Re-run after resume.
                        info!(
                            ?node,
                            "tty session paused; deferring drm device change",
                        );
                        if !state.pending_tty_device_changes
                            .contains(
                                &node,
                            ) {
                            state.pending_tty_device_changes.push(node);
                        }
                        break 'event;
                    }
                    if !state.tty_backends.contains_key(&node) {
                        tty::open_tty_device(state, node);
                        break 'event;
                    }
                    if let Err(err) = device_changed(state, node) {
                        if tty::error_chain_has_permission_denied(err.as_ref()) {
                            // The flag above said the session was still active,
                            // but DRM master was in fact already gone — logind
                            // had not dispatched `PauseSession` yet. So this
                            // scan half-applied exactly as the comment above
                            // warns, and merely warning here would leave the
                            // new topology recorded with no working CRTC and
                            // nothing to re-arm it: both panels stay dark for
                            // the rest of the session.
                            //
                            // `render_surface` already drops the flag when it
                            // observes the loss first, but the loss can just as
                            // easily surface here — a connector event arriving
                            // at suspend entry reaches the scanner before any
                            // frame is queued. Close that door too: drop the
                            // flag and queue the node so the post-resume replay
                            // rebuilds this device from scratch.
                            info!(
                                ?node,
                                "drm device change lost drm access mid-scan; deferring until session resume",
                            );
                            state.tty_session_active = false;
                            if !state.pending_tty_device_changes.contains(&node) {
                                state.pending_tty_device_changes.push(node);
                            }
                            break 'event;
                        }
                        warn!(?node, ?err, "failed to process drm device change");
                    }
                }
                UdevEvent::Removed { device_id } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, "failed to resolve removed drm node");
                        break 'event;
                    };
                    device_removed(state, node);
                    state.tty_device_paths.remove(&node);
                    state.tty_gpu_paths.remove(&node);
                }
            }
            }
            // Displays come and go with these events, and so do GPUs.
            state.refresh_gpus();
        })?;

    if state.space.outputs().next().is_none() {
        return Err(
            "tty backend did not find any connected drm outputs; set SHOJI_TTY_DRM_DEVICE=/dev/dri/cardN to override device selection"
                .into(),
        );
    }

    info!(socket = ?state.socket_name, "set wayland display for tty backend");
    state.enable_initial_decoration_runtime();
    // Shown only now: a config that loads clears the config error in `enable`.
    if let Some(error) = render_gpu_error
        && state.config_error_report.is_none()
    {
        state.config_error_report = Some(crate::config_error::ConfigErrorReport::runtime(error));
        state.schedule_redraw();
    }
    state.warp_cursor_to_initial_output_center();
    state.warmup_decoration_runtime();

    let maintenance_debug = tty_maintenance_debug_enabled();
    let mut last_idle_maintenance_at = Instant::now();
    while state.is_running {
        // Block until a real event arrives, matching niri's `event_loop.run(None, ...)`.
        // Using `Some(Duration::ZERO)` when `needs_redraw` is set spun the loop because
        // `refresh_window_decorations_for_output` (and other render-path code) calls
        // `schedule_redraw()` while rendering; that kept `needs_redraw=true` every turn,
        // and with an unconditional `flush_clients()` the spin became a 10k-iter/sec CPU
        // spike under Firefox. The redraw state machine + VBlank/frame-callback throttling
        // naturally rate-limit real work, so we don't need a non-blocking poll here.
        if let Err(error) = event_loop.dispatch(None, &mut state) {
            error!(
                error = ?error,
                "tty event loop dispatch failed; shutting down"
            );
            break;
        }

        // Gated post-dispatch maintenance.
        //
        // The wayland-display fd is registered with level-triggered polling; when a client
        // (notably Firefox) leaves data buffered but `wl_event_loop_dispatch` reports zero fd
        // events, the source keeps firing every iteration. Running `space.refresh()` /
        // `cleanup_popups` / `flush_clients()` unconditionally on every spin turned that into
        // a >10k-iterations/sec busy loop. We keep the niri-style per-commit `schedule_redraw()`
        // discipline from `handlers::compositor` (so Firefox's non-presented root-surface
        // commits no longer wake the compositor), and gate maintenance here on real signals.
        //
        // Popup-heavy clients such as noctalia's right-click menu stay responsive because their
        // `xdg_popup` / `wl_subsurface` commits hit the `schedule_redraw()` branches in the
        // shell handlers, and `state.needs_redraw` is included in the gate below.
        let event_source_wakes = state.take_event_source_wake_counts();
        let maintenance_pending = state.take_tty_maintenance_pending();
        let maintenance_reasons = state.take_tty_maintenance_reasons();
        let dispatched_wayland_requests = state.take_wayland_display_dispatched_request_count();
        let allow_idle_maintenance = last_idle_maintenance_at.elapsed() >= Duration::from_secs(1);
        let should_run_maintenance = maintenance_pending
            || dispatched_wayland_requests > 0
            || state.needs_redraw
            || allow_idle_maintenance;

        if maintenance_debug
            && (should_run_maintenance
                || !event_source_wakes.is_empty()
                || dispatched_wayland_requests > 0)
        {
            info!(
                needs_redraw = state.needs_redraw,
                maintenance_pending,
                maintenance_reasons = ?maintenance_reasons,
                allow_idle_maintenance,
                dispatched_wayland_requests,
                event_source_wakes = ?event_source_wakes,
                "tty maintenance decision",
            );
        }

        let mut ran_pre_render_maintenance = false;
        if should_run_maintenance {
            ran_pre_render_maintenance = true;
            let window_count_before_refresh = state.space.elements().count();
            state.space.refresh();
            let window_count_after_refresh = state.space.elements().count();
            if window_count_after_refresh != window_count_before_refresh {
                state.schedule_redraw();
            }
            state.cleanup_popups_with_debug("tty-pre-render-maintenance");
            // Connectors whose first modeset was rejected -- typically the first
            // post-resume commit -- hold no surface and will never be offered by
            // the scanner again, because it already recorded them as connected.
            // This tick and `resume_tty_session` are the only things that re-arm
            // them; it is a no-op with an empty queue.
            tty::retry_pending_connectors(&mut state);
        }

        // Cursor fast path: pointer motion whose only visual effect is the
        // cursor position skips the full render and just moves the DRM cursor
        // plane. Any other pending damage wins — the full render repositions
        // the cursor plane anyway.
        if state.cursor_fast_move_pending {
            state.cursor_fast_move_pending = false;
            if !state.needs_redraw && !try_fast_cursor_move(&mut state, &event_loop.handle()) {
                state.schedule_redraw();
            }
        }

        let mut rendered_this_iteration = false;
        if state.needs_redraw {
            trace!("tty loop observed pending redraw");
            rendered_this_iteration = true;
        }
        // A render/page-flip failure here would otherwise propagate up to
        // `main() -> Result`, where Rust's default `Termination` prints it to
        // stderr and exits — bypassing both the tracing log and the panic hook
        // (it is an `Err` return, not a panic). Log it via tracing first so the
        // failure is captured in the session log before we tear down.
        if let Err(err) = render_if_needed(&mut state, &event_loop.handle()) {
            // Safety net. Effect failures are normally absorbed where they happen (a broken
            // shader becomes a pass-through, a failing pipeline hands back its input); anything
            // config-caused that still gets this far costs a frame, not the session. A GLSL
            // typo used to end up here as `Gles(ShaderCompileError)` and killed the compositor
            // — on startup as well, leaving a session that could not boot.
            if crate::backend::tty::render_error_is_config_caused(err.as_ref()) {
                error!(error = ?err, "tty render iteration failed on a config-caused effect error; continuing");
                if state.config_error_report.is_none() {
                    state.config_error_report =
                        Some(crate::config_error::ConfigErrorReport::runtime(format!(
                            "rendering failed because of an effect in the config: {err}"
                        )));
                }
            } else {
                error!(error = ?err, "tty render iteration failed; shutting down");
                return Err(err);
            }
        }

        // Always flush client output buffers, even on iterations where we skipped
        // `space.refresh()` / popup cleanup. `flush_clients()` just writev()s each
        // client's pending output; the Firefox CPU regression came from `space.refresh()`
        // + `cleanup_popups()`, not from flushing. Skipping the flush delayed
        // server→client messages (pointer events, frame callbacks, protocol replies) that
        // don't themselves trigger `schedule_redraw`, which showed up as a small but
        // perceptible lag when opening the noctalia shell right-click menu.
        if let Err(error) = state.display_handle.flush_clients() {
            warn!(
                error = ?error,
                raw_os_error = ?error.raw_os_error(),
                "failed to flush pending wayland client events"
            );
        }
        if ran_pre_render_maintenance && !rendered_this_iteration && !state.needs_redraw {
            last_idle_maintenance_at = Instant::now();
        }
    }

    info!("tty backend loop exited");
    Ok(())
}

#[derive(Debug, Clone)]
struct TtyDeviceCandidate {
    node: DrmNode,
    path: PathBuf,
    connected_connectors: Vec<String>,
    is_primary: bool,
}

/// Put the render GPU first: the first GPU opened composites everything (see
/// `tty::device_added`). `SHOJI_RENDER_GPU` picks it, else the config
/// (`COMPOSITOR.gpu.selectRender`), else the order of `select_tty_devices` stays.
fn choose_render_gpu<'a>(
    state: &mut ShojiWM,
    candidates: &'a [TtyDeviceCandidate],
    selected: Vec<&'a TtyDeviceCandidate>,
    config_error: &mut Option<String>,
) -> Vec<&'a TtyDeviceCandidate> {
    // Nothing to choose from: the config is not even asked, so a single-GPU
    // machine starts exactly as before.
    if candidates.len() < 2 {
        return selected;
    }
    let auto = selected.first().map(|candidate| candidate.node);
    let mut gpus = candidates
        .iter()
        .map(|candidate| {
            let mut gpu = crate::gpu::describe_gpu(&candidate.path);
            gpu.is_render = auto == Some(candidate.node);
            gpu.in_use = selected
                .iter()
                .any(|selected| selected.node == candidate.node);
            (gpu, candidate)
        })
        .collect::<Vec<_>>();
    gpus.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
    let (gpus, gpu_candidates): (Vec<_>, Vec<_>) = gpus.into_iter().unzip();

    let from_env = crate::gpu::render_gpu_env_override();
    let chosen_by_env = from_env.is_some();
    let source = if chosen_by_env {
        "SHOJI_RENDER_GPU"
    } else {
        "COMPOSITOR.gpu.selectRender"
    };
    let choice = match from_env {
        Some(crate::gpu::RenderGpuChoice::Gpu(choice)) => choice,
        Some(crate::gpu::RenderGpuChoice::Auto) => {
            info!("SHOJI_RENDER_GPU=auto: choosing the render gpu automatically");
            return selected;
        }
        None => match state.config_runtime.select_render_gpu(&gpus) {
            Ok(crate::gpu::RenderGpuChoice::Auto) => return selected,
            Ok(crate::gpu::RenderGpuChoice::Gpu(choice)) => choice,
            Err(error) => {
                warn!(
                    ?error,
                    "the config failed to choose the render gpu; choosing automatically"
                );
                *config_error = Some(format!("{source} failed: {error}"));
                return selected;
            }
        },
    };
    let Some(index) = gpus.iter().position(|gpu| gpu.matches(&choice)) else {
        let known = gpus.iter().map(|gpu| gpu.id.as_str()).collect::<Vec<_>>();
        warn!(%choice, source, ?known, "the render gpu named matches no gpu; choosing automatically");
        if chosen_by_env {
            return selected;
        }
        *config_error = Some(format!(
            "{source} chose {choice:?}, which matches no GPU (known: {known:?})"
        ));
        return selected;
    };
    let chosen = gpu_candidates[index];
    let others_excluded = std::env::var_os("SHOJI_TTY_DRM_DEVICE").is_some();
    match put_render_gpu_first(
        &selected,
        chosen,
        |candidate| candidate.node,
        others_excluded,
    ) {
        Some(reordered) => {
            info!(
                gpu = %gpus[index].id,
                card = %gpus[index].dynamic_card_id,
                source,
                "chose the render gpu"
            );
            reordered
        }
        None => {
            warn!(
                gpu = %gpus[index].id,
                source,
                "the render gpu named is left out by SHOJI_TTY_DRM_DEVICE; choosing automatically"
            );
            selected
        }
    }
}

/// `selected` with `chosen` moved (or, when it was not going to be opened,
/// added) to the front. `None` when `SHOJI_TTY_DRM_DEVICE` named the GPUs to
/// open and `chosen` is not one of them: that list is not overridden.
fn put_render_gpu_first<T: Copy, K: PartialEq>(
    selected: &[T],
    chosen: T,
    key: impl Fn(T) -> K,
    others_excluded: bool,
) -> Option<Vec<T>> {
    let chosen_key = key(chosen);
    let present = selected.iter().any(|&item| key(item) == chosen_key);
    if !present && others_excluded {
        return None;
    }
    let mut reordered = Vec::with_capacity(selected.len() + usize::from(!present));
    reordered.push(chosen);
    reordered.extend(
        selected
            .iter()
            .copied()
            .filter(|&item| key(item) != chosen_key),
    );
    Some(reordered)
}

fn select_tty_devices(
    candidates: &[TtyDeviceCandidate],
) -> Result<Vec<&TtyDeviceCandidate>, Box<dyn std::error::Error>> {
    let desired_outputs = std::env::var_os("SHOJI_TTY_OUTPUT")
        .map(|value| {
            value
                .to_string_lossy()
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|outputs| !outputs.is_empty());

    if let Some(override_value) = std::env::var_os("SHOJI_TTY_DRM_DEVICE") {
        if override_value == "all" {
            return Ok(candidates.iter().collect());
        }

        let override_values = override_value
            .to_string_lossy()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let selected = candidates
            .iter()
            .filter(|candidate| {
                override_values
                    .iter()
                    .any(|value| path_matches_override(&candidate.path, OsStr::new(value)))
            })
            .collect::<Vec<_>>();

        if selected.is_empty() {
            return Err(format!(
                "SHOJI_TTY_DRM_DEVICE={:?} did not match any discovered drm device",
                override_value
            )
            .into());
        }

        return Ok(selected);
    }

    let candidates = if let Some(desired_outputs) = &desired_outputs {
        let selected = candidates
            .iter()
            .filter(|candidate| {
                candidate.connected_connectors.iter().any(|connector| {
                    desired_outputs
                        .iter()
                        .any(|desired| tty_output_names_match(desired, connector))
                })
            })
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(format!(
                "SHOJI_TTY_OUTPUT={:?} did not match any connected drm connector",
                desired_outputs
            )
            .into());
        }
        selected
    } else {
        candidates.iter().collect::<Vec<_>>()
    };

    // Every GPU is opened, also the ones with nothing connected yet: monitors plugged into
    // them later are found by force-probing on udev change events, as in KWin (see
    // `tty::open_tty_device` for why a GPU is not opened on demand instead). The first one
    // opened becomes the GPU clients render with (it hosts the linux-dmabuf global), so it
    // goes first: the one driving the built-in panel, which on a hybrid laptop is the iGPU.
    // `primary_gpu` is no help there, since without a `boot_vga` GPU it falls back to the
    // lowest card number, which may well be the dGPU.
    let mut connected = candidates
        .iter()
        .copied()
        .filter(|candidate| !candidate.connected_connectors.is_empty())
        .collect::<Vec<_>>();
    if !connected.is_empty() {
        connected.sort_by_key(|candidate| {
            std::cmp::Reverse((
                candidate
                    .connected_connectors
                    .iter()
                    .any(|connector| is_internal_panel_connector(connector)),
                candidate.is_primary,
                candidate.connected_connectors.len(),
            ))
        });
        connected.extend(
            candidates
                .iter()
                .copied()
                .filter(|candidate| candidate.connected_connectors.is_empty()),
        );
        return Ok(connected);
    }

    let primary = candidates
        .iter()
        .filter(|candidate| candidate.is_primary)
        .collect::<Vec<_>>();
    if !primary.is_empty() {
        warn!("no connected drm connectors detected; falling back to primary gpu");
        return Ok(vec![primary[0]]);
    }

    warn!(
        "no connected drm connectors detected and no primary gpu match found; falling back to first drm device"
    );
    Ok(vec![&candidates[0]])
}

/// `cardN-eDP-1` and the like: a laptop's built-in panel.
fn is_internal_panel_connector(connector: &str) -> bool {
    let name = connector
        .split_once('-')
        .map_or(connector, |(_, name)| name);
    ["eDP", "LVDS", "DSI"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn path_matches_override(path: &Path, override_value: &OsStr) -> bool {
    path == Path::new(override_value) || path.file_name().is_some_and(|name| name == override_value)
}

pub(crate) fn connected_drm_connectors(card_path: &Path) -> Vec<String> {
    let Some(card_name) = card_path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };

    fs::read_dir("/sys/class/drm")
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with(card_name) && name.as_bytes().get(card_name.len()) == Some(&b'-'))
                .then_some((name.to_string(), entry.path()))
        })
        .filter_map(|(name, path)| {
            let status = fs::read_to_string(path.join("status")).ok()?;
            (status.trim() == "connected").then_some(name)
        })
        .collect()
}

#[cfg(test)]
mod render_gpu_tests {
    use super::put_render_gpu_first;

    fn first(selected: &[u32], chosen: u32, others_excluded: bool) -> Option<Vec<u32>> {
        put_render_gpu_first(selected, chosen, |gpu| gpu, others_excluded)
    }

    #[test]
    fn the_chosen_gpu_moves_to_the_front() {
        assert_eq!(first(&[1, 2, 3], 3, false), Some(vec![3, 1, 2]));
        assert_eq!(first(&[1, 2, 3], 1, false), Some(vec![1, 2, 3]));
        // A list SHOJI_TTY_DRM_DEVICE made is reordered all the same.
        assert_eq!(first(&[1, 2], 2, true), Some(vec![2, 1]));
    }

    #[test]
    fn a_gpu_that_was_not_going_to_be_opened_is_added() {
        assert_eq!(first(&[1], 2, false), Some(vec![2, 1]));
    }

    #[test]
    fn a_gpu_left_out_by_shoji_tty_drm_device_stays_out() {
        assert_eq!(first(&[1], 2, true), None);
    }
}
