use std::hash::{Hash, Hasher};

use crate::backend::signature::{SignatureHasher, hash_debug};
use std::{
    collections::HashMap,
    os::fd::AsRawFd,
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::{Fourcc, format::FormatSet, gbm::GbmAllocator},
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode,
            VrrSupport,
            compositor::{CursorMoveOutcome, FrameFlags, PrimaryPlaneElement},
            exporter::gbm::{GbmFramebufferExporter, NodeFilter},
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        egl::{EGLContext, EGLDisplay, context::ContextPriority},
        renderer::{
            Bind, Color32F, ExportMem, ImportDma, ImportEgl, ImportMemWl, Offscreen, Renderer,
            Texture,
            damage::OutputDamageTracker,
            element::{
                AsRenderElements, Element, Id, Kind, RenderElement, RenderElementPresentationState,
                RenderElementStates, RenderingReason, UnderlyingStorage,
                memory::MemoryRenderBuffer,
                solid::SolidColorRenderElement,
                surface::WaylandSurfaceRenderElement,
                texture::TextureRenderElement,
                utils::{
                    Relocate, RelocateRenderElement, RescaleRenderElement, select_dmabuf_feedback,
                },
            },
            gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture},
            utils::{CommitCounter, DamageBag, DamageSet, OpaqueRegions},
        },
        session::{Session, libseat::LibSeatSession},
    },
    desktop::{PopupManager, layer_map_for_output},
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    output::{Mode as WlMode, Output, PhysicalProperties},
    reexports::{
        calloop::{
            LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::control::{ModeTypeFlags, connector, crtc},
        gbm::{BufferObjectFlags, Device, Format},
        rustix::fs::OFlags,
        wayland_protocols::wp::{
            linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags,
            presentation_time::server::wp_presentation_feedback,
        },
        wayland_server::Resource,
    },
    render_elements,
    utils::{
        Buffer, DeviceFd, IsAlive, Logical, Monotonic, Physical, Point, Rectangle, Scale, Size,
        Transform, user_data::UserDataMap,
    },
    wayland::{
        background_effect::BackgroundEffectSurfaceCachedState,
        compositor,
        dmabuf::{DmabufFeedback, DmabufFeedbackBuilder},
    },
};
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use tracing::{debug, error, info, trace, warn};

use crate::{
    backend::damage,
    backend::damage_blink,
    backend::decoration,
    backend::snapshot,
    backend::visual::{
        WindowVisualState, is_identity_visual_geometry, requires_full_window_snapshot,
        root_physical_origin, root_physical_origin_precise, transformed_rect,
        transformed_root_rect, window_visual_state,
    },
    backend::window as window_render,
    config::DisplayModePreference,
    drawing::PointerRenderElement,
    presentation::{take_presentation_feedback, update_primary_scanout_output},
    ssd::{EffectInput, PopupLayer, WindowSourceInclude},
    state::ShojiWM,
};
use smithay::wayland::presentation::Refresh;

// Keep hardware cursor updates on the cursor plane, but force window/layer content through
// the compositor for now.
//
// Keep primary, overlay, and cursor plane scanout enabled. Unlike niri's
// default, overlay assignment measurably improves performance on the target
// NVIDIA system.
//
// The earlier worry that primary scanout would skip our SSD/decorations is
// handled by smithay's `DrmCompositor`: plane assignment only picks the
// primary plane when a single element can realize the whole frame, i.e.
// nothing else (no decorations, no layer-shell, no shader effects) needs to
// be drawn on top. Multi-element frames fall back to the GL compositing
// path automatically, so decorations cannot disappear under this flag.
const TTY_FRAME_FLAGS: FrameFlags = FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
    .union(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT)
    .union(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);

fn frame_liveness_debug_enabled() -> bool {
    std::env::var_os("SHOJI_FRAME_LIVENESS_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn output_render_debug_enabled() -> bool {
    std::env::var_os("SHOJI_OUTPUT_RENDER_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

/// An output with `directScanout: false` composites every frame: no client buffer goes onto
/// the primary or an overlay plane. The cursor plane stays. A tearing window still gets an
/// async flip, of the composited buffer.
fn with_direct_scanout_setting(
    flags: FrameFlags,
    config: Option<&crate::config::RuntimeOutputConfig>,
) -> FrameFlags {
    if config.and_then(|config| config.direct_scanout) == Some(false) {
        flags
            .difference(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY)
            .difference(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT)
    } else {
        flags
    }
}

fn overlay_planes_disabled() -> bool {
    std::env::var_os("SHOJI_DISABLE_OVERLAY_PLANES")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn direct_scanout_debug_enabled() -> bool {
    std::env::var_os("SHOJI_DIRECT_SCANOUT_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn direct_scanout_debug_log_allowed(output_name: &str) -> bool {
    static LAST_LOGGED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let Ok(mut last_logged) = LAST_LOGGED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    else {
        return false;
    };
    let now = Instant::now();
    if last_logged
        .get(output_name)
        .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(1))
    {
        return false;
    }
    last_logged.insert(output_name.to_string(), now);
    true
}

fn window_effect_debug_enabled() -> bool {
    std::env::var_os("SHOJI_WINDOW_EFFECT_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn managed_rect_debug_enabled() -> bool {
    std::env::var_os("SHOJI_MANAGED_RECT_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn kinetic_scroll_trace_debug_enabled() -> bool {
    std::env::var_os("SHOJI_KINETIC_SCROLL_TRACE")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn animation_timing_debug_enabled() -> bool {
    std::env::var_os("SHOJI_ANIMATION_TIMING_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn animation_spike_threshold_ms() -> f64 {
    std::env::var("SHOJI_ANIMATION_SPIKE_THRESHOLD_MS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| *value > 0.0)
        .unwrap_or(12.0)
}

fn animation_gap_debug_enabled() -> bool {
    std::env::var_os("SHOJI_ANIMATION_GAP_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn animation_gap_threshold_ms() -> f64 {
    std::env::var("SHOJI_ANIMATION_GAP_THRESHOLD_MS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| *value > 0.0)
        .unwrap_or(80.0)
}

fn browser_cpu_debug_enabled() -> bool {
    std::env::var_os("SHOJI_BROWSER_CPU_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn mpv_frame_debug_enabled() -> bool {
    std::env::var_os("SHOJI_MPV_FRAME_DEBUG").is_some_and(|value| value != "0" && !value.is_empty())
}

/// Flip observations kept per output for `vblank_grid`.
const VBLANK_GRID_HISTORY: usize = 32;
/// How late an observation may be and still count as handled promptly.
const VBLANK_GRID_PROMPT: Duration = Duration::from_millis(1);

/// Places the latest flip-completion observation on the output's vblank grid.
///
/// An observation may be the time its event was handled rather than a driver timestamp:
/// never earlier than the real vblank, later by a varying delay (up to most of a frame
/// while the main thread is busy). Most events are handled promptly, so the grid phase is
/// the one the most recent observations land just after (within `VBLANK_GRID_PROMPT`),
/// taken from among the observations themselves; ties go to the one that leaves them
/// least late in total. A lone offset cannot tell a late event from an early grid, but a
/// few dozen of them can.
///
/// Returns the vblank the latest flip completed at and the first vblank after the
/// observation, which is when a frame rendered now can be shown.
fn vblank_grid(
    history: &std::collections::VecDeque<Duration>,
    observed: Duration,
    period: Duration,
) -> (Duration, Duration) {
    if period.is_zero() || history.is_empty() {
        return (observed, observed + period);
    }
    let period_s = period.as_secs_f64();
    let lateness = |time: Duration, phase: Duration| {
        (time.as_secs_f64() - phase.as_secs_f64()).rem_euclid(period_s)
    };
    let prompt_s = VBLANK_GRID_PROMPT.as_secs_f64();
    let fit = |phase: Duration| -> (usize, f64) {
        let mut prompt = 0;
        let mut total = 0.0;
        for time in history {
            let late = lateness(*time, phase);
            if late <= prompt_s {
                prompt += 1;
            }
            total += late;
        }
        (prompt, total)
    };
    let phase = history
        .iter()
        .copied()
        .max_by(|left, right| {
            let (left_prompt, left_total) = fit(*left);
            let (right_prompt, right_total) = fit(*right);
            left_prompt
                .cmp(&right_prompt)
                .then_with(|| right_total.total_cmp(&left_total))
        })
        .unwrap_or(observed);
    let vblank = observed.saturating_sub(Duration::from_secs_f64(lateness(observed, phase)));
    let mut next = vblank + period;
    while next <= observed {
        next += period;
    }
    (vblank, next)
}

/// Each flip is a frame of its own, so it cannot share a presentation time with the previous
/// one; that happens when a phase re-estimate or an event handled after the following vblank
/// lands both on the same grid point. The bump is only one period past the grid: flips that
/// come faster than the refresh period (tearing flips from a fullscreen game) would otherwise
/// push the target a period further every flip, running seconds ahead of the clock over a long
/// session, and every window animation sampled at that time finished instantly.
fn ratchet_frame_target(
    last: Option<Duration>,
    grid_next: Duration,
    frame_duration: Duration,
) -> Duration {
    match last {
        Some(last)
            if grid_next < last + frame_duration / 2
                && last + frame_duration <= grid_next + frame_duration =>
        {
            last + frame_duration
        }
        _ => grid_next,
    }
}

fn sanitize_next_frame_target(
    next_frame_target: Option<Duration>,
    fallback_frame_time: Duration,
    frame_duration: Duration,
) -> (Duration, bool) {
    let stale_before = fallback_frame_time
        .checked_sub(frame_duration)
        .unwrap_or(Duration::ZERO);
    // The target is at most about a period past the fallback (now + one period); anything
    // further is a bad prediction, and sampling animations there skips them to their end.
    let too_far_after = fallback_frame_time + frame_duration * 2;
    match next_frame_target {
        Some(target) if target < stale_before || target > too_far_after => {
            (fallback_frame_time, true)
        }
        Some(target) => (target, false),
        None => (fallback_frame_time, false),
    }
}

pub(super) fn error_chain_has_permission_denied(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|source| source.kind() == std::io::ErrorKind::PermissionDenied)
        {
            return true;
        }
        current = error.source();
    }
    false
}

/// Whether a render/commit error chain bottoms out in a failed DRM atomic
/// test (`DrmError::TestFailed`). That means the kernel rejected the screen
/// configuration itself — expected after suspend/resume when the connector
/// topology changed during sleep — and the surface should be rebuilt rather
/// than treated as a fatal render failure.
fn error_chain_has_drm_test_failed(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if matches!(
            error.downcast_ref::<DrmError>(),
            Some(DrmError::TestFailed(_),)
        ) {
            return true;
        }
        current = error.source();
    }
    false
}

/// Whether a render/commit error chain bottoms out in the kernel *rejecting* an
/// atomic commit outright (`DrmError::Access` carrying `EINVAL`).
///
/// This is the page-flip sibling of `error_chain_has_drm_test_failed`. A
/// TEST_ONLY commit the kernel refuses surfaces as `DrmError::TestFailed`, but
/// the real commit that follows surfaces as
/// `Access { errmsg: "Page flip commit failed", source: EINVAL }` -- a
/// different variant carrying the same meaning: this configuration is not one
/// the kernel will accept right now.
///
/// Treating only the first as recoverable is what turned a rejected
/// post-resume page flip into `tty render iteration failed; shutting down` --
/// the compositor exiting and taking the whole login session with it, several
/// seconds after the output had connected perfectly well. Both deserve the same
/// bounded surface rebuild. `reset_surface_after_commit_failure` still ends the
/// session if one CRTC keeps failing inside its window, so a configuration the
/// kernel will never accept cannot spin the render loop forever.
///
/// Deliberately narrow. EACCES is handled earlier (the session-paused path, and
/// `error_chain_has_permission_denied`), and EAGAIN/EINTR are transient
/// conditions smithay itself classifies as `TemporaryFailure`. Only EINVAL means
/// "the kernel looked at this configuration and said no".
///
/// EBUSY was excluded here on that same reasoning. That was wrong, and it cost a
/// login session -- see `error_chain_has_busy_commit`.
fn error_chain_has_rejected_commit(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.downcast_ref::<DrmError>().is_some_and(|drm| {
            matches!(
                drm,
                DrmError::Access(access)
                    if access.source.kind() == std::io::ErrorKind::InvalidInput
            )
        }) {
            return true;
        }
        current = error.source();
    }
    false
}

/// Whether a render/commit error chain bottoms out in the kernel refusing an
/// atomic commit because a page flip is *already in flight* (`DrmError::Access`
/// carrying `EBUSY`).
///
/// The third sibling of `error_chain_has_drm_test_failed` and
/// `error_chain_has_rejected_commit`, and the one the other two's "deliberately
/// narrow" note explicitly ruled out: EBUSY was assumed to reach us as
/// smithay's `TemporaryFailure`, never as `Access`.
///
/// The 7/9/2026 session log disproves that for the page-flip path. Twelve
/// milliseconds after `recovered tty output after retry attempts=2` reported
/// DP-1 back:
///
/// ```text
/// tty render iteration failed; shutting down
///   error=DrmError(Access(AccessError { errmsg: "Page flip commit failed",
///     source: Os { code: 16, kind: ResourceBusy } }))
/// ```
///
/// The same `Access` variant EINVAL uses. It fell through both predicates to
/// `render_if_needed`'s `Err` return and exited the compositor, taking the whole
/// login session with it -- several seconds after resume, with the output
/// connected and working.
///
/// A page flip still in flight when the machine suspends is never reaped, so on
/// resume the CRTC believes one is pending and refuses the next. Rebuilding the
/// surface clears the stale flip. This is intermittent by nature: a resume with
/// no flip pending at suspend time is unaffected.
///
/// `reset_surface_after_commit_failure` bounds this at 3 resets per 10s, so a
/// CRTC that is genuinely wedged still ends the session rather than spinning the
/// render loop forever.
fn error_chain_has_busy_commit(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.downcast_ref::<DrmError>().is_some_and(|drm| {
            matches!(
                drm,
                DrmError::Access(access)
                    if access.source.kind() == std::io::ErrorKind::ResourceBusy
            )
        }) {
            return true;
        }
        current = error.source();
    }
    false
}

fn browser_cpu_debug_allowed(output_name: &str) -> bool {
    if !browser_cpu_debug_enabled() {
        return false;
    }
    static STATE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = state.lock() else {
        return false;
    };
    let now = Instant::now();
    let should_log = guard.get(output_name).is_none_or(|previous| {
        now.saturating_duration_since(*previous) >= Duration::from_millis(250)
    });
    if should_log {
        guard.insert(output_name.to_string(), now);
    }
    should_log
}

fn output_has_visible_x11_chrome(state: &ShojiWM, output: &Output) -> bool {
    state.space.elements_for_output(output).any(|window| {
        window
            .x11_surface()
            .map(|x11| x11.class().to_ascii_lowercase())
            .is_some_and(|class| {
                class == "google-chrome" || class.contains("chromium") || class.contains("chrome")
            })
    })
}

fn output_has_visible_mpv(state: &ShojiWM, output: &Output) -> bool {
    state.space.elements_for_output(output).any(|window| {
        state
            .window_decorations
            .get(window)
            .and_then(|decoration| decoration.snapshot.app_id.as_deref())
            == Some("mpv")
    })
}

fn record_animation_gap(label: &str, key: &str, now: Instant) -> Option<f64> {
    static STATE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = state.lock().ok()?;
    let map_key = format!("{label}:{key}");
    let previous = guard.insert(map_key, now);
    previous.map(|previous| now.saturating_duration_since(previous).as_secs_f64() * 1000.0)
}

fn clipped_transform_debug_enabled() -> bool {
    std::env::var_os("SHOJI_CLIPPED_TRANSFORM_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

type GbmDrmOutput = DrmOutput<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<smithay::desktop::utils::OutputPresentationFeedback>,
    DrmDeviceFd,
>;

mod headless;
pub(crate) use headless::{attach_headless_output, detach_headless_output};

/// Where a surface's frames go: a connector's CRTC, or nowhere for an output
/// with no connector (see [`crate::headless_output`]).
enum SurfaceTarget {
    Drm(GbmDrmOutput),
    Headless(headless::HeadlessTarget),
}

impl SurfaceTarget {
    /// The presentation feedback of the frame that just completed.
    fn frame_submitted(&mut self) -> Option<smithay::desktop::utils::OutputPresentationFeedback> {
        match self {
            Self::Drm(drm_output) => drm_output.frame_submitted().ok().flatten().flatten(),
            Self::Headless(headless) => headless.frame_submitted(),
        }
    }

    fn reset_buffers(&mut self) {
        match self {
            Self::Drm(drm_output) => drm_output.reset_buffers(),
            Self::Headless(headless) => headless.reset_buffers(),
        }
    }

    fn update_cursor_position(
        &mut self,
        location: Point<i32, Physical>,
    ) -> Result<CursorMoveOutcome, Box<dyn std::error::Error>> {
        match self {
            Self::Drm(drm_output) => Ok(drm_output.update_cursor_position(location, None)?),
            Self::Headless(_) => Ok(CursorMoveOutcome::NotApplicable),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TitlebarFillFrameState {
    first_pre_fill: Option<Rectangle<i32, smithay::utils::Physical>>,
    second_pre_fill: Option<Rectangle<i32, smithay::utils::Physical>>,
}

fn previous_titlebar_fill_state(
    key: &str,
    current: TitlebarFillFrameState,
) -> Option<TitlebarFillFrameState> {
    static STATE: OnceLock<Mutex<HashMap<String, TitlebarFillFrameState>>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = state.lock().ok()?;
    guard.insert(key.to_string(), current)
}

#[derive(Debug, Clone, Copy, Default)]
struct ClientFrameState {
    client_geometry: Option<Rectangle<i32, smithay::utils::Physical>>,
    content_clip_physical: Option<Rectangle<i32, smithay::utils::Physical>>,
    fill_client_edge_delta: Option<(i32, i32, i32, i32)>,
}

fn previous_client_frame_state(key: &str, current: ClientFrameState) -> Option<ClientFrameState> {
    static STATE: OnceLock<Mutex<HashMap<String, ClientFrameState>>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = state.lock().ok()?;
    guard.insert(key.to_string(), current)
}

#[derive(Debug, Clone, Copy, Default)]
struct BackdropSampleFrameState {
    sample_screen_rect: Option<(f64, f64, f64, f64)>,
}

fn backdrop_sample_state_map() -> &'static Mutex<HashMap<String, BackdropSampleFrameState>> {
    static STATE: OnceLock<Mutex<HashMap<String, BackdropSampleFrameState>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn previous_backdrop_sample_state(
    key: &str,
    current: BackdropSampleFrameState,
) -> Option<BackdropSampleFrameState> {
    let mut guard = backdrop_sample_state_map().lock().ok()?;
    guard.insert(key.to_string(), current)
}

fn latest_backdrop_sample_rect(key: &str) -> Option<(f64, f64, f64, f64)> {
    let guard = backdrop_sample_state_map().lock().ok()?;
    guard.get(key).and_then(|state| state.sample_screen_rect)
}

fn direct_scanout_state_map() -> &'static Mutex<HashMap<String, bool>> {
    static STATE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fullscreen_fast_path_state_map() -> &'static Mutex<HashMap<String, bool>> {
    static STATE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn overlay_plane_state_map() -> &'static Mutex<HashMap<String, usize>> {
    static STATE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cursor_plane_state_map() -> &'static Mutex<HashMap<String, bool>> {
    static STATE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Edge-triggered log of hardware cursor plane assignment
/// (SHOJI_DIRECT_SCANOUT_DEBUG). The planned cursor-only fast-commit path only
/// helps while the cursor actually sits on the DRM cursor plane, so this
/// records when it lands there and when it falls back to GL compositing.
fn note_cursor_plane_transition(output_name: &str, assigned: bool) {
    let Ok(mut guard) = cursor_plane_state_map().lock() else {
        return;
    };
    let previous = guard.insert(output_name.to_string(), assigned);
    if previous == Some(assigned) {
        return;
    }
    tracing::info!(
        output = %output_name,
        cursor_plane_assigned = assigned,
        "cursor plane assignment changed"
    );
}

/// Edge-triggered log of overlay plane assignments (SHOJI_DIRECT_SCANOUT_DEBUG).
/// Overlay promotion of translucent client surfaces is a suspect for
/// "transparent regions render black / flicker, but screencopy looks fine",
/// so log which elements sit on overlay planes whenever the count changes.
fn note_overlay_plane_transition(output_name: &str, count: usize, details: &[String]) {
    let Ok(mut guard) = overlay_plane_state_map().lock() else {
        return;
    };
    let previous = guard.insert(output_name.to_string(), count);
    if previous == Some(count) {
        return;
    }
    tracing::info!(
        output = %output_name,
        overlay_plane_count = count,
        overlay_elements = ?details,
        "overlay plane assignment changed"
    );
}

/// Logs fullscreen-fast-path transitions edge-triggered. Separate from the
/// scanout-plane log so we can distinguish "fast path engaged but the buffer
/// was not promoted to a plane (e.g. shm or unsupported modifier)" from "fast
/// path never engaged".
pub(crate) fn note_fullscreen_fast_path_transition(output_name: &str, active: bool) {
    let Ok(mut guard) = fullscreen_fast_path_state_map().lock() else {
        return;
    };
    let previous = guard.insert(output_name.to_string(), active);
    if previous == Some(active) {
        return;
    }
    if active {
        tracing::info!(
            output = %output_name,
            "fullscreen fast path engaged: scene collapsed to overlay layers + bare client surface"
        );
    } else {
        tracing::info!(
            output = %output_name,
            "fullscreen fast path disengaged: full scene compositing resumed"
        );
    }
}

/// Logs direct-scanout transitions edge-triggered: one line when a client
/// buffer first lands on the primary plane and one line when compositing
/// resumes, instead of spamming per frame.
fn note_direct_scanout_transition(
    output_name: &str,
    active: bool,
    fullscreen_fast_path: bool,
    fullscreen_root_buffer: Option<&str>,
) {
    let Ok(mut guard) = direct_scanout_state_map().lock() else {
        return;
    };
    let previous = guard.insert(output_name.to_string(), active);
    if previous == Some(active) {
        return;
    }
    if active {
        tracing::info!(
            output = %output_name,
            fullscreen_fast_path,
            fullscreen_root_buffer,
            "direct scanout engaged: client buffer assigned to primary plane (zero-copy)"
        );
    } else {
        tracing::info!(
            output = %output_name,
            fullscreen_fast_path,
            fullscreen_root_buffer,
            "direct scanout disengaged: GL compositing resumed"
        );
    }
}

fn describe_underlying_storage(storage: Option<UnderlyingStorage<'_>>) -> String {
    let Some(storage) = storage else {
        return "none".to_string();
    };
    match storage {
        UnderlyingStorage::Wayland(buffer) => {
            let wl_buffer_id = buffer.id();
            let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(buffer) else {
                return format!("wayland wl_buffer={wl_buffer_id:?} storage=non-dmabuf");
            };
            let mut hasher = SignatureHasher::default();
            dmabuf.hash(&mut hasher);
            let dmabuf_id = hasher.finish();
            let size = smithay::backend::allocator::Buffer::size(dmabuf);
            let format = smithay::backend::allocator::Buffer::format(dmabuf);
            let handles = dmabuf
                .handles()
                .map(|handle| handle.as_raw_fd())
                .collect::<Vec<_>>();
            let offsets = dmabuf.offsets().collect::<Vec<_>>();
            let strides = dmabuf.strides().collect::<Vec<_>>();
            format!(
                "wayland wl_buffer={wl_buffer_id:?} dmabuf_id={dmabuf_id:#018x} \
                 size={size:?} fourcc={:?} modifier={:?} planes={} fds={handles:?} \
                 offsets={offsets:?} strides={strides:?} y_inverted={} node={:?}",
                format.code,
                format.modifier,
                dmabuf.num_planes(),
                dmabuf.y_inverted(),
                dmabuf.node(),
            )
        }
        UnderlyingStorage::Memory(memory) => format!("memory {memory:?}"),
    }
}

/// When set, forces the fullscreen tearing fast path on regardless of the
/// client's `wp_tearing_control` hint. Intended for testing tearing on clients
/// (or XWayland proxies) that don't advertise the hint.
fn tearing_force_enabled() -> bool {
    std::env::var_os("SHOJI_FORCE_TEARING").is_some_and(|value| value != "0" && !value.is_empty())
}

#[allow(clippy::type_complexity)]
fn present_rate_state_map() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static STATE: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Counts presents per output and logs the rate roughly once per second when
/// `SHOJI_PRESENT_RATE_DEBUG` is set. Lets us see the actual on-screen present
/// rate (vs. the output mode's refresh) to tell apart "compositor presents at
/// 60 Hz" from "client renders at 60 fps".
fn note_present_rate(output_name: &str) {
    if !std::env::var_os("SHOJI_PRESENT_RATE_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
    {
        return;
    }
    let Ok(mut guard) = present_rate_state_map().lock() else {
        return;
    };
    let now = Instant::now();
    let entry = guard.entry(output_name.to_string()).or_insert((0, now));
    entry.0 += 1;
    let elapsed = now.duration_since(entry.1);
    if elapsed >= Duration::from_secs(1) {
        let rate = entry.0 as f64 / elapsed.as_secs_f64();
        tracing::info!(
            output = %output_name,
            present_rate_hz = rate,
            presents = entry.0,
            window_ms = elapsed.as_secs_f64() * 1000.0,
            "present rate"
        );
        entry.0 = 0;
        entry.1 = now;
    }
}

fn tearing_state_map() -> &'static Mutex<HashMap<String, bool>> {
    static STATE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Logs tearing-path transitions edge-triggered: one line when a frame is first
/// submitted as an immediate (async) page flip and one when synced flips resume.
fn note_tearing_transition(output_name: &str, active: bool, forced: bool) {
    let Ok(mut guard) = tearing_state_map().lock() else {
        return;
    };
    if guard.insert(output_name.to_string(), active) == Some(active) {
        return;
    }
    if active {
        tracing::info!(
            output = %output_name,
            forced,
            "tearing engaged: submitting immediate (async) page flips on the fullscreen surface"
        );
    } else {
        tracing::info!(
            output = %output_name,
            "tearing disengaged: synced (vblank) page flips resumed"
        );
    }
}

/// The topmost window that renders on `output` (its decoration lets it,
/// and it reaches into `output_geo`).
pub(crate) fn topmost_window_on_output<'a>(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    windows_top_to_bottom: impl IntoIterator<Item = &'a smithay::desktop::Window>,
    output_name: &str,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
) -> Option<&'a smithay::desktop::Window> {
    windows_top_to_bottom.into_iter().find(|window| {
        let Some(decoration) = window_decorations.get(*window) else {
            return false;
        };
        if !decoration.managed_window_allows_render_on_output(output_name) {
            return false;
        }
        space
            .element_geometry(window)
            .is_some_and(|geometry| geometry.intersection(output_geo).is_some())
    })
}

/// The client acked and committed the xdg Fullscreen state.
pub(crate) fn is_committed_fullscreen(window: &smithay::desktop::Window) -> bool {
    window.toplevel().is_some_and(|toplevel| {
        toplevel.with_committed_state(|state| {
            state.is_some_and(|state| {
                state.states.contains(
                    smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen,
                )
            })
        })
    })
}

/// The fullscreen window that stacks above the Top layers of `output`: the
/// topmost window there, once it committed the Fullscreen state. Rendering
/// and hit testing both follow it, so the bar is never drawn over a window
/// that takes its clicks. The window does not need to cover the output or to
/// be still: that is only asked of the fast path
/// ([`fullscreen_scanout_window`]), and the bar shows where the window leaves
/// it uncovered.
///
/// A window that covers the output without the state is not guessed to be
/// fullscreen, X11 ones included: the config lays windows out, so it may just
/// as well be maximized, and it must hear of a fullscreen window through a
/// request to give it the stacking, the bare frame and the fast path.
pub(crate) fn fullscreen_window_above_top<'a>(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    windows_top_to_bottom: impl IntoIterator<Item = &'a smithay::desktop::Window>,
    output_name: &str,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
) -> Option<&'a smithay::desktop::Window> {
    topmost_window_on_output(
        space,
        window_decorations,
        windows_top_to_bottom,
        output_name,
        output_geo,
    )
    .filter(|window| is_committed_fullscreen(window))
}

/// Detects the window that should take the fullscreen fast path on this
/// output: the topmost rendered window carries the client-acked xdg
/// Fullscreen state, its committed geometry covers the whole output, and no
/// compositor-side visual transform or fade is in flight.
///
/// While this holds, scene assembly collapses to "overlay layers above one
/// raw client surface" (Top/Bottom/Background layers, other windows,
/// decorations and effects are all occluded and skipped). With nothing else
/// in the element list, smithay's DrmCompositor can promote the client's
/// dmabuf straight to the primary plane — zero-copy direct scanout.
pub(crate) fn fullscreen_scanout_window(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    windows_top_to_bottom: &[smithay::desktop::Window],
    closing_snapshot_count: usize,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
) -> Option<smithay::desktop::Window> {
    // Closing-window animations draw above live windows; let the normal
    // pipeline run while one is active. Count must be scoped to THIS output —
    // see `closing_snapshots_on_output`.
    let output_name = output.name();
    // `kind` is the edge-trigger key (stable across frames of one animation);
    // `detail` carries the numbers and is only printed when the kind changes.
    let reject = |kind: &'static str, detail: String| {
        note_fullscreen_fast_path_reject(output_name.as_str(), Some((kind, detail)));
        None
    };
    if closing_snapshot_count != 0 {
        return reject(
            "closing-snapshot",
            format!("closing snapshots on output: {closing_snapshot_count}"),
        );
    }
    // Topmost window that actually renders on this output. If that is not
    // the fullscreen window (e.g. a floating window stacked above it), the
    // fast path must stay off so the upper window remains visible.
    let Some(window) = topmost_window_on_output(
        space,
        window_decorations,
        windows_top_to_bottom,
        output_name.as_str(),
        output_geo,
    ) else {
        return reject("no-window", "no renderable window on output".to_string());
    };
    let describe = |window: &smithay::desktop::Window| {
        window
            .toplevel()
            .map(|toplevel| {
                let mut title = None;
                let mut app_id = None;
                smithay::wayland::compositor::with_states(toplevel.wl_surface(), |states| {
                    if let Some(data) = states
                        .data_map
                        .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>(
                    ) {
                        let data = data.lock().unwrap();
                        title = data.title.clone();
                        app_id = data.app_id.clone();
                    }
                });
                format!(
                    "{:?} title={title:?} app_id={app_id:?}",
                    toplevel.wl_surface().id()
                )
            })
            .unwrap_or_else(|| "<no toplevel>".to_string())
    };
    let Some(toplevel) = window.toplevel() else {
        return reject(
            "no-toplevel",
            format!("topmost window has no xdg toplevel: {}", describe(window)),
        );
    };
    let (fullscreen, pending_fullscreen) = {
        let committed = is_committed_fullscreen(window);
        let pending = toplevel.with_pending_state(|state| {
            state
                .states
                .contains(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen)
        });
        (committed, pending)
    };
    if !fullscreen {
        return reject(
            if pending_fullscreen {
                "not-committed"
            } else {
                "not-fullscreen"
            },
            format!(
                "topmost window not committed fullscreen (pending_fullscreen={pending_fullscreen}): {}",
                describe(window)
            ),
        );
    }
    // The committed window must actually cover the output; during the
    // fullscreen transition (configure sent, buffer not resized yet) the
    // normal pipeline keeps rendering the scene below.
    let Some(geometry) = space.element_geometry(window) else {
        return reject(
            "no-geometry",
            format!("fullscreen window has no geometry: {}", describe(window)),
        );
    };
    if geometry.intersection(output_geo) != Some(output_geo) {
        // Everything that feeds the space geometry, so a stuck offset can be
        // attributed: the static managed rect (config state), the laid-out
        // root/client rects, the xdg geometry/bbox (client-side offsets such
        // as subsurfaces above the surface) and whether an animation is live.
        let decoration = window_decorations.get(window);
        return reject(
            "not-covering",
            format!(
                "fullscreen window does not cover output: geometry={geometry:?} output={output_geo:?} \
                 xdg_geometry={:?} bbox={:?} root={:?} client={:?} managed_rect={:?} animation_active={:?} {}",
                window.geometry(),
                window.bbox(),
                decoration.map(|decoration| decoration.layout.root.rect),
                decoration.map(|decoration| decoration.client_rect),
                decoration.and_then(|decoration| decoration.managed_window.rect.as_ref()),
                decoration.map(|decoration| decoration.managed_window_animation_active),
                describe(window)
            ),
        );
    }
    // No animation transform/fade: effect and transform elements cannot ride
    // direct scanout, so fall back to compositing until the window settles.
    let decoration = window_decorations.get(window)?;
    let visual_state = window_visual_state(
        decoration.layout.root.rect,
        decoration.visual_transform,
        output_geo,
        scale,
    );
    if !is_identity_visual_geometry(visual_state) || visual_state.opacity < 1.0 {
        return reject(
            "animating",
            format!(
                "fullscreen window animating: visual={visual_state:?} root={:?} {}",
                decoration.layout.root.rect,
                describe(window)
            ),
        );
    }
    note_fullscreen_fast_path_reject(output_name.as_str(), None);
    Some(window.clone())
}

/// Per output: the last rejection kind, the last logged detail, and when it
/// was logged.
type FullscreenRejectEntry = (Option<&'static str>, String, Instant);

fn fullscreen_fast_path_reject_map() -> &'static Mutex<HashMap<String, FullscreenRejectEntry>> {
    static MAP: OnceLock<Mutex<HashMap<String, FullscreenRejectEntry>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How often a *changing* detail under an unchanged rejection kind is
/// re-logged. Frames of one animation share a kind, so this is what keeps a
/// 60 Hz slide from producing 60 lines a second while still showing whether
/// a "not-covering" window is drifting or stuck.
const FULLSCREEN_REJECT_DETAIL_INTERVAL: Duration = Duration::from_secs(1);

/// Logs *why* the fullscreen fast path is off (debug level), edge-triggered
/// per output: one line whenever the rejection kind changes, plus the changing
/// detail at most once per `FULLSCREEN_REJECT_DETAIL_INTERVAL`. The
/// engaged/disengaged log only says that the path dropped; this says which
/// precondition failed, which is what distinguishes "a bar popped over the
/// game" from "the client committed an undersized buffer" from "the config
/// left the window on an animation". Enable with `RUST_LOG=shojiwm_lib=debug`.
fn note_fullscreen_fast_path_reject(output_name: &str, reason: Option<(&'static str, String)>) {
    let Ok(mut guard) = fullscreen_fast_path_reject_map().lock() else {
        return;
    };
    let now = Instant::now();
    let kind = reason.as_ref().map(|(kind, _)| *kind);
    let detail = reason
        .as_ref()
        .map(|(_, detail)| detail.as_str())
        .unwrap_or_default();
    let (kind_changed, detail_due) = match guard.get(output_name) {
        Some((previous_kind, previous_detail, logged_at)) => (
            *previous_kind != kind,
            previous_detail != detail && logged_at.elapsed() >= FULLSCREEN_REJECT_DETAIL_INTERVAL,
        ),
        None => (true, false),
    };
    if !kind_changed && !detail_due {
        return;
    }
    if let Some(kind) = kind {
        tracing::debug!(
            output = %output_name,
            kind,
            detail,
            still = !kind_changed,
            "fullscreen fast path rejected"
        );
    }
    guard.insert(output_name.to_string(), (kind, detail.to_string(), now));
}

/// How many close animations are in flight *on this output*.
///
/// `closing_window_snapshots` is a single session-wide map keyed by window id, so
/// its raw `.len()` only says "something, somewhere, is closing". Passing that
/// straight into `fullscreen_scanout_window` meant a window closing on ANY output
/// dropped EVERY output out of the fullscreen fast path for the entire close
/// animation (`OPEN_CLOSE_ANIMATION_DURATION`, 0.5s in packages/config/src/
/// window-manager.ts). Measured 8/9/2026: a TV playing fullscreen video fell back
/// to full-scene compositing for ~0.506s every time an unrelated window closed on
/// the laptop panel.
///
/// The gate itself is correct — a closing snapshot draws above live windows, so
/// the fast path must yield to it. It just has to be scoped to the output the
/// snapshot actually appears on, using the same two tests the live-window search
/// above already applies: the decoration's per-output render gate, and a real
/// overlap with the output geometry.
pub(crate) fn closing_snapshots_on_output(
    closing_snapshots: &[crate::backend::snapshot::ClosingWindowSnapshot],
    output_name: &str,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
) -> usize {
    closing_snapshots
        .iter()
        .filter(|snapshot| {
            if !snapshot
                .decoration
                .managed_window_allows_render_on_output(output_name)
            {
                return false;
            }
            // Match the rect `closing_snapshot_elements` actually draws: the
            // close animation may have scaled or moved the window off this
            // output before it finishes.
            let rect =
                transformed_root_rect(snapshot.decoration.layout.root.rect, snapshot.transform);
            rect.width > 0
                && rect.height > 0
                && rect.x < output_geo.loc.x + output_geo.size.w
                && output_geo.loc.x < rect.x + rect.width
                && rect.y < output_geo.loc.y + output_geo.size.h
                && output_geo.loc.y < rect.y + rect.height
        })
        .count()
}

/// Latency diagnostic (`SHOJI_LATENCY_TRACE=1`): a pointer input that has been rendered
/// into a frame and committed, waiting for the page flip that will show it.
#[derive(Debug, Clone, Copy)]
struct LatencyInFlight {
    input: crate::state::PendingPointerInput,
    /// Start of the render that picked this input up.
    render_started_at: Duration,
    /// When the atomic commit was submitted.
    committed_at: Duration,
}

/// A rendered frame whose atomic commit is being held back until just before
/// the next vblank (cursor-freshness deferred submission). The frame itself
/// stays staged inside the `DrmCompositor` as `next_frame`; this carries the
/// bits `queue_frame` needs when the deadline timer finally submits it.
struct DeferredSubmit {
    feedback: smithay::desktop::utils::OutputPresentationFeedback,
    total_cpu_elapsed: Duration,
    /// Monotonic time the render began (`SHOJI_LATENCY_TRACE` only).
    latency_render_started_at: Option<Duration>,
    /// The vblank the frame was rendered for.
    frame_target: Duration,
}

/// A cross-GPU frame on its way from the render GPU to the output's (see
/// `finish_cross_gpu_frame`).
struct CrossGpuStaging {
    generation: u64,
    /// The frame is the `ahead_submit` one; otherwise it is the `deferred_submit` one, of
    /// `deferred_generation`.
    ahead: bool,
    deferred_generation: u64,
    clear_color: Color32F,
    frame_flags: FrameFlags,
    /// For an ahead frame: the flip it waited for completed before the frame was staged, so
    /// `frame_finish` left its submission (with this `redraw_needed`) to the staging.
    flip_done: Option<bool>,
}

struct SurfaceData {
    output: Output,
    target: SurfaceTarget,
    available_modes: Vec<smithay::reexports::drm::control::Mode>,
    blink_damage_tracker: OutputDamageTracker,
    frame_pending: bool,
    /// Latency diagnostic (`SHOJI_LATENCY_TRACE`): see [`LatencyInFlight`].
    latency_in_flight: Option<LatencyInFlight>,
    queued_at: Option<Instant>,
    queued_cpu_duration: Duration,
    skipped_while_pending_count: u32,
    /// When the decoration/effect refresh last ran for this output. A `render_surface` call
    /// that cannot render (flip still pending) skips the refresh; this is the watchdog that
    /// lets one through anyway if the output has gone unusually long without one.
    last_decoration_refresh_at: Option<Instant>,
    /// Client buffers the in-flight frame's GL render read from, kept alive until that frame's
    /// page flip completes (`frame_finish`). Dropping a `Buffer` sends `wl_buffer.release` and
    /// signals its explicit-sync release point; smithay does that as soon as the client attaches
    /// its next buffer, i.e. possibly while the GPU is still sampling the old one. Drivers with
    /// implicit dma-buf fences (Mesa) make the client's next render wait anyway; the NVIDIA
    /// proprietary driver has none, so the client cleared and re-rendered a buffer we were still
    /// compositing — a window that flashed transparent for one frame. Implicit-sync buffers are
    /// held only while a GPU without implicit sync is present; see
    /// `collect_client_buffers_for_hold`.
    held_client_buffers: Vec<smithay::backend::renderer::utils::Buffer>,
    frame_callback_timer_armed: bool,
    frame_callback_timer_generation: u64,
    commit_timing_timer_armed: bool,
    commit_timing_timer_generation: u64,
    frame_callback_sequence: u32,
    redraw_state: TtyRedrawState,
    frame_duration: Duration,
    next_frame_target: Option<Duration>,
    /// Recent flip-completion observations; see `vblank_grid`.
    vblank_observations: std::collections::VecDeque<Duration>,
    /// The last `next_frame_target` derived from the vblank grid.
    last_grid_frame_target: Option<Duration>,
    estimated_render_duration: Duration,
    last_presented_at: Option<Duration>,
    last_frame_callback_at: Option<Duration>,
    /// Whether the driver supports immediate (async) page flips on this
    /// surface, i.e. tearing. Queried once at surface creation since it is a
    /// constant device capability. Gates the fullscreen tearing fast path.
    supports_async_flip: bool,
    /// Whether this output is currently using the fullscreen tearing path. Updated on every
    /// real render and consulted by the redraw state machine: while tearing is active a fresh
    /// client commit must not be parked behind the estimated-vblank timer (see
    /// `queue_tty_redraws`).
    tearing_active: bool,
    /// Whether the flip in flight is an async (tearing) one. Its completion event carries
    /// the timestamp of the vblank before it, not the moment it reached the screen.
    async_flip_in_flight: bool,
    /// Whether the last real render assigned the cursor to the DRM cursor
    /// plane. Gates the cursor fast path: a position-only plane commit is
    /// meaningless while the cursor is composited into the primary plane.
    cursor_on_plane: bool,
    /// Hotspot used when the cursor was last rendered, in logical
    /// coordinates. Any hotspot change comes with a cursor image change,
    /// which damages the frame and forces a full render, so a cached value
    /// is always in sync while the fast path is allowed to run.
    last_cursor_hotspot: Point<i32, Logical>,
    /// A cursor fast-path move arrived while a page flip was in flight with
    /// nothing queued behind it (`CursorMoveOutcome::Busy`). Retried in
    /// `frame_finish` with the pointer position current at that time.
    cursor_move_pending: bool,
    /// A deadline timer is armed to commit the cursor position just before
    /// the next predicted vblank. Committing right after the previous flip
    /// would put a position that is already a frame old on screen; deferring
    /// the commit to `vblank - margin` makes the displayed position at most
    /// `margin` old instead.
    cursor_commit_timer_armed: bool,
    cursor_commit_timer_generation: u64,
    /// How far the kernel's vblank timestamps sit in the future of the actual
    /// event delivery (EMA, zero when events arrive after their timestamp).
    /// amdgpu on the eDP panel (60Hz, PSR suspected) timestamps flips ~4ms
    /// ahead of when it delivers the event, so a deadline computed purely in
    /// timestamp space would fire ~4ms later in real time than intended and
    /// the cursor commit would miss its vblank. Subtracted from the cursor
    /// commit deadline.
    vblank_timestamp_lead: Duration,
    /// Adaptive cursor commit margin (see [`CURSOR_MARGIN_INITIAL`]). Only
    /// consulted when `SHOJI_CURSOR_COMMIT_MARGIN_MS` is not set.
    cursor_commit_margin: Duration,
    /// The vblank a fast-path cursor commit targeted, recorded only when the
    /// commit happened in steady cadence (no idle gap — PSR exit makes the
    /// first flip after an idle period abnormally slow, and learning from
    /// those would inflate the steady-state margin). Compared with the actual
    /// presentation timestamp in `frame_finish` to adapt the margin.
    cursor_commit_predicted_vblank: Option<Duration>,
    /// Refresh period the adaptive margin was learned for; a rate change
    /// resets the margin since the driver's commit cutoff is rate-dependent.
    cursor_margin_period_basis: Duration,
    /// Miss-window state (see [`CURSOR_MARGIN_WINDOW_COMMITS`]).
    cursor_margin_window_commits: u16,
    cursor_margin_window_misses: u8,
    /// Variable refresh rate is on (`sync_output_vrr`). The panel then shows a frame as
    /// soon as it is committed, but no sooner than a refresh period after the previous one
    /// (see [`commit_deadline`]).
    vrr: bool,
    /// The connector reports `vrr_capable`: the monitor takes a variable refresh rate.
    vrr_capable: bool,
    /// A rendered frame held back until the commit deadline (see
    /// [`DeferredSubmit`]). While this is `Some`, `frame_pending` and
    /// `WaitingForVBlank` are already set as if the frame had been committed,
    /// so the existing throttling keeps new damage queued behind it and the
    /// cursor fast path patches the staged frame instead of committing.
    deferred_submit: Option<DeferredSubmit>,
    deferred_submit_generation: u64,
    /// A frame rendered ahead (see [`render_ahead_allowed`]): rendered while the previous
    /// frame's flip was still in flight and staged inside the `DrmCompositor` as
    /// `next_frame`, it is submitted by `frame_finish` once that flip completes.
    ahead_submit: Option<DeferredSubmit>,
    /// The client buffers the ahead frame read; they become `held_client_buffers` when it
    /// is submitted.
    ahead_held_client_buffers: Vec<smithay::backend::renderer::utils::Buffer>,
    /// An ahead render already ran for the flip in flight (it may have had no damage);
    /// another one waits for the flip, so a burst of redraw requests does not re-render.
    ahead_attempted: bool,
    /// A cross-GPU frame (the `deferred_submit` or the `ahead_submit` one) that is not staged
    /// in the `DrmCompositor` yet: the render GPU is still working on it.
    cross_gpu_staging: Option<CrossGpuStaging>,
    cross_gpu_staging_generation: u64,
    /// The vblank the newest submitted (or held) frame was rendered for; an ahead frame
    /// targets the vblank after it. `None` while what is in flight is not a rendered
    /// frame (a cursor-only commit) or nothing is.
    in_flight_frame_target: Option<Duration>,
    /// Whether the last render used the fullscreen fast path (a fullscreen window scanned
    /// out or composited alone); render-ahead stays off for it.
    fullscreen_fast_path_active: bool,
    /// DPMS off (see `crate::output_power`): nothing renders or commits on this surface.
    powered_off: bool,
    /// Whether the CRTC of a powered-off surface has been disabled yet. A flip that was in
    /// flight at power-off completes first; `frame_finish` disables the CRTC then.
    power_cleared: bool,
    /// Bumped on every power change; retires the powered-off frame callback timer.
    power_generation: u64,
    dmabuf_feedback: SurfaceDmabufFeedback,
    /// Set when this output hangs off another GPU than the one clients render with; see
    /// `CrossGpuTarget`.
    cross_gpu: Option<CrossGpuTarget>,
}

/// Frames for an output driven by a secondary GPU (on a hybrid laptop, a monitor on the dGPU's
/// port while clients render on the iGPU).
///
/// That GPU cannot sample the client buffers: they are laid out (modifiers) for the GPU that
/// rendered them, and the NVIDIA driver rejects them outright, which left every window black.
/// So the frame is rendered on the render GPU like any other output's, into a LINEAR buffer,
/// and the secondary GPU only draws that one buffer into its own framebuffer. LINEAR is the
/// layout every GPU can import (NVIDIA as an external-only texture). It is also why all of the
/// effect and snapshot machinery keeps running on a single renderer.
struct CrossGpuTarget {
    buffers: CrossGpuBuffers,
    size: Size<i32, Buffer>,
    damage_tracker: OutputDamageTracker,
    id: Id,
    /// Bumped whenever the buffer on screen changes, which is all the damage the output's GPU
    /// needs.
    commit: CommitCounter,
    /// How the output's GPU waits for the render GPU was logged.
    wait_logged: bool,
}

/// Where the render GPU puts the LINEAR frames.
enum CrossGpuBuffers {
    /// LINEAR dmabufs the render GPU renders into directly.
    Swapchain {
        swapchain: smithay::backend::allocator::Swapchain<GbmAllocator<DrmDeviceFd>>,
        /// The buffer on screen (or about to be). Holding the slot keeps the swapchain from
        /// handing it out for rendering while the secondary GPU may still read it.
        current:
            Option<smithay::backend::allocator::Slot<smithay::backend::allocator::gbm::GbmBuffer>>,
    },
    /// A render GPU that cannot render into LINEAR dmabufs (NVIDIA: LINEAR is external-only
    /// there) renders into a LINEAR GBM window surface instead; see `LinearWindowTarget`.
    Window(LinearWindowTarget),
}

impl CrossGpuTarget {
    fn new(gbm: &Device<DrmDeviceFd>, renderer: &GlesRenderer, output: &Output) -> Self {
        let size = output
            .current_mode()
            .map(|mode| Size::<i32, Buffer>::from((mode.size.w, mode.size.h)))
            .unwrap_or_else(|| Size::from((1, 1)));
        let linear_renderable = renderer.egl_context().dmabuf_render_formats().contains(
            &smithay::backend::allocator::Format {
                code: Fourcc::Argb8888,
                modifier: smithay::backend::allocator::Modifier::Linear,
            },
        );
        let window = (!linear_renderable).then(|| {
            LinearWindowTarget::new(gbm, renderer.egl_context().display(), size)
                .inspect(|_| {
                    info!(
                        output = %output.name(),
                        "the render gpu cannot render into LINEAR dmabufs; \
                         rendering cross-gpu frames into a LINEAR gbm surface"
                    )
                })
                .inspect_err(|error| {
                    warn!(
                        output = %output.name(),
                        ?error,
                        "the render gpu cannot render into LINEAR dmabufs, and no LINEAR gbm \
                         surface could be made either; this output will stay dark"
                    )
                })
                .ok()
        });
        let buffers = match window.flatten() {
            Some(window) => CrossGpuBuffers::Window(window),
            None => CrossGpuBuffers::Swapchain {
                swapchain: smithay::backend::allocator::Swapchain::new(
                    GbmAllocator::new(gbm.clone(), BufferObjectFlags::RENDERING),
                    size.w as u32,
                    size.h as u32,
                    Fourcc::Argb8888,
                    vec![smithay::backend::allocator::Modifier::Linear],
                ),
                current: None,
            },
        };
        Self {
            buffers,
            size,
            damage_tracker: OutputDamageTracker::from_output(output),
            id: Id::new(),
            commit: CommitCounter::default(),
            wait_logged: false,
        }
    }

    /// The buffer contents predate whatever invalidated them (a mode change, power-off).
    fn reset(&mut self, output: &Output) {
        self.damage_tracker = OutputDamageTracker::from_output(output);
        let resized = output
            .current_mode()
            .filter(|mode| (mode.size.w, mode.size.h) != (self.size.w, self.size.h));
        if let Some(mode) = resized {
            self.size = Size::from((mode.size.w, mode.size.h));
        }
        match &mut self.buffers {
            CrossGpuBuffers::Swapchain { swapchain, current } => {
                *current = None;
                swapchain.reset_buffers();
                if resized.is_some() {
                    swapchain.resize(self.size.w as u32, self.size.h as u32);
                }
            }
            CrossGpuBuffers::Window(window) => {
                window.settle();
                window.current = None;
                window.offscreen_age = 0;
                if resized.is_some() {
                    window.offscreen = None;
                }
                if resized.is_some()
                    && let Err(error) = window.resize(self.size)
                {
                    warn!(output = %output.name(), ?error, "failed to resize the cross-gpu gbm surface");
                }
            }
        }
    }
}

/// A LINEAR GBM surface on the render GPU, rendered to as an EGL window.
///
/// The NVIDIA driver imports LINEAR dmabufs only as external textures, so it cannot render
/// into one. Its EGL window surfaces on GBM can be LINEAR all the same: the driver renders in
/// its own layout and copies the frame into the LINEAR buffer when it is swapped, the way its
/// PRIME render offload hands frames to another GPU. That one copy is the least a frame has to
/// go through to reach another GPU, and the compositing itself runs in the fast layout.
///
/// The frame is not rendered into the window directly, though. A window's buffer is laid out
/// bottom row first, the other way up from a framebuffer object's, and the effects that read
/// back the framebuffer they render into expect the latter. So the frame is rendered into an
/// offscreen texture, as on every other path, and that texture is drawn into the window turned
/// over (a copy within the render GPU's memory).
struct LinearWindowTarget {
    /// What the frame is rendered into; `None` until the first frame and after a resize.
    offscreen: Option<GlesTexture>,
    /// The damage tracker's buffer age of `offscreen`: 1 once it holds the previous frame.
    offscreen_age: usize,
    /// A frame was swapped and its buffer not locked yet (`lock_front`). Locking waits for
    /// the render GPU to finish the frame, so it waits until the frame's fence is reached.
    swapped: bool,
    // Dropped in this order: buffers go back to the surface before it goes.
    /// The frame on screen (or about to be), locked so the surface does not render into it.
    current: Option<(usize, smithay::backend::allocator::gbm::GbmBuffer)>,
    /// The surface's buffers exported once each (by `gbm_bo` pointer): the output's GPU
    /// caches its imports by dmabuf identity.
    dmabufs: HashMap<usize, smithay::backend::allocator::dmabuf::Dmabuf>,
    egl_surface: smithay::backend::egl::EGLSurface,
    gbm_surface: std::sync::Arc<smithay::reexports::gbm::Surface<()>>,
    gbm: Device<DrmDeviceFd>,
    display: EGLDisplay,
}

/// The GBM surface as an EGL native window.
struct LinearGbmWindow(std::sync::Arc<smithay::reexports::gbm::Surface<()>>);

// `EGLSurface` is `Send` and asks the same of what backs it; the surface is only ever used
// on the main thread.
unsafe impl Send for LinearGbmWindow {}

unsafe impl smithay::backend::egl::native::EGLNativeSurface for LinearGbmWindow {
    unsafe fn create(
        &self,
        display: &std::sync::Arc<smithay::backend::egl::display::EGLDisplayHandle>,
        config_id: smithay::backend::egl::ffi::egl::types::EGLConfig,
    ) -> Result<*const std::ffi::c_void, smithay::backend::egl::EGLError> {
        use smithay::{backend::egl::ffi::egl, reexports::gbm::AsRaw};
        let attributes = [egl::NONE as egl::types::EGLint];
        let surface = unsafe {
            egl::CreatePlatformWindowSurfaceEXT(
                display.handle,
                config_id,
                self.0.as_raw() as *mut _,
                attributes.as_ptr(),
            )
        };
        if surface == egl::NO_SURFACE {
            return Err(smithay::backend::egl::EGLError::from(
                unsafe { egl::GetError() } as u32,
            ));
        }
        Ok(surface)
    }

    fn identifier(&self) -> Option<String> {
        Some("cross-gpu LINEAR gbm surface".into())
    }
}

impl LinearWindowTarget {
    fn new(
        gbm: &Device<DrmDeviceFd>,
        display: &EGLDisplay,
        size: Size<i32, Buffer>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (gbm_surface, egl_surface) = Self::create_surface(gbm, display, size)?;
        Ok(Self {
            offscreen: None,
            offscreen_age: 0,
            swapped: false,
            current: None,
            dmabufs: HashMap::new(),
            egl_surface,
            gbm_surface,
            gbm: gbm.clone(),
            display: display.clone(),
        })
    }

    fn create_surface(
        gbm: &Device<DrmDeviceFd>,
        display: &EGLDisplay,
        size: Size<i32, Buffer>,
    ) -> Result<
        (
            std::sync::Arc<smithay::reexports::gbm::Surface<()>>,
            smithay::backend::egl::EGLSurface,
        ),
        Box<dyn std::error::Error>,
    > {
        let gbm_surface = std::sync::Arc::new(gbm.create_surface_with_modifiers2::<()>(
            size.w.max(1) as u32,
            size.h.max(1) as u32,
            Format::Argb8888,
            [smithay::backend::allocator::Modifier::Linear].into_iter(),
            BufferObjectFlags::RENDERING,
        )?);
        let config = argb8888_window_config(display)?;
        let pixel_format = smithay::backend::egl::display::PixelFormat {
            hardware_accelerated: true,
            color_bits: 24,
            alpha_bits: 8,
            depth_bits: 0,
            stencil_bits: 0,
            stereoscopy: false,
            multisampling: None,
            srgb: false,
        };
        let egl_surface = unsafe {
            smithay::backend::egl::EGLSurface::new(
                display,
                pixel_format,
                config,
                LinearGbmWindow(gbm_surface.clone()),
            )?
        };
        Ok((gbm_surface, egl_surface))
    }

    fn resize(&mut self, size: Size<i32, Buffer>) -> Result<(), Box<dyn std::error::Error>> {
        self.settle();
        self.current = None;
        self.dmabufs.clear();
        let (gbm_surface, egl_surface) = Self::create_surface(&self.gbm, &self.display, size)?;
        self.egl_surface = egl_surface;
        self.gbm_surface = gbm_surface;
        Ok(())
    }

    /// The texture to render the frame into, made for `size` when there is none.
    fn offscreen(
        &mut self,
        renderer: &mut GlesRenderer,
        size: Size<i32, Buffer>,
    ) -> Result<GlesTexture, Box<dyn std::error::Error>> {
        if let Some(texture) = &self.offscreen {
            return Ok(texture.clone());
        }
        let texture = Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, size)?;
        self.offscreen = Some(texture.clone());
        self.offscreen_age = 0;
        Ok(texture)
    }

    /// Draw `offscreen` into the EGL surface and swap it into a LINEAR buffer. The returned
    /// sync point is reached once that buffer holds the frame; `lock_front` then makes it
    /// `current`.
    fn swap(
        &mut self,
        renderer: &mut GlesRenderer,
        size: Size<i32, Buffer>,
    ) -> Result<smithay::backend::renderer::sync::SyncPoint, Box<dyn std::error::Error>> {
        use smithay::backend::{
            egl::fence::EGLFence,
            renderer::{Frame as _, sync::SyncPoint},
        };
        let texture = self
            .offscreen
            .clone()
            .ok_or("no cross-gpu frame to present")?;
        // Every swap is locked exactly once (GBM's rule).
        self.lock_front()?;
        unsafe {
            renderer
                .egl_context()
                .make_current_with_surface(&self.egl_surface)?;
        }
        draw_to_back_buffer()?;
        {
            let output_size = Size::<i32, Physical>::from((size.w, size.h));
            let whole = Rectangle::from_size(output_size);
            let mut framebuffer = renderer.bind(&mut self.egl_surface)?;
            // Turned over: the window's rows run the other way from the texture's.
            let mut frame =
                renderer.render(&mut framebuffer, output_size, Transform::Flipped180)?;
            // Opaque, so nothing of what the window buffer held before blends in.
            frame.render_texture_from_to(
                &texture,
                Rectangle::from_size(size.to_f64()),
                whole,
                &[whole],
                &[whole],
                Transform::Normal,
                1.0,
                None,
                &[],
            )?;
            let _ = frame.finish()?;
        }
        unsafe {
            renderer
                .egl_context()
                .make_current_with_surface(&self.egl_surface)?;
        }
        self.egl_surface.swap_buffers(None)?;
        // The copy into the LINEAR buffer happens at the swap, so the fence goes after it.
        let sync = match EGLFence::create(renderer.egl_context().display()) {
            Ok(fence) => {
                renderer.with_context(|gl| unsafe { gl.Flush() })?;
                SyncPoint::from(fence)
            }
            Err(_) => {
                renderer.with_context(|gl| unsafe { gl.Finish() })?;
                SyncPoint::signaled()
            }
        };
        self.swapped = true;
        Ok(sync)
    }

    /// Make the buffer of the last swap `current`. This blocks until the render GPU has
    /// finished the frame, so it is called once the frame's fence is reached.
    fn lock_front(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        use smithay::{
            backend::allocator::{dmabuf::AsDmabuf, gbm::GbmBuffer},
            reexports::gbm::AsRaw,
        };
        if !std::mem::take(&mut self.swapped) {
            return Ok(());
        }
        let bo = unsafe { self.gbm_surface.lock_front_buffer() }
            .map_err(|_| "failed to lock the cross-gpu gbm surface's front buffer")?;
        let key = bo.as_raw() as usize;
        let buffer = GbmBuffer::from_bo(bo, false);
        if !self.dmabufs.contains_key(&key) {
            self.dmabufs.insert(key, buffer.export()?);
        }
        // The previous frame's buffer goes back to the surface here.
        self.current = Some((key, buffer));
        Ok(())
    }

    /// Lock a swap nothing is going to take on any more (its frame was dropped), so the
    /// surface can be swapped or destroyed again.
    fn settle(&mut self) {
        if let Err(error) = self.lock_front() {
            warn!(?error, "failed to settle the cross-gpu gbm surface");
        }
    }

    fn current_dmabuf(&self) -> Option<smithay::backend::allocator::dmabuf::Dmabuf> {
        let (key, _) = self.current.as_ref()?;
        self.dmabufs.get(key).cloned()
    }
}

/// Point the current context's drawing at the back buffer of the window it is current with.
///
/// The renderer's context is made current without a surface first, which leaves the default
/// framebuffer's draw buffer at `GL_NONE`; the NVIDIA driver keeps it there once a window is
/// current, and everything drawn into the window is dropped.
fn draw_to_back_buffer() -> Result<(), Box<dyn std::error::Error>> {
    const GL_FRAMEBUFFER: u32 = 0x8D40;
    const GL_BACK: u32 = 0x0405;
    type BindFramebuffer = unsafe extern "system" fn(u32, u32);
    type DrawBuffers = unsafe extern "system" fn(i32, *const u32);
    type ReadBuffer = unsafe extern "system" fn(u32);
    static FUNCTIONS: OnceLock<Option<(usize, usize, usize)>> = OnceLock::new();
    let functions = FUNCTIONS.get_or_init(|| {
        let load = |name: &str| {
            let name = std::ffi::CString::new(name).ok()?;
            let function =
                unsafe { smithay::backend::egl::ffi::egl::GetProcAddress(name.as_ptr()) };
            (!function.is_null()).then_some(function as usize)
        };
        Some((
            load("glBindFramebuffer")?,
            load("glDrawBuffers")?,
            load("glReadBuffer")?,
        ))
    });
    let &Some((bind_framebuffer, draw_buffers, read_buffer)) = functions else {
        return Err("glDrawBuffers is not available".into());
    };
    unsafe {
        let bind_framebuffer: BindFramebuffer = std::mem::transmute(bind_framebuffer);
        let draw_buffers: DrawBuffers = std::mem::transmute(draw_buffers);
        let read_buffer: ReadBuffer = std::mem::transmute(read_buffer);
        // The draw buffer is state of the framebuffer bound, so the window's goes first.
        bind_framebuffer(GL_FRAMEBUFFER, 0);
        draw_buffers(1, &GL_BACK);
        read_buffer(GL_BACK);
    }
    Ok(())
}

/// An EGL config for windows of ARGB8888 GBM surfaces. The renderer's context has no config
/// (`EGL_KHR_no_config_context`), so any config of a matching format works with it.
fn argb8888_window_config(
    display: &EGLDisplay,
) -> Result<smithay::backend::egl::ffi::egl::types::EGLConfig, Box<dyn std::error::Error>> {
    use smithay::backend::egl::ffi::egl;
    let handle = display.get_display_handle();
    let attributes = [
        egl::SURFACE_TYPE as egl::types::EGLint,
        egl::WINDOW_BIT as egl::types::EGLint,
        egl::RENDERABLE_TYPE as egl::types::EGLint,
        egl::OPENGL_ES3_BIT as egl::types::EGLint,
        egl::RED_SIZE as egl::types::EGLint,
        8,
        egl::GREEN_SIZE as egl::types::EGLint,
        8,
        egl::BLUE_SIZE as egl::types::EGLint,
        8,
        egl::ALPHA_SIZE as egl::types::EGLint,
        8,
        egl::NONE as egl::types::EGLint,
    ];
    let mut configs: [egl::types::EGLConfig; 64] = [std::ptr::null(); 64];
    let mut count = 0;
    let chosen = unsafe {
        egl::ChooseConfig(
            handle.handle,
            attributes.as_ptr(),
            configs.as_mut_ptr(),
            configs.len() as egl::types::EGLint,
            &mut count,
        )
    };
    if chosen == egl::FALSE {
        return Err("eglChooseConfig failed".into());
    }
    configs[..count.max(0) as usize]
        .iter()
        .copied()
        .find(|&config| {
            let mut visual = 0;
            let queried = unsafe {
                egl::GetConfigAttrib(
                    handle.handle,
                    config,
                    egl::NATIVE_VISUAL_ID as egl::types::EGLint,
                    &mut visual,
                )
            };
            queried != egl::FALSE && visual as u32 == Fourcc::Argb8888 as u32
        })
        .ok_or_else(|| "no EGL config for ARGB8888 windows".into())
}

fn cross_gpu_slot_dmabuf(
    slot: &smithay::backend::allocator::Slot<smithay::backend::allocator::gbm::GbmBuffer>,
) -> Result<smithay::backend::allocator::dmabuf::Dmabuf, Box<dyn std::error::Error>> {
    use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
    if let Some(dmabuf) = slot.userdata().get::<Dmabuf>() {
        return Ok(dmabuf.clone());
    }
    // Exported once per buffer: the importing renderers cache by dmabuf identity.
    let dmabuf = slot.export()?;
    slot.userdata().insert_if_missing(|| dmabuf.clone());
    Ok(dmabuf)
}

/// The finished frame of a `CrossGpuTarget` on the output's GPU: the whole buffer, pixel for
/// pixel, over the whole output.
///
/// A plain `TextureRenderElement` sizes itself in logical units and the compositor scales it
/// by the output scale, so the frame (already rendered at that scale) came out magnified by
/// it, its top-left corner filling the screen. The output scale has no say here: the
/// geometry is fixed to the output's physical size, and drawing and the sampled region are
/// the texture element's.
struct CrossGpuFrameElement {
    texture: TextureRenderElement<GlesTexture>,
    commit: CommitCounter,
    size: Size<i32, Physical>,
}

impl Element for CrossGpuFrameElement {
    fn id(&self) -> &Id {
        self.texture.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Element::src(&self.texture)
    }

    fn transform(&self) -> Transform {
        Element::transform(&self.texture)
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.size)
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&[Rectangle::from_size(self.size)])
    }
}

impl RenderElement<GlesRenderer> for CrossGpuFrameElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        RenderElement::<GlesRenderer>::draw(
            &self.texture,
            frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        )
    }
}

/// `SHOJI_CROSS_GPU_CPU_WAIT` (set to anything): the CPU waits for each cross-GPU frame, as it always did
/// before the output's GPU could wait on its own (a fallback, should a driver pair
/// mishandle the other's fences).
fn cross_gpu_cpu_wait_forced() -> bool {
    crate::env_flag!("SHOJI_CROSS_GPU_CPU_WAIT")
}

/// Make the output's GPU wait for the render GPU to finish `sync`'s frame before it reads
/// that frame.
///
/// With native fences on both sides (`EGL_ANDROID_native_fence_sync`) the render GPU's
/// fence goes to the output's GPU as a sync file and the wait is queued there: the CPU moves
/// right on, so rendering ahead (`COMPOSITOR.rendering.framePacing = "throughput"`) still
/// overlaps one frame's GPU work with the next frame's CPU work, and the event loop (input,
/// the other outputs) is not held up by the render GPU. Without them the CPU blocks until
/// the frame is done; smithay's `Renderer::wait` also ends there when importing fails.
fn wait_for_render_gpu(
    wait_logged: &mut bool,
    scanout_renderer: &mut GlesRenderer,
    sync: &smithay::backend::renderer::sync::SyncPoint,
    output: &Output,
) {
    let gpu_wait = !cross_gpu_cpu_wait_forced()
        && sync.is_exportable()
        && smithay::backend::egl::fence::EGLFence::supports_importing(
            scanout_renderer.egl_context().display(),
        );
    if !*wait_logged && !sync.is_reached() {
        *wait_logged = true;
        info!(
            output = %output.name(),
            gpu_wait,
            "cross-gpu frames: {}",
            if gpu_wait {
                "the output's gpu waits for the render gpu's fence"
            } else {
                "the cpu waits for the render gpu (no fence the output's gpu can import)"
            }
        );
    }
    if gpu_wait {
        if let Err(error) = scanout_renderer.wait(sync) {
            warn!(output = %output.name(), ?error, "cross-gpu fence wait failed; waiting on the cpu");
            let _ = sync.wait();
        }
    } else {
        let _ = sync.wait();
    }
}

/// The render GPU's half of a cross-GPU frame.
enum CrossGpuFrame {
    /// The frame is ready for the output's GPU (see `CrossGpuTarget::frame_element`).
    Ready,
    /// The render GPU is still working on it: the output's GPU takes it on once this sync
    /// point is reached (`finish_cross_gpu_frame`), without the CPU waiting for it.
    Pending(smithay::backend::renderer::sync::SyncPoint),
}

/// The render GPU's half of `render_cross_gpu_frame`: the frame in a LINEAR buffer.
fn prepare_cross_gpu_frame<E: RenderElement<GlesRenderer>>(
    target: &mut CrossGpuTarget,
    renderer: &mut GlesRenderer,
    scanout_renderer: &mut GlesRenderer,
    output: &Output,
    elements: &[E],
    clear_color: Color32F,
) -> Result<(CrossGpuFrame, RenderElementStates), Box<dyn std::error::Error>> {
    if output
        .current_mode()
        .is_some_and(|mode| (mode.size.w, mode.size.h) != (target.size.w, target.size.h))
    {
        target.reset(output);
    }
    match &mut target.buffers {
        CrossGpuBuffers::Swapchain { swapchain, current } => {
            let slot = swapchain
                .acquire()?
                .ok_or("no free buffer to render the cross-gpu frame into")?;
            let mut dmabuf = cross_gpu_slot_dmabuf(&slot)?;
            let (changed, sync, states) = {
                let mut framebuffer = renderer.bind(&mut dmabuf)?;
                let rendered = target.damage_tracker.render_output(
                    renderer,
                    &mut framebuffer,
                    slot.age() as usize,
                    elements,
                    clear_color,
                )?;
                let changed = rendered.damage.is_some_and(|damage| !damage.is_empty());
                (changed, rendered.sync, rendered.states)
            };
            if changed || current.is_none() {
                // The secondary GPU takes no part in the render GPU's implicit sync, so it is
                // told explicitly to wait for this frame.
                wait_for_render_gpu(&mut target.wait_logged, scanout_renderer, &sync, output);
                swapchain.submitted(&slot);
                target.commit.increment();
                *current = Some(slot);
            }
            Ok((CrossGpuFrame::Ready, states))
        }
        CrossGpuBuffers::Window(window) => {
            // A swap whose frame was dropped is locked first (this may wait for it).
            window.settle();
            if !window.gbm_surface.has_free_buffers() {
                return Err("no free buffer to render the cross-gpu frame into".into());
            }
            let mut offscreen = window.offscreen(renderer, target.size)?;
            let (changed, states) = {
                let mut framebuffer = renderer.bind(&mut offscreen)?;
                let rendered = target.damage_tracker.render_output(
                    renderer,
                    &mut framebuffer,
                    window.offscreen_age,
                    elements,
                    clear_color,
                )?;
                let changed = rendered.damage.is_some_and(|damage| !damage.is_empty());
                (changed, rendered.states)
            };
            window.offscreen_age = 1;
            if !changed && window.current.is_some() {
                return Ok((CrossGpuFrame::Ready, states));
            }
            let sync = window.swap(renderer, target.size)?;
            target.commit.increment();
            if !target.wait_logged {
                target.wait_logged = true;
                info!(
                    output = %output.name(),
                    exportable = sync.is_exportable(),
                    "cross-gpu frames: the output's gpu takes each frame on once the render \
                     gpu's fence is reached"
                );
            }
            Ok((CrossGpuFrame::Pending(sync), states))
        }
    }
}

impl CrossGpuTarget {
    /// The frame in the LINEAR buffer on screen, as an element for the output's GPU. A frame
    /// that was `Pending` must have reached its sync point.
    fn frame_element(
        &mut self,
        scanout_renderer: &mut GlesRenderer,
        output: &Output,
    ) -> Result<CrossGpuFrameElement, Box<dyn std::error::Error>> {
        let dmabuf = match &mut self.buffers {
            CrossGpuBuffers::Swapchain { current, .. } => {
                cross_gpu_slot_dmabuf(current.as_ref().ok_or("no cross-gpu frame yet")?)?
            }
            CrossGpuBuffers::Window(window) => {
                window.lock_front()?;
                window.current_dmabuf().ok_or("no cross-gpu frame yet")?
            }
        };
        let texture = scanout_renderer.import_dmabuf(&dmabuf, None)?;
        let transform = output.current_transform();
        Ok(CrossGpuFrameElement {
            texture: TextureRenderElement::from_static_texture(
                self.id.clone(),
                scanout_renderer.context_id(),
                (0.0, 0.0),
                texture,
                1,
                transform,
                None,
                None,
                None,
                None,
                Kind::Unspecified,
            ),
            commit: self.commit,
            size: transform
                .transform_size(self.size)
                .to_logical(1, Transform::Normal)
                .to_physical(1),
        })
    }
}

/// The output's GPU's half of a cross-GPU frame: stage the frame in the output's
/// `DrmCompositor`. Returns whether the frame is empty.
fn stage_cross_gpu_frame(
    target: &mut CrossGpuTarget,
    scanout_renderer: &mut GlesRenderer,
    drm_output: &mut GbmDrmOutput,
    output: &Output,
    clear_color: Color32F,
    frame_flags: FrameFlags,
) -> Result<bool, Box<dyn std::error::Error>> {
    let element = target.frame_element(scanout_renderer, output)?;
    // The cursor is in the frame already; nothing of a client can go on a plane of this GPU.
    let frame_flags = frame_flags
        .difference(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT)
        .difference(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
    let elements = [element];
    let result = drm_output.render_frame(scanout_renderer, &elements, clear_color, frame_flags)?;
    if result.needs_sync()
        && let PrimaryPlaneElement::Swapchain(ref element) = result.primary_element
    {
        let _ = element.sync.wait();
    }
    Ok(result.is_empty)
}

/// Render `elements` for a `CrossGpuTarget` output: on `renderer` (the render GPU) into the
/// target's LINEAR buffer, then on `scanout_renderer` (the output's GPU) from that buffer
/// into the output's framebuffer. When the render GPU's half is still running, the second
/// half is left to `finish_cross_gpu_frame` (`cross_gpu_pending`).
#[allow(clippy::too_many_arguments)]
fn render_cross_gpu_frame<E: RenderElement<GlesRenderer>>(
    target: &mut CrossGpuTarget,
    renderer: &mut GlesRenderer,
    scanout_renderer: &mut GlesRenderer,
    drm_output: &mut GbmDrmOutput,
    output: &Output,
    elements: &[E],
    clear_color: Color32F,
    frame_flags: FrameFlags,
) -> Result<TtyRenderFrameResult, Box<dyn std::error::Error>> {
    let mut result = TtyRenderFrameResult {
        is_empty: true,
        primary_scanout: false,
        primary_plane_kind: "cross-gpu",
        overlay_plane_count: 0,
        overlay_details: Vec::new(),
        cursor_plane_assigned: false,
        states: RenderElementStates {
            states: Default::default(),
        },
        cross_gpu_pending: None,
    };
    let prepared = prepare_cross_gpu_frame(
        target,
        renderer,
        scanout_renderer,
        output,
        elements,
        clear_color,
    );
    let (frame, states) = match prepared {
        Ok(prepared) => prepared,
        Err(err) => {
            // A frame lost, not the session: nothing went to the kernel yet.
            warn!(output = %output.name(), ?err, "failed to render the cross-gpu frame");
            return Ok(result);
        }
    };
    // The client elements' states (for presentation feedback and dmabuf feedback) come from
    // the render GPU's pass; the output's GPU only sees the one texture.
    result.states = states;
    match frame {
        CrossGpuFrame::Ready => {
            result.is_empty = stage_cross_gpu_frame(
                target,
                scanout_renderer,
                drm_output,
                output,
                clear_color,
                frame_flags,
            )?;
        }
        CrossGpuFrame::Pending(sync) => {
            result.is_empty = false;
            result.cross_gpu_pending = Some(sync);
        }
    }
    Ok(result)
}

impl SurfaceData {
    fn new(
        output: Output,
        target: SurfaceTarget,
        available_modes: Vec<smithay::reexports::drm::control::Mode>,
        dmabuf_feedback: SurfaceDmabufFeedback,
        frame_duration: Duration,
        supports_async_flip: bool,
        cross_gpu: Option<CrossGpuTarget>,
    ) -> Self {
        Self {
            output: output.clone(),
            target,
            available_modes,
            blink_damage_tracker: OutputDamageTracker::from_output(&output),
            frame_pending: false,
            latency_in_flight: None,
            queued_at: None,
            queued_cpu_duration: Duration::ZERO,
            skipped_while_pending_count: 0,
            last_decoration_refresh_at: None,
            held_client_buffers: Vec::new(),
            frame_callback_timer_armed: false,
            frame_callback_timer_generation: 0,
            commit_timing_timer_armed: false,
            commit_timing_timer_generation: 0,
            frame_callback_sequence: 0,
            redraw_state: TtyRedrawState::Idle,
            frame_duration,
            next_frame_target: None,
            vblank_observations: std::collections::VecDeque::with_capacity(VBLANK_GRID_HISTORY),
            last_grid_frame_target: None,
            estimated_render_duration: Duration::from_millis(4),
            last_presented_at: None,
            last_frame_callback_at: None,
            supports_async_flip,
            tearing_active: false,
            async_flip_in_flight: false,
            cursor_on_plane: false,
            last_cursor_hotspot: Point::default(),
            cursor_move_pending: false,
            cursor_commit_timer_armed: false,
            cursor_commit_timer_generation: 0,
            vblank_timestamp_lead: Duration::ZERO,
            cursor_commit_margin: CURSOR_MARGIN_INITIAL,
            cursor_commit_predicted_vblank: None,
            cursor_margin_period_basis: frame_duration,
            cursor_margin_window_commits: 0,
            cursor_margin_window_misses: 0,
            vrr: false,
            vrr_capable: false,
            deferred_submit: None,
            deferred_submit_generation: 0,
            ahead_submit: None,
            ahead_held_client_buffers: Vec::new(),
            ahead_attempted: false,
            cross_gpu_staging: None,
            cross_gpu_staging_generation: 0,
            in_flight_frame_target: None,
            fullscreen_fast_path_active: false,
            powered_off: false,
            power_cleared: false,
            power_generation: 0,
            dmabuf_feedback,
            cross_gpu,
        }
    }
}

struct SurfaceDmabufFeedback {
    render: DmabufFeedback,
    scanout: DmabufFeedback,
}

/// smithay's per-surface state (this file has its own `SurfaceData`).
type CompositorSurfaceData = smithay::wayland::compositor::SurfaceData;
type WlSurface = smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

/// The dmabuf feedback last sent to a surface, kept in its data map.
struct SentDmabufFeedback(std::cell::RefCell<Option<DmabufFeedback>>);

/// Sends each surface of a tree whose primary scan-out output is `output` the feedback `select`
/// picks, unless it is the one it was sent last. A surface on two outputs gets the feedback of
/// its primary one only, as smithay's own walk filters it; else the two would take turns.
///
/// smithay's `SurfaceDmabufFeedbackState::set_feedback` compares the format tables
/// whenever the feedback is another `Arc`, and keeps its old one when they are equal: given an
/// equal feedback on every frame, it compared the tables on every frame (about a tenth of the
/// compositor's CPU, bea4dev/ShojiWM#185). The feedback kept here is the one just picked, so
/// the next frame's comparison stops at the pointer.
fn send_dmabuf_feedback_tree<'a>(
    root: &WlSurface,
    output: &Output,
    select: impl Fn(&WlSurface, &CompositorSurfaceData) -> &'a DmabufFeedback,
) {
    smithay::wayland::compositor::with_surface_tree_downward(
        root,
        (),
        |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
        |wl_surface, states, &()| {
            if smithay::desktop::utils::surface_primary_scanout_output(wl_surface, states).as_ref()
                != Some(output)
            {
                return;
            }
            let Some(feedback_state) =
                smithay::wayland::dmabuf::SurfaceDmabufFeedbackState::from_states(states)
            else {
                return;
            };
            let chosen = select(wl_surface, states);
            states
                .data_map
                .insert_if_missing(|| SentDmabufFeedback(std::cell::RefCell::new(None)));
            let Some(sent) = states.data_map.get::<SentDmabufFeedback>() else {
                return;
            };
            let mut sent = sent.0.borrow_mut();
            if sent.as_ref() != Some(chosen) {
                feedback_state.set_feedback(chosen);
            }
            *sent = Some(chosen.clone());
        },
        |_, _, &()| true,
    );
}

/// [`send_dmabuf_feedback_tree`] for a root surface and its popups, as smithay's
/// `Window::send_dmabuf_feedback` and `LayerSurface::send_dmabuf_feedback` walk them.
fn send_dmabuf_feedback_with_popups<'a>(
    root: &WlSurface,
    output: &Output,
    select: impl Fn(&WlSurface, &CompositorSurfaceData) -> &'a DmabufFeedback + Copy,
) {
    send_dmabuf_feedback_tree(root, output, select);
    for (popup, _) in PopupManager::popups_for_surface(root) {
        send_dmabuf_feedback_tree(popup.wl_surface(), output, select);
    }
}

pub fn pause_tty_session(state: &mut ShojiWM) {
    crate::backend::overlay::close_all("Session paused");
    state.output_overlays.clear();
    for backend in state.tty_backends.values_mut() {
        backend.drm_output_manager.pause();
        for surface in backend.surfaces.values_mut() {
            reset_surface_after_tty_pause(surface);
        }
    }
}

pub fn resume_tty_session(state: &mut ShojiWM) {
    for (node, backend) in state.tty_backends.iter_mut() {
        if let Err(err) = backend.drm_output_manager.lock().activate(false) {
            warn!(
                ?node,
                ?err,
                "failed to activate drm backend after tty resume"
            );
        }
        for surface in backend.surfaces.values_mut() {
            reset_surface_after_tty_resume(surface);
        }
    }
    // While we were paused another DRM master (a session on another VT) could
    // have programmed the colour pipeline, range or content type, and the diff
    // based rescan below will not revisit an unchanged connector, so clear
    // them again here exactly as on connect.
    for backend in state.tty_backends.values() {
        let device = backend.drm_output_manager.device();
        // activate() above may have failed for this device (warned there); we
        // are not its master then, so every write would just fail again.
        if !device.is_active() {
            continue;
        }
        for (connector, crtc) in backend.drm_scanner.crtcs() {
            if backend.surfaces.contains_key(&crtc) {
                crate::color::drm_metadata::reset_inherited_color_state(device, crtc, connector);
                // The HDR signaling (Colorspace, HDR_OUTPUT_METADATA, max bpc)
                // is ours, but that master could have changed it too: a
                // session in SDR clears it, and the PQ-encoded frames would
                // then reach a sink that reads them as SDR, washed out.
                let output_name = format!(
                    "{}-{}",
                    connector.interface().as_str(),
                    connector.interface_id(),
                );
                if let Some(color) = state.output_color.get_mut(&output_name) {
                    reapply_hdr_connector_state(device, connector, &output_name, color);
                }
            }
        }
    }
    // Coming back to this VT means someone is at the screen, and whoever powered the outputs
    // off (an idle daemon) may be gone by now: never leave the user in front of a dark panel.
    state.power_on_all_outputs();
    // Connector changes that arrived while the session was paused were
    // deferred (scanning a paused device half-applies them and leaves stale
    // output state); re-run them now that the devices accept commits again.
    //
    // Rescan *every* device though, not only the ones a deferral queued.
    // Detecting mid-suspend master loss is structurally incomplete: smithay
    // maps EACCES during a `TEST_ONLY` commit to `Error::TestFailed` and drops
    // the errno, so a loss can go unnoticed, nothing is queued, and the
    // half-applied topology is never repaired — panels stay dark for the rest
    // of the session. Recovery must not depend on having noticed.
    //
    // This is cheap because `DrmScanner` is diff-based: a device whose
    // topology is unchanged emits no events, so the pass costs one connector
    // scan and touches no surfaces. The deferral queue is still drained and
    // still worth keeping — it records which nodes were *known* to need this,
    // which is the difference between a handled race and a silent one.
    let deferred = std::mem::take(&mut state.pending_tty_device_changes);
    let nodes: Vec<DrmNode> = state.tty_backends.keys().copied().collect();
    for node in nodes {
        if deferred.contains(&node) {
            info!(
                ?node,
                "processing deferred drm device change after tty resume",
            );
        }
        if let Err(err) = device_changed(state, node) {
            warn!(?node, ?err, "failed to rescan drm device after tty resume",);
        }
    }
    // Connectors that lost their first modeset are invisible to the rescan
    // above (the scanner already holds them as connected), so drive their retry
    // explicitly. Forced due now: this is the moment DRM master comes back, and
    // waiting out the normal interval leaves the panel dark meanwhile.
    let now = Instant::now();
    for pending in &mut state.pending_connector_retries {
        pending.next_attempt_at = now;
    }
    retry_pending_connectors(state);
    // GPUs that failed to open before get another chance.
    let closed: Vec<DrmNode> = state
        .tty_device_paths
        .keys()
        .filter(|node| !state.tty_backends.contains_key(node))
        .copied()
        .collect();
    for node in closed {
        open_tty_device(state, node);
    }
    // Outputs that are still off (disabled, or switched off while the session was paused,
    // when there was no DRM access to do it): whoever had the VT may have lit their CRTC.
    for backend in state.tty_backends.values_mut() {
        for surface in backend.surfaces.values_mut() {
            if surface.powered_off && !surface.frame_pending {
                clear_powered_off_surface(surface);
            }
        }
    }

    state.request_full_damage();
    state.request_tty_maintenance("tty-session-resume");
}

/// Record a mid-session config evaluation failure for the error overlay.
///
/// The render path retries every frame, so a persistently broken config would
/// rebuild this report ~60 times a second. Keep the first failure instead: it is
/// the one that names the original cause, later frames usually repeat it, and
/// the existing reload paths clear the field once a config loads cleanly again.
/// That mirrors `scheduler_tick`, which also reports once rather than per tick.
/// Effect failures recorded while building or drawing the previous frame (a shader that does
/// not compile, a pipeline stage that failed) go on the config-error overlay. The effect code
/// has no access to the compositor state, so it queues them and the render path collects them.
pub(crate) fn report_pending_effect_errors(state: &mut ShojiWM) {
    let Some(update) = crate::backend::shader_effect::take_effect_error_update() else {
        return;
    };
    let showing_effect_error = state
        .config_error_report
        .as_ref()
        .is_some_and(|report| matches!(report.kind, crate::config_error::ConfigErrorKind::Effect));
    match update {
        // Another kind of config error is on screen: it is the more fundamental one, keep it.
        Some(_) if state.config_error_report.is_some() && !showing_effect_error => return,
        Some(message) => {
            state.config_error_report =
                Some(crate::config_error::ConfigErrorReport::effect(message));
        }
        // Everything was fixed (shader files are re-read when they change, without a config
        // reload), so take our own report down again.
        None if showing_effect_error => state.config_error_report = None,
        None => return,
    }
    state.schedule_redraw();
}

/// Whether a render error comes from the user's effect configuration (shader source, effect
/// description) rather than from the display pipeline. Such an error must not end the session.
pub(crate) fn render_error_is_config_caused(error: &(dyn std::error::Error + 'static)) -> bool {
    use smithay::backend::renderer::gles::GlesError;
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if error.is::<crate::backend::shader_effect::ShaderEffectError>()
            || matches!(
                error.downcast_ref::<crate::backend::decoration::DecorationSceneError>(),
                Some(crate::backend::decoration::DecorationSceneError::Shader(_))
            )
            || matches!(
                error.downcast_ref::<GlesError>(),
                Some(
                    GlesError::ShaderCompileError
                        | GlesError::ProgramLinkError
                        | GlesError::UnknownUniform(_)
                        | GlesError::UniformTypeMismatch { .. }
                )
            )
        {
            return true;
        }
        current = error.source();
    }
    false
}

/// Record the outcome of one per-frame config evaluation (`stage`) for `output`.
///
/// A failure keeps the previous frame's result and goes on the config-error overlay, unless
/// another report is already there. The `Frame` report comes down again once every failed
/// evaluation has succeeded: a window that closes in the middle of an evaluation fails a few
/// frames and nothing else would clear the overlay before a config reload.
fn note_frame_evaluation(
    state: &mut ShojiWM,
    output: &str,
    stage: &'static str,
    result: Result<(), crate::ssd::DecorationEvaluationError>,
) {
    match result {
        Ok(()) => {
            if !state.failed_frame_evaluations.succeeded(output, stage) {
                return;
            }
            let showing_frame_error = state.config_error_report.as_ref().is_some_and(|report| {
                matches!(report.kind, crate::config_error::ConfigErrorKind::Frame)
            });
            if showing_frame_error {
                state.config_error_report = None;
                // The overlay was just cleared: effect failures that are still there must show
                // up again.
                crate::backend::shader_effect::reset_effect_error_reports();
                state.schedule_redraw();
            }
        }
        Err(error) => {
            warn!(
                output = %output,
                stage = %stage,
                error = ?error,
                "failed to evaluate the config for a tty frame; keeping the previous result"
            );
            state.failed_frame_evaluations.failed(output, stage);
            if state.config_error_report.is_none() {
                state.config_error_report =
                    Some(crate::config_error::ConfigErrorReport::frame(error));
                state.schedule_redraw();
            }
        }
    }
}

/// `SHOJI_RENDER_AHEAD=0` turns render-ahead off everywhere (measurement and fallback).
fn render_ahead_env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SHOJI_RENDER_AHEAD").is_none_or(|value| value != "0"))
}

/// Whether the next frame of `surface` may be rendered now, while the previous one's
/// flip is still in flight (render-ahead, a.k.a. triple buffering).
///
/// The kernel takes one flip per CRTC at a time, so a frame normally waits for the
/// previous flip before it can even start rendering: CPU and GPU work together must fit
/// between that vblank event and the driver's commit cutoff before the next vblank.
/// Rendering ahead starts the frame as soon as the previous one is submitted and stages
/// it until the flip completes (`frame_finish` submits it), which gives the frame up to
/// a whole extra refresh period and lets one frame's GPU work overlap the next frame's
/// CPU work, at the cost of one frame of latency while frames are continuous. A frame
/// after an idle period is never ahead of anything, so sporadic updates (typing) keep
/// their latency.
///
/// Always off for the tearing and fullscreen fast paths (a game wants its newest frame
/// on screen now, and a scanned-out client buffer would be held for an extra frame),
/// and per output when the config asks for low latency (`COMPOSITOR.rendering.framePacing`).
fn render_ahead_allowed(surface: &SurfaceData, policy_allows: bool) -> bool {
    policy_allows
        && render_ahead_env_enabled()
        && !surface.powered_off
        && !surface.tearing_active
        && !surface.fullscreen_fast_path_active
        // A flip of a rendered frame is in flight (not a held frame or a cursor-only
        // commit), and nothing is staged on top of it yet.
        && surface.frame_pending
        && surface.in_flight_frame_target.is_some()
        && surface.deferred_submit.is_none()
        && surface.ahead_submit.is_none()
        && !surface.ahead_attempted
}

fn drop_ahead_frame(surface: &mut SurfaceData) {
    // Every caller drops the deferred frame too, so a frame still on the render GPU is
    // dropped whichever it was.
    if let Some(staging) = surface.cross_gpu_staging.take()
        && staging.flip_done.is_some()
    {
        // Its flip completed and `frame_finish` left the surface waiting for this frame:
        // nothing is in flight any more.
        surface.frame_pending = false;
        surface.in_flight_frame_target = None;
    }
    surface.ahead_submit = None;
    surface.ahead_held_client_buffers.clear();
    surface.ahead_attempted = false;
}

/// The vblank the next render of `surface` is for: the one after the frame in flight
/// when rendering ahead, otherwise the one predicted at the last flip.
fn upcoming_frame_target(surface: &SurfaceData) -> Option<Duration> {
    if surface.frame_pending && surface.redraw_state == TtyRedrawState::Queued {
        surface
            .in_flight_frame_target
            .map(|target| target + surface.frame_duration)
    } else {
        surface.next_frame_target
    }
}

fn reset_surface_after_tty_pause(surface: &mut SurfaceData) {
    surface.deferred_submit = None;
    surface.deferred_submit_generation = surface.deferred_submit_generation.wrapping_add(1);
    drop_ahead_frame(surface);
    surface.in_flight_frame_target = None;
    surface.frame_pending = false;
    // DRM access is gone, so no flip will release these: drop them now.
    surface.held_client_buffers.clear();
    surface.queued_at = None;
    surface.queued_cpu_duration = Duration::ZERO;
    surface.skipped_while_pending_count = 0;
    surface.frame_callback_timer_armed = false;
    surface.commit_timing_timer_armed = false;
    surface.next_frame_target = None;
    surface.tearing_active = false;
    surface.async_flip_in_flight = false;
    surface.redraw_state = TtyRedrawState::Idle;
}

fn reset_surface_after_tty_resume(surface: &mut SurfaceData) {
    reset_surface_after_tty_pause(surface);
    surface.redraw_state = TtyRedrawState::Queued;
}

/// How often clients on a powered-off output still get frame callbacks. Nothing renders
/// there, so without these a client that paces itself on frame callbacks would stall until
/// power-on; the same throttle invisible surfaces get keeps them alive at almost no cost.
const POWERED_OFF_FRAME_CALLBACK_INTERVAL: Duration = Duration::from_secs(1);

/// Bring every surface in line with `state.powered_off_outputs` (see `crate::output_power`)
/// and with the display configuration: an output it disables, or leaves out of the layout,
/// is switched off as well. Merely not rendering it would leave the CRTC scanning out the last
/// frame, so a disabled panel would keep showing it, lit.
/// Switching off disables the CRTC (DPMS off) and stops rendering; switching on renders a
/// full frame, which re-enables the CRTC.
pub fn sync_output_power(state: &mut ShojiWM) {
    let session_active = state.tty_session_active;
    let laid_out: std::collections::HashSet<String> = state
        .space
        .outputs()
        .filter(|output| state.runtime_output_render_enabled(&output.name()))
        .map(Output::name)
        .collect();
    let mut powered_off = Vec::new();
    let mut powered_on = Vec::new();
    for (node, backend) in state.tty_backends.iter_mut() {
        for (crtc, surface) in backend.surfaces.iter_mut() {
            let name = surface.output.name();
            let off = state.powered_off_outputs.contains_key(&name) || !laid_out.contains(&name);
            if off == surface.powered_off {
                continue;
            }
            surface.powered_off = off;
            surface.power_generation = surface.power_generation.wrapping_add(1);
            if off {
                if let Some(targets) = state.composition_targets.get_mut(&name) {
                    targets.clear_presentation();
                }
                power_off_surface(surface, session_active);
                powered_off.push((*node, *crtc, surface.power_generation));
            } else {
                power_on_surface(surface);
                powered_on.push(surface.output.name());
            }
        }
    }
    let loop_handle = state.loop_handle.clone();
    for (node, crtc, generation) in powered_off {
        schedule_powered_off_frame_callbacks(&loop_handle, node, crtc, generation);
    }
    if !powered_on.is_empty() {
        // Shared damage was consumed by other outputs' renders while this one was dark.
        state.full_damage_pending_outputs.extend(powered_on);
        state.schedule_redraw();
    }
}

fn power_off_surface(surface: &mut SurfaceData, session_active: bool) {
    drop_ahead_frame(surface);
    if surface.deferred_submit.take().is_some() {
        // Staged for a deadline commit but never committed: nothing is in flight.
        surface.deferred_submit_generation = surface.deferred_submit_generation.wrapping_add(1);
        surface.frame_pending = false;
    }
    surface.cursor_on_plane = false;
    surface.cursor_move_pending = false;
    surface.tearing_active = false;
    surface.async_flip_in_flight = false;
    surface.queued_at = None;
    surface.next_frame_target = None;
    surface.power_cleared = false;
    if surface.frame_pending {
        // Disabling the CRTC under an in-flight flip would race it; `frame_finish` does it.
        return;
    }
    surface.redraw_state = TtyRedrawState::Idle;
    // While the session is paused there is no DRM access; resuming switches outputs on anyway.
    if session_active {
        clear_powered_off_surface(surface);
    }
}

fn clear_powered_off_surface(surface: &mut SurfaceData) {
    surface.power_cleared = true;
    if let SurfaceTarget::Drm(drm_output) = &surface.target
        && let Err(err) = drm_output.with_compositor(|compositor| compositor.clear())
    {
        warn!(output = %surface.output.name(), ?err, "failed to switch output off");
    }
    // Nothing scans these out any more.
    surface.held_client_buffers.clear();
}

fn power_on_surface(surface: &mut SurfaceData) {
    surface.power_cleared = false;
    // The swapchain contents predate the dark period; render the first frame from scratch.
    surface.target.reset_buffers();
    if let Some(target) = surface.cross_gpu.as_mut() {
        target.reset(&surface.output);
    }
    surface.redraw_state = if surface.frame_pending {
        TtyRedrawState::WaitingForVBlank {
            redraw_needed: true,
        }
    } else {
        TtyRedrawState::Queued
    };
}

fn schedule_powered_off_frame_callbacks(
    loop_handle: &LoopHandle<'static, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    generation: u64,
) {
    let timer = Timer::from_duration(POWERED_OFF_FRAME_CALLBACK_INTERVAL);
    let inserted = loop_handle.insert_source(timer, move |_, _, state| {
        let Some(surface) = state
            .tty_backends
            .get_mut(&node)
            .and_then(|backend| backend.surfaces.get_mut(&crtc))
        else {
            return TimeoutAction::Drop;
        };
        if !surface.powered_off || surface.power_generation != generation {
            return TimeoutAction::Drop;
        }
        surface.frame_callback_sequence = surface.frame_callback_sequence.wrapping_add(1);
        let sequence = surface.frame_callback_sequence;
        let output = surface.output.clone();
        let now = Duration::from(state.clock.now());
        // A dark output never repaints; its windows' FIFO barriers clear with these
        // throttled frame callbacks, so their clients keep going as slowly.
        state.signal_post_repaint_barriers(&output);
        state.send_primary_frame_callbacks_for_output(&output, now, Some(sequence));
        let _ = state.display_handle.flush_clients();
        TimeoutAction::ToDuration(POWERED_OFF_FRAME_CALLBACK_INTERVAL)
    });
    if inserted.is_err() {
        warn!(
            ?node,
            ?crtc,
            "failed to schedule powered-off frame callbacks"
        );
    }
}

enum RenderSurfaceOutcome {
    Skipped,
    Processed,
    /// The DRM atomic test rejected the current screen configuration
    /// (`DrmError::TestFailed`). The caller must rebuild this CRTC's surface
    /// via `reset_surface_after_commit_failure` instead of exiting.
    CommitFailed,
}

struct TtyRenderFrameResult {
    is_empty: bool,
    /// True when DrmCompositor assigned a client buffer directly to the
    /// primary plane (zero-copy direct scanout) instead of GL-compositing
    /// into the swapchain.
    primary_scanout: bool,
    primary_plane_kind: &'static str,
    overlay_plane_count: usize,
    /// Id/geometry/alpha of elements assigned to overlay planes. Only
    /// populated when SHOJI_DIRECT_SCANOUT_DEBUG is set.
    overlay_details: Vec<String>,
    cursor_plane_assigned: bool,
    states: RenderElementStates,
    /// A cross-GPU frame the render GPU is still working on: rendered, but not staged in the
    /// `DrmCompositor` yet (see `CrossGpuFrame::Pending`).
    cross_gpu_pending: Option<smithay::backend::renderer::sync::SyncPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TtyRedrawState {
    Idle,
    Queued,
    WaitingForVBlank { redraw_needed: bool },
    WaitingForEstimatedVBlank { queued: bool, generation: u64 },
}

#[derive(Default)]
struct TtyAnimationTimingMetrics {
    closing_snapshot_count: usize,
    transform_snapshot_window_count: usize,
    snapshot_capture_count: usize,
    render_element_count: usize,
    result_is_empty: bool,
    cursor_elapsed_ms: f64,
    upper_layers_elapsed_ms: f64,
    closing_snapshots_elapsed_ms: f64,
    window_loop_elapsed_ms: f64,
    snapshot_capture_elapsed_ms: f64,
    lower_layers_elapsed_ms: f64,
    damage_profile_elapsed_ms: f64,
    render_elapsed_ms: f64,
    total_cpu_elapsed_ms: f64,
    max_window_elapsed_ms: f64,
    max_window_id: Option<String>,
}

#[derive(Default)]
struct TtyWindowTimingMetrics {
    direct_surface_lookup_ms: f64,
    decoration_phase_ms: f64,
    backdrop_ms: f64,
    background_ms: f64,
    icon_ms: f64,
    text_ms: f64,
    client_phase_ms: f64,
    popup_phase_ms: f64,
    full_snapshot_scene_ms: f64,
    full_snapshot_capture_ms: f64,
    live_snapshot_refresh_ms: f64,
}

pub struct BackendData {
    pub drm_scanner: DrmScanner,
    pub drm_output_manager: DrmOutputManager<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        Option<smithay::desktop::utils::OutputPresentationFeedback>,
        DrmDeviceFd,
    >,
    pub renderer: GlesRenderer,
    /// For `CrossGpuTarget` buffers when this is the render GPU.
    gbm: Device<DrmDeviceFd>,
    /// This GPU can render into fp16 targets (probed once at device_added);
    /// gates HDR10 output modes, which need the fp16 intermediate.
    pub supports_fp16: bool,
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    /// The device's vblank event source. It holds a clone of the device fd, so closing the
    /// device has to remove it.
    drm_events: RegistrationToken,
    /// Per-CRTC (window start, count) of recent surface rebuilds after failed
    /// atomic commit tests. Bounds the recovery path: a configuration the
    /// kernel keeps rejecting must not turn into an endless reset loop.
    surface_reset_attempts: HashMap<crtc::Handle, (Instant, u32)>,
}

fn driver_load_error(path: &Path, step: &str, error: &dyn std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!(
        "failed to {step} for {}: {error}. The GPU driver could not be loaded; look for \
         MESA-LOADER or libglvnd messages on stderr. On NixOS this usually means ShojiWM and \
         the system graphics drivers (/run/opengl-driver) come from different nixpkgs \
         revisions (e.g. a glibc version mismatch).",
        path.display()
    ))
}

/// Scanout formats for an output showing the 8-bit composite as it is. Intel's
/// framebuffer compression (i915 FBC), which saves memory bandwidth and power,
/// runs only on 8-bit formats without alpha, hence XRGB8888 first.
const SCANOUT_FORMATS_8BIT: [Format; 2] = [Format::Xrgb8888, Format::Argb8888];
/// Scanout formats for an output whose picture goes through the encode pass
/// (`hdr_pipeline`): the PQ curve bands visibly at 8 bits, and so does the
/// reshaping by an ICC profile's LUT.
const SCANOUT_FORMATS_10BIT: [Format; 2] = [Format::Abgr2101010, Format::Argb2101010];

/// `SHOJI_FORCE_10BIT`: scan out every output at 10 bits, as before 8-bit
/// scanout was preferred.
fn force_10bit_scanout() -> bool {
    crate::env_flag!("SHOJI_FORCE_10BIT")
}

/// Whether `output_name` needs a 10-bit scanout buffer: it runs HDR10 or has a
/// monitor ICC profile, the same test the render path uses to engage the
/// encode pass.
fn output_wants_10bit_scanout(state: &ShojiWM, output_name: &str) -> bool {
    force_10bit_scanout()
        || state.output_icc.contains_key(output_name)
        || state
            .output_color
            .get(output_name)
            .is_some_and(|color| matches!(color.mode, crate::color::OutputColorMode::Hdr10 { .. }))
}

/// Give each DRM output the scanout depth its color pipeline needs. The
/// swapchain format is fixed when the output is created, which is before the
/// config says whether it runs HDR or has a profile, and both change at runtime
/// without recreating the output; so the format is switched here, through
/// smithay's `set_format`. The new swapchain has no history, so the next frame
/// is drawn in full. A switch the driver refuses keeps the current format.
/// Returns whether any output changed format.
fn sync_output_scanout_formats(state: &mut ShojiWM) -> bool {
    let mut wanted = Vec::new();
    for (&node, backend) in &state.tty_backends {
        for (&crtc, surface) in &backend.surfaces {
            if matches!(surface.target, SurfaceTarget::Drm(_)) {
                let name = surface.output.name();
                wanted.push((node, crtc, output_wants_10bit_scanout(state, &name), name));
            }
        }
    }

    let mut changed = false;
    for (node, crtc, ten_bit, output_name) in wanted {
        let Some(backend) = state.tty_backends.get(&node) else {
            continue;
        };
        let Some(SurfaceTarget::Drm(drm_output)) =
            backend.surfaces.get(&crtc).map(|surface| &surface.target)
        else {
            continue;
        };
        let candidates = if ten_bit {
            SCANOUT_FORMATS_10BIT
        } else {
            SCANOUT_FORMATS_8BIT
        };
        let current = drm_output.format();
        if candidates.contains(&current) {
            continue;
        }
        let render_formats = backend.renderer.egl_context().dmabuf_render_formats();
        let switched = drm_output.with_compositor(|compositor| {
            // An output smithay could only bring up with implicit modifiers
            // stays on them.
            let implicit_only = compositor
                .modifiers()
                .iter()
                .all(|modifier| *modifier == smithay::backend::allocator::Modifier::Invalid);
            let mut errors = Vec::new();
            for code in candidates {
                let modifiers = render_formats
                    .iter()
                    .filter(|format| format.code == code)
                    .map(|format| format.modifier)
                    .filter(|modifier| {
                        !implicit_only
                            || *modifier == smithay::backend::allocator::Modifier::Invalid
                    })
                    .collect::<Vec<_>>();
                if modifiers.is_empty() {
                    continue;
                }
                let allocator = GbmAllocator::new(
                    backend.gbm.clone(),
                    BufferObjectFlags::RENDERING | BufferObjectFlags::SCANOUT,
                );
                match compositor.set_format(allocator, code, modifiers) {
                    Ok(()) => {
                        // Makes the next frame a full one even without damage,
                        // so the new buffers reach the screen right away.
                        if let Err(error) = compositor.reset_state() {
                            warn!(
                                ?error,
                                "failed to reset drm surface state after a format switch"
                            );
                        }
                        return Ok(code);
                    }
                    Err(error) => errors.push(format!("{code:?}: {error}")),
                }
            }
            Err(errors)
        });
        match switched {
            Ok(format) => {
                info!(
                    output = %output_name,
                    from = ?current,
                    to = ?format,
                    "switched scanout format for the output's color pipeline"
                );
                changed = true;
            }
            Err(errors) => warn!(
                output = %output_name,
                current = ?current,
                ten_bit,
                ?errors,
                "could not switch the scanout format; keeping the current one"
            ),
        }
    }
    if changed {
        state.schedule_redraw();
    }
    changed
}

pub fn device_added(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    session: &mut LibSeatSession,
    node: DrmNode,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    info!(?node, path = ?path, "opening drm device");
    let fd = session.open(
        path,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
    )?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));

    let (drm, drm_events) = DrmDevice::new(fd.clone(), true)?;
    // Both steps load the GPU driver's userspace (GBM backend, EGL vendor library). When that
    // fails the bare errno says nothing, while the real reason is usually on stderr from
    // MESA-LOADER / libglvnd: a driver that cannot be loaded into this process.
    let gbm = Device::new(fd.clone())
        .map_err(|error| driver_load_error(path, "create a GBM device", &error))?;

    let egl = unsafe { EGLDisplay::new(gbm.clone()) }
        .map_err(|error| driver_load_error(path, "initialize EGL", &error))?;
    // The driver does not report a refused priority, so the log says what decides it.
    let sys_nice = crate::gpu_priority::is_permitted();
    let ctx = crate::gpu_priority::with_privilege(|| {
        EGLContext::new_with_priority(&egl, ContextPriority::High)
    })?;
    if sys_nice {
        info!(
            ?node,
            "asked for a high-priority GPU context with CAP_SYS_NICE"
        );
    } else {
        info!(
            ?node,
            "asked for a high-priority GPU context without CAP_SYS_NICE; the kernel may refuse \
             it, and busy clients can then delay frames"
        );
    }
    let mut renderer = unsafe { GlesRenderer::new(ctx)? };
    // Only the GPU clients render with (the first one opened, which hosts the dmabuf global)
    // binds the display. Binding it on another GPU advertises that GPU's `wl_drm`: on a hybrid
    // laptop with Mesa (no EGL_WL_bind_wayland_display) on the iGPU, NVIDIA's binding then
    // made Xwayland render on the dGPU, and compositing those buffers on the iGPU failed the
    // command submission (ENOMEM), which radeonsi answers with abort().
    if state.dmabuf_global.is_none() {
        match renderer.bind_wl_display(&state.display_handle) {
            Ok(()) => info!(?node, "bound wl_display for tty EGL clients"),
            Err(error) => warn!(
                ?node,
                ?error,
                "failed to bind wl_display for tty EGL clients"
            ),
        }
    }
    state.shm_state.update_formats(renderer.shm_formats());
    if state.dmabuf_global.is_none() {
        let all_formats = renderer.dmabuf_formats();
        // PipeWire/OBS consume DMA-BUF much faster from uncompressed buffers.
        // When the Intel render-compressed modifier is selected by the
        // wlr-screencopy → PipeWire → OBS chain, throughput drops to ~19 fps on
        // a 60-fps target. Setting SHOJI_DMABUF_FEEDBACK_LINEAR_ONLY=1 narrows
        // the advertised modifiers to LINEAR/INVALID so consumers cannot
        // negotiate a compressed format.
        let formats: smithay::backend::allocator::format::FormatSet =
            if crate::env_flag!("SHOJI_DMABUF_FEEDBACK_LINEAR_ONLY") {
                use smithay::backend::allocator::Modifier;
                all_formats
                    .iter()
                    .filter(|fmt| matches!(fmt.modifier, Modifier::Linear | Modifier::Invalid))
                    .copied()
                    .collect()
            } else {
                all_formats
            };
        let modifier_count = formats.iter().count();
        // List unique modifiers (across fourccs) so we can verify the filter.
        let mut unique_mods: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        for fmt in formats.iter() {
            unique_mods.insert(Into::<u64>::into(fmt.modifier));
        }
        let unique_mods_hex: Vec<String> =
            unique_mods.iter().map(|m| format!("0x{:x}", m)).collect();
        info!(
            ?node,
            modifier_count,
            unique_modifier_count = unique_mods.len(),
            unique_modifiers = ?unique_mods_hex,
            "advertising linux-dmabuf modifiers"
        );
        let default_feedback = DmabufFeedbackBuilder::new(node.dev_id(), formats)
            .build()
            .unwrap();
        let global = state
            .dmabuf_state
            .create_global_with_default_feedback::<ShojiWM>(
                &state.display_handle,
                &default_feedback,
            );
        state.dmabuf_global = Some(global);
        state.tty_render_node = Some(node);
        info!(?node, "initialized linux-dmabuf global");
    }
    // Explicit sync (`linux-drm-syncobj-v1`), on the same (primary) node as the dmabuf global.
    // The commit hook in `handlers/compositor.rs` blocks a commit on its acquire point, which
    // is the only synchronization available on drivers without implicit dma-buf fences (the
    // NVIDIA proprietary driver): without it a client's not-yet-rendered buffer got composited,
    // visible as the window turning transparent for a frame.
    if state.drm_syncobj_state.is_none() {
        if smithay::wayland::drm_syncobj::supports_syncobj_eventfd(&fd) {
            state.drm_syncobj_state = Some(smithay::wayland::drm_syncobj::DrmSyncobjState::new::<
                ShojiWM,
            >(&state.display_handle, fd.clone()));
            info!(
                ?node,
                "initialized linux-drm-syncobj global (explicit sync)"
            );
        } else {
            warn!(
                ?node,
                "drm device does not support syncobj eventfd; explicit sync unavailable"
            );
        }
    }

    // Re-checked on every added device; this also sees GPUs without outputs, which are never
    // added but can still render client buffers (PRIME offload).
    let implicit_sync_trusted = all_gpus_take_part_in_implicit_sync();
    if implicit_sync_trusted != state.implicit_sync_trusted {
        info!(
            implicit_sync_trusted,
            "client buffer hold policy: {}",
            if implicit_sync_trusted {
                "explicit-sync buffers only"
            } else {
                "all client buffers (a GPU without implicit sync is present)"
            }
        );
    }
    state.implicit_sync_trusted = implicit_sync_trusted;

    let allocator = GbmAllocator::new(
        gbm.clone(),
        BufferObjectFlags::RENDERING | BufferObjectFlags::SCANOUT,
    );
    // NodeFilter gates whether a client dmabuf is even considered for direct
    // scanout (GbmFramebufferExporter::can_add_framebuffer). It compares the
    // filter against the dmabuf's recorded source node — but smithay's
    // zwp_linux_dmabuf import path hardcodes that node to `None`
    // (wayland/dmabuf/dispatch.rs create_dmabuf(..., None)). So any
    // `NodeFilter::Node(_)` — including the primary node we used before —
    // never matches, silently disabling client direct scanout for every
    // buffer (it always fell back to GL compositing with no reason).
    //
    // This exporter is per-GPU: `device_added` runs once per DRM node and each
    // `BackendData` owns its own renderer/allocator/exporter, so this serves
    // exactly the outputs driven by `node`. `NodeFilter::All` lets
    // can_add_framebuffer return true for any client buffer and defers the real
    // decision to `add_framebuffer`, which imports the dmabuf into THIS GPU's
    // gbm device. Buffers this GPU cannot import (e.g. a foreign-GPU buffer with
    // an incompatible modifier in a multi-GPU setup) fail there and fall back to
    // GL compositing — no garbage, no crash, just no zero-copy for that buffer.
    // (We cannot filter by source node precisely because smithay leaves it None,
    // so "attempt and let the import decide" is the only workable policy.)
    let exporter = GbmFramebufferExporter::new(gbm.clone(), NodeFilter::All);

    let render_formats = renderer.egl_context().dmabuf_render_formats().clone();
    let drm_output_manager = DrmOutputManager::new(
        drm,
        allocator,
        exporter,
        Some(gbm.clone()),
        // Outputs start 8-bit: whether one runs HDR or has an ICC profile is only
        // known once the config is in, and `sync_output_scanout_formats` then
        // switches those to 10 bits.
        if force_10bit_scanout() {
            [SCANOUT_FORMATS_10BIT, SCANOUT_FORMATS_8BIT].concat()
        } else {
            [SCANOUT_FORMATS_8BIT, SCANOUT_FORMATS_10BIT].concat()
        },
        render_formats,
    );

    let supports_fp16 = crate::backend::hdr_pipeline::probe_fp16_render_support(&mut renderer);
    info!(?node, supports_fp16, "probed fp16 render target support");

    let drm_loop_handle = loop_handle.clone();
    let drm_events = loop_handle.insert_source(drm_events, move |event, metadata, state| {
        if let DrmEvent::VBlank(crtc) = event {
            trace!(?node, ?crtc, "received drm vblank");
            frame_finish(state, &drm_loop_handle, node, crtc, metadata);
            // The next frame can start now, and it should show where the pointer is: this
            // is what keeps a drag's redraws in step with the display. Not any earlier:
            // without a driver timestamp, `frame_finish` takes the time it runs for the
            // time of the flip.
            state.flush_pointer_dispatch();
        }
    })?;

    let backend = BackendData {
        drm_scanner: DrmScanner::new(),
        drm_output_manager,
        renderer,
        gbm,
        supports_fp16,
        surfaces: HashMap::new(),
        surface_reset_attempts: HashMap::new(),
        drm_events,
    };
    state.tty_backends.insert(node, backend);
    info!(?node, "drm backend stored in state");

    let backend = state.tty_backends.get_mut(&node).unwrap();
    let scan_result = backend
        .drm_scanner
        .scan_connectors(backend.drm_output_manager.device());
    let scan_result = match scan_result {
        Ok(scan_result) => scan_result,
        Err(err) => {
            device_removed(state, node);
            return Err(err.into());
        }
    };
    for scan in scan_result {
        debug!(?node, ?scan, "connector scan event");
        if let DrmScanEvent::Connected {
            connector,
            crtc: Some(crtc),
        } = scan
        {
            // Not `?`: the scanner has recorded the connector as connected and will not offer
            // it again (see `PendingConnectorRetry`), and one failing connector must not cost
            // the others on this device.
            if let Err(err) = connector_connected(state, node, crtc, connector.clone()) {
                warn!(
                    ?node,
                    ?crtc,
                    ?err,
                    "connector failed to initialize; queueing retry"
                );
                queue_connector_retry(state, node, crtc, connector);
            }
        }
    }

    Ok(())
}

/// Open the GPU `node`, known from startup or a udev add event, if it is not open yet: it
/// failed to open before. Every GPU is opened up front and stays open, as in KWin. An open GPU
/// still powers down when idle (NVIDIA's runtime D3 included, with our EGL context on it), and
/// its connectors are force-probed on every change event. A GPU closed again after its monitor
/// was unplugged did not see the monitor come back: no event reached us that `sysfs` (which
/// reports the last probed status, not a fresh one) would confirm.
pub fn open_tty_device(state: &mut ShojiWM, node: DrmNode) {
    if state.tty_backends.contains_key(&node) || !state.tty_session_active {
        return;
    }
    let Some(path) = state.tty_device_paths.get(&node).cloned() else {
        return;
    };
    let Some(mut session) = state.tty_session.clone() else {
        return;
    };
    info!(?node, ?path, "opening drm device that is not open yet");
    let loop_handle = state.loop_handle.clone();
    if let Err(err) = device_added(state, &loop_handle, &mut session, node, &path) {
        warn!(?node, ?path, ?err, "failed to open drm device");
        if state.tty_backends.contains_key(&node) {
            device_removed(state, node);
        }
    }
    state.notify_runtime_outputs_changed();
}

/// Kernel drivers of GPUs whose userspace (Mesa) takes part in implicit dma-buf sync: a reader
/// attaches its fence to the dma-buf and a writer waits for it before rendering again.
const IMPLICIT_SYNC_DRIVERS: &[&str] = &["amdgpu", "radeon", "i915", "xe", "nouveau"];

/// Whether every GPU in the system has a driver in [`IMPLICIT_SYNC_DRIVERS`]. Implicit sync
/// needs both sides: the GPU we render with must attach a read fence and the GPU the client
/// renders with must wait for it. A client may render on any GPU (PRIME offload onto a dGPU
/// that drives no output), so this looks at all of them rather than at the output's. Unknown
/// drivers and an unreadable sysfs count as not taking part.
fn all_gpus_take_part_in_implicit_sync() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return false;
    };
    let mut drivers = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // `cardN` only: skip connectors (`cardN-eDP-1`) and render nodes (same GPU).
        if !name
            .strip_prefix("card")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let driver = std::fs::read_link(entry.path().join("device/driver"))
            .ok()
            .and_then(|path| path.file_name()?.to_str().map(str::to_owned));
        drivers.push(driver);
    }
    drivers_take_part_in_implicit_sync(&drivers)
}

/// `drivers` holds one entry per GPU, `None` where the driver could not be read.
fn drivers_take_part_in_implicit_sync(drivers: &[Option<String>]) -> bool {
    !drivers.is_empty()
        && drivers.iter().all(|driver| {
            driver
                .as_deref()
                .is_some_and(|driver| IMPLICIT_SYNC_DRIVERS.contains(&driver))
        })
}

#[cfg(test)]
mod vblank_grid_tests {
    use super::{
        HeldSubmit, VBLANK_GRID_HISTORY, held_submit, ratchet_frame_target,
        sanitize_next_frame_target, vblank_grid,
    };
    use std::collections::VecDeque;
    use std::time::Duration;

    /// A frame is held until its deadline. Past it, a fixed rate submits it at once, and VRR
    /// (the panel is waiting for it) after the input that is already in.
    #[test]
    fn held_frames_wait_for_the_deadline_then_for_pending_input_under_vrr() {
        let ms = Duration::from_millis;
        for vrr in [false, true] {
            assert_eq!(
                held_submit(vrr, Some(ms(105)), ms(100)),
                Some(HeldSubmit::Deadline(ms(5)))
            );
        }
        assert_eq!(held_submit(false, Some(ms(100)), ms(100)), None);
        assert_eq!(held_submit(false, None, ms(100)), None);
        for deadline in [Some(ms(100)), Some(ms(95)), None] {
            assert_eq!(
                held_submit(true, deadline, ms(100)),
                Some(HeldSubmit::AfterPendingInput)
            );
        }
    }

    const PERIOD_US: f64 = 1_000_000.0 / 120.0;

    fn us(value: f64) -> Duration {
        Duration::from_secs_f64(value / 1_000_000.0)
    }

    /// Feeds flips completing at real vblanks `1 s + n * period`, each observed `delay`
    /// later, and returns each predicted next-frame time in microseconds.
    fn predictions(delays: &[f64]) -> Vec<f64> {
        let period = us(PERIOD_US);
        let mut history = VecDeque::new();
        delays
            .iter()
            .enumerate()
            .map(|(index, delay)| {
                let observed = us(1_000_000.0 + index as f64 * PERIOD_US + delay);
                if history.len() == VBLANK_GRID_HISTORY {
                    history.pop_front();
                }
                history.push_back(observed);
                vblank_grid(&history, observed, period).1.as_secs_f64() * 1_000_000.0
            })
            .collect()
    }

    #[test]
    fn late_events_still_predict_frames_on_the_grid() {
        // Mostly prompt, with the multi-millisecond delays seen under load mixed in.
        let delays = [
            100.0, 250.0, 4000.0, 180.0, 5000.0, 300.0, 120.0, 7000.0, 150.0, 6100.0, 200.0,
            2500.0, 110.0, 400.0,
        ];
        // Settled after a few flips: every prediction is the vblank after the one the
        // flip completed at, on the phase of the promptest observation so far.
        for (index, target) in predictions(&delays).iter().enumerate().skip(2) {
            let expected = 1_000_000.0 + (index + 1) as f64 * PERIOD_US + 100.0;
            assert!(
                (target - expected).abs() < 1.0,
                "frame {index}: predicted {target} us, the grid says {expected} us"
            );
        }
    }

    #[test]
    fn a_late_first_event_is_corrected_by_the_next_on_time_one() {
        let targets = predictions(&[2800.0, 200.0]);
        let expected = 1_000_000.0 + 2.0 * PERIOD_US + 200.0;
        assert!(
            (targets[1] - expected).abs() < 1.0,
            "predicted {} us",
            targets[1]
        );
    }

    /// Tearing flips from a fullscreen game complete faster than the refresh period. The
    /// duplicate-target bump must not accumulate: it ran the target seconds ahead of the
    /// clock, and window animations sampled there finished instantly.
    #[test]
    fn flips_faster_than_the_period_keep_the_target_near_the_clock() {
        let period = us(PERIOD_US);
        let mut history = VecDeque::new();
        let mut last = None;
        // 200 fps for a minute on a 120 Hz output.
        for index in 0..12_000u32 {
            let observed = us(1_000_000.0 + f64::from(index) * 5_000.0);
            if history.len() == VBLANK_GRID_HISTORY {
                history.pop_front();
            }
            history.push_back(observed);
            let grid_next = vblank_grid(&history, observed, period).1;
            let target = ratchet_frame_target(last, grid_next, period);
            last = Some(target);
            assert!(
                target <= observed + period * 2,
                "flip {index}: target {target:?} ran ahead of observation {observed:?}"
            );
        }
    }

    #[test]
    fn a_far_future_target_falls_back_to_the_clock() {
        let period = us(PERIOD_US);
        let fallback = us(2_000_000.0);
        assert_eq!(
            sanitize_next_frame_target(Some(fallback + period * 600), fallback, period),
            (fallback, true)
        );
        assert_eq!(
            sanitize_next_frame_target(Some(fallback + period), fallback, period),
            (fallback + period, false)
        );
    }
}

#[cfg(test)]
mod window_backdrop_effect_tests {
    use super::{TtyRenderElements, window_backdrop_effect_elements};
    use crate::ssd::{
        CompiledEffect, EffectAlphaMode, EffectInput, EffectInvalidationPolicy, EffectStage,
        LogicalRect, ShaderModule, ShaderStage, WindowEffectSlot,
    };
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::damage::OutputDamageTracker;
    use smithay::backend::renderer::element::solid::SolidColorRenderElement;
    use smithay::backend::renderer::element::{Element, Id, Kind};
    use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
    use smithay::backend::renderer::utils::CommitCounter;
    use smithay::backend::renderer::{Bind, Color32F, ExportMem, Offscreen};
    use smithay::utils::{Physical, Rectangle, Scale, Size, Transform};

    fn try_renderer() -> Option<GlesRenderer> {
        let gbm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
            .ok()
            .and_then(|fd| smithay::backend::allocator::gbm::GbmDevice::new(fd).ok())?;
        let egl = unsafe { EGLDisplay::new(gbm).ok()? };
        let ctx = EGLContext::new(&egl).ok()?;
        unsafe { GlesRenderer::new(ctx).ok() }
    }

    fn solid(rect: Rectangle<i32, Physical>, color: Color32F) -> TtyRenderElements {
        TtyRenderElements::Blink(SolidColorRenderElement::new(
            Id::new(),
            rect,
            0,
            color,
            Kind::Unspecified,
        ))
    }

    fn pass_through_slot(
        shader_path: &std::path::Path,
        invalidate: EffectInvalidationPolicy,
    ) -> WindowEffectSlot {
        WindowEffectSlot {
            effect: CompiledEffect {
                input: EffectInput::Backdrop,
                capture_padding: 0,
                invalidate,
                pipeline: vec![EffectStage::Shader(ShaderStage {
                    shader: ShaderModule {
                        path: shader_path.to_string_lossy().into_owned(),
                    },
                    uniforms: Default::default(),
                    textures: Default::default(),
                })],
                alpha: EffectAlphaMode::Preserve,
                optimize: Default::default(),
            },
            outsets: Default::default(),
            region: Default::default(),
        }
    }

    /// The commit of the element built for `slot` on a second frame, after
    /// one built from the same state.
    fn commits_over_two_frames(
        renderer: &mut GlesRenderer,
        slot: &WindowEffectSlot,
    ) -> (CommitCounter, CommitCounter) {
        let mut state = Default::default();
        let mut commit = || {
            let elements = window_backdrop_effect_elements(
                renderer,
                &mut state,
                Rectangle::from_size((48, 48).into()),
                Scale::from(1.0),
                LogicalRect::new(8, 8, 32, 32),
                slot,
                Default::default(),
                1.0,
            )
            .unwrap();
            elements[0].current_commit()
        };
        (commit(), commit())
    }

    /// `invalidate: always` re-runs the pipeline every frame; the default only
    /// when something under the window changes.
    #[test]
    fn an_always_invalidated_behind_backdrop_commits_every_frame() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("no render node; skipping");
            return;
        };
        let shader_path = std::path::Path::new("unused.frag");
        let (first, second) = commits_over_two_frames(
            &mut renderer,
            &pass_through_slot(shader_path, EffectInvalidationPolicy::Always),
        );
        assert_ne!(first, second);
        let (first, second) = commits_over_two_frames(
            &mut renderer,
            &pass_through_slot(
                shader_path,
                EffectInvalidationPolicy::OnSourceDamageBox { damage_padding: 0 },
            ),
        );
        assert_eq!(first, second);
    }

    /// A window at half opacity over white, with a pass-through
    /// `backdropSource()` effect behind it, blends with the white once: the
    /// effect shows what is under the window, not the window again.
    #[test]
    fn a_behind_backdrop_shows_what_is_under_a_translucent_window() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("no render node; skipping");
            return;
        };
        let shader_path = std::env::temp_dir().join(format!(
            "shojiwm-window-backdrop-test-{}.frag",
            std::process::id()
        ));
        std::fs::write(
            &shader_path,
            "vec4 shader_main(EffectContext effect) {\n\
             \x20   return texture2D(tex, effect.texture_uv);\n\
             }\n",
        )
        .unwrap();
        let slot = pass_through_slot(&shader_path, EffectInvalidationPolicy::Always);
        let size = Size::<i32, Physical>::from((48, 48));
        let opacity = 0.5;
        let mut state = Default::default();
        let behind = window_backdrop_effect_elements(
            &mut renderer,
            &mut state,
            Rectangle::from_size((48, 48).into()),
            Scale::from(1.0),
            LogicalRect::new(8, 8, 32, 32),
            &slot,
            Default::default(),
            opacity,
        )
        .unwrap();
        assert_eq!(behind.len(), 1);

        // Front to back: the window (41 73 105, premultiplied at its opacity),
        // the effect, the white below.
        let [r, g, b] = [41.0f32, 73.0, 105.0].map(|channel| channel / 255.0 * opacity);
        let mut elements = vec![solid(
            Rectangle::new((8, 8).into(), (32, 32).into()),
            Color32F::new(r, g, b, opacity),
        )];
        elements.extend(behind);
        elements.push(solid(
            Rectangle::from_size(size),
            Color32F::new(1.0, 1.0, 1.0, 1.0),
        ));
        let mut target: GlesTexture = Offscreen::<GlesTexture>::create_buffer(
            &mut renderer,
            Fourcc::Abgr8888,
            (size.w, size.h).into(),
        )
        .unwrap();
        {
            let mut fb = renderer.bind(&mut target).unwrap();
            let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
            tracker
                .render_output(&mut renderer, &mut fb, 0, &elements, [0.0, 0.0, 0.0, 0.0])
                .unwrap();
        }
        let _ = std::fs::remove_file(&shader_path);
        let pixels = {
            let fb = renderer.bind(&mut target).unwrap();
            let mapping = renderer
                .copy_framebuffer(&fb, Rectangle::from_size((48, 48).into()), Fourcc::Abgr8888)
                .unwrap();
            drop(fb);
            renderer.map_texture(&mapping).unwrap().to_vec()
        };
        let pixel = |x: usize, y: usize| {
            let offset = (y * 48 + x) * 4;
            [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
        };
        let near = |actual: [u8; 3], expected: [u8; 3]| {
            actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
        };
        // Half of 41 73 105 over white. Drawing the window into the backdrop
        // too gave 95 119 143.
        let inside = pixel(24, 24);
        assert!(
            near(inside, [148, 164, 180]),
            "inside the window: {inside:?}"
        );
        assert_eq!(pixel(2, 2), [255, 255, 255], "outside the window");
    }
}

#[cfg(test)]
mod capture_mirror_tests {
    use super::{CAPTURE_MIRROR_LINGER, capture_mirror_wanted};
    use std::time::{Duration, Instant};

    #[test]
    fn the_mirror_bridges_the_frames_between_two_captures() {
        let last = Instant::now();
        // Nobody captures.
        assert!(!capture_mirror_wanted(false, None, last));
        assert!(capture_mirror_wanted(true, None, last));
        // 60 fps of 120 Hz, then 10 fps: the next capture is still expected.
        for gap in [8, 100] {
            let now = last + Duration::from_millis(gap);
            assert!(capture_mirror_wanted(false, Some(last), now));
        }
        // The capture has ended.
        assert!(!capture_mirror_wanted(
            false,
            Some(last),
            last + CAPTURE_MIRROR_LINGER
        ));
    }
}

#[cfg(test)]
mod direct_scanout_setting_tests {
    use super::{TTY_FRAME_FLAGS, with_direct_scanout_setting};
    use crate::config::RuntimeOutputConfig;
    use smithay::backend::drm::compositor::FrameFlags;

    fn config(direct_scanout: Option<bool>) -> RuntimeOutputConfig {
        serde_json::from_value(serde_json::json!({ "directScanout": direct_scanout })).unwrap()
    }

    #[test]
    fn only_an_explicit_false_turns_plane_scanout_off() {
        assert_eq!(
            with_direct_scanout_setting(TTY_FRAME_FLAGS, None),
            TTY_FRAME_FLAGS
        );
        for unset_or_on in [None, Some(true)] {
            assert_eq!(
                with_direct_scanout_setting(TTY_FRAME_FLAGS, Some(&config(unset_or_on))),
                TTY_FRAME_FLAGS
            );
        }
        assert_eq!(
            with_direct_scanout_setting(TTY_FRAME_FLAGS, Some(&config(Some(false)))),
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT,
            "the cursor plane stays"
        );
    }
}

#[cfg(test)]
mod implicit_sync_tests {
    use super::drivers_take_part_in_implicit_sync as trusted;

    fn gpus(drivers: &[Option<&str>]) -> Vec<Option<String>> {
        drivers
            .iter()
            .map(|driver| driver.map(str::to_owned))
            .collect()
    }

    #[test]
    fn only_all_mesa_systems_trust_implicit_sync() {
        assert!(trusted(&gpus(&[Some("amdgpu")])));
        assert!(trusted(&gpus(&[Some("i915"), Some("amdgpu")])));
        // Mesa iGPU + NVIDIA dGPU: a client may render on the dGPU even if it drives nothing.
        assert!(!trusted(&gpus(&[Some("amdgpu"), Some("nvidia")])));
        assert!(!trusted(&gpus(&[Some("nvidia")])));
        assert!(!trusted(&gpus(&[Some("amdgpu"), None])));
        assert!(!trusted(&gpus(&[Some("simpledrm")])));
        assert!(!trusted(&[]));
    }
}

/// Every client buffer that the next render of `output` can sample and that needs a hold: the
/// windows drawn on it (`windows`, with their popups and subsurfaces), its layer
/// surfaces, its session-lock surface and a surface cursor while the pointer is on it. See
/// `SurfaceData::held_client_buffers` for why they are held past the render.
///
/// Only what this output draws is held. Holding every window in the space kept windows on a
/// fast panel waiting for the slowest output's flip (a 30 Hz TV). Toplevel image-copy captures,
/// which can sample windows on other outputs, need no hold: they read back into shm, which waits
/// for the GPU before the capture completes.
///
/// Surfaces that use `linux-drm-syncobj-v1` are always held: their release point is signalled
/// from the CPU when the buffer drops, and nothing orders it after our GPU read. Other buffers
/// are held unless `ShojiWM::implicit_sync_trusted`: when every GPU runs Mesa, an implicit-sync
/// dma-buf carries our read as a fence the client waits on before rendering into it again. The
/// NVIDIA proprietary driver takes no part in implicit sync, neither as the GPU we render with
/// nor as the one a client renders with (PRIME offload), so with one present every dma-buf is
/// held. An shm buffer is never held: it is copied during the render, so holding it would only
/// delay its release.
fn collect_client_buffers_for_hold(
    state: &ShojiWM,
    output: &Output,
    windows: &[smithay::desktop::Window],
) -> Vec<smithay::backend::renderer::utils::Buffer> {
    let hold_implicit_sync = !state.implicit_sync_trusted;
    use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
    use smithay::reexports::wayland_protocols::wp::linux_drm_syncobj::v1::server::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1;
    use smithay::wayland::compositor::{SurfaceData, TraversalAction, with_surface_tree_downward};
    use std::cell::RefCell;

    let mut held = Vec::new();
    // Read through the `SurfaceData` the traversal already holds. Going back in through
    // `with_states` / `with_renderer_surface_state` for the same surface re-locks its mutex
    // from inside the traversal and deadlocks the compositor on its first frame.
    let mut hold = |states: &SurfaceData| {
        // smithay inserts this once the client creates a syncobj surface, and leaves it (as
        // `None`) if that object is destroyed later: a buffer committed before then still
        // carries its release point, so a surface that ever had one is still held (along with
        // any later implicit or shm buffers it attaches, which is harmless).
        if !hold_implicit_sync
            && states
                .data_map
                .get::<RefCell<Option<WpLinuxDrmSyncobjSurfaceV1>>>()
                .is_none()
        {
            return;
        }
        if let Some(buffer) = states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|renderer_state| renderer_state.lock().ok()?.buffer().cloned())
        {
            // An shm buffer is copied into a texture during the render, so the GPU never
            // reads it: holding it only delays its release past the frame callback. A client
            // that renders on the callback into whichever buffer is free (hyprpicker,
            // double-buffered) then finds both busy, skips the frame and never draws again.
            if matches!(
                smithay::backend::renderer::buffer_type(&buffer),
                Some(smithay::backend::renderer::BufferType::Shm)
            ) {
                return;
            }
            held.push(buffer);
        }
    };
    for window in windows {
        window.with_surfaces(|_, states| hold(states));
    }
    if state.session_lock_active
        && state
            .session_lock_surface_for_output(output)
            .as_ref()
            .is_some_and(crate::backend::lock_scene::locker_ready)
    {
        for window in state.space.elements().filter(|window| {
            !windows.contains(window)
                && state.space.outputs_for_element(window).contains(output)
                && crate::backend::lock_scene::window_selected(window)
        }) {
            window.with_surfaces(|_, states| hold(states));
        }
    }
    // A mirror shows the layers of its source.
    let layer_output = crate::output_mirror::content_output(output);
    for layer in layer_map_for_output(&layer_output).layers() {
        layer.with_surfaces(|_, states| hold(states));
    }
    // The same test `render_surface` uses before drawing a client cursor; nothing is dispatched
    // between this and the render, so the pointer cannot move in between.
    let cursor_drawn_here = state.cursor_override.is_none()
        && state.config_cursor_override.is_none()
        && state
            .space
            .output_geometry(output)
            .is_some_and(|output_geo| {
                state
                    .seat
                    .get_pointer()
                    .is_some_and(|pointer| output_geo.to_f64().contains(pointer.current_location()))
            });
    let roots = state
        .session_lock_surface_for_output(output)
        .map(|lock_surface| lock_surface.wl_surface().clone())
        .into_iter()
        .chain(match &state.cursor_status {
            CursorImageStatus::Surface(surface) if cursor_drawn_here => Some(surface.clone()),
            _ => None,
        })
        .chain(state.dnd.active_icon_surface().cloned());
    for root in roots {
        with_surface_tree_downward(
            &root,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |_, states, _| hold(states),
            |_, _, _| true,
        );
    }
    held
}

fn frame_finish(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    metadata: &mut Option<DrmEventMetadata>,
) {
    let Some(backend) = state.tty_backends.get_mut(&node) else {
        warn!(?node, ?crtc, "frame_finish without backend");
        return;
    };
    let Some(surface) = backend.surfaces.get_mut(&crtc) else {
        warn!(?node, ?crtc, "frame_finish without surface");
        return;
    };
    let output_name = surface.output.name();
    // Present-rate diagnostic (SHOJI_PRESENT_RATE_DEBUG): frame_finish runs once
    // per completed flip = once per present, so counting it gives the real
    // present rate per output — the ground truth for "is the compositor showing
    // 120 Hz or 60 Hz".
    note_present_rate(output_name.as_str());
    let gap_threshold_ms = animation_gap_threshold_ms();
    if animation_gap_debug_enabled()
        && let Some(gap_ms) =
            record_animation_gap("tty-frame-finish", output_name.as_str(), Instant::now())
        && gap_ms >= gap_threshold_ms
    {
        let queued_wait_ms = surface
            .queued_at
            .map(|queued_at| queued_at.elapsed().as_secs_f64() * 1000.0);
        warn!(
            output = %output_name,
            gap_ms,
            redraw_state = ?surface.redraw_state,
            frame_pending = surface.frame_pending,
            queued_wait_ms,
            queued_cpu_duration_ms = surface.queued_cpu_duration.as_secs_f64() * 1000.0,
            skipped_while_pending_count = surface.skipped_while_pending_count,
            last_presented_at = ?surface.last_presented_at,
            next_frame_target = ?surface.next_frame_target,
            frame_duration_ms = surface.frame_duration.as_secs_f64() * 1000.0,
            closing_snapshot_count = state.closing_window_snapshots.len(),
            gap_threshold_ms,
            "animation gap: tty frame_finish cadence gap"
        );
    }

    trace!(?node, ?crtc, "marking frame submitted");
    let submitted_feedback = surface.target.frame_submitted();
    let present_sequence = metadata
        .as_ref()
        .map(|metadata| metadata.sequence)
        .unwrap_or(0);
    // A zero timestamp is no timestamp: amdgpu reports one for the flip that follows a
    // modeset (after another output was unplugged, say). Taken at face value it is a vblank
    // at boot time, and the grid below underflowed on it.
    let presentation_clock = metadata
        .as_ref()
        .and_then(|metadata| match metadata.time {
            DrmEventTime::Monotonic(tp) if !tp.is_zero() => Some(tp),
            _ => None,
        })
        .unwrap_or_else(|| Duration::from(state.clock.now()));
    // The next frame's presentation time, on the output's vblank grid. It is what frame
    // callbacks report and what frame-driven runtime work (kinetic scrolling) is stamped
    // with, so it has to advance by whole refresh periods: `presentation_clock` itself is
    // only as good as the driver's timestamp, and NVIDIA's flip events carry none, which
    // leaves the time this event was dispatched — late by however long the main thread
    // was busy. Stepping a glide by those gaps (8, 12, 10.7, 10 ms while the display
    // flipped every 8.33) was the judder in kinetic scrolling.
    if surface.vblank_observations.len() == VBLANK_GRID_HISTORY {
        surface.vblank_observations.pop_front();
    }
    surface.vblank_observations.push_back(presentation_clock);
    let (grid_vblank, mut next_frame_target) = vblank_grid(
        &surface.vblank_observations,
        presentation_clock,
        surface.frame_duration,
    );
    next_frame_target = ratchet_frame_target(
        surface.last_grid_frame_target,
        next_frame_target,
        surface.frame_duration,
    );
    surface.last_grid_frame_target = Some(next_frame_target);
    surface.next_frame_target = Some(next_frame_target);
    if ShojiWM::motion_trace_enabled() {
        info!(
            output = %surface.output.name(),
            presented_ms = presentation_clock.as_secs_f64() * 1000.0,
            grid_ms = grid_vblank.as_secs_f64() * 1000.0,
            next_frame_target_ms = next_frame_target.as_secs_f64() * 1000.0,
            timestamped = metadata
                .as_ref()
                .is_some_and(|metadata| matches!(metadata.time, DrmEventTime::Monotonic(_))),
            sequence = present_sequence,
            "motion trace: vblank"
        );
    }
    // Track how far the kernel timestamp runs ahead of the event delivery
    // (zero on drivers whose events arrive after their timestamp); the cursor
    // commit deadline subtracts this so its lead time is real, not
    // timestamp-space. Event delivery jitters with dispatch load, so smooth
    // with an EMA rather than trusting single samples.
    let lead_sample = presentation_clock.saturating_sub(Duration::from(state.clock.now()));
    surface.vblank_timestamp_lead = (surface.vblank_timestamp_lead * 7 + lead_sample) / 8;
    // Adapt the cursor commit margin from where fast-path commits actually
    // land. Ratchet only: a miss (landed at least half a period past its
    // predicted vblank) bumps the margin immediately; hits never shrink it,
    // so the steady state does not probe the miss boundary and stutter
    // periodically. A refresh-rate change resets the learned value.
    if surface.cursor_margin_period_basis != surface.frame_duration {
        surface.cursor_margin_period_basis = surface.frame_duration;
        surface.cursor_commit_margin = CURSOR_MARGIN_INITIAL;
        surface.cursor_margin_window_commits = 0;
        surface.cursor_margin_window_misses = 0;
    }
    if let Some(predicted) = surface.cursor_commit_predicted_vblank.take()
        && cursor_commit_margin_override().is_none()
        && !surface.frame_duration.is_zero()
    {
        surface.cursor_margin_window_commits += 1;
        if presentation_clock > predicted + surface.frame_duration / 2 {
            surface.cursor_margin_window_misses += 1;
        }
        if surface.cursor_margin_window_misses >= CURSOR_MARGIN_WINDOW_MISSES {
            surface.cursor_margin_window_commits = 0;
            surface.cursor_margin_window_misses = 0;
            let ceil = CURSOR_MARGIN_CEIL.min(surface.frame_duration.mul_f64(0.8));
            let bumped = (surface.cursor_commit_margin + CURSOR_MARGIN_MISS_BUMP).min(ceil);
            if bumped != surface.cursor_commit_margin {
                // Deliberately an unconditional info log (not gated behind
                // SHOJI_LATENCY_TRACE): a bump is a rare, meaningful
                // operational event — the driver/panel commit cutoff turned
                // out wider than the current margin (rate change, PSR state,
                // sustained load) — and its trail in a normal session log is
                // exactly what explains "the cursor felt different today".
                info!(
                    output = %output_name,
                    margin_before_ms = surface.cursor_commit_margin.as_secs_f64() * 1000.0,
                    margin_after_ms = bumped.as_secs_f64() * 1000.0,
                    refresh_ms = surface.frame_duration.as_secs_f64() * 1000.0,
                    "cursor commits are systematically missing their vblank; widening deadline margin"
                );
                surface.cursor_commit_margin = bumped;
            }
        } else if surface.cursor_margin_window_commits >= CURSOR_MARGIN_WINDOW_COMMITS {
            surface.cursor_margin_window_commits = 0;
            surface.cursor_margin_window_misses = 0;
        }
    }
    // Latency diagnostic (`SHOJI_LATENCY_TRACE`): `presentation_clock` is the kernel's
    // own scanout timestamp for this flip, so this is real input-to-photon
    // (everything but the panel's internal delay). The breakdown separates the
    // three waits: reaching the compositor, sitting until a render starts, and
    // sitting rendered until the next vblank.
    if let Some(in_flight) = surface.latency_in_flight.take() {
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let sub = |later: Duration, earlier: Duration| ms(later.saturating_sub(earlier));
        // How far the vblank event's delivery sits from the kernel's own
        // scanout timestamp. Negative would mean the event (and this handler)
        // ran before the moment the timestamp refers to — a driver that
        // timestamps the upcoming scanout rather than the completed one.
        let event_delay_ms = ms(Duration::from(state.clock.now())) - ms(presentation_clock);
        info!(
            output = %output_name,
            input_to_photon_ms = sub(presentation_clock, in_flight.input.event_time),
            kernel_to_compositor_ms = sub(in_flight.input.handled_at, in_flight.input.event_time),
            wait_for_render_ms = sub(in_flight.render_started_at, in_flight.input.handled_at),
            render_to_commit_ms = sub(in_flight.committed_at, in_flight.render_started_at),
            commit_to_photon_ms = sub(presentation_clock, in_flight.committed_at),
            vblank_event_delay_ms = event_delay_ms,
            cursor_margin_ms = ms(
                cursor_commit_margin_override().unwrap_or(surface.cursor_commit_margin)
            ),
            refresh_ms = ms(surface.frame_duration),
            "latency trace: pointer input to photon"
        );
    }
    let async_flip = std::mem::take(&mut surface.async_flip_in_flight);
    if let Some(mut feedback) = submitted_feedback {
        let sequence = present_sequence;
        // amdgpu stamps an async flip with the vblank before it, so a game tearing
        // at 180 fps on 120 Hz was told its frames came in pairs, 0 and 8.33 ms
        // apart, while each reached the screen ~0.1 ms after its commit. The
        // flip took effect when its completion event arrived; report that,
        // as not vsynced. `presentation_clock` stays on the vblank grid for
        // our own frame timing.
        let (clock, flags) = if async_flip {
            (
                Duration::from(state.clock.now()),
                wp_presentation_feedback::Kind::HwCompletion,
            )
        } else if metadata
            .as_ref()
            .is_some_and(|metadata| matches!(metadata.time, DrmEventTime::Monotonic(_)))
        {
            (
                presentation_clock,
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            )
        } else {
            (presentation_clock, wp_presentation_feedback::Kind::Vsync)
        };

        let refresh = if surface.vrr {
            Refresh::variable(surface.frame_duration)
        } else {
            Refresh::fixed(surface.frame_duration)
        };
        feedback.presented::<Duration, Monotonic>(clock, refresh, sequence as u64, flags);
    }

    surface.last_presented_at = Some(presentation_clock);
    let queued_wait_ms = surface
        .queued_at
        .map(|queued_at| queued_at.elapsed().as_secs_f64() * 1000.0);
    if animation_gap_debug_enabled()
        && queued_wait_ms.is_some_and(|queued_wait_ms| queued_wait_ms >= gap_threshold_ms)
    {
        info!(
            output = %surface.output.name(),
            queued_wait_ms,
            queued_cpu_duration_ms = surface.queued_cpu_duration.as_secs_f64() * 1000.0,
            redraw_state = ?surface.redraw_state,
            skipped_while_pending_count = surface.skipped_while_pending_count,
            sequence = present_sequence,
            "animation gap: tty frame_finish queue wait"
        );
    }
    if crate::env_flag!("SHOJI_XDG_POPUP_LATENCY_DEBUG")
        && let Some(popup_debug) = state.popup_latency_debug.take()
    {
        tracing::info!(
            surface_id = popup_debug.surface_id,
            created_to_frame_finish_ms = presentation_clock
                .checked_sub(popup_debug.created_at)
                .map(|delta| delta.as_secs_f64() * 1000.0),
            commit_to_frame_finish_ms = popup_debug
                .committed_at
                .and_then(|commit| presentation_clock.checked_sub(commit))
                .map(|delta| delta.as_secs_f64() * 1000.0),
            output = %surface.output.name(),
            "xdg popup latency: frame finish"
        );
    }

    surface.frame_pending = false;
    // The flip is done, so the GPU finished reading these: release them to their clients now.
    surface.held_client_buffers.clear();
    surface.queued_at = None;
    surface.queued_cpu_duration = Duration::ZERO;
    surface.skipped_while_pending_count = 0;
    if surface.powered_off {
        // The flip that was in flight at power-off is done; the CRTC can go dark now. No
        // follow-up render: the powered-off frame callback timer keeps clients going.
        surface.redraw_state = TtyRedrawState::Idle;
        surface.next_frame_target = None;
        surface.cursor_move_pending = false;
        if !surface.power_cleared {
            clear_powered_off_surface(surface);
        }
        return;
    }
    let redraw_needed = match surface.redraw_state {
        TtyRedrawState::WaitingForVBlank { redraw_needed } => redraw_needed,
        _ => false,
    };
    // The flip is done, so the next one may get a frame rendered ahead of it.
    surface.ahead_attempted = false;
    if surface.ahead_submit.is_some()
        && let Some(staging) = surface
            .cross_gpu_staging
            .as_mut()
            .filter(|staging| staging.ahead)
    {
        // The frame rendered ahead is still on the render GPU; `finish_cross_gpu_frame`
        // submits it once it is staged. Until then it is the frame in flight.
        staging.flip_done = Some(redraw_needed);
        surface.frame_pending = true;
        surface.redraw_state = TtyRedrawState::WaitingForVBlank { redraw_needed };
        return;
    }
    if let Some(ahead) = surface.ahead_submit.take() {
        // A frame was rendered ahead while this flip was in flight; it goes next. It
        // carries the cursor, so a pending fast-path move is superseded.
        surface.held_client_buffers = std::mem::take(&mut surface.ahead_held_client_buffers);
        surface.cursor_move_pending = false;
        submit_ahead_frame(state, loop_handle, node, crtc, ahead, redraw_needed);
        return;
    }
    surface.in_flight_frame_target = None;
    // A cursor fast-path move that hit `CursorMoveOutcome::Busy` waited for
    // this vblank; retry it below once the surface borrow ends. A full redraw
    // supersedes it — the render carries the cursor position anyway.
    let cursor_retry = !redraw_needed && surface.cursor_move_pending;
    surface.cursor_move_pending = false;
    surface.redraw_state = if redraw_needed {
        TtyRedrawState::Queued
    } else {
        TtyRedrawState::Idle
    };
    if !redraw_needed {
        // `next_frame_target` predicts the next vblank for already-queued follow-up work.
        // Once the output goes idle, keeping it would make the next unrelated commit reuse
        // a stale presentation target, sometimes more than a second in the past.
        surface.next_frame_target = None;
    }
    if mpv_frame_debug_enabled() {
        info!(
            output = %surface.output.name(),
            presentation_clock_ms = presentation_clock.as_secs_f64() * 1000.0,
            frame_duration_ms = surface.frame_duration.as_secs_f64() * 1000.0,
            redraw_needed,
            idle_callback_sent = false,
            next_redraw_state = ?surface.redraw_state,
            frame_callback_sequence = surface.frame_callback_sequence,
            queued_wait_ms,
            pending_window_damage = state.window_source_damage.len(),
            pending_lower_layer_damage = state.lower_layer_source_damage.len(),
            pending_upper_layer_damage = state.upper_layer_source_damage.len(),
            pending_decoration_damage = state.pending_decoration_damage.len(),
            "mpv frame debug: frame_finish"
        );
    }
    if redraw_needed {
        // Once a flip completes, any redraw requested while that output was pending is local to
        // this output. Calling the global `schedule_redraw()` here re-queues every output; with
        // multiple monitors that makes outputs continually mark each other as `redraw_needed`
        // while they wait for vblank, creating a 120Hz-per-output idle render loop.
        //
        // Render this CRTC directly instead. This preserves the low-latency tearing path and also
        // handles normal vblank-synced follow-up frames without waking unrelated outputs.
        render_queued_surface_after_frame_finish(state, loop_handle, node, crtc);
    } else {
        schedule_commit_timing_timer(loop_handle, state, node, crtc);
        if cursor_retry && !try_fast_cursor_move(state, loop_handle) {
            // The plane layout changed while we waited; let a normal render
            // reposition the cursor instead.
            state.schedule_redraw();
        }
    }
}

fn render_queued_surface_after_frame_finish(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
) {
    let outcome = render_surface(state, loop_handle, node, crtc);
    // The frame updated which output each surface is primarily shown on.
    crate::protocols::color_management::refresh_preferred_descriptions(state);
    match outcome {
        Ok(RenderSurfaceOutcome::Processed) => {
            let output_name = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .map(|surface| surface.output.name());
            if let Some(output_name) = output_name {
                finish_processed_outputs(state, &[output_name]);
            }
        }
        Ok(RenderSurfaceOutcome::Skipped) => {
            trace!(
                ?node,
                ?crtc,
                "queued tty follow-up redraw was skipped after frame_finish"
            );
        }
        Ok(RenderSurfaceOutcome::CommitFailed) => {
            if let Err(err) = reset_surface_after_commit_failure(state, node, crtc) {
                // This path was never fatal; stay consistent and let the
                // main render loop decide when a reset storm ends the session.
                warn!(
                    ?node,
                    ?crtc,
                    error = ?err,
                    "surface reset after follow-up commit failure did not recover",
                );
            }
        }
        Err(err) => {
            warn!(
                ?node,
                ?crtc,
                error = ?err,
                "queued tty follow-up redraw failed; falling back to scheduled redraw"
            );
            state.schedule_redraw();
        }
    }
}

/// Kill switch for the cursor-plane fast path: `SHOJI_CURSOR_FAST_PATH=0`
/// falls back to full renders for every pointer motion.
/// Hardware cursor on HDR10 outputs (`hdr_cursor`); `SHOJI_HDR_SOFTWARE_CURSOR=1`
/// composites the cursor into the encode pass instead.
fn hdr_hardware_cursor_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| !std::env::var("SHOJI_HDR_SOFTWARE_CURSOR").is_ok_and(|value| value == "1"))
}

pub fn cursor_fast_path_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("SHOJI_CURSOR_FAST_PATH").is_none_or(|value| value != "0"))
}

/// Fixed override for the cursor commit margin (`SHOJI_CURSOR_COMMIT_MARGIN_MS`).
/// When set, the adaptive margin is bypassed entirely — useful for measuring
/// how much lead time a driver/panel actually needs.
fn cursor_commit_margin_override() -> Option<Duration> {
    static MARGIN: OnceLock<Option<Duration>> = OnceLock::new();
    *MARGIN.get_or_init(|| {
        std::env::var("SHOJI_CURSOR_COMMIT_MARGIN_MS")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .map(|ms| Duration::from_secs_f64(ms.clamp(0.5, 15.0) / 1000.0))
    })
}

/// Starting cursor commit margin. The margin adapts upward from here when
/// misses are *systematic* (see [`CURSOR_MARGIN_MISS_SCORE_BUMP`]); it never
/// decays, so the steady state does not probe the miss boundary and stutter
/// periodically. A refresh-rate change resets it, since the driver's commit
/// cutoff is rate/panel-state dependent (measured: ~5ms needed at 60Hz with
/// PSR-style timestamp skew, ~3ms at 120Hz without).
///
/// Isolated misses are deliberately tolerated: measured at 120Hz, a 3ms
/// margin has a ~0.3% miss rate, and the user judged that occasional
/// one-frame hiccup clearly preferable to a permanently 1ms staler cursor.
const CURSOR_MARGIN_INITIAL: Duration = Duration::from_millis(3);
const CURSOR_MARGIN_MISS_BUMP: Duration = Duration::from_millis(1);
const CURSOR_MARGIN_CEIL: Duration = Duration::from_millis(8);
/// Windowed miss counting for the ratchet: the margin widens as soon as
/// [`CURSOR_MARGIN_WINDOW_MISSES`] cursor commits miss their vblank within a
/// window of [`CURSOR_MARGIN_WINDOW_COMMITS`] commits (≈1.6% sustained). The
/// two regimes this must separate are far apart — ~0.1% isolated misses at a
/// healthy margin (measured at 120Hz/3ms, must never bump) versus 2–3% at a
/// marginal one (measured at 60Hz/5ms, perceived as visible frame drops, must
/// bump) — and Poisson statistics make the window a near-perfect classifier:
/// four misses land in one window virtually never at 0.1%, within a few
/// seconds at 2%, and within 4 commits right after a rate change. An earlier
/// score-drift scheme put its critical rate at 2.4%, straddling the marginal
/// regime's own 2–3% variance, and stalled one bump short.
const CURSOR_MARGIN_WINDOW_COMMITS: u16 = 256;
const CURSOR_MARGIN_WINDOW_MISSES: u8 = 4;

/// Cursor-only fast path: commit a new hardware-cursor-plane position without
/// re-rendering.
///
/// A full render/queue cycle gives pointer motion two waits: the input sits
/// until a render slot opens (the previous flip is still in flight) and the
/// finished frame then waits up to a whole refresh for its vblank. When
/// nothing but the cursor moved we can skip both — the cursor plane keeps its
/// buffer and only its CRTC position changes, which
/// `DrmCompositor::update_cursor_position` either commits immediately, merges
/// into an already queued frame, or asks us to retry after the in-flight flip
/// (latched via `cursor_move_pending`, resolved in `frame_finish`).
///
/// Returns `false` when the fast path cannot run; the caller falls back to
/// `schedule_redraw()` and the normal render carries the cursor instead.
pub fn try_fast_cursor_move(state: &mut ShojiWM, loop_handle: &LoopHandle<'_, ShojiWM>) -> bool {
    fast_cursor_move_inner(state, loop_handle, true)
}

/// Deadline submission: the commit half of a render whose `queue_frame` was
/// held back until just before the next vblank (see `DeferredSubmit`). Runs
/// from the one-shot timer armed in `render_surface`; patches the staged
/// frame with the freshest pointer position and then submits it.
fn submit_deferred_frame(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    generation: u64,
    deadline_scheduled: bool,
) {
    {
        let Some(surface) = state
            .tty_backends
            .get_mut(&node)
            .and_then(|backend| backend.surfaces.get_mut(&crtc))
        else {
            return;
        };
        if surface.deferred_submit.is_none() || surface.deferred_submit_generation != generation {
            return;
        }
    }
    // Carry the freshest pointer position: the frame is still staged inside
    // the DrmCompositor, so this patches its cursor plane in place
    // (`MergedIntoQueued`) rather than committing anything by itself.
    let _ = fast_cursor_move_inner(state, loop_handle, false);
    let Some(surface) = state
        .tty_backends
        .get_mut(&node)
        .and_then(|backend| backend.surfaces.get_mut(&crtc))
    else {
        return;
    };
    let Some(deferred) = surface.deferred_submit.take() else {
        return;
    };
    let queue_started_at = Instant::now();
    let submit_error = {
        timescope::scope!("tty deferred queue_frame");
        match &mut surface.target {
            SurfaceTarget::Drm(drm_output) => drm_output
                .queue_frame_tearing(Some(deferred.feedback), false)
                .err(),
            SurfaceTarget::Headless(headless) => {
                headless.queue_frame(deferred.feedback);
                None
            }
        }
    };
    match submit_error {
        None => {
            let now = Duration::from(state.clock.now());
            // A deadline-scheduled commit participates in the margin adaptation
            // (immediately-submitted frames do not — a late render, not the
            // margin, decides those).
            if deadline_scheduled {
                record_margin_learning_sample(surface, now);
            }
            surface.queued_at = Some(queue_started_at);
            surface.queued_cpu_duration = deferred.total_cpu_elapsed;
            surface.skipped_while_pending_count = 0;
            // `frame_pending` and `WaitingForVBlank` were already set when
            // the frame was staged.
            // Latency diagnostic (`SHOJI_LATENCY_TRACE`)
            if crate::input::latency_trace_enabled()
                && surface.latency_in_flight.is_none()
                && let Some(input) = state.pending_pointer_input.take()
            {
                surface.latency_in_flight = Some(LatencyInFlight {
                    input,
                    render_started_at: deferred.latency_render_started_at.unwrap_or(now),
                    committed_at: now,
                });
            }
            // A flip is in flight again: redraws that waited for it can render ahead.
            let redraw_waiting = surface.redraw_state
                == TtyRedrawState::WaitingForVBlank {
                    redraw_needed: true,
                };
            let policy_allows = state
                .frame_pacing
                .allows_render_ahead(&surface.output.name());
            if redraw_waiting && render_ahead_allowed(surface, policy_allows) {
                surface.redraw_state = TtyRedrawState::Queued;
                render_queued_surface_after_frame_finish(state, loop_handle, node, crtc);
            }
        }
        Some(err) => {
            // The held frame is gone either way; put the surface back into a
            // state where a fresh render can recover through the normal
            // (fully error-handled) path. `EmptyFrame` is expected and stays
            // quiet, but still redraws: besides a follow-up render emptying
            // the staged frame, smithay's modeset bandwidth fallback in
            // `use_mode` consumes the staged frame of every output and
            // commits a black one, which would otherwise stay on screen
            // until the next input or client commit. After a genuine
            // no-damage replacement the redraw is one empty render.
            surface.frame_pending = false;
            surface.redraw_state = TtyRedrawState::Idle;
            // The staged frame is dropped and will never flip, so no flip releases its hold,
            // and a later empty render does not replace it: an idle output would pin those
            // client buffers indefinitely. Nothing waits for the render here. It was submitted
            // before the deadline timer was armed, so it has usually finished, but a slow render
            // may still be reading a buffer released now.
            surface.held_client_buffers.clear();
            let output_name = surface.output.name();
            use smithay::backend::drm::compositor::FrameError;
            if !matches!(err, FrameError::EmptyFrame) {
                warn!(
                    output = %output_name,
                    ?err,
                    "deferred frame submission failed; falling back to a fresh render"
                );
            }
            state.schedule_redraw();
        }
    }
}

/// Submit a frame that was rendered ahead, now that the flip it waited for completed.
/// Like any frame rendered while the pointer moves, it is held until the commit deadline
/// so the cursor plane carries the freshest position (nothing renders ahead of a held
/// frame: the `DrmCompositor` stages one frame at a time); otherwise it is committed
/// right away, and a redraw that waited renders ahead of it at once.
fn submit_ahead_frame(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    ahead: DeferredSubmit,
    redraw_needed: bool,
) {
    let pointer_moving = state
        .last_pointer_motion_at
        .is_some_and(|at| at.elapsed() < Duration::from_secs(1));
    let now = Duration::from(state.clock.now());
    let Some(surface) = state
        .tty_backends
        .get_mut(&node)
        .and_then(|backend| backend.surfaces.get_mut(&crtc))
    else {
        return;
    };
    surface.frame_pending = true;
    surface.in_flight_frame_target = Some(ahead.frame_target);
    surface.redraw_state = TtyRedrawState::WaitingForVBlank { redraw_needed };
    surface.deferred_submit = Some(ahead);
    let generation = surface.deferred_submit_generation.wrapping_add(1);
    surface.deferred_submit_generation = generation;
    if cursor_fast_path_enabled()
        && surface.cursor_on_plane
        && pointer_moving
        && let Some(hold) = held_submit(surface.vrr, commit_deadline(surface, now), now)
        && arm_held_submit(loop_handle, node, crtc, generation, hold)
    {
        return;
    }
    submit_deferred_frame(state, loop_handle, node, crtc, generation, false);
}

/// Have `finish_cross_gpu_frame` take the cross-GPU frame of `generation` on once `sync`
/// is reached, without the CPU waiting for the render GPU in the meantime.
fn schedule_cross_gpu_staging(
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    generation: u64,
    sync: smithay::backend::renderer::sync::SyncPoint,
) {
    use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};
    if let Some(fence) = sync.export() {
        let callback_loop_handle = loop_handle.clone();
        let inserted = loop_handle.insert_source(
            Generic::new(fence, Interest::READ, Mode::OneShot),
            move |_, _, state| {
                finish_cross_gpu_frame(state, &callback_loop_handle, node, crtc, generation);
                Ok(PostAction::Remove)
            },
        );
        if inserted.is_ok() {
            return;
        }
    }
    // No fence to watch: wait for the frame here, and take it on once this render is over.
    let _ = sync.wait();
    let callback_loop_handle = loop_handle.clone();
    loop_handle.insert_idle(move |state| {
        finish_cross_gpu_frame(state, &callback_loop_handle, node, crtc, generation);
    });
}

/// The render GPU finished the cross-GPU frame of `generation`: stage it on the output's
/// GPU and submit it the way it was held (`deferred_submit`, or `ahead_submit` once its
/// flip is done).
fn finish_cross_gpu_frame(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    generation: u64,
) {
    let (staging, staged) = {
        let Some(BackendData {
            renderer, surfaces, ..
        }) = state.tty_backends.get_mut(&node)
        else {
            return;
        };
        let Some(surface) = surfaces.get_mut(&crtc) else {
            return;
        };
        // Gone when the frame was dropped (power-off, a mode change, a paused session).
        let Some(staging) = surface
            .cross_gpu_staging
            .take_if(|staging| staging.generation == generation)
        else {
            return;
        };
        let staged = match (surface.cross_gpu.as_mut(), &mut surface.target) {
            (Some(target), SurfaceTarget::Drm(drm_output)) => {
                timescope::scope!("tty stage cross-gpu frame");
                stage_cross_gpu_frame(
                    target,
                    renderer,
                    drm_output,
                    &surface.output,
                    staging.clear_color,
                    staging.frame_flags,
                )
                .map(|_| ())
            }
            _ => Err("the output has no cross-gpu target any more".into()),
        };
        if ShojiWM::motion_trace_enabled() {
            let frame_target = if staging.ahead {
                surface.ahead_submit.as_ref()
            } else {
                surface.deferred_submit.as_ref()
            }
            .map(|submit| submit.frame_target);
            let wall = Duration::from(state.clock.now());
            info!(
                output = %surface.output.name(),
                ahead = staging.ahead,
                flip_done = staging.flip_done.is_some(),
                wall_ms = wall.as_secs_f64() * 1000.0,
                frame_time_ms = frame_target.map(|target| target.as_secs_f64() * 1000.0),
                // Negative: the frame reached the output's GPU after the vblank it was for.
                slack_ms = frame_target
                    .map(|target| (target.as_secs_f64() - wall.as_secs_f64()) * 1000.0),
                "motion trace: cross-gpu staged"
            );
        }
        if let Err(error) = &staged {
            warn!(
                output = %surface.output.name(),
                ?error,
                "failed to stage the cross-gpu frame; rendering a new one"
            );
            if staging.ahead {
                surface.ahead_submit = None;
                surface.ahead_held_client_buffers.clear();
                if staging.flip_done.is_some() {
                    surface.frame_pending = false;
                    surface.in_flight_frame_target = None;
                    surface.redraw_state = TtyRedrawState::Idle;
                }
            } else {
                surface.deferred_submit = None;
                surface.deferred_submit_generation =
                    surface.deferred_submit_generation.wrapping_add(1);
                surface.frame_pending = false;
                surface.redraw_state = TtyRedrawState::Idle;
                surface.held_client_buffers.clear();
            }
        }
        (staging, staged)
    };
    if staged.is_err() {
        state.schedule_redraw();
        return;
    }
    if !staging.ahead {
        submit_deferred_frame(
            state,
            loop_handle,
            node,
            crtc,
            staging.deferred_generation,
            false,
        );
        return;
    }
    // An ahead frame goes once the flip before it is done; `frame_finish` did not submit it
    // if that flip completed first.
    let Some(flip_redraw_needed) = staging.flip_done else {
        return;
    };
    let ahead = {
        let Some(surface) = state
            .tty_backends
            .get_mut(&node)
            .and_then(|backend| backend.surfaces.get_mut(&crtc))
        else {
            return;
        };
        let Some(ahead) = surface.ahead_submit.take() else {
            return;
        };
        surface.held_client_buffers = std::mem::take(&mut surface.ahead_held_client_buffers);
        surface.cursor_move_pending = false;
        let redraw_needed = flip_redraw_needed
            || surface.redraw_state
                == TtyRedrawState::WaitingForVBlank {
                    redraw_needed: true,
                };
        (ahead, redraw_needed)
    };
    submit_ahead_frame(state, loop_handle, node, crtc, ahead.0, ahead.1);
}

/// Deadline for a commit that wants to land on the next vblank while carrying
/// the freshest possible cursor position: `predicted next vblank − (margin +
/// timestamp skew)`. `None` when there is no vblank basis to predict from.
///
/// Under VRR the next vblank is the earliest one, a period after the last flip: the panel
/// cannot go faster than its maximum rate, so while the pointer keeps moving it runs at
/// that rate and a frame committed right after a flip waits a whole period, just as at a
/// fixed rate (measured: commit to photon 8.1ms at 120Hz). Past that point the panel waits
/// for the next frame instead, so there is no later vblank to aim for and the deadline
/// stays in the past.
fn commit_deadline(surface: &SurfaceData, now: Duration) -> Option<Duration> {
    let last_presented_at = surface.last_presented_at?;
    let period = surface.frame_duration;
    if period.is_zero() {
        return None;
    }
    let elapsed_periods = if surface.vrr {
        0
    } else {
        (now.saturating_sub(last_presented_at).as_nanos() / period.as_nanos()) as u32
    };
    let next_vblank = last_presented_at + period * (elapsed_periods + 1);
    let margin = cursor_commit_margin_override().unwrap_or(surface.cursor_commit_margin);
    Some(next_vblank.saturating_sub(margin + surface.vblank_timestamp_lead))
}

/// When a frame rendered while the pointer moves is submitted, so that its cursor plane
/// carries the freshest pointer position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldSubmit {
    /// After this long: just before the next vblank (`commit_deadline`).
    Deadline(Duration),
    /// Under VRR, past the deadline: the panel is waiting for this frame and shows it as
    /// soon as it is committed, so it goes out as soon as the event loop has handled the
    /// input that arrived while it rendered.
    AfterPendingInput,
}

/// How to hold a frame rendered while the pointer moves; `None` submits it now (at a fixed
/// rate, its deadline already passed or there is no vblank to predict from).
fn held_submit(vrr: bool, deadline: Option<Duration>, now: Duration) -> Option<HeldSubmit> {
    match deadline {
        Some(deadline) if deadline > now => Some(HeldSubmit::Deadline(deadline - now)),
        _ if vrr => Some(HeldSubmit::AfterPendingInput),
        _ => None,
    }
}

/// Arm the submission of the frame held as the surface's `deferred_submit` (`generation`).
/// `false` when nothing could be armed; the caller submits the frame itself.
fn arm_held_submit(
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
    generation: u64,
    hold: HeldSubmit,
) -> bool {
    let callback_loop_handle = loop_handle.clone();
    match hold {
        HeldSubmit::Deadline(delay) => loop_handle
            .insert_source(Timer::from_duration(delay), move |_, _, state| {
                submit_deferred_frame(state, &callback_loop_handle, node, crtc, generation, true);
                TimeoutAction::Drop
            })
            .is_ok(),
        // The render ran on this thread, so input that arrived meanwhile is still unread.
        // An expired timer makes the next poll return at once with whatever is ready, and
        // an idle callback runs after every source that poll woke has been dispatched.
        HeldSubmit::AfterPendingInput => loop_handle
            .insert_source(Timer::immediate(), move |_, _, _| {
                let submit_loop_handle = callback_loop_handle.clone();
                callback_loop_handle.insert_idle(move |state| {
                    submit_deferred_frame(
                        state,
                        &submit_loop_handle,
                        node,
                        crtc,
                        generation,
                        false,
                    );
                });
                TimeoutAction::Drop
            })
            .is_ok(),
    }
}

/// Record which vblank a deadline-scheduled commit targets so `frame_finish`
/// can adapt the margin from where it actually lands. Only commits for which
/// the margin was the binding constraint may participate: callers must not
/// record immediately-submitted frames (a late render, not the margin, decides
/// those), and this skips non-steady cadence (the first flip after an idle
/// gap can be abnormally slow — PSR exit — and would inflate the margin).
fn record_margin_learning_sample(surface: &mut SurfaceData, now: Duration) {
    surface.cursor_commit_predicted_vblank = None;
    let Some(last_presented_at) = surface.last_presented_at else {
        return;
    };
    let period = surface.frame_duration;
    if period.is_zero() {
        return;
    }
    let elapsed = now.saturating_sub(last_presented_at);
    if elapsed < period * 2 {
        let k = (elapsed.as_nanos() / period.as_nanos()) as u32 + 1;
        surface.cursor_commit_predicted_vblank = Some(last_presented_at + period * k);
    }
}

fn fast_cursor_move_inner(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    allow_defer: bool,
) -> bool {
    if !cursor_fast_path_enabled() {
        return false;
    }
    let ShojiWM {
        space,
        seat,
        tty_backends,
        tty_session_active,
        pending_pointer_input,
        clock,
        ..
    } = state;
    if !*tty_session_active {
        return false;
    }
    let Some(pointer) = seat.get_pointer() else {
        return false;
    };
    let pointer_pos = pointer.current_location();
    let Some((output, output_geo)) = space.outputs().find_map(|output| {
        let geo = space.output_geometry(output)?;
        geo.to_f64()
            .contains(pointer_pos)
            .then(|| (output.clone(), geo))
    }) else {
        return false;
    };

    let Some((node, crtc, surface)) = tty_backends.iter_mut().find_map(|(node, backend)| {
        backend.surfaces.iter_mut().find_map(|(crtc, surface)| {
            if surface.output == output {
                Some((*node, *crtc, surface))
            } else {
                None
            }
        })
    }) else {
        return false;
    };

    // Only when the last real render actually put the cursor on the DRM
    // cursor plane, and never while the tearing path is active (async flips
    // reject commits that touch anything but the primary plane).
    if !surface.cursor_on_plane || surface.tearing_active || surface.powered_off {
        return false;
    }
    // While an estimated-vblank timer stands in for a real vblank a fast
    // commit would make a real vblank event race that timer; keep the slow
    // path for this state.
    if matches!(
        surface.redraw_state,
        TtyRedrawState::WaitingForEstimatedVBlank { .. }
    ) {
        return false;
    }

    // Deadline scheduling for the commit only: a commit made right after the
    // previous flip carries a position that is a whole frame old by the time
    // its vblank scans it out. Defer the commit to `next vblank - margin` and
    // read the pointer position at that moment instead. Rendering is never
    // deferred — a late timer only means the cursor shows one frame later,
    // exactly like today's behaviour.
    // While a rendered frame is being held for deferred submission there is
    // no point arming a cursor timer of our own: patching the staged frame
    // immediately (below) is free, and the hold timer re-patches with the
    // final position right before it submits.
    // Under VRR the deadline is a period after the last flip (`commit_deadline`); past it
    // the panel shows a commit at once, so the position goes out right away.
    if allow_defer && surface.deferred_submit.is_none() {
        let now = Duration::from(clock.now());
        if let Some(deadline) = commit_deadline(surface, now) {
            if now < deadline {
                if surface.cursor_commit_timer_armed {
                    // Already scheduled; the timer reads the freshest pointer
                    // position when it fires.
                    return true;
                }
                let generation = surface.cursor_commit_timer_generation.wrapping_add(1);
                surface.cursor_commit_timer_generation = generation;
                surface.cursor_commit_timer_armed = true;
                let callback_loop_handle = loop_handle.clone();
                let armed = loop_handle
                    .insert_source(Timer::from_duration(deadline - now), move |_, _, state| {
                        let timer_is_current = {
                            let Some(surface) = state
                                .tty_backends
                                .get_mut(&node)
                                .and_then(|backend| backend.surfaces.get_mut(&crtc))
                            else {
                                return TimeoutAction::Drop;
                            };
                            if !surface.cursor_commit_timer_armed
                                || surface.cursor_commit_timer_generation != generation
                            {
                                return TimeoutAction::Drop;
                            }
                            surface.cursor_commit_timer_armed = false;
                            true
                        };
                        // Motion the config has yet to see may well lead to a redraw (it does
                        // during a drag), which needs this flip more than the cursor does.
                        if timer_is_current {
                            state.flush_pointer_dispatch();
                        }
                        // A pending full redraw carries the cursor position by
                        // itself; committing here as well would only occupy
                        // the CRTC ahead of it.
                        if timer_is_current
                            && !state.needs_redraw
                            && !fast_cursor_move_inner(state, &callback_loop_handle, false)
                        {
                            state.schedule_redraw();
                        }
                        TimeoutAction::Drop
                    })
                    .is_ok();
                if !armed {
                    surface.cursor_commit_timer_armed = false;
                    return false;
                }
                return true;
            }
        }
    }

    let scale = Scale::from(output.current_scale().fractional_scale());
    // Same formula as the render path's cursor element location.
    let location = (pointer_pos - output_geo.loc.to_f64() - surface.last_cursor_hotspot.to_f64())
        .to_physical(scale)
        .to_i32_round();

    match surface.target.update_cursor_position(location) {
        Ok(CursorMoveOutcome::Committed) => {
            record_margin_learning_sample(surface, Duration::from(clock.now()));
            surface.cursor_move_pending = false;
            surface.frame_pending = true;
            // A cursor-only flip: no rendered frame to render ahead of.
            surface.in_flight_frame_target = None;
            surface.queued_at = Some(Instant::now());
            surface.queued_cpu_duration = Duration::ZERO;
            surface.skipped_while_pending_count = 0;
            surface.redraw_state = TtyRedrawState::WaitingForVBlank {
                redraw_needed: false,
            };
            // Latency diagnostic (`SHOJI_LATENCY_TRACE`): a fast-path commit goes
            // straight from input handling to the atomic commit, so render
            // start and commit time coincide.
            if crate::input::latency_trace_enabled()
                && surface.latency_in_flight.is_none()
                && let Some(input) = pending_pointer_input.take()
            {
                let now = Duration::from(clock.now());
                surface.latency_in_flight = Some(LatencyInFlight {
                    input,
                    render_started_at: now,
                    committed_at: now,
                });
            }
            true
        }
        Ok(CursorMoveOutcome::MergedIntoQueued) | Ok(CursorMoveOutcome::AlreadyUpToDate) => {
            surface.cursor_move_pending = false;
            true
        }
        Ok(CursorMoveOutcome::Busy) => {
            surface.cursor_move_pending = true;
            true
        }
        Ok(CursorMoveOutcome::NotApplicable) => false,
        Err(err) => {
            warn!(
                output = %output.name(),
                ?err,
                "cursor fast path commit failed; falling back to a full render"
            );
            false
        }
    }
}

pub fn render_if_needed(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !state.needs_redraw {
        return Ok(());
    }
    if !state.tty_session_active {
        trace!("skipping tty redraw while session is inactive");
        return Ok(());
    }

    let gap_threshold_ms = animation_gap_threshold_ms();
    if animation_gap_debug_enabled()
        && let Some(gap_ms) = record_animation_gap("tty-render-if-needed", "global", Instant::now())
        && gap_ms >= gap_threshold_ms
    {
        warn!(
            gap_ms,
            closing_snapshot_count = state.closing_window_snapshots.len(),
            window_count = state.space.elements().count(),
            needs_redraw = state.needs_redraw,
            gap_threshold_ms,
            "animation gap: render_if_needed cadence gap"
        );
    }

    if crate::env_flag!("SHOJI_XDG_POPUP_LATENCY_DEBUG")
        && let Some(popup_debug) = state.popup_latency_debug
    {
        let now = Duration::from(state.clock.now());
        tracing::info!(
            surface_id = popup_debug.surface_id,
            created_to_render_start_ms = now
                .checked_sub(popup_debug.created_at)
                .map(|delta| delta.as_secs_f64() * 1000.0),
            commit_to_render_start_ms = popup_debug
                .committed_at
                .and_then(|commit| now.checked_sub(commit))
                .map(|delta| delta.as_secs_f64() * 1000.0),
            "xdg popup latency: render_if_needed start"
        );
    }

    trace!(
        backend_count = state.tty_backends.len(),
        window_count = state.space.elements().count(),
        "rendering pending redraw"
    );
    state.needs_redraw = false;
    let mut processed_outputs: Vec<String> = Vec::new();

    queue_tty_redraws(state);

    let nodes: Vec<_> = state.tty_backends.keys().copied().collect();
    for node in nodes {
        let crtcs: Vec<_> = state
            .tty_backends
            .get(&node)
            .unwrap()
            .surfaces
            .keys()
            .copied()
            .collect();

        for crtc in crtcs {
            let outcome = render_surface(state, loop_handle, node, crtc)?;
            // The frame updated which output each surface is primarily shown on.
            crate::protocols::color_management::refresh_preferred_descriptions(state);
            // Latency diagnostic (`SHOJI_LATENCY_TRACE`): a commit took the pending
            // input onto the screen, so stop tracking it here — the next input
            // starts its own measurement. Matched by event time so a render
            // that skipped its commit leaves the input pending.
            if let Some(pending) = state.pending_pointer_input
                && state
                    .tty_backends
                    .get(&node)
                    .and_then(|backend| backend.surfaces.get(&crtc))
                    .and_then(|surface| surface.latency_in_flight)
                    .is_some_and(|in_flight| in_flight.input.event_time == pending.event_time)
            {
                state.pending_pointer_input = None;
            }
            match outcome {
                RenderSurfaceOutcome::Skipped => {}
                RenderSurfaceOutcome::CommitFailed => {
                    // An invalid screen configuration is expected right after
                    // resume when the connector topology changed during
                    // sleep. Rebuild the surface instead of exiting the
                    // session; only a repeated reset storm propagates as
                    // fatal.
                    reset_surface_after_commit_failure(state, node, crtc)?;
                }
                RenderSurfaceOutcome::Processed => {
                    let output_name = state
                        .tty_backends
                        .get(&node)
                        .and_then(|backend| backend.surfaces.get(&crtc))
                        .map(|surface| surface.output.name())
                        .unwrap();
                    processed_outputs.push(output_name);
                }
            }
        }
    }

    finish_processed_outputs(state, &processed_outputs);

    Ok(())
}

fn finish_processed_outputs(state: &mut ShojiWM, processed_outputs: &[String]) {
    if processed_outputs.is_empty() {
        return;
    }

    // In multi-monitor configurations the outputs run at independent refresh rates.
    // Retain source damage while any output that can consume it still has a render queued.
    let pending_output_names: std::collections::HashSet<String> = state
        .tty_backends
        .values()
        .flat_map(|backend| backend.surfaces.values())
        .filter(|surface| {
            matches!(
                surface.redraw_state,
                TtyRedrawState::Queued
                    | TtyRedrawState::WaitingForVBlank {
                        redraw_needed: true
                    }
                    | TtyRedrawState::WaitingForEstimatedVBlank { queued: true, .. }
            )
        })
        .map(|surface| surface.output.name())
        .collect();

    if !pending_output_names.is_empty() {
        let window_outputs: std::collections::HashMap<String, Vec<String>> = state
            .space
            .elements()
            .filter_map(|window| {
                let id = state
                    .window_decorations
                    .get(window)
                    .map(|decoration| decoration.snapshot.id.clone())?;
                let outputs = state
                    .space
                    .outputs_for_element(window)
                    .into_iter()
                    .map(|output| output.name())
                    .collect();
                Some((id, outputs))
            })
            .collect();
        let mut layer_outputs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for output in state.space.outputs() {
            let output_name = output.name();
            let layer_output = crate::output_mirror::content_output(output);
            let map = smithay::desktop::layer_map_for_output(&layer_output);
            for layer in map
                .layers()
                .filter(|layer| crate::backend::window::layer_surface_is_mapped(layer))
            {
                layer_outputs
                    .entry(layer.wl_surface().id().protocol_id().to_string())
                    .or_default()
                    .push(output_name.clone());
            }
        }

        let owner_still_needed =
            |owner: &str, visibility: &std::collections::HashMap<String, Vec<String>>| -> bool {
                visibility
                    .get(owner)
                    .map(|outputs| {
                        outputs
                            .iter()
                            .any(|name| pending_output_names.contains(name))
                    })
                    .unwrap_or(false)
            };

        state
            .window_source_damage
            .retain(|entry| owner_still_needed(&entry.owner, &window_outputs));
        state
            .lower_layer_source_damage
            .retain(|entry| owner_still_needed(&entry.owner, &layer_outputs));
        state
            .upper_layer_source_damage
            .retain(|entry| owner_still_needed(&entry.owner, &layer_outputs));
        state.pending_decoration_damage.clear();
    } else {
        state.pending_decoration_damage.clear();
        state.clear_source_damage();
    }
    state.finish_damage_blink_for_outputs(processed_outputs.iter().map(String::as_str));
}

render_elements! {
    pub TtyRenderElements<=GlesRenderer>;
    Window=WaylandSurfaceRenderElement<GlesRenderer>,
    PolicyWindow=crate::backend::visual::IgnoredOpaqueRegionElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    TransformedPolicyWindow=RelocateRenderElement<RescaleRenderElement<crate::backend::visual::IgnoredOpaqueRegionElement<WaylandSurfaceRenderElement<GlesRenderer>>>>,
    TransformedWindow=RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>,
    Clipped=crate::backend::clipped_surface::ClippedSurfaceElement,
    TransformedClipped=RelocateRenderElement<RescaleRenderElement<crate::backend::clipped_surface::ClippedSurfaceElement>>,
    Text=crate::backend::text::DecorationTextureElements,
    RelocatedText=RelocateRenderElement<crate::backend::text::DecorationTextureElements>,
    TransformedText=RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<crate::backend::text::DecorationTextureElements>>>,
    Snapshot=TextureRenderElement<GlesTexture>,
    Composited=crate::backend::exact_texture::ExactTextureElement,
    TransformedSnapshot=RelocateRenderElement<RescaleRenderElement<TextureRenderElement<GlesTexture>>>,
    Damage=crate::backend::damage::DamageOnlyElement,
    Blink=SolidColorRenderElement,
    Decoration=crate::backend::decoration::DecorationSceneElements,
    RelocatedDecoration=RelocateRenderElement<crate::backend::decoration::DecorationSceneElements>,
    TransformedDecoration=RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<crate::backend::decoration::DecorationSceneElements>>>,
    Backdrop=crate::backend::shader_effect::StableBackdropTextureElement,
    RelocatedBackdrop=RelocateRenderElement<crate::backend::shader_effect::StableBackdropTextureElement>,
    TransformedBackdrop=RelocateRenderElement<RescaleRenderElement<RelocateRenderElement<crate::backend::shader_effect::StableBackdropTextureElement>>>,
    Cursor=PointerRenderElement<GlesRenderer>,
    HdrEncode=crate::backend::hdr_pipeline::HdrEncodeElement,
    HdrCursor=crate::backend::hdr_cursor::PqCursorElement,
    TransformedCursor=crate::backend::cursor_transform::TransformedCursorElement,
}

fn tty_render_element_name(element: &TtyRenderElements) -> &'static str {
    match element {
        TtyRenderElements::Window(_) => "Window",
        TtyRenderElements::PolicyWindow(_) => "PolicyWindow",
        TtyRenderElements::TransformedPolicyWindow(_) => "TransformedPolicyWindow",
        TtyRenderElements::TransformedWindow(_) => "TransformedWindow",
        TtyRenderElements::Clipped(_) => "Clipped",
        TtyRenderElements::TransformedClipped(_) => "TransformedClipped",
        TtyRenderElements::Text(_) => "Text",
        TtyRenderElements::RelocatedText(_) => "RelocatedText",
        TtyRenderElements::TransformedText(_) => "TransformedText",
        TtyRenderElements::Snapshot(_) => "Snapshot",
        TtyRenderElements::Composited(_) => "Composited",
        TtyRenderElements::TransformedSnapshot(_) => "TransformedSnapshot",
        TtyRenderElements::Damage(_) => "Damage",
        TtyRenderElements::Blink(_) => "Blink",
        TtyRenderElements::Decoration(_) => "Decoration",
        TtyRenderElements::RelocatedDecoration(_) => "RelocatedDecoration",
        TtyRenderElements::TransformedDecoration(_) => "TransformedDecoration",
        TtyRenderElements::Backdrop(_) => "Backdrop",
        TtyRenderElements::RelocatedBackdrop(_) => "RelocatedBackdrop",
        TtyRenderElements::TransformedBackdrop(_) => "TransformedBackdrop",
        TtyRenderElements::Cursor(_) => "Cursor",
        TtyRenderElements::HdrEncode(_) => "HdrEncode",
        TtyRenderElements::HdrCursor(_) => "HdrCursor",
        TtyRenderElements::TransformedCursor(_) => "TransformedCursor",
        _ => "Generic",
    }
}

pub struct OutputCaptureMirror {
    texture: GlesTexture,
    damage_tracker: OutputDamageTracker,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    /// Identity of the element the mirror is drawn through, and what changed
    /// in it per render: the passes that sample the mirror redraw only that.
    id: Id,
    damage: DamageBag<i32, Buffer>,
    /// When a capture last asked for the mirror.
    last_capture_at: Instant,
}

/// How long the mirror outlives the last capture. A capture slower than the
/// output leaves frames without one in between; dropping the mirror there
/// would redraw the whole scene for the display and again for the next
/// capture.
const CAPTURE_MIRROR_LINGER: Duration = Duration::from_millis(500);

/// Whether this frame goes through the capture mirror: a capture is waiting
/// for it, or one was recent enough that the next is expected.
fn capture_mirror_wanted(
    capture_pending: bool,
    last_capture_at: Option<Instant>,
    now: Instant,
) -> bool {
    capture_pending
        || last_capture_at
            .is_some_and(|last| now.saturating_duration_since(last) < CAPTURE_MIRROR_LINGER)
}

/// `(textures, render element states)` from an output-capture mirror pass.
type OutputCaptureMirrorRenderResult = Result<
    Option<(TtyRenderElements, TtyRenderElements, RenderElementStates)>,
    Box<dyn std::error::Error>,
>;

fn render_output_capture_mirror(
    renderer: &mut GlesRenderer,
    mirror: &mut Option<OutputCaptureMirror>,
    output: &Output,
    elements: &[TtyRenderElements],
    clear_color: [f32; 4],
    capture_pending: bool,
) -> OutputCaptureMirrorRenderResult {
    let Some(mode) = output.current_mode() else {
        return Ok(None);
    };
    let scale: Scale<f64> = output.current_scale().fractional_scale().into();
    let transform = output.current_transform();
    // The mirror is the canonical *upright* copy of the scene: it is rendered
    // with Transform::Normal at the transformed-orientation size, in the same
    // space the scene elements live in. Every consumer then applies its own
    // transform exactly once — the DRM display pass and wlr-screencopy rotate
    // it onto the scanout orientation, ext-image-copy-capture keeps it
    // upright. Rendering the mirror with the output transform instead would
    // bake the rotation into the texture and every consumer would rotate a
    // second time.
    let size = transform.transform_size(mode.size);

    let recreate = mirror.as_ref().is_none_or(|mirror| {
        mirror.size != size || mirror.scale != scale || mirror.transform != transform
    });
    if recreate {
        let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
        let texture =
            Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, buffer_size)?;
        *mirror = Some(OutputCaptureMirror {
            texture,
            damage_tracker: OutputDamageTracker::new(size, scale, Transform::Normal),
            size,
            scale,
            transform,
            id: Id::new(),
            damage: DamageBag::new(4),
            last_capture_at: Instant::now(),
        });
    }

    let Some(mirror) = mirror.as_mut() else {
        return Ok(None);
    };
    if capture_pending {
        mirror.last_capture_at = Instant::now();
    }
    let mirror_logical_size: Size<i32, Logical> = (
        ((size.w as f64) / scale.x.abs().max(0.0001)).round() as i32,
        ((size.h as f64) / scale.y.abs().max(0.0001)).round() as i32,
    )
        .into();
    let mirror_src = Rectangle::<f64, Logical>::from_size((size.w as f64, size.h as f64).into());
    let mirror_render_states = {
        let mut target = renderer.bind(&mut mirror.texture)?;
        // The texture holds the previous frame, so only what changed since is
        // redrawn, and backdrop effects keep their cached captures. That needs
        // the mirror to see every frame: some damage is announced only once.
        let age = if recreate { 0 } else { 1 };
        let rendered = mirror.damage_tracker.render_output(
            renderer,
            &mut target,
            age,
            elements,
            Color32F::new(
                clear_color[0],
                clear_color[1],
                clear_color[2],
                clear_color[3],
            ),
        )?;
        if let Some(damage) = rendered.damage {
            // The mirror is upright and unscaled: its pixels are the output's.
            mirror.damage.add(damage.iter().map(|rect| {
                Rectangle::new(
                    (rect.loc.x, rect.loc.y).into(),
                    (rect.size.w, rect.size.h).into(),
                )
            }));
        }
        rendered.states
    };

    let make_element = || {
        TextureRenderElement::from_texture_with_damage(
            mirror.id.clone(),
            renderer.context_id(),
            (0.0, 0.0),
            mirror.texture.clone(),
            1,
            Transform::Normal,
            None,
            Some(mirror_src),
            Some(mirror_logical_size),
            None,
            mirror.damage.snapshot(),
            Kind::Unspecified,
        )
    };
    Ok(Some((
        TtyRenderElements::Snapshot(make_element()),
        TtyRenderElements::Snapshot(make_element()),
        mirror_render_states,
    )))
}

struct ProfiledTtyRenderElement<'a> {
    inner: &'a TtyRenderElements,
    draw_label: &'static str,
}

impl<'a> ProfiledTtyRenderElement<'a> {
    fn new(inner: &'a TtyRenderElements) -> Self {
        let draw_label = match inner {
            TtyRenderElements::Window(_) | TtyRenderElements::TransformedWindow(_) => {
                "tty-element-window-draw"
            }
            TtyRenderElements::Clipped(_) | TtyRenderElements::TransformedClipped(_) => {
                "tty-element-clipped-draw"
            }
            TtyRenderElements::Text(_)
            | TtyRenderElements::RelocatedText(_)
            | TtyRenderElements::TransformedText(_) => "tty-element-text-draw",
            TtyRenderElements::Snapshot(_)
            | TtyRenderElements::TransformedSnapshot(_)
            | TtyRenderElements::Composited(_) => "tty-element-snapshot-draw",
            TtyRenderElements::Damage(_) => "tty-element-damage-draw",
            TtyRenderElements::Blink(_) => "tty-element-blink-draw",
            TtyRenderElements::Decoration(_)
            | TtyRenderElements::RelocatedDecoration(_)
            | TtyRenderElements::TransformedDecoration(_) => "tty-element-decoration-draw",
            TtyRenderElements::Backdrop(_)
            | TtyRenderElements::RelocatedBackdrop(_)
            | TtyRenderElements::TransformedBackdrop(_) => "tty-element-backdrop-draw",
            TtyRenderElements::Cursor(_)
            | TtyRenderElements::HdrCursor(_)
            | TtyRenderElements::TransformedCursor(_) => "tty-element-cursor-draw",
            _ => "tty-element-generic-draw",
        };
        Self { inner, draw_label }
    }
}

impl Element for ProfiledTtyRenderElement<'_> {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }

    fn is_framebuffer_effect(&self) -> bool {
        self.inner.is_framebuffer_effect()
    }

    fn framebuffer_capture_region(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.framebuffer_capture_region(scale)
    }
}

impl RenderElement<GlesRenderer> for ProfiledTtyRenderElement<'_> {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let timing = crate::backend::shader_effect::begin_gpu_timing_frame_span(
            frame,
            self.draw_label,
            (dst.size.w, dst.size.h),
        );
        let result = RenderElement::<GlesRenderer>::draw(
            self.inner,
            frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        );
        crate::backend::shader_effect::end_gpu_timing_frame_span(frame, timing);
        result
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        RenderElement::<GlesRenderer>::underlying_storage(self.inner, renderer)
    }

    fn capture_framebuffer(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), GlesError> {
        let timing = crate::backend::shader_effect::begin_gpu_timing_frame_span(
            frame,
            "tty-element-framebuffer-capture",
            (dst.size.w, dst.size.h),
        );
        let result =
            RenderElement::<GlesRenderer>::capture_framebuffer(self.inner, frame, src, dst, cache);
        crate::backend::shader_effect::end_gpu_timing_frame_span(frame, timing);
        result
    }
}

fn capture_scene_texture_for_effect(
    renderer: &mut GlesRenderer,
    source: &'static str,
    capture_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    scene: &[TtyRenderElements],
) -> Option<GlesTexture> {
    if scene.is_empty() {
        return None;
    }
    let mut tracker = smithay::backend::renderer::damage::OutputDamageTracker::new(
        (0, 0),
        1.0,
        Transform::Normal,
    );
    let capture_size = crate::backend::visual::logical_size_to_physical_buffer_size(
        capture_geo.size.w,
        capture_geo.size.h,
        scale,
    );
    crate::backend::shader_effect::record_snapshot_fallback(source, capture_size, scene.len());
    crate::backend::shader_effect::with_gpu_timing_renderer_span(
        renderer,
        "backdrop-scene-capture",
        capture_size,
        |renderer| {
            renderer.with_deferred_frame_flushes(|renderer| {
                crate::backend::snapshot::capture_snapshot(
                    renderer,
                    None,
                    &mut tracker,
                    crate::ssd::LogicalRect::new(
                        capture_geo.loc.x,
                        capture_geo.loc.y,
                        capture_geo.size.w,
                        capture_geo.size.h,
                    ),
                    0,
                    true,
                    scale,
                    scene,
                )
            })
        },
    )
    .ok()
    .flatten()
    .map(|snapshot| snapshot.texture)
}

/// Outputs that render frames on the TTY backend, each ticking its own runtime clock
/// (see `SchedulerTickRequest`). Empty under other backends: their runtime work runs
/// on wall-clock timer ticks.
pub(crate) fn frame_tick_outputs(state: &ShojiWM) -> Vec<String> {
    if !state.tty_session_active {
        return Vec::new();
    }
    let mut outputs = state
        .tty_backends
        .values()
        .flat_map(|backend| backend.surfaces.values())
        .filter(|surface| !surface.powered_off)
        .map(|surface| surface.output.name())
        .filter(|name| state.runtime_output_render_enabled(name))
        .collect::<Vec<_>>();
    outputs.sort();
    outputs.dedup();
    outputs
}

fn queue_tty_redraws(state: &mut ShojiWM) {
    let gap_threshold_ms = animation_gap_threshold_ms();
    let renderable_outputs = state
        .space
        .outputs()
        .filter(|output| state.runtime_output_render_enabled(&output.name()))
        .map(Output::name)
        .collect::<std::collections::HashSet<_>>();
    // `schedule_redraw` asks for every output; `schedule_output_redraw` for some.
    let redraw_all = std::mem::take(&mut state.redraw_all_outputs);
    let requested_outputs = std::mem::take(&mut state.pending_output_redraws);
    for backend in state.tty_backends.values_mut() {
        for surface in backend.surfaces.values_mut() {
            if surface.powered_off || !renderable_outputs.contains(&surface.output.name()) {
                if !surface.frame_pending {
                    surface.redraw_state = TtyRedrawState::Idle;
                    surface.queued_at = None;
                    surface.next_frame_target = None;
                }
                continue;
            }
            if !redraw_all && !requested_outputs.contains(&surface.output.name()) {
                continue;
            }
            let previous_state = surface.redraw_state;
            let tearing_active = surface.tearing_active;
            match surface.redraw_state {
                TtyRedrawState::Idle => {
                    surface.redraw_state = TtyRedrawState::Queued;
                }
                TtyRedrawState::Queued => {}
                TtyRedrawState::WaitingForVBlank { .. } => {
                    let policy_allows = state
                        .frame_pacing
                        .allows_render_ahead(&surface.output.name());
                    surface.redraw_state = if render_ahead_allowed(surface, policy_allows) {
                        TtyRedrawState::Queued
                    } else {
                        TtyRedrawState::WaitingForVBlank {
                            redraw_needed: true,
                        }
                    };
                }
                TtyRedrawState::WaitingForEstimatedVBlank { generation, .. } => {
                    // Tearing fast-path fix: do not let a fresh client commit get stuck behind the
                    // previous estimated-vblank timer.
                    //
                    // Background: `frame_finish` re-renders immediately after each async (tearing)
                    // flip completes. That re-render frequently runs in the sub-millisecond gap
                    // *before* the client's next buffer commit, so it produces a no-damage frame.
                    // The no-damage path parks the surface in `WaitingForEstimatedVBlank` and arms a
                    // ~one-refresh-period timer (`schedule_estimated_vblank_callback`). For a normal
                    // desktop surface that is correct throttling, but a tearing client commits fresh
                    // buffers far above the refresh rate. With the default arm below, every such
                    // commit only sets `queued = true` and waits for that timer to fire — so the
                    // effective present cadence collapses to ~refresh rate and frames bunch up
                    // unevenly (this was the root cause of the uneven view-motion / afterimage
                    // spacing during fullscreen Direct Scanout + tearing; the present rate measured
                    // ~2 flips clustered then a ~one-refresh gap).
                    //
                    // Fix: while tearing is active, promote straight to `Queued` so the very next
                    // commit tears immediately instead of waiting a whole refresh period. The
                    // already-armed estimated-vblank timer becomes a no-op: queuing the real frame
                    // bumps `frame_callback_timer_generation`, and the timer's generation guard then
                    // drops the stale callback. Keeping the timer armed still provides the
                    // frame-callback safety net for the case where the client genuinely stops
                    // committing (e.g. a paused game).
                    //
                    // Possible second-stage improvement (not yet implemented): gate the
                    // `frame_finish` re-render on whether the fullscreen window actually has a new
                    // buffer since the last present — e.g. compare
                    // `with_renderer_surface_state(surface, |s| s.current_commit())` against a stored
                    // `last_present_window_commit`. That would skip the redundant no-damage
                    // re-render entirely (and the no-damage churn that non-buffer redraws such as
                    // cursor motion cause), tightening the cadence further and cutting wasted GPU/CPU
                    // work. The promotion here is enough to remove the refresh-rate cap; the gate
                    // would mostly be an efficiency/evenness refinement.
                    surface.redraw_state = if tearing_active {
                        TtyRedrawState::Queued
                    } else {
                        TtyRedrawState::WaitingForEstimatedVBlank {
                            queued: true,
                            generation,
                        }
                    };
                }
            }
            if animation_gap_debug_enabled() && previous_state != surface.redraw_state {
                let queued_wait_ms = surface
                    .queued_at
                    .map(|queued_at| queued_at.elapsed().as_secs_f64() * 1000.0);
                if queued_wait_ms.is_some_and(|gap_ms| gap_ms >= gap_threshold_ms)
                    || matches!(
                        (&previous_state, &surface.redraw_state),
                        (
                            TtyRedrawState::WaitingForVBlank { .. },
                            TtyRedrawState::WaitingForVBlank {
                                redraw_needed: true
                            }
                        )
                    )
                {
                    warn!(
                        output = %surface.output.name(),
                        previous_state = ?previous_state,
                        next_state = ?surface.redraw_state,
                        frame_pending = surface.frame_pending,
                        queued_wait_ms,
                        skipped_while_pending_count = surface.skipped_while_pending_count,
                        gap_threshold_ms,
                        "animation gap: tty queue_redraw transition"
                    );
                }
            }
            if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG")
                && previous_state != surface.redraw_state
            {
                tracing::info!(
                    output = %surface.output.name(),
                    previous_state = ?previous_state,
                    next_state = ?surface.redraw_state,
                    frame_pending = surface.frame_pending,
                    skipped_while_pending_count = surface.skipped_while_pending_count,
                    "transform snapshot tty queue redraw transition"
                );
            }
        }
    }
}

fn retire_unmapped_surface(state: &mut ShojiWM, node: DrmNode, crtc: crtc::Handle) {
    let Some(surface) = state
        .tty_backends
        .get_mut(&node)
        .and_then(|backend| backend.surfaces.get_mut(&crtc))
    else {
        return;
    };
    if surface.frame_pending {
        return;
    }
    surface.redraw_state = TtyRedrawState::Idle;
    surface.queued_at = None;
    surface.next_frame_target = None;
}

/// Bookkeeping for a `render_surface` call that cannot render right now (the output is not
/// `Queued`, typically because the previous flip is still pending).
fn note_render_surface_skipped(
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
    output: &Output,
    redraw_state: TtyRedrawState,
    gap_threshold_ms: f64,
) {
    if let Some(surface) = state
        .tty_backends
        .get_mut(&node)
        .and_then(|backend| backend.surfaces.get_mut(&crtc))
    {
        if surface.frame_pending {
            surface.skipped_while_pending_count =
                surface.skipped_while_pending_count.saturating_add(1);
        }
        if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
            tracing::info!(
                output = %output.name(),
                redraw_state = ?redraw_state,
                frame_pending = surface.frame_pending,
                skipped_while_pending_count = surface.skipped_while_pending_count,
                "transform snapshot tty skipped render_surface"
            );
        }
        if animation_gap_debug_enabled() {
            let queued_wait_ms = surface
                .queued_at
                .map(|queued_at| queued_at.elapsed().as_secs_f64() * 1000.0);
            if queued_wait_ms.is_some_and(|queued_wait_ms| queued_wait_ms >= gap_threshold_ms)
                || surface.frame_pending
            {
                warn!(
                    output = %output.name(),
                    redraw_state = ?redraw_state,
                    frame_pending = surface.frame_pending,
                    queued_wait_ms,
                    skipped_while_pending_count = surface.skipped_while_pending_count,
                    frame_callback_timer_armed = surface.frame_callback_timer_armed,
                    last_presented_at = ?surface.last_presented_at,
                    next_frame_target = ?surface.next_frame_target,
                    "animation gap: tty render_surface skipped"
                );
            }
        }
    }
}

fn render_surface(
    state: &mut ShojiWM,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    node: DrmNode,
    crtc: crtc::Handle,
) -> Result<RenderSurfaceOutcome, Box<dyn std::error::Error>> {
    let frame_started_at = Instant::now();
    // Latency diagnostic (`SHOJI_LATENCY_TRACE`): anchor pair for the input-to-photon
    // measurement. Both readings are CLOCK_MONOTONIC, so a later `Instant`
    // delta added to the monotonic anchor gives a monotonic timestamp that is
    // directly comparable to libinput and DRM timestamps — without having to
    // reach for `state.clock` deeper in the render, where it is borrowed.
    // Peeked, not taken. A render that ends up skipping its commit (most
    // commonly because a flip is still pending) does not put anything on
    // screen, so the input it looked at is still waiting and must stay pending
    // for the render that does commit. Consuming it here instead would drop
    // exactly the inputs that wait longest and report only the lucky ones that
    // arrived just before a committing render — i.e. the best case only.
    // `render_if_needed` clears it once a commit actually took it.
    let latency_anchor = crate::input::latency_trace_enabled().then(|| {
        (
            Duration::from(state.clock.now()),
            frame_started_at,
            state.pending_pointer_input,
        )
    });
    timescope::scope!("tty render_surface");
    let spike_threshold_ms = animation_spike_threshold_ms();
    let Some((output, powered_off)) = state
        .tty_backends
        .get(&node)
        .and_then(|backend| backend.surfaces.get(&crtc))
        .map(|surface| (surface.output.clone(), surface.powered_off))
    else {
        return Ok(RenderSurfaceOutcome::Skipped);
    };
    // A powered-off panel must stay dark: `queue_frame` would switch it back on.
    if powered_off {
        return Ok(RenderSurfaceOutcome::Skipped);
    }
    if !state.runtime_output_render_enabled(&output.name())
        || state.space.output_geometry(&output).is_none()
    {
        retire_unmapped_surface(state, node, crtc);
        return Ok(RenderSurfaceOutcome::Skipped);
    }
    {
        timescope::scope!("tty render_surface debug gates");
        if crate::env_flag!("SHOJI_SCREENCOPY_PROFILE") {
            let frame_pending = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .map(|surface| surface.frame_pending)
                .unwrap_or(false);
            let redraw_state = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .map(|surface| surface.redraw_state)
                .unwrap_or(TtyRedrawState::Idle);
            tracing::info!(
                output = %output.name(),
                frame_pending,
                redraw_state = ?redraw_state,
                "screencopy: render_surface called"
            );
        }
        let gap_threshold_ms = animation_gap_threshold_ms();
        if animation_gap_debug_enabled()
            && let Some(gap_ms) =
                record_animation_gap("tty-render-surface", output.name().as_str(), Instant::now())
            && gap_ms >= gap_threshold_ms
        {
            let redraw_state = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .map(|surface| surface.redraw_state)
                .unwrap_or(TtyRedrawState::Idle);
            let frame_pending = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .map(|surface| surface.frame_pending)
                .unwrap_or(false);
            warn!(
                output = %output.name(),
                gap_ms,
                redraw_state = ?redraw_state,
                frame_pending,
                queued_wait_ms = state
                    .tty_backends
                    .get(&node)
                    .and_then(|backend| backend.surfaces.get(&crtc))
                    .and_then(|surface| surface.queued_at)
                    .map(|queued_at| queued_at.elapsed().as_secs_f64() * 1000.0),
                closing_snapshot_count = state.closing_window_snapshots.len(),
                gap_threshold_ms,
                "animation gap: tty render_surface cadence gap"
            );
        }
    }
    let gap_threshold_ms = animation_gap_threshold_ms();
    report_pending_effect_errors(state);

    // Skip gate, deliberately *before* the refresh below. `render_if_needed` runs after every
    // event-loop dispatch, so while a flip is pending this function is entered once per input
    // event (measured: 3491 entries for 453 rendered frames during a window drag). The refresh
    // is the expensive part — it re-evaluates dirty windows through a synchronous round trip
    // to the TypeScript runtime and re-runs layout — and its result is only ever consumed by a
    // render. Running it for entries that then return `Skipped` burned ~7 ms of main-thread
    // time per displayed frame and saturated the 8.33 ms budget at 120 Hz. A skipped entry is
    // always retried: `queue_tty_redraws` marked the pending flip `redraw_needed`, and
    // `frame_finish` re-enters here as `Queued`, where the refresh runs once against the
    // latest state. Nothing in the refresh can turn this output `Queued` (the redraw state is
    // private to this backend), so deciding before it is equivalent to deciding after it.
    //
    // Watchdog: if this output somehow has not been refreshed for a while (a lost vblank, a
    // flip that never completes), let the refresh through so window evaluation and configures
    // cannot stall behind a stuck flip.
    const SKIPPED_REFRESH_WATCHDOG: Duration = Duration::from_millis(100);
    let (redraw_state_at_entry, refresh_overdue) = state
        .tty_backends
        .get(&node)
        .and_then(|backend| backend.surfaces.get(&crtc))
        .map(|surface| {
            (
                surface.redraw_state,
                surface
                    .last_decoration_refresh_at
                    .is_none_or(|at| at.elapsed() >= SKIPPED_REFRESH_WATCHDOG),
            )
        })
        .unwrap_or((TtyRedrawState::Idle, true));
    if redraw_state_at_entry != TtyRedrawState::Queued && !refresh_overdue {
        note_render_surface_skipped(
            state,
            node,
            crtc,
            &output,
            redraw_state_at_entry,
            gap_threshold_ms,
        );
        return Ok(RenderSurfaceOutcome::Skipped);
    }
    if let Some(surface) = state
        .tty_backends
        .get_mut(&node)
        .and_then(|backend| backend.surfaces.get_mut(&crtc))
    {
        surface.last_decoration_refresh_at = Some(Instant::now());
    }
    // This frame is about to be laid out: it should show where the pointer is now.
    if redraw_state_at_entry == TtyRedrawState::Queued {
        state.flush_pointer_dispatch();
    }
    let mut motion_trace_frame_tick: Option<(f64, bool)> = None;
    // Frame-driven runtime work (kinetic scrolling, poll-driven animations) steps here, at
    // the time this frame will be shown, so the refresh below lays out exactly that step.
    // See `tick_runtime_scheduler_for_frame`.
    if redraw_state_at_entry == TtyRedrawState::Queued
        && let Some(surface) = state
            .tty_backends
            .get(&node)
            .and_then(|backend| backend.surfaces.get(&crtc))
    {
        let frame_duration = surface.frame_duration;
        let fallback_frame_time = Duration::from(state.clock.now()) + frame_duration;
        let (frame_time, _) = sanitize_next_frame_target(
            upcoming_frame_target(surface),
            fallback_frame_time,
            frame_duration,
        );
        if let Some(target) = upcoming_frame_target(surface)
            && target > fallback_frame_time + frame_duration * 2
        {
            warn!(
                output = %output.name(),
                ahead_ms = (target - fallback_frame_time).as_secs_f64() * 1000.0,
                "predicted frame time is far ahead of the clock; using the clock instead"
            );
        }
        let frame_time_ms = frame_time.as_secs_f64() * 1000.0;
        // Usually already stepped for this frame right after the previous flip was queued.
        let output_name = output.name();
        let preticked = state
            .runtime_scheduler_pretick
            .remove(&output_name)
            .is_some_and(|pretick_ms| (pretick_ms - frame_time_ms).abs() < 1.0);
        let ticked =
            preticked || state.tick_runtime_scheduler_for_frame(&output_name, frame_time_ms);
        motion_trace_frame_tick = Some((frame_time_ms, ticked));
        // Rust-side window animations (rect / offset / opacity) sample at the same time.
        state.animation_frame_time_ms = Some(frame_time_ms);
    }

    let decoration_refresh_started_at = Instant::now();
    {
        timescope::scope!("tty refresh_window_decorations");
        // A config that fails to evaluate mid-session must not end the session.
        // This `?` propagated out of `render_if_needed` into `main() -> Result`,
        // so one bad evaluation tore the whole compositor down and dropped the
        // user back at the display manager. That is a live tripwire whenever
        // `$SHOJI_CONFIG` points into a working tree: an ordinary `git checkout`
        // across a revision that changed the config is enough to trigger it,
        // with no way to read the error afterwards. Degrade the way the winit
        // backend already does — keep the previous decorations for this frame —
        // and surface the failure through the config-error overlay so it is
        // legible and recoverable in place.
        let result = state.refresh_window_decorations_for_output(Some(output.name().as_str()));
        note_frame_evaluation(state, &output.name(), "window decorations", result);
    }
    state.refresh_drag_views();
    state.animation_frame_time_ms = None;
    // Output configuration is reactive. Evaluating the TypeScript runtime above can unmap this
    // output (for example, disabling the internal panel when a dock output appears). Do not carry
    // the stale DRM render request into scene preparation after that transition.
    if !state.runtime_output_render_enabled(&output.name())
        || state.space.output_geometry(&output).is_none()
    {
        retire_unmapped_surface(state, node, crtc);
        return Ok(RenderSurfaceOutcome::Skipped);
    }
    let decoration_refresh_elapsed_ms =
        decoration_refresh_started_at.elapsed().as_secs_f64() * 1000.0;
    let layer_effects_started_at = Instant::now();
    {
        timescope::scope!("tty refresh_layer_and_popup_effects");
        // Same reasoning as the decoration refresh above: layer and popup
        // effects come from the same runtime evaluation, so a broken config
        // fails here too and must not be fatal either.
        let result = state.refresh_layer_effects_for_output(output.name().as_str());
        note_frame_evaluation(state, &output.name(), "layer effects", result);
        let result = state.refresh_popup_effects_for_output(output.name().as_str());
        note_frame_evaluation(state, &output.name(), "popup effects", result);
    }
    let layer_effects_elapsed_ms = layer_effects_started_at.elapsed().as_secs_f64() * 1000.0;
    if ShojiWM::motion_trace_enabled() {
        log_motion_trace_frame(state, &output, motion_trace_frame_tick);
    }

    let Some(output_geo) = state.space.output_geometry(&output) else {
        retire_unmapped_surface(state, node, crtc);
        return Ok(RenderSurfaceOutcome::Skipped);
    };

    // Is this output being driven as HDR10? Captured once, at function scope,
    // as a plain `bool`: the fullscreen fast-path decision below needs it, and
    // by that point `state` has been partially destructured into the scene
    // borrows, so a fresh `state.output_color` lookup there would not compile.
    let output_is_hdr = matches!(
        state
            .output_color
            .get(output.name().as_str())
            .map(|color| color.mode),
        Some(crate::color::OutputColorMode::Hdr10 { .. })
    );
    // An SDR output with a monitor ICC profile goes through the encode stage
    // too, with the profile's LUT instead of the PQ encode.
    let output_icc = (!output_is_hdr)
        .then(|| state.output_icc.get(output.name().as_str()).cloned())
        .flatten();
    let output_encoded = output_is_hdr || output_icc.is_some();
    let intermediate_fp16 = output_icc.is_some() && hdr_render_supports_fp16(state, node);
    // Color-managed surfaces built for this output are converted for it: past
    // SDR white up to the display's peak on HDR10, clamped to SDR otherwise.
    // The profile's source side is a pure gamma (`color::icc`), so tagged
    // content is encoded with that gamma rather than the piecewise sRGB curve.
    let _render_color_target = crate::color::RenderColorTargetGuard::new(
        state
            .output_color
            .get(output.name().as_str())
            .map_or(crate::color::RenderColorTarget::SDR, |color| {
                color.mode.render_target()
            })
            .with_icc(output_icc.is_some()),
    );

    let redraw_state = state
        .tty_backends
        .get(&node)
        .and_then(|backend| backend.surfaces.get(&crtc))
        .map(|surface| surface.redraw_state)
        .unwrap_or(TtyRedrawState::Idle);

    if redraw_state != TtyRedrawState::Queued {
        note_render_surface_skipped(state, node, crtc, &output, redraw_state, gap_threshold_ms);
        return Ok(RenderSurfaceOutcome::Skipped);
    }

    let has_visible_mpv = {
        timescope::scope!("tty visible mpv check");
        mpv_frame_debug_enabled() && output_has_visible_mpv(state, &output)
    };
    let (frame_duration, fallback_frame_time, raw_frame_target, frame_target, stale_frame_target) = {
        timescope::scope!("tty frame timing setup");
        let frame_duration = state
            .tty_backends
            .get(&node)
            .and_then(|backend| backend.surfaces.get(&crtc))
            .map(|surface| surface.frame_duration)
            .unwrap_or(Duration::ZERO);
        let fallback_frame_time = Duration::from(state.clock.now()) + frame_duration;
        let raw_frame_target = state
            .tty_backends
            .get(&node)
            .and_then(|backend| backend.surfaces.get(&crtc))
            .and_then(upcoming_frame_target);
        let (frame_target, stale_frame_target) =
            sanitize_next_frame_target(raw_frame_target, fallback_frame_time, frame_duration);
        (
            frame_duration,
            fallback_frame_time,
            raw_frame_target,
            frame_target,
            stale_frame_target,
        )
    };
    if stale_frame_target && mpv_frame_debug_enabled() && output_has_visible_mpv(state, &output) {
        info!(
            output = %output.name(),
            raw_frame_target_ms = raw_frame_target.map(|target| target.as_secs_f64() * 1000.0),
            fallback_frame_time_ms = fallback_frame_time.as_secs_f64() * 1000.0,
            frame_duration_ms = frame_duration.as_secs_f64() * 1000.0,
            "mpv frame debug: stale next_frame_target ignored before pre_repaint"
        );
    }
    {
        timescope::scope!("tty pre_repaint");
        state.pre_repaint(&output, frame_target.into());
    }

    let mut timing = TtyAnimationTimingMetrics::default();

    let (
        should_capture_blink,
        blink_visible,
        has_visible_x11_chrome,
        mut extra_damage,
        windows_top_to_bottom_for_output,
        session_lock_surface_for_output,
    ) = {
        timescope::scope!("tty render prep");
        let should_capture_blink = state.damage_blink_enabled;
        let blink_visible = state.damage_blink_rects_for_output(&output).to_vec();
        let has_visible_x11_chrome = output_has_visible_x11_chrome(state, &output);
        let mut extra_damage = state.pending_decoration_damage.clone();
        if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") && !extra_damage.is_empty() {
            tracing::info!(
                output = %output.name(),
                pending_decoration_damage_count = extra_damage.len(),
                "transform snapshot tty pending decoration damage at render start"
            );
        }
        if state.take_full_damage(&output.name()) {
            extra_damage.add(crate::ssd::LogicalRect::new(
                output_geo.loc.x,
                output_geo.loc.y,
                output_geo.size.w,
                output_geo.size.h,
            ));
        }
        let windows_top_to_bottom_for_output: Vec<_> = state
            .windows_for_output_top_to_bottom(&output)
            .into_iter()
            .cloned()
            .collect();
        let session_lock_surface_for_output = state.session_lock_surface_for_output(&output);
        (
            should_capture_blink,
            blink_visible,
            has_visible_x11_chrome,
            extra_damage,
            windows_top_to_bottom_for_output,
            session_lock_surface_for_output,
        )
    };
    let mut newly_ready_initial_focus_window_ids = Vec::new();
    let capture_waits_for_next_vblank;
    let composition_plan = state.output_composition_plan(output.name().as_str());
    let composition_all_windows = if composition_plan.selected_window_ids().is_empty() {
        Vec::new()
    } else {
        state.windows_top_to_bottom_all()
    };
    // Taken before the render so it names exactly the buffers this frame will sample (commits
    // cannot land in between: the loop is single-threaded). Stored on the surface once the
    // frame is actually submitted; see `SurfaceData::held_client_buffers`.
    crate::backend::lock_scene::apply_pending();
    let held_client_buffers = if composition_all_windows.is_empty() {
        collect_client_buffers_for_hold(state, &output, &windows_top_to_bottom_for_output)
    } else {
        // Windows the plan picks by id are sampled too, possibly hidden ones.
        let selected = composition_plan.selected_window_ids();
        let mut windows = windows_top_to_bottom_for_output.clone();
        windows.extend(
            composition_all_windows
                .iter()
                .map(|(window, _)| window)
                .filter(|window| {
                    !windows_top_to_bottom_for_output.contains(window)
                        && state
                            .window_decorations
                            .get(*window)
                            .is_some_and(|decoration| selected.contains(&decoration.snapshot.id))
                })
                .cloned(),
        );
        collect_client_buffers_for_hold(state, &output, &windows)
    };
    let captured_blink_damage = {
        timescope::scope!("tty render mutable section");
        let window_source_damage_snapshot = state.window_source_damage.clone();
        let ShojiWM {
            space,
            tty_session_active,
            tty_backends,
            start_time,
            cursor_status,
            cursor_override,
            config_cursor_override,
            cursor_theme,
            pointer_images,
            current_pointer_image,
            pointer_element,
            seat,
            window_decorations,
            windows_ready_for_decoration,
            live_window_snapshots,
            live_window_snapshot_trackers,
            complete_window_snapshots,
            complete_window_snapshot_trackers,
            closing_window_snapshots,
            snapshot_dirty_window_ids,
            transform_snapshot_window_ids,
            screencopy_state,
            image_copy_capture_pending,
            hyprland_toplevel_export_state,
            fps_counter,
            text_rasterizer,
            config_error_report,
            tty_render_node,
            ..
        } = state;

        // The scene is built and rendered by the GPU clients render with; for an output of
        // another GPU that one only puts the result on screen (see `CrossGpuTarget`).
        let cross_gpu_render_node = tty_render_node.filter(|render_node| {
            *render_node != node
                && tty_backends.contains_key(render_node)
                && tty_backends
                    .get(&node)
                    .and_then(|backend| backend.surfaces.get(&crtc))
                    .is_some_and(|surface| surface.cross_gpu.is_some())
        });
        let (backend, render_backend) = match cross_gpu_render_node {
            Some(render_node) => {
                let [backend, render_backend] =
                    tty_backends.get_disjoint_mut([&node, &render_node]);
                (backend.unwrap(), render_backend)
            }
            None => (tty_backends.get_mut(&node).unwrap(), None),
        };
        let BackendData {
            renderer: output_renderer,
            surfaces,
            ..
        } = backend;
        let (renderer, cross_gpu_scanout_renderer) = match render_backend {
            Some(render_backend) => (&mut render_backend.renderer, Some(output_renderer)),
            None => (output_renderer, None),
        };
        let surface = surfaces.get_mut(&crtc).unwrap();
        let render_started_at = Instant::now();
        // Rendering ahead: the flip of the previous frame is still in flight and this frame
        // is for the vblank after it (see `render_ahead_allowed`). Its prediction for the
        // following frame stays for the render after the flip.
        let rendering_ahead = surface.frame_pending;
        let raw_frame_time = if rendering_ahead {
            surface.ahead_attempted = true;
            upcoming_frame_target(surface)
        } else {
            surface.next_frame_target.take()
        };
        let (frame_time, stale_frame_time) =
            sanitize_next_frame_target(raw_frame_time, fallback_frame_time, frame_duration);
        surface.last_frame_callback_at = Some(frame_time);
        if has_visible_mpv {
            info!(
                output = %output.name(),
                frame_time_ms = frame_time.as_secs_f64() * 1000.0,
                raw_frame_time_ms = raw_frame_time.map(|target| target.as_secs_f64() * 1000.0),
                stale_frame_time,
                fallback_frame_time_ms = fallback_frame_time.as_secs_f64() * 1000.0,
                frame_duration_ms = frame_duration.as_secs_f64() * 1000.0,
                pending_window_damage = window_source_damage_snapshot.len(),
                pending_decoration_damage = extra_damage.len(),
                redraw_state = ?surface.redraw_state,
                frame_pending = surface.frame_pending,
                frame_callback_sequence = surface.frame_callback_sequence,
                "mpv frame debug: render_start"
            );
        }
        // The raw `PointerRenderElement` Vec is kept separately so the
        // toplevel image-copy-capture path can wrap each cursor with a
        // window-local `RelocateRenderElement` before rendering. After the
        // capture pass we move the same elements into the unified
        // `TtyRenderElements::Cursor` list used by the DRM render and the
        // other capture queues.
        let mut cursor_pointer_elements: Vec<PointerRenderElement<GlesRenderer>> = Vec::new();
        let mut cursor_hotspot: Option<Point<f64, Physical>> = None;
        let cursor_started_at = Instant::now();

        let pointer_pos = seat.get_pointer().unwrap().current_location();
        let scale = Scale::from(output.current_scale().fractional_scale());
        let windows_top_to_bottom = windows_top_to_bottom_for_output;
        let all_windows: Vec<_> = space.elements().cloned().collect();
        let window_count = all_windows.len();
        let closing_snapshots = closing_window_snapshots
            .values()
            .cloned()
            .collect::<Vec<_>>();
        timing.closing_snapshot_count = closing_snapshots.len();
        let (_, _lower_layer_elements) =
            window_render::layer_elements_for_output(&mut *renderer, &output, scale, 1.0);

        {
            timescope::scope!("tty cursor elements");
            if output_geo.to_f64().contains(pointer_pos) {
                let reset = matches!(cursor_status, CursorImageStatus::Surface(surface) if !surface.alive());
                if reset {
                    *cursor_status = CursorImageStatus::default_named();
                }

                let effective_cursor_status = config_cursor_override
                    .map(crate::cursor::CursorOverride::status)
                    .or_else(|| cursor_override.map(CursorImageStatus::Named))
                    .unwrap_or_else(|| cursor_status.clone());

                let hotspot = if let CursorImageStatus::Surface(surface) = &effective_cursor_status
                {
                    *current_pointer_image = None;
                    compositor::with_states(surface, |states| {
                        states
                            .data_map
                            .get::<std::sync::Mutex<CursorImageAttributes>>()
                            .unwrap()
                            .lock()
                            .unwrap()
                            .hotspot
                    })
                } else {
                    let icon = match &effective_cursor_status {
                        CursorImageStatus::Named(icon) => *icon,
                        _ => smithay::input::pointer::CursorIcon::Default,
                    };
                    let cursor_scale =
                        output.current_scale().fractional_scale().ceil().max(1.0) as u32;
                    let frame = cursor_theme.get_image(icon, cursor_scale, start_time.elapsed());
                    let buffer = pointer_images
                        .iter()
                        .find_map(|(image, buffer)| (image == &frame).then_some(buffer.clone()))
                        .unwrap_or_else(|| {
                            let buffer = MemoryRenderBuffer::from_slice(
                                &frame.pixels_rgba,
                                Fourcc::Argb8888,
                                (frame.width as i32, frame.height as i32),
                                cursor_scale as i32,
                                Transform::Normal,
                                None,
                            );
                            pointer_images.push((frame.clone(), buffer.clone()));
                            buffer
                        });
                    if current_pointer_image.as_ref() != Some(&frame) {
                        pointer_element.set_buffer(buffer);
                        *current_pointer_image = Some(frame.clone());
                    }
                    (
                        (frame.xhot / cursor_scale) as i32,
                        (frame.yhot / cursor_scale) as i32,
                    )
                        .into()
                };

                pointer_element.set_status(effective_cursor_status);
                // The cursor fast path recomputes this location for newer
                // pointer positions; keep the hotspot it needs in sync.
                surface.last_cursor_hotspot = hotspot;

                let cursor_location = (pointer_pos - output_geo.loc.to_f64() - hotspot.to_f64())
                    .to_physical(scale)
                    .to_i32_round();

                cursor_hotspot =
                    Some(cursor_location.to_f64() + hotspot.to_f64().to_physical(scale));
                cursor_pointer_elements.extend(
                    pointer_element.render_elements::<PointerRenderElement<GlesRenderer>>(
                        &mut *renderer,
                        cursor_location,
                        scale,
                        1.0,
                    ),
                );
            }
        }
        let cursor_elapsed_ms = cursor_started_at.elapsed().as_secs_f64() * 1000.0;
        timing.cursor_elapsed_ms = cursor_elapsed_ms;

        // Fullscreen fast path: when the topmost window is settled fullscreen
        // on this output, only overlay layers and the raw client surface are
        // rendered (Hyprland-style stacking: fullscreen above Top, below
        // Overlay). Keep this separate from the direct-scanout decision below:
        // a notification/OSD overlay must not unfullscreen the window, but it
        // must temporarily force compositing and synced flips until it goes
        // away. Only a plan that shows the output's own window stack has one.
        //
        // The fullscreen fast path is unsafe on an HDR10 output because it
        // renders the client as a BARE surface tree (`window::surface_elements`,
        // a plain `WaylandSurfaceRenderElement`) instead of going through
        // `clipped_surface_elements`, which is the only path that carries the
        // surface's `image_description` into the shader's `src_transfer`
        // uniform. The tag is silently dropped.
        //
        // On an SDR output that costs nothing: untagged and sRGB-tagged content
        // decode identically. On HDR10 it is actively destructive. ShojiWM
        // advertises PQ/BT.2020 through `wp_color_manager_v1` as soon as any
        // output sets `hdr: true` (see `hdr_experiment_enabled`), so a client
        // that asks — mpv with `target-colorspace-hint`, which is its default —
        // hands over genuine PQ pixels. Losing the tag makes the HDR pipeline
        // decode them as sRGB and re-encode: measured 9/9/2026 on a 4K HDR
        // remux, shadows came out 2.4x too bright and a frame graded to
        // 133 cd/m2 emerged at 46, which reads as washed out with grain in the
        // darks.
        //
        // Skipping the fast path here costs nothing real. Its entire purpose is
        // to collapse the frame to one scanout-capable element, and HDR outputs
        // set `FrameFlags::empty()` before `render_frame` (nothing may bypass
        // the PQ encode pass), so plane promotion cannot happen on them at all.
        //
        // The stacking stays, though: the window still hides Top, the lower
        // layers and the windows under it, it is just drawn through the normal
        // path instead of as a bare surface. Input hit-testing follows the
        // same stacking on every output (`output_has_topmost_fullscreen_window`);
        // without it the bar showed over a fullscreen game while clicks went to
        // the game.
        let fullscreen_stack_window = if composition_plan.has_default_windows() {
            fullscreen_scanout_window(
                space,
                window_decorations,
                &windows_top_to_bottom,
                closing_snapshots_on_output(&closing_snapshots, output.name().as_str(), output_geo),
                &output,
                output_geo,
                scale,
            )
        } else {
            None
        };
        let fullscreen_above_top = composition_plan.has_default_windows()
            && fullscreen_window_above_top(
                space,
                window_decorations,
                &windows_top_to_bottom,
                output.name().as_str(),
                output_geo,
            )
            .is_some();
        let fullscreen_window = fullscreen_stack_window.clone().filter(|_| !output_encoded);
        note_fullscreen_fast_path_transition(output.name().as_str(), fullscreen_window.is_some());

        let close_debug = crate::env_flag!("SHOJI_CLOSE_DEBUG");
        if close_debug && !closing_window_snapshots.is_empty() {
            tracing::info!(
                output = %output.name(),
                closing_count = closing_window_snapshots.len(),
                closing_ids = ?closing_window_snapshots.keys().collect::<Vec<_>>(),
                "close debug: closing snapshots active"
            );
        }
        let mut composition_windows = std::collections::HashSet::new();
        let mut composition_targets = state
            .composition_targets
            .remove(output.name().as_str())
            .unwrap_or_default();
        let mut scene = TtyScene {
            renderer: &mut *renderer,
            output: &output,
            space,
            window_decorations,
            windows_ready_for_decoration,
            live_window_snapshots,
            live_window_snapshot_trackers,
            complete_window_snapshots,
            complete_window_snapshot_trackers,
            closing_window_snapshots,
            closing_snapshots: &closing_snapshots,
            snapshot_dirty_window_ids,
            transform_snapshot_window_ids,
            state: TtySceneState {
                window_commit_times: &state.window_commit_times,
                window_source_damage: &state.window_source_damage,
                lower_layer_source_damage: &state.lower_layer_source_damage,
                upper_layer_source_damage: &state.upper_layer_source_damage,
                configured_background_effect: &state.configured_background_effect,
                configured_layer_effects: &state.configured_layer_effects,
                configured_popup_effects: &state.configured_popup_effects,
                configured_popup_surface_policies: &state.configured_popup_surface_policies,
                layer_backdrop_cache: &mut state.layer_backdrop_cache,
                layer_framebuffer_effect_states: &mut state.layer_framebuffer_effect_states,
                layer_effect_cache: &mut state.layer_effect_cache,
                popup_effect_cache: &mut state.popup_effect_cache,
                popup_framebuffer_effect_states: &mut state.popup_framebuffer_effect_states,
            },
            windows_top_to_bottom: &windows_top_to_bottom,
            all_windows_top_to_bottom: &composition_all_windows,
            fullscreen_window: fullscreen_window.as_ref(),
            fullscreen_stack_window: fullscreen_stack_window.as_ref(),
            fullscreen_above_top,
            extra_damage: &mut extra_damage,
            newly_ready_initial_focus_window_ids: &mut newly_ready_initial_focus_window_ids,
            composition_windows: &mut composition_windows,
            scope_caches: &mut state.composition_scope_caches,
            stats: TtyWindowLoopStats::default(),
            spike_threshold_ms,
            close_debug,
        };
        let scene_context = crate::backend::composition::SceneContext {
            output_geo,
            scale,
            primary: true,
            scope: output.name(),
        };
        let built = crate::backend::composition::Builder::new(&composition_plan, &output.name())
            .build(&mut scene, &mut composition_targets, &scene_context);
        let stats = std::mem::take(&mut scene.stats);
        drop(scene);
        state
            .composition_targets
            .insert(output.name(), composition_targets);
        state.composition_scope_caches.retain_scopes(
            output.name().as_str(),
            &composition_plan,
            window_decorations,
        );
        if composition_windows.is_empty() {
            state.composition_windows.remove(output.name().as_str());
        } else {
            state
                .composition_windows
                .insert(output.name(), composition_windows);
        }
        let mut built = built?;
        for snapshot in live_window_snapshots
            .values()
            .chain(complete_window_snapshots.values())
        {
            built.presentation.add_snapshot(snapshot);
        }
        let frame_had_transform_snapshot_damage = stats.frame_had_transform_snapshot_damage;
        let frame_transform_snapshot_window_count = stats.frame_transform_snapshot_window_count;
        let frame_snapshot_damage_window_count = stats.frame_snapshot_damage_window_count;
        timing.upper_layers_elapsed_ms = stats.upper_layers_elapsed_ms;
        timing.closing_snapshots_elapsed_ms = stats.closing_snapshots_elapsed_ms;
        timing.lower_layers_elapsed_ms = stats.lower_layers_elapsed_ms;
        timing.transform_snapshot_window_count = frame_transform_snapshot_window_count;
        timing.snapshot_capture_count = stats.snapshot_capture_count;
        timing.window_loop_elapsed_ms = stats.window_loop_elapsed_ms;
        timing.snapshot_capture_elapsed_ms = stats.snapshot_capture_elapsed_ms;
        timing.max_window_elapsed_ms = stats.max_window_elapsed_ms;
        timing.max_window_id = stats.max_window_id;
        let scene_elements = built.elements;
        let composition_presentation = built.presentation;
        let mut overlay_below_layers = built.below_layers;
        let fullscreen_overlay_visible = fullscreen_window.is_some()
            && (built.covers_fullscreen || crate::backend::overlay::has_output(&output.name()));

        let mut content_elements: Vec<TtyRenderElements> = Vec::new();
        // Synthetic DamageOnly elements force the OutputDamageTracker to repaint
        // regions (decorations, manual invalidation). During the fullscreen fast
        // path they are actively harmful: the fullscreen surface occludes every
        // region they target, but as non-scanout elements stacked above the
        // client surface they knock it off the primary plane. Worse, scanning
        // out skips the swapchain render, which feeds back as fresh decoration
        // damage the next frame — so the damage element reappears every other
        // frame and direct scanout flaps engaged/disengaged at ~30 Hz. The
        // client surface carries its own damage for smithay's tracker, so
        // dropping these here is safe and keeps scanout steady.
        if fullscreen_window.is_none() {
            content_elements.extend(
                damage::elements_for_output(extra_damage.rects(), output_geo)
                    .into_iter()
                    .map(TtyRenderElements::Damage),
            );
        }
        overlay_below_layers += content_elements.len();
        content_elements.extend(scene_elements);
        // What this frame repaints: the elements the frame is drawn from, before the
        // overlays above them (the blink itself among them) are added.
        let damage_profile_started_at = Instant::now();
        let captured_blink_damage = if should_capture_blink {
            timescope::scope!("tty damage profile");
            match surface
                .blink_damage_tracker
                .damage_output(1, &content_elements)
            {
                Ok((damage, _)) => damage.cloned(),
                Err(_) => None,
            }
        } else {
            None
        };
        timing.damage_profile_elapsed_ms =
            damage_profile_started_at.elapsed().as_secs_f64() * 1000.0;
        let live_locker = session_lock_surface_for_output
            .as_ref()
            .is_some_and(crate::backend::lock_scene::locker_ready);
        if state.session_lock_active {
            content_elements = if live_locker {
                crate::backend::lock_scene::background_elements(
                    &mut *renderer,
                    space,
                    window_decorations,
                    &output,
                    scale,
                )
                .into_iter()
                .map(TtyRenderElements::Window)
                .collect()
            } else {
                Vec::new()
            };
        }

        let cursor_status_for_log = config_cursor_override
            .map(crate::cursor::CursorOverride::status)
            .or_else(|| cursor_override.map(CursorImageStatus::Named))
            .unwrap_or_else(|| cursor_status.clone());
        // Capture paths receive content_for_capture (everything but cursor)
        // and cursor_elements separately so they can honour the client's
        // cursor-visibility preference. The normal render to DRM still
        // composites them together below.
        let mut content_for_capture: Vec<TtyRenderElements> = Vec::new();
        content_for_capture.extend(
            damage_blink::elements_for_output(&blink_visible, output_geo, scale)
                .into_iter()
                .map(TtyRenderElements::Blink),
        );
        if let Some(lock_surface) = session_lock_surface_for_output.as_ref() {
            content_for_capture.extend(
                crate::backend::window::lock_surface_elements(
                    &mut *renderer,
                    lock_surface,
                    scale,
                    1.0,
                )
                .into_iter()
                .map(TtyRenderElements::Window),
            );
        }
        overlay_below_layers += content_for_capture.len();
        // Locked content contains only explicitly selected roots. A dead
        // locker leaves both the background and unlock overlays hidden.
        content_for_capture.extend(content_elements);
        if !state.session_lock_active || live_locker {
            state.output_overlays.render(
                &mut *renderer,
                &output,
                (output_geo.size.w, output_geo.size.h),
                scale,
                &mut content_for_capture,
                if state.session_lock_active {
                    0
                } else {
                    overlay_below_layers
                },
                TtyRenderElements::Snapshot,
            );
        }
        if !state.session_lock_active {
            // Drag views: above everything but the cursor.
            let drag_elements = crate::backend::dnd::drag_elements(
                &mut *renderer,
                &mut state.dnd,
                &output,
                output_geo,
                scale,
                pointer_pos,
            );
            content_for_capture.splice(
                0..0,
                drag_elements.into_iter().map(|element| match element {
                    crate::backend::dnd::DragElement::Texture(element) => {
                        TtyRenderElements::TransformedSnapshot(element)
                    }
                    crate::backend::dnd::DragElement::Backdrop(element) => {
                        TtyRenderElements::TransformedDecoration(element)
                    }
                }),
            );
        }
        // The element count for diagnostics — final elements is built below
        // after capture has run against the by-reference slices.
        timing.render_element_count = cursor_pointer_elements.len() + content_for_capture.len();

        trace!(
            ?node,
            ?crtc,
            output = %output.name(),
            window_count,
            render_element_count = timing.render_element_count,
            cursor_status = ?cursor_status_for_log,
            "rendering tty surface"
        );

        // Phase 5b-iii / 5f: drain toplevel captures first while we still
        // have the raw cursor PointerRenderElement Vec (those need window-
        // local translation that we can't apply after wrapping into
        // TtyRenderElements::Cursor).
        let presented = start_time.elapsed();
        {
            timescope::scope!("tty toplevel image capture");
            crate::backend::image_copy_capture_render::process_image_copy_capture_for_toplevels(
                image_copy_capture_pending,
                space,
                &mut *renderer,
                &cursor_pointer_elements,
                presented,
            );
            crate::backend::image_copy_capture_render::process_hyprland_toplevel_exports(
                hyprland_toplevel_export_state,
                space,
                &mut *renderer,
                &cursor_pointer_elements,
                presented,
            );
        }

        // Now wrap cursor elements into the unified TtyRenderElements list
        // used by the output capture paths and the DRM render.
        let transformed_cursor = match (state.config_cursor_transform, cursor_hotspot) {
            (Some(transform), Some(hotspot)) => state
                .cursor_transform_caches
                .entry(output.name())
                .or_default()
                .render(
                    &mut *renderer,
                    &cursor_pointer_elements,
                    scale,
                    hotspot,
                    &transform,
                )
                .unwrap_or_else(|err| {
                    warn!(output = %output.name(), ?err, "cursor transform: drawing it untransformed");
                    None
                }),
            _ => None,
        };
        let cursor_elements: Vec<TtyRenderElements> = match transformed_cursor {
            Some(element) => vec![TtyRenderElements::TransformedCursor(element)],
            None => cursor_pointer_elements
                .into_iter()
                .map(TtyRenderElements::Cursor)
                .collect(),
        };
        let cursor_visible = !cursor_elements.is_empty();

        let capture_pending = screencopy_state.has_screencopy_for_output(&output)
            || crate::backend::image_copy_capture_render::has_pending_output_capture(
                image_copy_capture_pending,
                &output,
            );
        let use_capture_mirror = capture_mirror_wanted(
            capture_pending,
            state
                .output_capture_mirrors
                .get(output.name().as_str())
                .map(|mirror| mirror.last_capture_at),
            Instant::now(),
        );
        let mut mirrored_capture_content = None;
        let mut mirrored_display_content = None;
        let mut mirrored_render_states = None;
        if use_capture_mirror {
            timescope::scope!("tty capture mirror");
            let output_name = output.name();
            let mut mirror = state.output_capture_mirrors.remove(&output_name);
            match render_output_capture_mirror(
                &mut *renderer,
                &mut mirror,
                &output,
                &content_for_capture,
                state.clear_color,
                capture_pending,
            ) {
                Ok(Some((capture_element, display_element, render_states))) => {
                    mirrored_capture_content = Some(vec![capture_element]);
                    mirrored_display_content = Some(vec![display_element]);
                    mirrored_render_states = Some(render_states);
                    if let Some(mirror) = mirror {
                        state.output_capture_mirrors.insert(output_name, mirror);
                    }
                }
                Ok(None) => {
                    if let Some(mirror) = mirror {
                        state.output_capture_mirrors.insert(output_name, mirror);
                    }
                }
                Err(err) => {
                    warn!(
                        output = %output.name(),
                        ?err,
                        "screencopy mirror: falling back to direct content render"
                    );
                }
            }
        } else {
            state.output_capture_mirrors.remove(output.name().as_str());
        }
        let capture_content_for_output = mirrored_capture_content
            .as_deref()
            .unwrap_or(content_for_capture.as_slice());

        {
            timescope::scope!("tty screencopy output");
            capture_waits_for_next_vblank =
                crate::backend::screencopy_render::process_screencopy_queue_for_output(
                    screencopy_state,
                    loop_handle,
                    &mut *renderer,
                    &output,
                    capture_content_for_output,
                    &cursor_elements,
                    Some(frame_target),
                );
        }
        // Phase 5b-ii: serve ext-image-copy-capture-v1 frames for this output
        // alongside the existing wlr-screencopy queue.
        {
            timescope::scope!("tty output image capture");
            crate::backend::image_copy_capture_render::process_image_copy_capture_for_output(
                image_copy_capture_pending,
                &mut *renderer,
                &output,
                capture_content_for_output,
                &cursor_elements,
                presented,
            );
        }

        // FPS overlay: pre-rasterized glyph buffers composed at the top-left
        // of this output. Built before render_frame so it sits in the
        // top-most position (smithay treats index 0 as front-most).
        let error_text_elements: Vec<TtyRenderElements> =
            crate::config_error::text_elements_for_output(
                &mut *renderer,
                text_rasterizer,
                config_error_report.as_ref(),
                output_geo,
                scale,
            )
            .unwrap_or_default()
            .into_iter()
            .map(TtyRenderElements::Text)
            .collect();
        let error_background_elements: Vec<TtyRenderElements> =
            crate::config_error::background_elements_for_output(
                config_error_report.as_ref(),
                output_geo,
                scale,
            )
            .into_iter()
            .map(TtyRenderElements::Blink)
            .collect();
        let fps_overlay_elements: Vec<TtyRenderElements> = fps_counter
            .render_elements(&mut *renderer, output.name().as_str(), output_geo, scale)
            .into_iter()
            .map(TtyRenderElements::Text)
            .collect();

        // After capture has run against the cursor / content slices by
        // reference, move them into a single element list for the DRM render.
        let mut elements: Vec<TtyRenderElements> = Vec::with_capacity(
            error_text_elements.len()
                + error_background_elements.len()
                + fps_overlay_elements.len()
                + cursor_elements.len()
                + content_for_capture.len(),
        );
        elements.extend(error_text_elements);
        elements.extend(error_background_elements);
        elements.extend(fps_overlay_elements);
        elements.extend(cursor_elements);
        if let Some(mirrored_display_content) = mirrored_display_content {
            elements.extend(mirrored_display_content);
        } else {
            elements.extend(content_for_capture);
        }

        // HDR10 outputs composite the element list into the fp16
        // intermediate, and the DRM pass renders a single PQ-encode element
        // instead: anything drawn outside the encode pass would end up
        // sRGB-encoded inside a PQ signal. SDR outputs with a monitor ICC
        // profile do the same with the profile's LUT. The one exception is the
        // cursor, which is encoded on the CPU (`hdr_cursor`) and kept out of
        // the composite so it can go on the cursor plane.
        let mut hdr_encode_active = false;
        let mut hdr_hardware_cursor = false;
        let mut hdr_stage1_states = None;
        let output_encoding = match state
            .output_color
            .get(output.name().as_str())
            .map(|color| color.mode)
        {
            Some(crate::color::OutputColorMode::Hdr10 {
                max_display_luminance,
                sdr_white_luminance,
                sdr_primaries,
                ..
            }) => Some((
                crate::backend::hdr_pipeline::OutputEncoding::Pq(
                    crate::backend::hdr_pipeline::EncodeParams::new(
                        sdr_white_luminance,
                        max_display_luminance,
                        sdr_primaries,
                    ),
                ),
                Fourcc::Abgr16161616f,
            )),
            _ => output_icc.map(|lut| {
                // fp16 keeps the composite from being quantized to 8 bits
                // before the profile reshapes it; HDR implies it is there.
                let format = if intermediate_fp16 {
                    Fourcc::Abgr16161616f
                } else {
                    Fourcc::Abgr8888
                };
                (
                    crate::backend::hdr_pipeline::OutputEncoding::Icc(lut),
                    format,
                )
            }),
        };
        if let Some((encoding, intermediate_format)) = output_encoding {
            let output_name = output.name();
            // A cross-GPU output gets its frame as one texture from the render
            // GPU and cannot use planes of its own; it keeps the software cursor.
            let hdr_cursor_elements =
                if surface.cross_gpu.is_none() && hdr_hardware_cursor_enabled() {
                    let cursor = elements
                        .iter()
                        .filter_map(|element| match element {
                            TtyRenderElements::Cursor(cursor) => Some(cursor),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    state
                        .hdr_cursor_caches
                        .entry(output_name.clone())
                        .or_default()
                        .convert(&mut *renderer, &cursor, scale, &encoding)
                } else {
                    None
                };
            if hdr_cursor_elements.is_some() {
                elements.retain(|element| !matches!(element, TtyRenderElements::Cursor(_)));
            }
            let mut pipeline = state.hdr_pipelines.remove(&output_name);
            // The scene's renderer, i.e. the render GPU's for a cross-GPU output:
            // the element textures live there.
            match crate::backend::hdr_pipeline::render_hdr_pipeline(
                &mut *renderer,
                &mut pipeline,
                &output,
                &elements,
                state.clear_color,
                encoding,
                intermediate_format,
            ) {
                Ok(Some((encode_element, stage1_states))) => {
                    elements = hdr_cursor_elements
                        .into_iter()
                        .flatten()
                        .map(TtyRenderElements::HdrCursor)
                        .collect();
                    hdr_hardware_cursor = !elements.is_empty();
                    elements.push(TtyRenderElements::HdrEncode(encode_element));
                    hdr_encode_active = true;
                    // Stage 1 saw the real element list; the DRM pass will not.
                    // Keep its states so the client surfaces below still count
                    // as presented on this output.
                    hdr_stage1_states = Some(stage1_states);
                }
                Ok(None) => {}
                Err(err) => {
                    // Fall through with the raw element list: the frame shows
                    // unconverted colors but stays visible.
                    warn!(
                        output = %output_name,
                        ?err,
                        "output encode pipeline failed; rendering unencoded frame"
                    );
                }
            }
            if let Some(pipeline) = pipeline {
                state.hdr_pipelines.insert(output_name, pipeline);
            }
        } else {
            state.hdr_pipelines.remove(output.name().as_str());
            state.hdr_cursor_caches.remove(output.name().as_str());
        }

        let fullscreen_scanout_candidate = if fullscreen_overlay_visible {
            None
        } else {
            fullscreen_window.as_ref()
        };

        // Direct scanout only kicks in if the CRTC background (clear color) is
        // black/transparent OR the topmost element reports itself opaque and
        // spans the output (smithay DrmCompositor::render_frame). Many clients
        // (Chrome, Minecraft) never set a wl_surface opaque region, so the
        // opaque check fails and the non-black desktop clear color blocks the
        // primary-plane promotion. During the fullscreen fast path the window
        // covers the whole output, so the clear color is never visible — swap
        // in black there to satisfy the easy scanout path.
        let frame_clear_color: [f32; 4] = if fullscreen_window.is_some() {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            state.clear_color
        };
        // An async page flip may only touch the primary plane; changing the cursor plane in the
        // same commit is rejected by the kernel. Match Hyprland's policy and block tearing while
        // a cursor is visible, allowing the hardware cursor to update independently at the output
        // refresh rate. Fullscreen games normally hide/lock the pointer, so their frames still use
        // direct scanout with async flips.
        let tearing_forced = tearing_force_enabled();
        let fullscreen_window_id = fullscreen_scanout_candidate
            .and_then(|window| window_decorations.get(window))
            .map(|decoration| decoration.snapshot.id.clone());
        let fullscreen_root_element_id = fullscreen_scanout_candidate.and_then(|window| {
            window
                .toplevel()
                .map(|toplevel| Id::from_wayland_resource(toplevel.wl_surface()))
                .or_else(|| {
                    window
                        .x11_surface()
                        .and_then(|surface| surface.wl_surface())
                        .map(|surface| Id::from_wayland_resource(&surface))
                })
        });
        // Tearing only ever happens for the fullscreen direct-scanout window with the pointer
        // hidden (an async flip may not touch the cursor plane). Within that gate the per-window
        // `allowTearing` config prop is the source of truth (Model B): when the config sets it we
        // honor that value directly; when it leaves it unset we fall back to the client's
        // `wp_tearing_control` hint. Driving the decision from config (rather than requiring the
        // client hint) lets X11/Xwayland games — which never send `wp_tearing_control` — tear too.
        // `SHOJI_FORCE_TEARING` still forces it on for testing.
        let should_tear = surface.supports_async_flip
            && !cursor_visible
            && fullscreen_scanout_candidate.is_some_and(|window| {
                if tearing_forced {
                    return true;
                }
                window_decorations
                    .get(window)
                    .and_then(|decoration| decoration.managed_window.allow_tearing)
                    .unwrap_or_else(|| {
                        window
                            .toplevel()
                            .map(|toplevel| toplevel.wl_surface())
                            .is_some_and(crate::protocols::tearing_control::surface_prefers_tearing)
                    })
            });
        surface.tearing_active = should_tear;
        surface.fullscreen_fast_path_active = fullscreen_scanout_candidate.is_some();
        let mut frame_flags = TTY_FRAME_FLAGS;
        if overlay_planes_disabled() {
            frame_flags = frame_flags.difference(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
        }
        // A cross-GPU frame is composited on the render GPU already: the one buffer the
        // output's GPU scans out is ours, never a client's, so the setting would only add a copy.
        if cross_gpu_scanout_renderer.is_none() || surface.cross_gpu.is_none() {
            frame_flags = with_direct_scanout_setting(
                frame_flags,
                state.runtime_output_configs.get(output.name().as_str()),
            );
        }
        if fullscreen_overlay_visible {
            frame_flags = frame_flags.difference(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY);
        }
        if should_tear {
            frame_flags = frame_flags.difference(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
        }
        if hdr_encode_active {
            // Nothing may bypass the encode pass: direct scanout or plane
            // promotion would put unconverted pixels straight into the signal.
            // Only the cursor plane stays, and only for a cursor encoded
            // already.
            frame_flags = if hdr_hardware_cursor {
                frame_flags.intersection(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT)
            } else {
                FrameFlags::empty()
            };
        }
        // Keep every real damage frame asynchronous for the whole tearing period. In
        // particular, a visible software-cursor update must not fall back to a synced flip:
        // alternating async game frames with vblank-bound cursor frames produces visibly uneven
        // cursor motion even when both the game and the output are otherwise running fast.
        let mut fullscreen_root_buffer_details = None;
        let render_frame_result: Result<TtyRenderFrameResult, Box<dyn std::error::Error>> =
            match &mut surface.target {
                SurfaceTarget::Headless(headless) => {
                    timescope::scope!("tty render_frame headless");
                    headless.render_frame(&output, &elements)
                }
                SurfaceTarget::Drm(drm_output) => {
                    if let Some(scanout_renderer) = cross_gpu_scanout_renderer
                        && let Some(target) = surface.cross_gpu.as_mut()
                    {
                        timescope::scope!("tty render_frame cross-gpu");
                        render_cross_gpu_frame(
                            target,
                            renderer,
                            scanout_renderer,
                            drm_output,
                            &output,
                            &elements,
                            frame_clear_color.into(),
                            frame_flags,
                        )
                    } else {
                        timescope::scope!("tty render_frame");
                        crate::backend::shader_effect::with_gpu_timing_renderer_span(
                            &mut *renderer,
                            "tty-render-frame",
                            (output_geo.size.w, output_geo.size.h),
                            |renderer| {
                                if direct_scanout_debug_enabled()
                                    && let Some(root_id) = fullscreen_root_element_id.as_ref()
                                    && let Some(element) =
                                        elements.iter().find(|element| element.id() == root_id)
                                {
                                    let src = element.src();
                                    let geometry = element.geometry(scale);
                                    let transform = element.transform();
                                    let storage = describe_underlying_storage(
                                        element.underlying_storage(renderer),
                                    );
                                    fullscreen_root_buffer_details = Some(format!(
                                        "element={} id={:?} src={src:?} geometry={geometry:?} \
                         transform={transform:?} storage=[{storage}]",
                                        tty_render_element_name(element),
                                        element.id(),
                                    ));
                                }
                                if crate::backend::shader_effect::gpu_element_timing_debug_enabled()
                                {
                                    let profiled_elements = elements
                                        .iter()
                                        .map(ProfiledTtyRenderElement::new)
                                        .collect::<Vec<_>>();
                                    drm_output
                                        .render_frame(
                                            renderer,
                                            &profiled_elements,
                                            frame_clear_color,
                                            frame_flags,
                                        )
                                        .map(|result| {
                                            // NVIDIA: IN_FENCE_FD is broken on nvidia-drm (see
                                            // https://github.com/NVIDIA/open-gpu-kernel-modules/issues/622),
                                            // so smithay cannot attach a fence to the atomic commit. When
                                            // needs_sync() is true the page flip would be submitted before
                                            // the GPU finishes rendering, causing the display to scan out a
                                            // partially-rendered buffer and producing visible microstutter
                                            // during scroll/animation. Block on the swapchain sync point
                                            // manually before queue_frame commits the flip.
                                            if result.needs_sync()
                                                && let PrimaryPlaneElement::Swapchain(ref element) =
                                                    result.primary_element
                                            {
                                                let _ = element.sync.wait();
                                            }
                                            let primary_scanout = matches!(
                                                result.primary_element,
                                                PrimaryPlaneElement::Element(_)
                                            );
                                            let primary_plane_kind = match &result.primary_element {
                                                PrimaryPlaneElement::Element(_) => "element",
                                                PrimaryPlaneElement::Swapchain(_) => "swapchain",
                                            };
                                            let overlay_details = if direct_scanout_debug_enabled()
                                            {
                                                result
                                                    .overlay_elements
                                                    .iter()
                                                    .map(|element| {
                                                        format!(
                                                            "id={:?} geo={:?} alpha={:.3}",
                                                            element.id(),
                                                            element.geometry(scale),
                                                            element.alpha(),
                                                        )
                                                    })
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            };
                                            TtyRenderFrameResult {
                                                is_empty: result.is_empty,
                                                primary_scanout,
                                                primary_plane_kind,
                                                overlay_plane_count: result.overlay_elements.len(),
                                                overlay_details,
                                                cursor_plane_assigned: result
                                                    .cursor_element
                                                    .is_some(),
                                                states: result.states,
                                                cross_gpu_pending: None,
                                            }
                                        })
                                } else {
                                    drm_output
                                        .render_frame(
                                            renderer,
                                            &elements,
                                            frame_clear_color,
                                            frame_flags,
                                        )
                                        .map(|result| {
                                            // NVIDIA: IN_FENCE_FD is broken on nvidia-drm (see
                                            // https://github.com/NVIDIA/open-gpu-kernel-modules/issues/622),
                                            // so smithay cannot attach a fence to the atomic commit. When
                                            // needs_sync() is true the page flip would be submitted before
                                            // the GPU finishes rendering, causing the display to scan out a
                                            // partially-rendered buffer and producing visible microstutter
                                            // during scroll/animation. Block on the swapchain sync point
                                            // manually before queue_frame commits the flip.
                                            if result.needs_sync()
                                                && let PrimaryPlaneElement::Swapchain(ref element) =
                                                    result.primary_element
                                            {
                                                let _ = element.sync.wait();
                                            }
                                            let primary_scanout = matches!(
                                                result.primary_element,
                                                PrimaryPlaneElement::Element(_)
                                            );
                                            let primary_plane_kind = match &result.primary_element {
                                                PrimaryPlaneElement::Element(_) => "element",
                                                PrimaryPlaneElement::Swapchain(_) => "swapchain",
                                            };
                                            let overlay_details = if direct_scanout_debug_enabled()
                                            {
                                                result
                                                    .overlay_elements
                                                    .iter()
                                                    .map(|element| {
                                                        format!(
                                                            "id={:?} geo={:?} alpha={:.3}",
                                                            element.id(),
                                                            element.geometry(scale),
                                                            element.alpha(),
                                                        )
                                                    })
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            };
                                            TtyRenderFrameResult {
                                                is_empty: result.is_empty,
                                                primary_scanout,
                                                primary_plane_kind,
                                                overlay_plane_count: result.overlay_elements.len(),
                                                overlay_details,
                                                cursor_plane_assigned: result
                                                    .cursor_element
                                                    .is_some(),
                                                states: result.states,
                                                cross_gpu_pending: None,
                                            }
                                        })
                                }
                            },
                        )
                        .map_err(Into::into)
                    }
                }
            };
        let mut result = match render_frame_result {
            Ok(result) => result,
            Err(err) => {
                if error_chain_has_drm_test_failed(err.as_ref())
                    || error_chain_has_rejected_commit(err.as_ref())
                    || error_chain_has_busy_commit(err.as_ref())
                {
                    warn!(
                        output = %output.name(),
                        ?err,
                        "tty render_frame was rejected by the kernel; requesting surface reset",
                    );
                    return Ok(RenderSurfaceOutcome::CommitFailed);
                }
                return Err(err);
            }
        };
        fps_counter.record_present(output.name().as_str());
        if !result.is_empty {
            // Submitted (now or deferred): hold until `frame_finish`. An empty frame is not
            // flipped, so nothing waits on it; the previous hold, if any, stays as it is.
            if rendering_ahead {
                surface.ahead_held_client_buffers = held_client_buffers;
            } else {
                surface.held_client_buffers = held_client_buffers;
            }
        }
        surface.cursor_on_plane = result.cursor_plane_assigned;
        if direct_scanout_debug_enabled() {
            note_overlay_plane_transition(
                output.name().as_str(),
                result.overlay_plane_count,
                &result.overlay_details,
            );
            note_cursor_plane_transition(output.name().as_str(), result.cursor_plane_assigned);
        }
        note_direct_scanout_transition(
            output.name().as_str(),
            result.primary_scanout,
            fullscreen_scanout_candidate.is_some(),
            fullscreen_root_buffer_details.as_deref(),
        );
        if direct_scanout_debug_enabled()
            && fullscreen_scanout_candidate.is_some()
            && direct_scanout_debug_log_allowed(output.name().as_str())
        {
            let mut zero_copy_count = 0usize;
            let mut rendered_count = 0usize;
            let mut skipped_count = 0usize;
            let mut format_unsupported_count = 0usize;
            let mut scanout_failed_count = 0usize;
            for state in result.states.states.values() {
                match state.presentation_state {
                    RenderElementPresentationState::ZeroCopy => zero_copy_count += 1,
                    RenderElementPresentationState::Skipped => skipped_count += 1,
                    RenderElementPresentationState::Rendering { reason } => {
                        rendered_count += 1;
                        match reason {
                            Some(RenderingReason::FormatUnsupported) => {
                                format_unsupported_count += 1
                            }
                            Some(RenderingReason::ScanoutFailed) => scanout_failed_count += 1,
                            None => {}
                        }
                    }
                }
            }
            let fullscreen_root_state = fullscreen_root_element_id
                .as_ref()
                .and_then(|id| result.states.states.get(id))
                .map(|state| format!("{:?}", state));
            let element_details = elements
                .iter()
                .enumerate()
                .map(|(index, element)| {
                    let element_state = result.states.states.get(element.id());
                    format!(
                        "#{index}:{} id={:?} kind={:?} src={:?} geo={:?} transform={:?} \
                         alpha={:.3} opaque={:?} state={:?}",
                        tty_render_element_name(element),
                        element.id(),
                        element.kind(),
                        element.src(),
                        element.geometry(scale),
                        element.transform(),
                        element.alpha(),
                        element.opaque_regions(scale),
                        element_state,
                    )
                })
                .collect::<Vec<_>>();
            info!(
                output = %output.name(),
                fullscreen_window_id,
                should_tear,
                result_is_empty = result.is_empty,
                primary_scanout = result.primary_scanout,
                primary_plane_kind = result.primary_plane_kind,
                overlay_plane_count = result.overlay_plane_count,
                cursor_plane_assigned = result.cursor_plane_assigned,
                element_count = elements.len(),
                zero_copy_count,
                rendered_count,
                skipped_count,
                format_unsupported_count,
                scanout_failed_count,
                fullscreen_root_element_id = ?fullscreen_root_element_id,
                fullscreen_root_state,
                fullscreen_root_buffer_details,
                element_details = ?element_details,
                "direct scanout debug: fullscreen frame result"
            );
        }
        if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG")
            && (frame_transform_snapshot_window_count > 0 || frame_had_transform_snapshot_damage)
        {
            tracing::info!(
                output = %output.name(),
                frame_transform_snapshot_window_count,
                frame_snapshot_damage_window_count,
                frame_had_transform_snapshot_damage,
                extra_damage_count = extra_damage.len(),
                result_is_empty = result.is_empty,
                "transform snapshot tty render result"
            );
        }
        let render_elapsed = render_started_at.elapsed();
        let total_cpu_elapsed = frame_started_at.elapsed();
        timing.result_is_empty = result.is_empty;
        timing.render_elapsed_ms = render_elapsed.as_secs_f64() * 1000.0;
        timing.total_cpu_elapsed_ms = total_cpu_elapsed.as_secs_f64() * 1000.0;
        if has_visible_x11_chrome && browser_cpu_debug_allowed(output.name().as_str()) {
            info!(
                output = %output.name(),
                result_is_empty = result.is_empty,
                window_count,
                render_element_count = timing.render_element_count,
                decoration_refresh_elapsed_ms,
                layer_effects_elapsed_ms,
                upper_layers_elapsed_ms = timing.upper_layers_elapsed_ms,
                closing_snapshots_elapsed_ms = timing.closing_snapshots_elapsed_ms,
                window_loop_elapsed_ms = timing.window_loop_elapsed_ms,
                lower_layers_elapsed_ms = timing.lower_layers_elapsed_ms,
                damage_profile_elapsed_ms = timing.damage_profile_elapsed_ms,
                render_elapsed_ms = timing.render_elapsed_ms,
                total_cpu_elapsed_ms = timing.total_cpu_elapsed_ms,
                snapshot_capture_elapsed_ms = timing.snapshot_capture_elapsed_ms,
                frame_transform_snapshot_window_count,
                frame_snapshot_damage_window_count,
                frame_had_transform_snapshot_damage,
                pending_decoration_damage_count = state.pending_decoration_damage.len(),
                window_source_damage_count = state.window_source_damage.len(),
                transform_snapshot_window_ids_count = state.transform_snapshot_window_ids.len(),
                "browser cpu: tty frame summary"
            );
        }
        surface.estimated_render_duration =
            blend_render_duration(surface.estimated_render_duration, render_elapsed);
        // The capture mirror and the HDR encode pass both replace the whole
        // element list with ONE synthetic element, so `result.states` names that
        // element and no client `wl_surface` at all. Merge back the states each
        // pass captured before it collapsed the list.
        //
        // This is not cosmetic. `update_primary_scanout_output` below is called
        // unconditionally, so a surface missing from these states has its
        // primary_scanout_output cleared. Combined with the 1s throttle in
        // send_frame_callbacks that silently caps the client at ~1 frame per
        // second and drops its wp_presentation feedback entirely — on an HDR
        // output that hit *every* client on the output, every frame, so a video
        // player was never told when to present and juddered. Measured 8/9/2026
        // on HDMI-A-3 with a fullscreen Discord stream.
        //
        // `result.states` is extended last so the real DRM pass still wins on
        // any id collision, exactly as it did when only the mirror merged here.
        let mut effective_render_states_storage = {
            let mut merged = mirrored_render_states;
            if let Some(hdr_states) = hdr_stage1_states {
                merged = Some(match merged {
                    Some(mut states) => {
                        states.states.extend(
                            hdr_states
                                .states
                                .iter()
                                .map(|(id, state)| (id.clone(), *state)),
                        );
                        states
                    }
                    None => hdr_states,
                });
            }
            merged.map(|mut states| {
                states.states.extend(
                    result
                        .states
                        .states
                        .iter()
                        .map(|(id, state)| (id.clone(), *state)),
                );
                states
            })
        };
        let composition_states = if state.session_lock_active {
            Default::default()
        } else {
            composition_presentation.presented_states(
                effective_render_states_storage
                    .as_ref()
                    .unwrap_or(&result.states),
            )
        };
        let source_states = if state.session_lock_active {
            Default::default()
        } else {
            composition_presentation.source_states(
                effective_render_states_storage
                    .as_ref()
                    .unwrap_or(&result.states),
            )
        };
        if !source_states.states.is_empty() {
            crate::backend::composition::merge_presented_states(
                effective_render_states_storage.get_or_insert_with(|| result.states.clone()),
                &source_states,
            );
        }
        // A transformed cursor reaches the frame as one element of its own, so
        // the client cursor surface it was drawn from counts as presented with
        // it; otherwise the surface loses this output as its primary one and
        // its frame callbacks fall to the 1s throttle.
        if let Some(cursor_states) =
            state
                .cursor_transform_caches
                .get(&output.name())
                .and_then(|cache| {
                    cache.presented_source_states(
                        effective_render_states_storage
                            .as_ref()
                            .unwrap_or(&result.states),
                    )
                })
        {
            crate::backend::composition::merge_presented_states(
                effective_render_states_storage.get_or_insert_with(|| result.states.clone()),
                &cursor_states,
            );
        }
        if let Some(targets) = state.composition_targets.get_mut(&output.name()) {
            targets.update_presentation(
                composition_states,
                effective_render_states_storage
                    .as_ref()
                    .unwrap_or(&result.states)
                    .clone(),
            );
        }
        let effective_render_states = effective_render_states_storage
            .as_ref()
            .unwrap_or(&result.states);
        // Update primary-scanout metadata unconditionally — even for no-damage frames.
        //
        // Firefox's root wl_surface commits without a buffer (pure frame-callback registration).
        // Surfaces without a buffer produce no render elements and are therefore absent from
        // result.states. Calling update_primary_scanout_output here clears those surfaces'
        // primary_scanout_output. Combined with throttle = Some(1s) in send_frame_callbacks,
        // this limits Firefox frame callbacks to ~1/second when idle, dropping its CPU from
        // ~8% to ~0.1%. (Anvil does the same: its update_primary_scanout_output call is
        // unconditional, outside the `if rendered` branch.)
        update_primary_scanout_output(
            &state.space,
            &output,
            &cursor_status_for_log,
            session_lock_surface_for_output.as_ref(),
            effective_render_states,
            window_decorations,
            &crate::presentation::WindowPrimaryOutputContext {
                composition_targets: &state.composition_targets,
                snapshot_window_ids: (!result.is_empty && !state.session_lock_active)
                    .then_some(&state.transform_snapshot_window_ids),
                restore_presented: !result.is_empty && !state.session_lock_active,
                restore_replacements: !result.is_empty && !state.session_lock_active,
            },
        );
        let select = |wl_surface: &WlSurface, _: &CompositorSurfaceData| {
            select_dmabuf_feedback(
                wl_surface,
                effective_render_states,
                &surface.dmabuf_feedback.render,
                &surface.dmabuf_feedback.scanout,
            )
        };
        for window in state.space.elements_for_output(&output) {
            if let Some(wl_surface) = smithay::wayland::seat::WaylandFocus::wl_surface(window) {
                send_dmabuf_feedback_with_popups(&wl_surface, &output, select);
            }
        }
        for layer in layer_map_for_output(&output)
            .layers()
            .filter(|layer| crate::backend::window::layer_surface_is_mapped(layer))
        {
            send_dmabuf_feedback_with_popups(layer.wl_surface(), &output, select);
        }
        if let Some(lock_surface) = session_lock_surface_for_output.as_ref() {
            send_dmabuf_feedback_tree(lock_surface.wl_surface(), &output, select);
        }
        if !result.is_empty {
            if frame_liveness_debug_enabled() {
                tracing::info!(
                    output = %output.name(),
                    result_is_empty = false,
                    frame_callback_sequence = surface.frame_callback_sequence,
                    "tty frame liveness: damage frame rendered",
                );
            }
            if crate::env_flag!("SHOJI_FRAME_THROTTLE_DEBUG") {
                tracing::info!(
                    output = %output.name(),
                    states_count = effective_render_states.states.len(),
                    states_ids = ?effective_render_states.states.keys().map(|id| format!("{:?}", id)).collect::<Vec<_>>(),
                    "tty DAMAGE frame",
                );
            }
            trace!(output = %output.name(), "queueing tty frame");
            let output_presentation_feedback = take_presentation_feedback(
                &output,
                &state.space,
                session_lock_surface_for_output.as_ref(),
                effective_render_states,
            );
            // Edge-triggered "tearing engaged/disengaged" log (kept as a normal operational
            // log; see `note_tearing_transition`).
            note_tearing_transition(output.name().as_str(), should_tear, tearing_forced);
            let queue_started_at = Instant::now();
            // Deferred submission (cursor freshness): hold the rendered frame
            // — it stays staged inside the DrmCompositor as `next_frame` —
            // until the commit deadline, so the cursor plane carries the
            // freshest pointer position when it finally flies (under VRR,
            // past the deadline, until the input that came in meanwhile is
            // handled; see `HeldSubmit`). The hold only
            // buys cursor freshness, so it is gated on the pointer actually
            // moving; a render that finishes past the deadline (or when the
            // gate is off) submits immediately below, exactly as before.
            // `frame_pending`/`WaitingForVBlank` are set for both paths, so
            // the existing throttling treats the held frame as in-flight and
            // the cursor fast path patches it instead of committing.
            // A cross-GPU frame still on the render GPU is held like a deferred one, and
            // staged and submitted by `finish_cross_gpu_frame`.
            let cross_gpu_pending = result.cross_gpu_pending.take();
            let mut deferred = false;
            if !rendering_ahead
                && cross_gpu_pending.is_none()
                && !should_tear
                && cursor_fast_path_enabled()
                && result.cursor_plane_assigned
                && state
                    .last_pointer_motion_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
            {
                let now = Duration::from(state.clock.now());
                if let Some(hold) = held_submit(surface.vrr, commit_deadline(surface, now), now) {
                    let generation = surface.deferred_submit_generation.wrapping_add(1);
                    surface.deferred_submit_generation = generation;
                    deferred = arm_held_submit(loop_handle, node, crtc, generation, hold);
                }
            }
            if rendering_ahead {
                // Staged until the flip in flight completes; `frame_finish` submits it.
                surface.ahead_submit = Some(DeferredSubmit {
                    feedback: output_presentation_feedback,
                    total_cpu_elapsed,
                    latency_render_started_at: latency_anchor
                        .map(|(anchor_mono, _, _)| anchor_mono),
                    frame_target: frame_time,
                });
            } else if deferred || cross_gpu_pending.is_some() {
                if cross_gpu_pending.is_some() {
                    surface.deferred_submit_generation =
                        surface.deferred_submit_generation.wrapping_add(1);
                }
                surface.deferred_submit = Some(DeferredSubmit {
                    feedback: output_presentation_feedback,
                    total_cpu_elapsed,
                    latency_render_started_at: latency_anchor
                        .map(|(anchor_mono, _, _)| anchor_mono),
                    frame_target: frame_time,
                });
            } else {
                // `should_tear` selects an immediate (async) page flip when the fullscreen
                // direct-scanout tearing fast path is active, and a normal vblank-synced flip
                // otherwise. See `should_tear` / the tearing fast-path block above.
                {
                    timescope::scope!("tty queue_frame");
                    let queued = match &mut surface.target {
                        SurfaceTarget::Drm(drm_output) => drm_output
                            .queue_frame_tearing(Some(output_presentation_feedback), should_tear),
                        SurfaceTarget::Headless(headless) => {
                            headless.queue_frame(output_presentation_feedback);
                            Ok(())
                        }
                    };
                    if let Err(err) = queued {
                        if error_chain_has_permission_denied(&err) {
                            warn!(
                                output = %output.name(),
                                ?err,
                                "tty queue_frame lost drm access; waiting for session resume"
                            );
                            // A permission-denied commit means DRM master is already gone,
                            // but logind's `PauseSession` has not been dispatched yet —
                            // measured ~20ms wide on resume from suspend. Until the flag
                            // flips, `run_tty_udev` still treats `UdevEvent::Changed` as a
                            // live hotplug, so a connector event landing inside that window
                            // half-applies exactly as its comment warns: the scanner records
                            // the new topology while every CRTC commit fails with EACCES, and
                            // the post-resume replay then skips the output because it is
                            // already recorded as connected. Nothing re-arms it and the panel
                            // stays dark for the rest of the session. Drop the flag where the
                            // loss is first observed so the existing deferral covers the gap;
                            // `ActivateSession` restores it.
                            *tty_session_active = false;
                            reset_surface_after_tty_pause(surface);
                            return Ok(RenderSurfaceOutcome::Skipped);
                        }
                        if error_chain_has_drm_test_failed(&err)
                            || error_chain_has_rejected_commit(&err)
                            || error_chain_has_busy_commit(&err)
                        {
                            warn!(
                                output = %output.name(),
                                ?err,
                                "tty queue_frame was rejected by the kernel; requesting surface reset",
                            );
                            return Ok(RenderSurfaceOutcome::CommitFailed);
                        }
                        return Err(Box::new(err));
                    }
                }
                if animation_gap_debug_enabled() {
                    info!(
                        output = %output.name(),
                        redraw_state_before = ?surface.redraw_state,
                        frame_pending_before = surface.frame_pending,
                        frame_callback_timer_armed = surface.frame_callback_timer_armed,
                        next_frame_target = ?surface.next_frame_target,
                        estimated_render_duration_ms =
                            surface.estimated_render_duration.as_secs_f64() * 1000.0,
                        result_is_empty = result.is_empty,
                        "animation gap: tty queue_frame submitted"
                    );
                }
                // Latency diagnostic (`SHOJI_LATENCY_TRACE`): this frame now carries every
                // pointer input that arrived before the render began. Record the
                // oldest so `frame_finish` can report how long it took to appear.
                if let Some((anchor_mono, anchor_instant, Some(input))) = latency_anchor {
                    surface.latency_in_flight = Some(LatencyInFlight {
                        input,
                        render_started_at: anchor_mono,
                        committed_at: anchor_mono + queue_started_at.duration_since(anchor_instant),
                    });
                }
                surface.queued_at = Some(queue_started_at);
                // smithay retries a rejected async flip as a synced one; that rare
                // frame then reports its event's arrival instead of the vblank.
                surface.async_flip_in_flight = should_tear;
                surface.queued_cpu_duration = total_cpu_elapsed;
            }
            surface.cross_gpu_staging = None;
            if let Some(sync) = cross_gpu_pending {
                surface.cross_gpu_staging_generation =
                    surface.cross_gpu_staging_generation.wrapping_add(1);
                let generation = surface.cross_gpu_staging_generation;
                surface.cross_gpu_staging = Some(CrossGpuStaging {
                    generation,
                    ahead: rendering_ahead,
                    deferred_generation: surface.deferred_submit_generation,
                    clear_color: frame_clear_color.into(),
                    frame_flags,
                    flip_done: None,
                });
                schedule_cross_gpu_staging(loop_handle, node, crtc, generation, sync);
            }
            surface.frame_pending = true;
            surface.in_flight_frame_target = Some(frame_time);
            surface.skipped_while_pending_count = 0;
            surface.frame_callback_timer_armed = false;
            surface.frame_callback_timer_generation =
                surface.frame_callback_timer_generation.wrapping_add(1);
            surface.frame_callback_sequence = surface.frame_callback_sequence.wrapping_add(1);
            surface.redraw_state = TtyRedrawState::WaitingForVBlank {
                redraw_needed: false,
            };
            let frame_callback_sequence = surface.frame_callback_sequence;
            let callback_time = Duration::from(state.clock.now());
            if has_visible_mpv {
                info!(
                    output = %output.name(),
                    callback_time_ms = callback_time.as_secs_f64() * 1000.0,
                    frame_time_ms = frame_time.as_secs_f64() * 1000.0,
                    result_states_count = effective_render_states.states.len(),
                    total_cpu_elapsed_ms = total_cpu_elapsed.as_secs_f64() * 1000.0,
                    render_elapsed_ms = timing.render_elapsed_ms,
                    frame_callback_sequence,
                    "mpv frame debug: queue_frame"
                );
            }
            let _ = surface;
            let _ = backend;
            state.post_repaint_with_sequence(
                &output,
                callback_time,
                effective_render_states,
                Some(frame_callback_sequence),
            );
            let _ = state.display_handle.flush_clients();
            // Step frame-driven runtime work for the *next* frame now, while this flip is
            // pending and the main thread would otherwise idle. Done at the start of the
            // next render instead, the runtime round trip — and a kinetic step lays out
            // every tile, so it grows with the window count — sat between the vblank and
            // the flip commit and made crowded workspaces miss vblanks. The next render
            // finds it done (`runtime_scheduler_pretick`) and only catches up when its
            // frame turned out to be a different one.
            if ShojiWM::motion_trace_enabled() {
                let wall_ms = callback_time.as_secs_f64() * 1000.0;
                let frame_time_ms = frame_time.as_secs_f64() * 1000.0;
                info!(
                    output = %output.name(),
                    frame_time_ms,
                    wall_ms,
                    // Negative: the flip was committed after the vblank it was meant for.
                    slack_ms = frame_time_ms - wall_ms,
                    total_cpu_elapsed_ms = total_cpu_elapsed.as_secs_f64() * 1000.0,
                    "motion trace: queued"
                );
            }
            let next_frame_time_ms = (frame_time + frame_duration).as_secs_f64() * 1000.0;
            let output_name = output.name();
            if state.tick_runtime_scheduler_for_frame(&output_name, next_frame_time_ms) {
                state
                    .runtime_scheduler_pretick
                    .insert(output_name, next_frame_time_ms);
            }
        } else {
            if frame_liveness_debug_enabled() {
                tracing::info!(
                    output = %output.name(),
                    result_is_empty = true,
                    frame_callback_sequence = surface.frame_callback_sequence,
                    "tty frame liveness: no-damage frame rendered",
                );
            }
            if crate::env_flag!("SHOJI_FRAME_THROTTLE_DEBUG") {
                tracing::info!(
                    output = %output.name(),
                    states_count = result.states.states.len(),
                    "tty no-damage frame: update_primary_scanout_output already called unconditionally",
                );
            }
            trace!(output = %output.name(), "tty frame had no damage");
            // A completely idle no-damage frame still advances the logical refresh cycle.
            // If we drop straight to Idle here, visible clients such as Kitty can end up waiting
            // forever for the next frame callback after an animation finishes, and their next
            // input-driven repaint only appears once some unrelated event (for example pointer
            // motion) forces another redraw.
            //
            // We therefore keep a lightweight estimated-vblank timer, but unlike the earlier
            // version we only send callbacks to surfaces whose primary scanout output is this
            // output. That preserves the "next callback after no-damage" behaviour that visible
            // clients need without reintroducing the Firefox `primary=None` callback burst.
            if rendering_ahead {
                // Nothing changed since the frame in flight. Leave it to the render after
                // its flip, which on no damage keeps clients' frame callbacks going through
                // the estimated-vblank timer below; `ahead_attempted` keeps further redraw
                // requests from re-rendering until then.
                surface.redraw_state = TtyRedrawState::WaitingForVBlank {
                    redraw_needed: true,
                };
            } else {
                let generation = surface.frame_callback_timer_generation.wrapping_add(1);
                surface.frame_callback_timer_generation = generation;
                surface.redraw_state = TtyRedrawState::WaitingForEstimatedVBlank {
                    queued: false,
                    generation,
                };
                if animation_gap_debug_enabled() {
                    info!(
                        output = %output.name(),
                        generation,
                        frame_duration_ms = surface.frame_duration.as_secs_f64() * 1000.0,
                        frame_callback_timer_armed = surface.frame_callback_timer_armed,
                        next_frame_target = ?surface.next_frame_target,
                        "animation gap: tty estimated-vblank armed"
                    );
                }
                schedule_estimated_vblank_callback(loop_handle, state, node, crtc, frame_time);
            }
        }

        captured_blink_damage
    };

    // An unchanged screen is not flipped, so nothing else would bring this output
    // back to serve the copy.
    if capture_waits_for_next_vblank {
        state.schedule_output_redraw(&output.name());
    }

    for window_id in newly_ready_initial_focus_window_ids {
        state.apply_pending_initial_focus_for_window(&window_id);
    }

    if let Some(damage) = captured_blink_damage.as_deref() {
        state.record_damage_blink(&output, damage);
    }

    if animation_timing_debug_enabled()
        && (timing.transform_snapshot_window_count > 0
            || timing.closing_snapshot_count > 0
            || decoration_refresh_elapsed_ms >= spike_threshold_ms
            || layer_effects_elapsed_ms >= spike_threshold_ms
            || timing.render_elapsed_ms >= spike_threshold_ms
            || timing.total_cpu_elapsed_ms >= spike_threshold_ms)
    {
        if timing.total_cpu_elapsed_ms >= spike_threshold_ms
            || timing.render_elapsed_ms >= spike_threshold_ms
            || decoration_refresh_elapsed_ms >= spike_threshold_ms
            || layer_effects_elapsed_ms >= spike_threshold_ms
        {
            warn!(
                output = %output.name(),
                decoration_refresh_elapsed_ms,
                layer_effects_elapsed_ms,
                cursor_elapsed_ms = timing.cursor_elapsed_ms,
                upper_layers_elapsed_ms = timing.upper_layers_elapsed_ms,
                closing_snapshots_elapsed_ms = timing.closing_snapshots_elapsed_ms,
                window_loop_elapsed_ms = timing.window_loop_elapsed_ms,
                snapshot_capture_elapsed_ms = timing.snapshot_capture_elapsed_ms,
                lower_layers_elapsed_ms = timing.lower_layers_elapsed_ms,
                damage_profile_elapsed_ms = timing.damage_profile_elapsed_ms,
                render_elapsed_ms = timing.render_elapsed_ms,
                total_cpu_elapsed_ms = timing.total_cpu_elapsed_ms,
                render_element_count = timing.render_element_count,
                transform_snapshot_window_count = timing.transform_snapshot_window_count,
                closing_snapshot_count = timing.closing_snapshot_count,
                snapshot_capture_count = timing.snapshot_capture_count,
                result_is_empty = timing.result_is_empty,
                max_window_elapsed_ms = timing.max_window_elapsed_ms,
                max_window_id = timing.max_window_id.as_deref(),
                spike_threshold_ms,
                "animation timing: tty frame spike"
            );
        } else {
            info!(
                output = %output.name(),
                decoration_refresh_elapsed_ms,
                layer_effects_elapsed_ms,
                cursor_elapsed_ms = timing.cursor_elapsed_ms,
                upper_layers_elapsed_ms = timing.upper_layers_elapsed_ms,
                closing_snapshots_elapsed_ms = timing.closing_snapshots_elapsed_ms,
                window_loop_elapsed_ms = timing.window_loop_elapsed_ms,
                snapshot_capture_elapsed_ms = timing.snapshot_capture_elapsed_ms,
                lower_layers_elapsed_ms = timing.lower_layers_elapsed_ms,
                damage_profile_elapsed_ms = timing.damage_profile_elapsed_ms,
                render_elapsed_ms = timing.render_elapsed_ms,
                total_cpu_elapsed_ms = timing.total_cpu_elapsed_ms,
                render_element_count = timing.render_element_count,
                transform_snapshot_window_count = timing.transform_snapshot_window_count,
                closing_snapshot_count = timing.closing_snapshot_count,
                snapshot_capture_count = timing.snapshot_capture_count,
                result_is_empty = timing.result_is_empty,
                max_window_elapsed_ms = timing.max_window_elapsed_ms,
                max_window_id = timing.max_window_id.as_deref(),
                spike_threshold_ms,
                "animation timing: tty frame"
            );
        }
    }

    Ok(RenderSurfaceOutcome::Processed)
}

fn transform_window_elements(
    elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>>,
    visual: WindowVisualState,
    direct: fn(WaylandSurfaceRenderElement<GlesRenderer>) -> TtyRenderElements,
    transformed: fn(
        RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>,
    ) -> TtyRenderElements,
) -> Vec<TtyRenderElements> {
    if is_identity_visual_geometry(visual) {
        return elements.into_iter().map(direct).collect();
    }

    elements
        .into_iter()
        .map(|element| {
            transformed(RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(element, visual.origin, visual.scale),
                visual.translation,
                Relocate::Relative,
            ))
        })
        .collect()
}

/// Like `transform_window_elements`, but clamps every element's opaque
/// regions to the window's xdg geometry box. Everything outside the geometry
/// is decoration/shadow by protocol contract and must never be treated as
/// opaque — Chromium declares a full-surface opaque region (shadow margins
/// included) once it considers itself minimized, and honouring that culls
/// the content beneath the translucent margins into a black rectangle
/// hugging the window.
/// Wrap client surface elements per the window's resolved surface policy.
/// With `ignore_opaque` the whole surface tree loses its declared opaque
/// regions and is composited with blending (used e.g. for minimized Chromium,
/// whose post-`set_minimized` buffers declare transparent-black CSD margins
/// as fully opaque).
fn transform_policy_window_elements(
    elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>>,
    ignore_opaque: bool,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    if !ignore_opaque {
        return transform_window_elements(
            elements,
            visual,
            TtyRenderElements::Window,
            TtyRenderElements::TransformedWindow,
        );
    }
    if is_identity_visual_geometry(visual) {
        return elements
            .into_iter()
            .map(|element| {
                TtyRenderElements::PolicyWindow(
                    crate::backend::visual::IgnoredOpaqueRegionElement::from_element(element),
                )
            })
            .collect();
    }

    elements
        .into_iter()
        .map(|element| {
            TtyRenderElements::TransformedPolicyWindow(RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(
                    crate::backend::visual::IgnoredOpaqueRegionElement::from_element(element),
                    visual.origin,
                    visual.scale,
                ),
                visual.translation,
                Relocate::Relative,
            ))
        })
        .collect()
}

fn transform_clipped_elements(
    elements: Vec<crate::backend::clipped_surface::ClippedSurfaceElement>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    if is_identity_visual_geometry(visual) {
        if clipped_transform_debug_enabled() {
            for element in &elements {
                info!(
                    debug_label = element.debug_label(),
                    visual_origin = ?visual.origin,
                    visual_scale = ?visual.scale,
                    visual_translation = ?visual.translation,
                    pre_transform_geometry = ?element.geometry(Scale::from((1.0, 1.0))),
                    post_transform_geometry = ?element.geometry(Scale::from((1.0, 1.0))),
                    "gap debug tty transformed clipped geometry"
                );
            }
        }
        return elements
            .into_iter()
            .map(TtyRenderElements::Clipped)
            .collect();
    }

    elements
        .into_iter()
        .map(|element| {
            let debug_label = element.debug_label().map(|label| label.to_owned());
            let pre_transform_geometry = element.geometry(Scale::from((1.0, 1.0)));
            let transformed = RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(element, visual.origin, visual.scale),
                visual.translation,
                Relocate::Relative,
            );
            if clipped_transform_debug_enabled() {
                info!(
                    debug_label = debug_label.as_deref(),
                    visual_origin = ?visual.origin,
                    visual_scale = ?visual.scale,
                    visual_translation = ?visual.translation,
                    pre_transform_geometry = ?pre_transform_geometry,
                    post_transform_geometry = ?transformed.geometry(Scale::from((1.0, 1.0))),
                    "gap debug tty transformed clipped geometry"
                );
            }
            TtyRenderElements::TransformedClipped(transformed)
        })
        .collect()
}

/// `WindowClipElement`s as scene elements, in order. `Clipped` and
/// `ColorConverted` both draw through the clipped-surface shader.
fn window_clip_elements_to_tty(
    elements: Vec<window_render::WindowClipElement>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    elements
        .into_iter()
        .flat_map(|element| match element {
            window_render::WindowClipElement::Clipped(element)
            | window_render::WindowClipElement::ColorConverted(element) => {
                transform_clipped_elements(vec![element], visual)
            }
            window_render::WindowClipElement::Raw(element) => transform_window_elements(
                vec![element],
                visual,
                TtyRenderElements::Window,
                TtyRenderElements::TransformedWindow,
            ),
        })
        .collect()
}

/// Unclipped surface elements of `window` as scene elements, color converting
/// the tagged ones (see `window_render::color_converted_surface_elements`).
fn unclipped_window_surface_elements(
    window: &smithay::desktop::Window,
    renderer: &mut GlesRenderer,
    elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>>,
    output_scale: Scale<f64>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    let elements =
        window_render::color_converted_surface_elements(window, renderer, elements, output_scale)
            .inspect_err(|error| warn!(?error, "failed to color convert window surface elements"))
            .unwrap_or_default();
    window_clip_elements_to_tty(elements, visual)
}

fn window_surface_source_elements_for_window(
    window: &smithay::desktop::Window,
    renderer: &mut GlesRenderer,
    physical_location: Point<i32, smithay::utils::Physical>,
    client_physical_geometry: Option<Rectangle<i32, smithay::utils::Physical>>,
    output_origin: Point<i32, Logical>,
    output_scale: Scale<f64>,
    clip_scale: Scale<f64>,
    visual: WindowVisualState,
    alpha: f32,
    content_clip: Option<crate::ssd::ContentClip>,
    include_subsurfaces: bool,
) -> Vec<TtyRenderElements> {
    if let Some(content_clip) = content_clip.filter(|clip| clip.clips_surface) {
        let clipped = window_render::clipped_surface_elements(
            window,
            renderer,
            physical_location,
            client_physical_geometry,
            output_origin,
            output_scale,
            clip_scale,
            alpha,
            Some(content_clip),
            false,
        )
        .inspect_err(|error| {
            warn!(
                ?error,
                "failed to build clipped window surface source elements"
            );
        })
        .unwrap_or_default();

        if include_subsurfaces {
            return window_clip_elements_to_tty(clipped, visual);
        }

        let mut root_raw_element = None;
        for element in clipped {
            match element {
                window_render::WindowClipElement::Clipped(element) => {
                    return transform_clipped_elements(vec![element], visual);
                }
                window_render::WindowClipElement::Raw(element) if root_raw_element.is_none() => {
                    root_raw_element = Some(element);
                }
                window_render::WindowClipElement::Raw(_)
                | window_render::WindowClipElement::ColorConverted(_) => {}
            }
        }
        if let Some(element) = root_raw_element {
            return transform_window_elements(
                vec![element],
                visual,
                TtyRenderElements::Window,
                TtyRenderElements::TransformedWindow,
            );
        }
    }

    let elements = if include_subsurfaces {
        window_render::surface_elements(window, renderer, physical_location, output_scale, alpha)
    } else {
        window_render::root_surface_elements(
            window,
            renderer,
            physical_location,
            output_scale,
            alpha,
        )
    };
    unclipped_window_surface_elements(window, renderer, elements, output_scale, visual)
}

/// A window's subsurfaces, split around the root surface; each group is front-to-back like
/// render elements.
#[derive(Default)]
struct SubsurfaceGroups {
    above: Vec<TtyRenderElements>,
    below: Vec<TtyRenderElements>,
    ids: std::collections::HashSet<smithay::backend::renderer::element::Id>,
}

fn subsurface_groups_for_window(
    window: &smithay::desktop::Window,
    renderer: &mut GlesRenderer,
    physical_location: Point<i32, smithay::utils::Physical>,
    output_scale: Scale<f64>,
    visual: WindowVisualState,
    alpha: f32,
) -> SubsurfaceGroups {
    let smithay::desktop::WindowSurface::Wayland(surface) = window.underlying_surface() else {
        return SubsurfaceGroups::default();
    };
    let root_id =
        smithay::backend::renderer::element::Id::from_wayland_resource(surface.wl_surface());
    let mut elements =
        window_render::surface_elements(window, renderer, physical_location, output_scale, alpha);
    // Paint order puts subsurfaces placed above the root before it. Without a root buffer
    // there is nothing to be above or below; keep them all in front.
    let root_index = elements
        .iter()
        .position(|element| smithay::backend::renderer::element::Element::id(element) == &root_id);
    let below = match root_index {
        Some(index) => {
            let mut below = elements.split_off(index);
            below.remove(0);
            below
        }
        None => Vec::new(),
    };
    let above = elements;
    let ids = above
        .iter()
        .chain(below.iter())
        .map(|element| smithay::backend::renderer::element::Element::id(element).clone())
        .collect();
    let transform = |elements| {
        transform_window_elements(
            elements,
            visual,
            TtyRenderElements::Window,
            TtyRenderElements::TransformedWindow,
        )
    };
    SubsurfaceGroups {
        above: transform(above),
        below: transform(below),
        ids,
    }
}

/// Logical bounds of render elements, rounded outwards.
fn logical_bounds_of_elements(
    elements: &[TtyRenderElements],
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Option<crate::ssd::LogicalRect> {
    let physical = elements
        .iter()
        .map(|element| smithay::backend::renderer::element::Element::geometry(element, scale))
        .filter(|geometry| !geometry.is_empty())
        .reduce(|acc, geometry| acc.merge(geometry))?;
    let left = (physical.loc.x as f64 / scale.x).floor() as i32;
    let top = (physical.loc.y as f64 / scale.y).floor() as i32;
    let right = ((physical.loc.x + physical.size.w) as f64 / scale.x).ceil() as i32;
    let bottom = ((physical.loc.y + physical.size.h) as f64 / scale.y).ceil() as i32;
    Some(crate::ssd::LogicalRect::new(
        output_geo.loc.x + left,
        output_geo.loc.y + top,
        right - left,
        bottom - top,
    ))
}

/// Runs a subsurface slot (`replaceSubsurfaces` / `behindSubsurfaces`) over one subsurface
/// group, covering the group's own bounds so subsurfaces outside the window are covered too.
#[allow(clippy::too_many_arguments)]
fn subsurface_effect_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: Scale<f64>,
    window_id: &str,
    placement: &'static str,
    decoration: &mut crate::ssd::WindowDecorationState,
    effect: &crate::ssd::WindowEffectSlot,
    group: &[TtyRenderElements],
) -> Result<Vec<TtyRenderElements>, crate::backend::shader_effect::ShaderEffectError> {
    let Some(rect) = logical_bounds_of_elements(group, output_geo, scale) else {
        return Ok(Vec::new());
    };
    let frame_rect =
        transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform);
    let mut hasher = SignatureHasher::default();
    window_effect_signature(placement, rect, effect, scale, group).hash(&mut hasher);
    (
        frame_rect.x - rect.x,
        frame_rect.y - rect.y,
        frame_rect.width,
        frame_rect.height,
    )
        .hash(&mut hasher);
    let (element_id, commit_counter) = window_effect_element_state(
        decoration,
        format!("{placement}@{}", output.name()),
        hasher.finish(),
    );
    window_effect_elements_in_frame(
        renderer,
        output,
        output_geo,
        scale,
        window_id,
        placement,
        element_id,
        commit_counter,
        rect,
        frame_rect,
        effect,
        decoration.effect_frame_shape(false),
        group,
    )
    .inspect_err(|error| {
        warn!(
            window_id,
            placement,
            ?error,
            "failed to build subsurface window effect"
        );
    })
}

fn non_root_surface_elements_for_window(
    window: &smithay::desktop::Window,
    renderer: &mut GlesRenderer,
    physical_location: Point<i32, smithay::utils::Physical>,
    client_physical_geometry: Option<Rectangle<i32, smithay::utils::Physical>>,
    output_origin: Point<i32, Logical>,
    output_scale: Scale<f64>,
    clip_scale: Scale<f64>,
    visual: WindowVisualState,
    alpha: f32,
    content_clip: Option<crate::ssd::ContentClip>,
) -> Vec<TtyRenderElements> {
    if let Some(content_clip) = content_clip.filter(|clip| clip.clips_surface) {
        let clipped = window_render::clipped_surface_elements(
            window,
            renderer,
            physical_location,
            client_physical_geometry,
            output_origin,
            output_scale,
            clip_scale,
            alpha,
            Some(content_clip),
            false,
        )
        .inspect_err(|error| {
            warn!(?error, "failed to build clipped non-root surface elements");
        })
        .unwrap_or_default();

        let mut saw_root = false;
        let mut non_root_elements = Vec::new();
        for element in clipped {
            match element {
                window_render::WindowClipElement::Clipped(_) => {
                    saw_root = true;
                }
                other => non_root_elements.push(other),
            }
        }
        // No clipped root means the root came back raw: it is the first raw one.
        if !saw_root
            && let Some(root) = non_root_elements
                .iter()
                .position(|element| matches!(element, window_render::WindowClipElement::Raw(_)))
        {
            non_root_elements.remove(root);
        }

        return window_clip_elements_to_tty(non_root_elements, visual);
    }

    let elements = window_render::non_root_surface_elements(
        window,
        renderer,
        physical_location,
        output_scale,
        alpha,
    );
    unclipped_window_surface_elements(window, renderer, elements, output_scale, visual)
}

fn transform_text_elements(
    elements: Vec<crate::backend::text::DecorationTextureElements>,
    root_origin: Point<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    if is_identity_visual_geometry(visual) {
        return Ok(elements
            .into_iter()
            .map(|element| {
                TtyRenderElements::RelocatedText(RelocateRenderElement::from_element(
                    element,
                    root_origin,
                    Relocate::Relative,
                ))
            })
            .collect());
    }

    Ok(elements
        .into_iter()
        .map(|element| {
            let relocated =
                RelocateRenderElement::from_element(element, root_origin, Relocate::Relative);
            TtyRenderElements::TransformedText(RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(relocated, visual.origin, visual.scale),
                visual.translation,
                Relocate::Relative,
            ))
        })
        .collect())
}

fn transform_snapshot_elements(
    elements: Vec<TextureRenderElement<GlesTexture>>,
    visual: WindowVisualState,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    if is_identity_visual_geometry(visual) {
        return Ok(elements
            .into_iter()
            .map(TtyRenderElements::Snapshot)
            .collect());
    }

    Ok(elements
        .into_iter()
        .map(|element| {
            TtyRenderElements::TransformedSnapshot(RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(element, visual.origin, visual.scale),
                visual.translation,
                Relocate::Relative,
            ))
        })
        .collect())
}

/// The open SSD `<Popup>`s of `layer` of `windows` (front to back). Popups
/// are drawn only while their window sits still: during a move / scale
/// animation the window renders through paths a popup is not part of.
fn ssd_popup_scene_elements(
    renderer: &mut GlesRenderer,
    window_decorations: &mut HashMap<smithay::desktop::Window, crate::ssd::WindowDecorationState>,
    windows: &[smithay::desktop::Window],
    output: &Output,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    layer: PopupLayer,
) -> Vec<TtyRenderElements> {
    let mut elements = Vec::new();
    for window in windows {
        let Some(decoration) = window_decorations.get_mut(window) else {
            continue;
        };
        if !decoration.managed_window_allows_render_on_output(output.name().as_str())
            || !decoration.popup_scopes().has_layer(layer)
        {
            continue;
        }
        let visual = window_visual_state(
            decoration.layout.root.rect,
            decoration.visual_transform,
            output_geo,
            scale,
        );
        if !is_identity_visual_geometry(visual) {
            continue;
        }
        let root_origin = root_physical_origin_precise(
            decoration.layout.root.rect,
            decoration.root_subpixel_offset,
            output_geo,
            scale,
        );
        let popups = match decoration::popup_elements_for_decoration(
            renderer,
            decoration,
            layer,
            output_geo,
            scale,
            visual.opacity,
        ) {
            Ok(popups) => popups,
            Err(error) => {
                warn!(?error, "failed to build SSD popup elements");
                continue;
            }
        };
        elements.extend(popups.into_iter().map(|element| match element {
            decoration::PopupSceneElement::Decoration(element) => {
                TtyRenderElements::RelocatedDecoration(RelocateRenderElement::from_element(
                    element,
                    root_origin,
                    Relocate::Relative,
                ))
            }
            decoration::PopupSceneElement::Texture(element) => TtyRenderElements::RelocatedText(
                RelocateRenderElement::from_element(element, root_origin, Relocate::Relative),
            ),
        }));
    }
    elements
}

fn transform_decoration_elements(
    elements: Vec<crate::backend::decoration::DecorationSceneElements>,
    root_origin: Point<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    if is_identity_visual_geometry(visual) {
        return Ok(elements
            .into_iter()
            .map(|element| {
                TtyRenderElements::RelocatedDecoration(RelocateRenderElement::from_element(
                    element,
                    root_origin,
                    Relocate::Relative,
                ))
            })
            .collect());
    }

    Ok(elements
        .into_iter()
        .map(|element| {
            let relocated =
                RelocateRenderElement::from_element(element, root_origin, Relocate::Relative);
            TtyRenderElements::TransformedDecoration(RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(relocated, visual.origin, visual.scale),
                visual.translation,
                Relocate::Relative,
            ))
        })
        .collect())
}

fn transform_backdrop_elements(
    elements: Vec<crate::backend::shader_effect::StableBackdropTextureElement>,
    root_origin: Point<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    if is_identity_visual_geometry(visual) {
        return Ok(elements
            .into_iter()
            .map(|element| {
                let debug_label = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                    Some(element.debug_label().to_string())
                } else {
                    None
                };
                let pre_transform_geometry = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                    Some(smithay::backend::renderer::element::Element::geometry(
                        &element,
                        Scale::from((1.0, 1.0)),
                    ))
                } else {
                    None
                };
                let relocated = TtyRenderElements::RelocatedBackdrop(
                    RelocateRenderElement::from_element(element, root_origin, Relocate::Relative),
                );
                if let (Some(debug_label), Some(pre_transform_geometry)) =
                    (debug_label, pre_transform_geometry)
                {
                    let post_transform_geometry =
                        smithay::backend::renderer::element::Element::geometry(
                            &relocated,
                            Scale::from((1.0, 1.0)),
                        );
                    let sample_screen_rect = latest_backdrop_sample_rect(&debug_label);
                    let backdrop_vs_sample_screen = sample_screen_rect.map(|sample| {
                        (
                            post_transform_geometry.loc.x as f64 - sample.0,
                            post_transform_geometry.loc.y as f64 - sample.1,
                            post_transform_geometry.size.w as f64 - sample.2,
                            post_transform_geometry.size.h as f64 - sample.3,
                        )
                    });
                    tracing::info!(
                        backdrop = %debug_label,
                        root_origin = ?root_origin,
                        visual_origin = ?visual.origin,
                        visual_scale = ?visual.scale,
                        visual_translation = ?visual.translation,
                        pre_transform_geometry = ?pre_transform_geometry,
                        post_transform_geometry = ?post_transform_geometry,
                        sample_screen_rect = ?sample_screen_rect,
                        backdrop_vs_sample_screen = ?backdrop_vs_sample_screen,
                        "gap debug tty transformed backdrop geometry"
                    );
                }
                relocated
            })
            .collect());
    }

    Ok(elements
        .into_iter()
        .map(|element| {
            let debug_label = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                Some(element.debug_label().to_string())
            } else {
                None
            };
            let pre_transform_geometry = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                Some(smithay::backend::renderer::element::Element::geometry(
                    &element,
                    Scale::from((1.0, 1.0)),
                ))
            } else {
                None
            };
            let relocated =
                RelocateRenderElement::from_element(element, root_origin, Relocate::Relative);
            let transformed =
                TtyRenderElements::TransformedBackdrop(RelocateRenderElement::from_element(
                    RescaleRenderElement::from_element(relocated, visual.origin, visual.scale),
                    visual.translation,
                    Relocate::Relative,
                ));
            if let (Some(debug_label), Some(pre_transform_geometry)) =
                (debug_label, pre_transform_geometry)
            {
                let post_transform_geometry =
                    smithay::backend::renderer::element::Element::geometry(
                        &transformed,
                        Scale::from((1.0, 1.0)),
                    );
                let sample_screen_rect = latest_backdrop_sample_rect(&debug_label);
                let backdrop_vs_sample_screen = sample_screen_rect.map(|sample| {
                    (
                        post_transform_geometry.loc.x as f64 - sample.0,
                        post_transform_geometry.loc.y as f64 - sample.1,
                        post_transform_geometry.size.w as f64 - sample.2,
                        post_transform_geometry.size.h as f64 - sample.3,
                    )
                });
                tracing::info!(
                    backdrop = %debug_label,
                    root_origin = ?root_origin,
                    visual_origin = ?visual.origin,
                    visual_scale = ?visual.scale,
                    visual_translation = ?visual.translation,
                    pre_transform_geometry = ?pre_transform_geometry,
                    post_transform_geometry = ?post_transform_geometry,
                    sample_screen_rect = ?sample_screen_rect,
                    backdrop_vs_sample_screen = ?backdrop_vs_sample_screen,
                    "gap debug tty transformed backdrop geometry"
                );
            }
            transformed
        })
        .collect())
}

/// `(overall bounds, per-element bounds)` for a debug scene geometry dump.
type DebugSceneGeometrySnapshot = (
    Option<smithay::utils::Rectangle<i32, smithay::utils::Physical>>,
    Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>,
);

fn debug_scene_geometry_snapshot(
    elements: &[TtyRenderElements],
    scale: Scale<f64>,
) -> DebugSceneGeometrySnapshot {
    let geometries = elements
        .iter()
        .map(|element| smithay::backend::renderer::element::Element::geometry(element, scale))
        .collect::<Vec<_>>();

    let union = geometries.iter().copied().reduce(|current, rect| {
        let left = current.loc.x.min(rect.loc.x);
        let top = current.loc.y.min(rect.loc.y);
        let right = (current.loc.x + current.size.w).max(rect.loc.x + rect.size.w);
        let bottom = (current.loc.y + current.size.h).max(rect.loc.y + rect.size.h);
        smithay::utils::Rectangle::new(
            smithay::utils::Point::from((left, top)),
            ((right - left).max(0), (bottom - top).max(0)).into(),
        )
    });

    (union, geometries.into_iter().take(8).collect())
}

fn log_gap_readback_probe(
    renderer: &mut GlesRenderer,
    output_scale: Scale<f64>,
    elements: &[TtyRenderElements],
    probe_rect: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
    side: &str,
    subject: &str,
    output_name: &str,
    window_id: &str,
) {
    if probe_rect.size.w <= 0 || probe_rect.size.h <= 0 || elements.is_empty() {
        return;
    }
    let probe_size = smithay::utils::Size::<i32, smithay::utils::Buffer>::from((
        probe_rect.size.w,
        probe_rect.size.h,
    ));

    let Ok(mut offscreen) =
        Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, probe_size)
    else {
        return;
    };
    let Ok(mut framebuffer) = renderer.bind(&mut offscreen) else {
        return;
    };

    let relocated = elements
        .iter()
        .map(|element| {
            RelocateRenderElement::from_element(
                element,
                smithay::utils::Point::from((-probe_rect.loc.x, -probe_rect.loc.y)),
                Relocate::Relative,
            )
        })
        .collect::<Vec<_>>();
    let mut damage_tracker = OutputDamageTracker::new(probe_rect.size, 1.0, Transform::Normal);
    let Ok(_) = damage_tracker.render_output(
        renderer,
        &mut framebuffer,
        0,
        &relocated,
        [0.0, 0.0, 0.0, 0.0],
    ) else {
        return;
    };

    let Ok(mapping) = renderer.copy_framebuffer(
        &framebuffer,
        smithay::utils::Rectangle::from_size(probe_size),
        Fourcc::Abgr8888,
    ) else {
        return;
    };
    let Ok(bytes) = renderer.map_texture(&mapping) else {
        return;
    };

    let mut transparent = 0usize;
    let mut opaque = 0usize;
    let mut min_alpha = u8::MAX;
    let mut max_alpha = 0u8;
    for px in bytes.chunks_exact(4) {
        let alpha = px[3];
        min_alpha = min_alpha.min(alpha);
        max_alpha = max_alpha.max(alpha);
        if alpha == 0 {
            transparent += 1;
        } else {
            opaque += 1;
        }
    }
    let stride = probe_rect.size.w.max(1) as usize * 4;
    let sample_raw = |x: i32, y: i32| -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x >= probe_rect.size.w || y >= probe_rect.size.h {
            return None;
        }
        let index = y as usize * stride + x as usize * 4;
        bytes
            .get(index..index + 4)
            .map(|px| [px[0], px[1], px[2], px[3]])
    };
    let sample_points = [
        (0, 0),
        (probe_rect.size.w / 2, probe_rect.size.h / 2),
        (probe_rect.size.w.saturating_sub(1), 0),
        (probe_rect.size.w.saturating_sub(1), probe_rect.size.h / 2),
        (
            probe_rect.size.w.saturating_sub(1),
            probe_rect.size.h.saturating_sub(1),
        ),
    ];
    let raw_samples = sample_points
        .into_iter()
        .filter_map(|(x, y)| sample_raw(x, y).map(|raw| format!("({},{}):{:?}", x, y, raw)))
        .collect::<Vec<_>>();

    tracing::info!(
        output = output_name,
        window_id,
        subject,
        side,
        probe_rect = ?probe_rect,
        output_scale = output_scale.x,
        transparent_pixels = transparent,
        opaque_pixels = opaque,
        min_alpha,
        max_alpha,
        raw_samples = ?raw_samples,
        "gap readback tty client edge probe"
    );
}

static GAP_FINAL_READBACK_COUNT: AtomicUsize = AtomicUsize::new(0);

fn gap_final_readback_debug_enabled() -> bool {
    crate::env_flag!("SHOJI_GAP_FINAL_READBACK_DEBUG")
}

fn translate_physical_rect(
    rect: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
    offset: smithay::utils::Point<i32, smithay::utils::Physical>,
) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
    smithay::utils::Rectangle::new(rect.loc + offset, rect.size)
}

fn transform_physical_rect_for_visual(
    rect: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
    if is_identity_visual_geometry(visual) {
        return rect;
    }

    let left = visual.origin.x as f64
        + (rect.loc.x - visual.origin.x) as f64 * visual.scale.x
        + visual.translation.x as f64;
    let top = visual.origin.y as f64
        + (rect.loc.y - visual.origin.y) as f64 * visual.scale.y
        + visual.translation.y as f64;
    let right = visual.origin.x as f64
        + (rect.loc.x + rect.size.w - visual.origin.x) as f64 * visual.scale.x
        + visual.translation.x as f64;
    let bottom = visual.origin.y as f64
        + (rect.loc.y + rect.size.h - visual.origin.y) as f64 * visual.scale.y
        + visual.translation.y as f64;

    let x = left.min(right).floor() as i32;
    let y = top.min(bottom).floor() as i32;
    let width = (left.max(right) - left.min(right)).ceil().max(0.0) as i32;
    let height = (top.max(bottom) - top.min(bottom)).ceil().max(0.0) as i32;
    smithay::utils::Rectangle::new(
        smithay::utils::Point::from((x, y)),
        smithay::utils::Size::from((width, height)),
    )
}

fn log_managed_rect_physical_debug(
    window_id: &str,
    output_name: &str,
    root_rect: crate::ssd::LogicalRect,
    root_subpixel: crate::backend::visual::RootSubpixelEdges,
    content_clip: Option<crate::ssd::ContentClip>,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: Scale<f64>,
) {
    if !managed_rect_debug_enabled() {
        return;
    }

    let scale_x = scale.x.abs().max(0.0001);
    let scale_y = scale.y.abs().max(0.0001);
    let root_origin = root_physical_origin_precise(root_rect, root_subpixel, output_geo, scale);
    let root_size_independent = smithay::utils::Size::<i32, smithay::utils::Physical>::from((
        ((root_rect.width as f64) * scale_x).round().max(0.0) as i32,
        ((root_rect.height as f64) * scale_y).round().max(0.0) as i32,
    ));
    let root_global_edges =
        crate::backend::visual::logical_rect_to_physical_rect(root_rect, output_geo.loc, scale);

    let client = content_clip.map(|clip| {
        let local = crate::backend::visual::relative_physical_rect_from_root_precise(
            clip.rect_precise,
            root_rect,
            root_subpixel,
            output_geo,
            scale,
        );
        let independent = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((root_origin.x + local.loc.x, root_origin.y + local.loc.y)),
            local.size,
        );
        let global = crate::backend::visual::relative_physical_rect_from_root_global_edges_precise(
            clip.rect_precise,
            root_rect,
            output_geo,
            scale,
        );
        (
            independent.loc.x,
            independent.loc.y,
            independent.size.w,
            independent.size.h,
            independent.loc.x + independent.size.w,
            independent.loc.y + independent.size.h,
            global.loc.x,
            global.loc.y,
            global.size.w,
            global.size.h,
            global.loc.x + global.size.w,
            global.loc.y + global.size.h,
        )
    });

    tracing::info!(
        output = %output_name,
        window_id = %window_id,
        scale_x,
        scale_y,
        logical_root_x = root_rect.x,
        logical_root_y = root_rect.y,
        logical_root_width = root_rect.width,
        logical_root_height = root_rect.height,
        logical_root_right = root_rect.x + root_rect.width,
        logical_root_bottom = root_rect.y + root_rect.height,
        root_origin_x = root_origin.x,
        root_origin_y = root_origin.y,
        root_size_independent_width = root_size_independent.w,
        root_size_independent_height = root_size_independent.h,
        root_independent_right = root_origin.x + root_size_independent.w,
        root_independent_bottom = root_origin.y + root_size_independent.h,
        root_global_x = root_global_edges.loc.x,
        root_global_y = root_global_edges.loc.y,
        root_global_width = root_global_edges.size.w,
        root_global_height = root_global_edges.size.h,
        root_global_right = root_global_edges.loc.x + root_global_edges.size.w,
        root_global_bottom = root_global_edges.loc.y + root_global_edges.size.h,
        client_physical = ?client,
        "managed rect debug: physical geometry"
    );
}

fn log_kinetic_window_render_state_debug(
    phase: &str,
    output_name: &str,
    decoration: &crate::ssd::WindowDecorationState,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: Scale<f64>,
    visual_state: Option<WindowVisualState>,
    render_allowed: bool,
) {
    if !managed_rect_debug_enabled() && !kinetic_scroll_trace_debug_enabled() {
        return;
    }

    let root_rect = decoration.layout.root.rect;
    let visual_root = transformed_root_rect(root_rect, decoration.visual_transform);
    let root_physical =
        crate::backend::visual::logical_rect_to_physical_rect(root_rect, output_geo.loc, scale);
    let visual_physical =
        crate::backend::visual::logical_rect_to_physical_rect(visual_root, output_geo.loc, scale);
    let managed_rect = decoration.managed_window.rect.map(|rect| {
        (
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            rect.x + rect.width,
            rect.y + rect.height,
        )
    });
    let static_managed_rect = decoration.static_managed_window.rect.map(|rect| {
        (
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            rect.x + rect.width,
            rect.y + rect.height,
        )
    });
    let visual_origin = visual_state.map(|visual| (visual.origin.x, visual.origin.y));
    let visual_scale = visual_state.map(|visual| (visual.scale.x, visual.scale.y));
    let visual_translation =
        visual_state.map(|visual| (visual.translation.x, visual.translation.y));
    let visual_opacity = visual_state.map(|visual| visual.opacity);

    tracing::info!(
        phase,
        output = %output_name,
        window_id = %decoration.snapshot.id,
        title = %decoration.snapshot.title,
        render_allowed,
        managed = decoration.managed_window.managed,
        visible = decoration.managed_window.visible,
        idle = decoration.managed_window.idle,
        interactive = decoration.managed_window.interactive,
        animation_active = decoration.managed_window_animation_active,
        client_rect_stale = decoration.client_rect_potentially_stale,
        managed_rect = ?managed_rect,
        static_managed_rect = ?static_managed_rect,
        layout_root = ?(
            root_rect.x,
            root_rect.y,
            root_rect.width,
            root_rect.height,
            root_rect.x + root_rect.width,
            root_rect.y + root_rect.height,
        ),
        visual_root = ?(
            visual_root.x,
            visual_root.y,
            visual_root.width,
            visual_root.height,
            visual_root.x + visual_root.width,
            visual_root.y + visual_root.height,
        ),
        root_physical = ?(
            root_physical.loc.x,
            root_physical.loc.y,
            root_physical.size.w,
            root_physical.size.h,
            root_physical.loc.x + root_physical.size.w,
            root_physical.loc.y + root_physical.size.h,
        ),
        visual_physical = ?(
            visual_physical.loc.x,
            visual_physical.loc.y,
            visual_physical.size.w,
            visual_physical.size.h,
            visual_physical.loc.x + visual_physical.size.w,
            visual_physical.loc.y + visual_physical.size.h,
        ),
        transform_translate_x = decoration.visual_transform.translate_x,
        transform_translate_y = decoration.visual_transform.translate_y,
        transform_scale_x = decoration.visual_transform.scale_x,
        transform_scale_y = decoration.visual_transform.scale_y,
        transform_opacity = decoration.visual_transform.opacity,
        visual_origin = ?visual_origin,
        visual_scale = ?visual_scale,
        visual_translation = ?visual_translation,
        visual_opacity = ?visual_opacity,
        "kinetic-scroll render-state"
    );
}

fn log_gap_final_composite_readback(
    renderer: &mut GlesRenderer,
    output_scale: Scale<f64>,
    elements: &[TtyRenderElements],
    decoration: &crate::ssd::WindowDecorationState,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    visual: WindowVisualState,
    output_name: &str,
    window_id: &str,
) {
    if !gap_final_readback_debug_enabled() {
        return;
    }
    if visual.opacity < 0.99 || elements.len() <= 1 {
        return;
    }
    // Keep the debug log bounded. This readback renders several offscreen
    // probes and is meant for one short reproduction run.
    if GAP_FINAL_READBACK_COUNT.fetch_add(1, Ordering::Relaxed) >= 12 {
        return;
    }

    let root_rect = decoration.layout.root.rect;
    let root_origin =
        crate::backend::visual::root_physical_origin(root_rect, output_geo, output_scale);
    let titlebar_shader = decoration
        .shader_buffers
        .iter()
        .find(|buffer| buffer.stable_key.ends_with(":shader") && buffer.rect.height == 30)
        .or_else(|| decoration.shader_buffers.first());
    let Some(titlebar_shader) = titlebar_shader else {
        return;
    };

    let titlebar_pre = titlebar_shader
        .rect_precise
        .map(|rect| {
            crate::backend::visual::relative_physical_rect_from_root_precise(
                rect,
                root_rect,
                decoration.root_subpixel_offset,
                output_geo,
                output_scale,
            )
        })
        .unwrap_or_else(|| {
            crate::backend::visual::relative_physical_rect_from_root_snapped_edges(
                titlebar_shader.rect,
                root_rect,
                decoration.root_subpixel_offset,
                output_geo,
                output_scale,
            )
        });
    let titlebar_geometry = transform_physical_rect_for_visual(
        translate_physical_rect(titlebar_pre, root_origin),
        visual,
    );

    tracing::info!(
        output = output_name,
        window_id,
        element_count = elements.len(),
        visual = ?visual,
        root_rect = ?root_rect,
        root_origin = ?root_origin,
        titlebar_key = %titlebar_shader.stable_key,
        titlebar_rect = ?titlebar_shader.rect,
        titlebar_rect_precise = ?titlebar_shader.rect_precise,
        titlebar_geometry = ?titlebar_geometry,
        "gap final composite geometry"
    );

    let mut probes = Vec::new();
    for inset in [0, 1, 2, 3, 4, 8] {
        if titlebar_geometry.size.w > inset {
            probes.push((
                format!("titlebar-right-inset-{inset}px"),
                smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((
                        titlebar_geometry.loc.x + titlebar_geometry.size.w - 1 - inset,
                        titlebar_geometry.loc.y,
                    )),
                    smithay::utils::Size::from((1, titlebar_geometry.size.h)),
                ),
            ));
        }
    }

    for (side, probe_rect) in probes {
        log_gap_readback_probe(
            renderer,
            output_scale,
            elements,
            probe_rect,
            &side,
            "final-window-composite",
            output_name,
            window_id,
        );
    }
}

fn log_gap_readback_edge_probes(
    renderer: &mut GlesRenderer,
    output_scale: Scale<f64>,
    elements: &[TtyRenderElements],
    first_geometry: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
    subject: &str,
    output_name: &str,
    window_id: &str,
) {
    for probe in [1, 2, 4] {
        let probe_width = first_geometry.size.w.min(probe);
        let probe_height = first_geometry.size.h.min(probe);

        let left_probe = smithay::utils::Rectangle::new(
            first_geometry.loc,
            smithay::utils::Size::from((probe_width, first_geometry.size.h)),
        );
        let top_probe = smithay::utils::Rectangle::new(
            first_geometry.loc,
            smithay::utils::Size::from((first_geometry.size.w, probe_height)),
        );
        let right_probe = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((
                first_geometry.loc.x + first_geometry.size.w.saturating_sub(probe_width),
                first_geometry.loc.y,
            )),
            smithay::utils::Size::from((probe_width, first_geometry.size.h)),
        );
        let bottom_probe = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((
                first_geometry.loc.x,
                first_geometry.loc.y + first_geometry.size.h.saturating_sub(probe_height),
            )),
            smithay::utils::Size::from((first_geometry.size.w, probe_height)),
        );

        let left_side = format!("left-{probe}px");
        let top_side = format!("top-{probe}px");
        let right_side = format!("right-{probe}px");
        let bottom_side = format!("bottom-{probe}px");

        log_gap_readback_probe(
            renderer,
            output_scale,
            elements,
            left_probe,
            &left_side,
            subject,
            output_name,
            window_id,
        );
        log_gap_readback_probe(
            renderer,
            output_scale,
            elements,
            top_probe,
            &top_side,
            subject,
            output_name,
            window_id,
        );
        log_gap_readback_probe(
            renderer,
            output_scale,
            elements,
            right_probe,
            &right_side,
            subject,
            output_name,
            window_id,
        );
        log_gap_readback_probe(
            renderer,
            output_scale,
            elements,
            bottom_probe,
            &bottom_side,
            subject,
            output_name,
            window_id,
        );
    }

    for inset in [1, 2, 4, 8] {
        if first_geometry.size.w > inset {
            let right_inset_probe = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    first_geometry.loc.x + first_geometry.size.w - 1 - inset,
                    first_geometry.loc.y,
                )),
                smithay::utils::Size::from((1, first_geometry.size.h)),
            );
            let right_side = format!("right-inset-{inset}px");
            log_gap_readback_probe(
                renderer,
                output_scale,
                elements,
                right_inset_probe,
                &right_side,
                subject,
                output_name,
                window_id,
            );
        }

        if first_geometry.size.h > inset {
            let bottom_inset_probe = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    first_geometry.loc.x,
                    first_geometry.loc.y + first_geometry.size.h - 1 - inset,
                )),
                smithay::utils::Size::from((first_geometry.size.w, 1)),
            );
            let bottom_side = format!("bottom-inset-{inset}px");
            log_gap_readback_probe(
                renderer,
                output_scale,
                elements,
                bottom_inset_probe,
                &bottom_side,
                subject,
                output_name,
                window_id,
            );
        }
    }
}

#[allow(dead_code)]
fn capture_snapshot_from_output_elements(
    renderer: &mut GlesRenderer,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    rect: crate::ssd::LogicalRect,
    scale: smithay::utils::Scale<f64>,
    existing: Option<crate::backend::snapshot::LiveWindowSnapshot>,
    tracker: &mut smithay::backend::renderer::damage::OutputDamageTracker,
    elements: &[TtyRenderElements],
) -> Result<
    Option<crate::backend::snapshot::LiveWindowSnapshot>,
    smithay::backend::renderer::gles::GlesError,
> {
    let capture_origin = capture_origin_for_logical_rect(output_geo, rect, scale);
    let relocated = elements
        .iter()
        .map(|element| {
            RelocateRenderElement::from_element(
                element,
                smithay::utils::Point::from((-capture_origin.x, -capture_origin.y)),
                Relocate::Relative,
            )
        })
        .collect::<Vec<_>>();
    snapshot::capture_snapshot(
        renderer, existing, tracker, rect, 0, true, scale, &relocated,
    )
}

fn capture_origin_for_logical_rect(
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    rect: crate::ssd::LogicalRect,
    scale: smithay::utils::Scale<f64>,
) -> smithay::utils::Point<i32, smithay::utils::Physical> {
    (smithay::utils::Point::from((rect.x, rect.y)) - output_geo.loc)
        .to_f64()
        .to_physical_precise_round(scale)
}

/// `frame` in the physical-pixel space of a texture captured over `capture`.
/// The shape a window effect's `EffectContext` sees (see
/// `WindowDecorationState::effect_frame_shape`).
fn window_effect_frame_shape(
    decoration: Option<&crate::ssd::WindowDecorationState>,
    effect: &crate::ssd::WindowEffectSlot,
) -> crate::backend::shader_effect::NodeEffectShape {
    let root_surface_only = matches!(
        effect.effect.input,
        crate::ssd::EffectInput::WindowSource(crate::ssd::WindowSourceInclude::RootSurface)
    );
    decoration
        .map(|decoration| decoration.effect_frame_shape(root_surface_only))
        .unwrap_or_default()
}

fn effect_frame_rect_in_texture(
    capture: crate::ssd::LogicalRect,
    frame: crate::ssd::LogicalRect,
    scale: smithay::utils::Scale<f64>,
) -> Rectangle<i32, smithay::utils::Buffer> {
    Rectangle::new(
        Point::from((
            ((frame.x - capture.x) as f64 * scale.x).round() as i32,
            ((frame.y - capture.y) as f64 * scale.y).round() as i32,
        )),
        (
            (frame.width as f64 * scale.x).round().max(1.0) as i32,
            (frame.height as f64 * scale.y).round().max(1.0) as i32,
        )
            .into(),
    )
}

fn window_effect_signature(
    placement: &'static str,
    window_rect: crate::ssd::LogicalRect,
    effect: &crate::ssd::WindowEffectSlot,
    scale: smithay::utils::Scale<f64>,
    window_elements: &[TtyRenderElements],
) -> u64 {
    let mut hasher = SignatureHasher::default();
    placement.hash(&mut hasher);
    (
        window_rect.x,
        window_rect.y,
        window_rect.width,
        window_rect.height,
    )
        .hash(&mut hasher);
    (
        effect.outsets.left,
        effect.outsets.right,
        effect.outsets.top,
        effect.outsets.bottom,
    )
        .hash(&mut hasher);
    hash_debug(&mut hasher, &effect.effect);
    scale.x.to_bits().hash(&mut hasher);
    scale.y.to_bits().hash(&mut hasher);
    snapshot::render_element_scene_signature(window_elements, scale).hash(&mut hasher);
    hasher.finish()
}

fn window_effect_element_state(
    decoration: &mut crate::ssd::WindowDecorationState,
    cache_key: String,
    signature: u64,
) -> (
    smithay::backend::renderer::element::Id,
    smithay::backend::renderer::utils::CommitCounter,
) {
    let state = decoration.window_effect_cache.entry(cache_key).or_default();
    if state.signature != signature {
        state.signature = signature;
        state.commit_counter.increment();
    }
    (state.id.clone(), state.commit_counter)
}

fn layer_effect_element_state(
    cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    cache_key: String,
    signature: u64,
) -> (
    smithay::backend::renderer::element::Id,
    smithay::backend::renderer::utils::CommitCounter,
) {
    let state = cache.entry(cache_key).or_default();
    if state.signature != signature {
        state.signature = signature;
        state.commit_counter.increment();
    }
    (state.id.clone(), state.commit_counter)
}

fn window_effect_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    window_id: &str,
    placement: &'static str,
    element_id: smithay::backend::renderer::element::Id,
    commit_counter: smithay::backend::renderer::utils::CommitCounter,
    window_rect: crate::ssd::LogicalRect,
    effect: &crate::ssd::WindowEffectSlot,
    frame_shape: crate::backend::shader_effect::NodeEffectShape,
    window_elements: &[TtyRenderElements],
) -> Result<Vec<TtyRenderElements>, crate::backend::shader_effect::ShaderEffectError> {
    window_effect_elements_in_frame(
        renderer,
        output,
        output_geo,
        scale,
        window_id,
        placement,
        element_id,
        commit_counter,
        window_rect,
        window_rect,
        effect,
        frame_shape,
        window_elements,
    )
}

/// A `behind` / `behindRootSurface` effect that reads only `backdropSource()`, resolved from
/// the framebuffer under the window when it is drawn. The capture path would hand it the
/// window's own pixels as the backdrop, drawing a translucent window a second time behind
/// itself.
#[allow(clippy::too_many_arguments)]
fn window_backdrop_effect_elements(
    renderer: &mut GlesRenderer,
    state: &mut crate::backend::shader_effect::ShaderEffectElementState,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    window_rect: crate::ssd::LogicalRect,
    effect: &crate::ssd::WindowEffectSlot,
    frame_shape: crate::backend::shader_effect::NodeEffectShape,
    alpha: f32,
) -> Result<Vec<TtyRenderElements>, crate::backend::shader_effect::ShaderEffectError> {
    let rect = expand_logical_rect(window_rect, effect.outsets);
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(Vec::new());
    }
    // Re-run every frame, as for layers; otherwise only a change under the window does.
    if matches!(
        effect.effect.invalidate_policy(),
        crate::ssd::EffectInvalidationPolicy::Always
    ) {
        state.invalidate();
    }
    let frame = frame_shape.effect_frame(
        Some(effect_frame_rect_in_texture(rect, window_rect, scale)),
        scale.x,
    );
    Ok(
        crate::backend::shader_effect::framebuffer_backdrop_element_for_window_effect(
            renderer,
            state,
            rect,
            frame,
            effect.effect.clone(),
            output_geo,
            scale,
            alpha,
        )?
        .map(|element| {
            vec![TtyRenderElements::Decoration(
                decoration::DecorationSceneElements::Backdrop(element),
            )]
        })
        .unwrap_or_default(),
    )
}

/// Like [`window_effect_elements`], for an effect covering `window_rect` that belongs to a
/// larger or offset `frame_rect` (the window, for subsurface effects). The frame is exposed to
/// shaders as `effect.frame_rect_phy_px`.
#[allow(clippy::too_many_arguments)]
fn window_effect_elements_in_frame(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    window_id: &str,
    placement: &'static str,
    element_id: smithay::backend::renderer::element::Id,
    commit_counter: smithay::backend::renderer::utils::CommitCounter,
    window_rect: crate::ssd::LogicalRect,
    frame_rect: crate::ssd::LogicalRect,
    effect: &crate::ssd::WindowEffectSlot,
    frame_shape: crate::backend::shader_effect::NodeEffectShape,
    window_elements: &[TtyRenderElements],
) -> Result<Vec<TtyRenderElements>, crate::backend::shader_effect::ShaderEffectError> {
    if window_elements.is_empty() || window_rect.width <= 0 || window_rect.height <= 0 {
        if window_effect_debug_enabled() {
            info!(
                output = %output.name(),
                window_id,
                placement,
                window_rect = ?window_rect,
                window_element_count = window_elements.len(),
                "window effect debug: skipping effect due empty input"
            );
        }
        return Ok(Vec::new());
    }

    let rect = expand_logical_rect(window_rect, effect.outsets);
    if rect.width <= 0 || rect.height <= 0 {
        if window_effect_debug_enabled() {
            info!(
                output = %output.name(),
                window_id,
                placement,
                window_rect = ?window_rect,
                expanded_rect = ?rect,
                outsets = ?effect.outsets,
                "window effect debug: skipping effect due invalid expanded rect"
            );
        }
        return Ok(Vec::new());
    }
    let logical = Rectangle::new(
        Point::from((rect.x, rect.y)),
        (rect.width, rect.height).into(),
    );
    if logical.intersection(output_geo).is_none() {
        if window_effect_debug_enabled() {
            info!(
                output = %output.name(),
                window_id,
                placement,
                output_geo = ?output_geo,
                expanded_rect = ?rect,
                "window effect debug: skipping effect outside output"
            );
        }
        return Ok(Vec::new());
    }
    if window_effect_debug_enabled() {
        let first_geometry = window_elements
            .first()
            .map(|element| smithay::backend::renderer::element::Element::geometry(element, scale));
        info!(
            output = %output.name(),
            window_id,
            placement,
            window_rect = ?window_rect,
            expanded_rect = ?rect,
            outsets = ?effect.outsets,
            window_element_count = window_elements.len(),
            first_window_element_geometry = ?first_geometry,
            "window effect debug: capturing source"
        );
    }

    let mut tracker = smithay::backend::renderer::damage::OutputDamageTracker::new(
        (0, 0),
        1.0,
        Transform::Normal,
    );
    let Some(source) = capture_snapshot_from_output_elements(
        renderer,
        output_geo,
        rect,
        scale,
        None,
        &mut tracker,
        window_elements,
    )
    .map_err(crate::backend::shader_effect::ShaderEffectError::Gles)?
    else {
        if window_effect_debug_enabled() {
            info!(
                output = %output.name(),
                window_id,
                placement,
                expanded_rect = ?rect,
                "window effect debug: source capture returned none"
            );
        }
        return Ok(Vec::new());
    };
    let texture_size = source.texture.size();
    if window_effect_debug_enabled() {
        info!(
            output = %output.name(),
            window_id,
            placement,
            source_texture_size = ?texture_size,
            source_rect = ?source.rect,
            "window effect debug: source captured"
        );
    }
    // The captured subject feeds every subject alias (backdrop/windowSource,
    // layerSource, popupSource) so the slot's declared input kind — and any
    // extra subject-sampling shader textures — resolve inside these slots.
    let texture =
        crate::backend::shader_effect::apply_effect_pipeline_cached_for_key_with_captured_subject(
            renderer,
            format!(
                "tty:window-effect:{}:{}:{}",
                output.name(),
                window_id,
                placement
            ),
            source.texture,
            Some(crate::backend::snapshot::render_element_scene_signature(
                window_elements,
                scale,
            )),
            (texture_size.w, texture_size.h),
            None,
            Some((texture_size.w, texture_size.h)),
            &effect.effect,
            frame_shape.effect_frame(
                Some(effect_frame_rect_in_texture(rect, frame_rect, scale)),
                scale.x,
            ),
        )?;
    if window_effect_debug_enabled() {
        info!(
            output = %output.name(),
            window_id,
            placement,
            effect_texture_size = ?texture.size(),
            display_rect = ?logical,
            "window effect debug: pipeline applied"
        );
    }
    let texture_size = texture.size();
    let capture_origin = capture_origin_for_logical_rect(output_geo, rect, scale);
    let geometry = Rectangle::new(capture_origin, (texture_size.w, texture_size.h).into());
    let element = crate::backend::shader_effect::backdrop_shader_element_with_geometry(
        renderer,
        element_id,
        commit_counter,
        texture,
        logical,
        geometry,
        logical,
        logical,
        &effect.effect,
        1.0,
        scale.x as f32,
        [0.0, 0.0],
        None,
        0.0,
        format!(
            "window-effect:{}:{}:{}",
            placement,
            output.name(),
            window_id
        ),
    )?;
    if window_effect_debug_enabled() {
        let geometry = smithay::backend::renderer::element::Element::geometry(&element, scale);
        info!(
            output = %output.name(),
            window_id,
            placement,
            geometry = ?geometry,
            "window effect debug: render element created"
        );
    }
    Ok(vec![TtyRenderElements::Backdrop(element)])
}

fn layer_surface_logical_rect(
    output: &Output,
    layer_surface: &smithay::desktop::LayerSurface,
) -> Option<crate::ssd::LogicalRect> {
    let layer_output = crate::output_mirror::content_output(output);
    let map = layer_map_for_output(&layer_output);
    let geometry = map.layer_geometry(layer_surface)?;
    let output_location = output.current_location();
    Some(crate::ssd::LogicalRect::new(
        output_location.x + geometry.loc.x,
        output_location.y + geometry.loc.y,
        geometry.size.w,
        geometry.size.h,
    ))
}

fn layer_source_effect_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    layer_id: &str,
    layer_rect: crate::ssd::LogicalRect,
    effects: &crate::ssd::WindowEffectConfig,
    // What gets shown when no `replace` slot is active. Excludes the layer's
    // popups: those are displayed (and effect-composed) separately so popup
    // effects don't double-render them.
    display_elements: Vec<TtyRenderElements>,
    // What layerSource() captures sample. Includes popups ("full" semantics).
    capture_elements: &[TtyRenderElements],
    cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
) -> Vec<TtyRenderElements> {
    let mut render_slot = |placement: &'static str,
                           effect: &crate::ssd::WindowEffectSlot|
     -> Vec<TtyRenderElements> {
        if !matches!(effect.effect.input, EffectInput::LayerSource(_)) {
            return Vec::new();
        }
        let signature =
            window_effect_signature(placement, layer_rect, effect, scale, capture_elements);
        let (element_id, commit_counter) = layer_effect_element_state(
            cache,
            format!("{}@{}@{}", layer_id, placement, output.name()),
            signature,
        );
        window_effect_elements(
            renderer,
            output,
            output_geo,
            scale,
            layer_id,
            placement,
            element_id,
            commit_counter,
            layer_rect,
            effect,
            Default::default(),
            capture_elements,
        )
        .inspect_err(|error| {
            warn!(
                layer_id,
                placement,
                ?error,
                "failed to build layer source effect"
            );
        })
        .unwrap_or_default()
    };

    let in_front = effects
        .in_front
        .as_ref()
        .map(|effect| render_slot("layer-in-front", effect))
        .unwrap_or_default();
    let replacement = effects
        .replace
        .as_ref()
        .map(|effect| render_slot("layer-replace", effect))
        .unwrap_or_default();
    let behind_root = effects
        .behind_root_surface
        .as_ref()
        .map(|effect| render_slot("layer-behind-root-surface", effect))
        .unwrap_or_default();
    let behind = effects
        .behind
        .as_ref()
        .map(|effect| render_slot("layer-behind", effect))
        .unwrap_or_default();

    let mut elements = Vec::new();
    elements.extend(in_front);
    if replacement.is_empty() {
        elements.extend(display_elements);
    } else {
        elements.extend(replacement);
    }
    elements.extend(behind_root);
    elements.extend(behind);
    elements
}

/// Display elements for all popups of a layer surface, each composed with its
/// configured popup effects (`COMPOSITOR.effect.popup`). Popups without
/// an assignment pass through unchanged. Returned front-to-back, in the same
/// order the popups would have rendered inside `layer_surface_elements`.
fn composed_popup_scene_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    layer_surface: &smithay::desktop::LayerSurface,
    configured_popup_effects: &std::collections::HashMap<String, crate::ssd::WindowEffectConfig>,
    surface_policies: &std::collections::HashMap<String, crate::ssd::SurfacePolicy>,
    popup_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    popup_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
) -> Vec<TtyRenderElements> {
    let groups =
        window_render::layer_surface_popup_groups(renderer, output, layer_surface, scale, 1.0);
    if groups.is_empty() {
        return Vec::new();
    }
    let output_loc = output.current_location();
    let mut elements = Vec::new();
    for (popup_id, local_rect, local_buffer_origin, popup_surface, raw_elements) in groups {
        // Surface policy applies to the popup's raw surface elements whether
        // or not an effect is configured for it.
        let ignore_opaque = matches!(
            surface_policies
                .get(&popup_id)
                .map(|policy| policy.opaque_region),
            Some(crate::ssd::OpaqueRegionPolicy::Ignore)
        );
        let popup_elements = raw_elements
            .into_iter()
            .map(|element| {
                if ignore_opaque {
                    TtyRenderElements::PolicyWindow(
                        crate::backend::visual::IgnoredOpaqueRegionElement::from_element(element),
                    )
                } else {
                    TtyRenderElements::Window(element)
                }
            })
            .collect::<Vec<_>>();
        let protocol_background = popup_protocol_background_elements(
            renderer,
            output,
            output_geo,
            scale,
            &popup_id,
            &popup_surface,
            smithay::utils::Point::from((
                output_loc.x + local_buffer_origin.x,
                output_loc.y + local_buffer_origin.y,
            )),
            configured_background_effect,
            popup_framebuffer_effect_states,
        );
        let Some(effects) = configured_popup_effects.get(&popup_id) else {
            elements.extend(popup_elements);
            elements.extend(protocol_background);
            continue;
        };
        let popup_rect = crate::ssd::LogicalRect::new(
            output_loc.x + local_rect.x,
            output_loc.y + local_rect.y,
            local_rect.width,
            local_rect.height,
        );
        elements.extend(compose_one_popup_elements(
            renderer,
            output,
            output_geo,
            scale,
            &popup_id,
            popup_rect,
            effects,
            popup_elements,
            popup_effect_cache,
            popup_framebuffer_effect_states,
        ));
        elements.extend(protocol_background);
    }
    elements
}

/// Backdrop-effect elements for a popup that requested background blur via
/// `ext-background-effect-v1` (fcitx5's candidate window does this). The
/// configured `COMPOSITOR.effect.background_effect` pipeline renders behind
/// the popup, clipped to the client's requested blur region. Only
/// framebuffer-resolvable pipelines are supported — popups render inline
/// with their parent's element stream, so there is no offline "scene below
/// the popup" capture (same restriction as popup `behind` effects).
#[allow(clippy::too_many_arguments)]
fn popup_protocol_background_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    popup_id: &str,
    popup_surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    buffer_origin: smithay::utils::Point<i32, Logical>,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
    popup_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
) -> Vec<TtyRenderElements> {
    let Some(config) = configured_background_effect else {
        return Vec::new();
    };
    let rects =
        window_render::protocol_background_effect_rects_for_popup(popup_surface, buffer_origin);
    if rects.is_empty() {
        return Vec::new();
    }
    if !config.effect.supports_popup_framebuffer_backdrop() {
        return Vec::new();
    }
    let stable_key = format!("{}@popup-protocol-background@{}", popup_id, output.name());
    match crate::backend::shader_effect::framebuffer_backdrop_element_for_output_rects_with_popup_source(
        renderer,
        popup_framebuffer_effect_states
            .entry(stable_key)
            .or_default(),
        &rects,
        config.effect.clone(),
        output_geo,
        scale,
        1.0,
        None,
    ) {
        Ok(Some(element)) => vec![TtyRenderElements::Decoration(
            decoration::DecorationSceneElements::Backdrop(element),
        )],
        Ok(None) => Vec::new(),
        Err(error) => {
            warn!(
                popup_id,
                ?error,
                "failed to build popup protocol background effect"
            );
            Vec::new()
        }
    }
}

/// Render all layer-shell popups in one front-most pass.
///
/// `zwlr_layer_surface_v1.get_popup` makes the popup a child of its layer
/// surface, but placing it directly next to a Bottom-layer parent would leave
/// it behind ordinary toplevels. This mirrors Hyprland's separate layer-popup
/// pass while preserving the normal layer ordering for the parent roots.
fn layer_popup_scene_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    // Front to back, like the elements.
    kinds: &[crate::backend::composition::LayerKind],
    configured_popup_effects: &std::collections::HashMap<String, crate::ssd::WindowEffectConfig>,
    surface_policies: &std::collections::HashMap<String, crate::ssd::SurfacePolicy>,
    popup_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    popup_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
) -> Vec<TtyRenderElements> {
    let kinds: Vec<_> = kinds.iter().map(|kind| kind.wlr()).collect();
    crate::backend::window::layer_surfaces_on(output, &kinds)
        .into_iter()
        .flat_map(|layer_surface| {
            composed_popup_scene_elements(
                renderer,
                output,
                output_geo,
                scale,
                &layer_surface,
                configured_popup_effects,
                surface_policies,
                popup_effect_cache,
                popup_framebuffer_effect_states,
                configured_background_effect,
            )
        })
        .collect()
}

/// Display elements for all popups of a toplevel window, each composed with
/// its configured popup effects. `location` is the window's output-local
/// physical render location (same as `popup_elements` receives). Used only
/// while the window's visual transform is identity: effect elements cannot
/// ride the window animation transform, so animating windows fall back to the
/// raw popup pass-through.
fn composed_window_popup_scene_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    window: &smithay::desktop::Window,
    location: Point<i32, smithay::utils::Physical>,
    alpha: f32,
    configured_popup_effects: &std::collections::HashMap<String, crate::ssd::WindowEffectConfig>,
    popup_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    popup_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
) -> Vec<TtyRenderElements> {
    let groups =
        window_render::window_popup_groups(window, renderer, location, output_geo, scale, alpha);
    if groups.is_empty() {
        return Vec::new();
    }
    let mut elements = Vec::new();
    for (popup_id, popup_rect, buffer_origin, popup_surface, raw_elements) in groups {
        let popup_elements = raw_elements
            .into_iter()
            .map(TtyRenderElements::Window)
            .collect::<Vec<_>>();
        let protocol_background = popup_protocol_background_elements(
            renderer,
            output,
            output_geo,
            scale,
            &popup_id,
            &popup_surface,
            buffer_origin,
            configured_background_effect,
            popup_framebuffer_effect_states,
        );
        let Some(effects) = configured_popup_effects.get(&popup_id) else {
            elements.extend(popup_elements);
            elements.extend(protocol_background);
            continue;
        };
        elements.extend(compose_one_popup_elements(
            renderer,
            output,
            output_geo,
            scale,
            &popup_id,
            popup_rect,
            effects,
            popup_elements,
            popup_effect_cache,
            popup_framebuffer_effect_states,
        ));
        elements.extend(protocol_background);
    }
    elements
}

/// Compose a single popup's display elements with its assigned effects.
/// Shared by the layer-popup and window-popup paths.
fn compose_one_popup_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    popup_id: &str,
    popup_rect: crate::ssd::LogicalRect,
    effects: &crate::ssd::WindowEffectConfig,
    popup_elements: Vec<TtyRenderElements>,
    popup_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    popup_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
) -> Vec<TtyRenderElements> {
    {
        let mut render_slot = |placement: &'static str,
                               effect: &crate::ssd::WindowEffectSlot|
         -> Vec<TtyRenderElements> {
            if !matches!(effect.effect.input, EffectInput::PopupSource(_)) {
                return Vec::new();
            }
            let signature =
                window_effect_signature(placement, popup_rect, effect, scale, &popup_elements);
            let (element_id, commit_counter) = layer_effect_element_state(
                popup_effect_cache,
                format!("{}@{}@{}", popup_id, placement, output.name()),
                signature,
            );
            window_effect_elements(
                renderer,
                output,
                output_geo,
                scale,
                popup_id,
                placement,
                element_id,
                commit_counter,
                popup_rect,
                effect,
                Default::default(),
                &popup_elements,
            )
            .inspect_err(|error| {
                warn!(
                    popup_id,
                    placement,
                    ?error,
                    "failed to build popup source effect"
                );
            })
            .unwrap_or_default()
        };

        let in_front = effects
            .in_front
            .as_ref()
            .map(|effect| render_slot("popup-in-front", effect))
            .unwrap_or_default();
        let replacement = effects
            .replace
            .as_ref()
            .map(|effect| render_slot("popup-replace", effect))
            .unwrap_or_default();
        let behind_root = effects
            .behind_root_surface
            .as_ref()
            .map(|effect| render_slot("popup-behind-root-surface", effect))
            .unwrap_or_default();
        let behind_popup_source = effects
            .behind
            .as_ref()
            .filter(|effect| matches!(effect.effect.input, EffectInput::PopupSource(_)))
            .map(|effect| render_slot("popup-behind", effect))
            .unwrap_or_default();
        // `behind` with a backdrop input: popups render inline with their
        // parent's element stream, so there is no offline "scene below the
        // popup" capture. Framebuffer-resolvable effects sample whatever has
        // already been drawn below them at draw time, which is exactly the
        // content behind the popup (including its parent).
        let behind_backdrop = effects
            .behind
            .as_ref()
            .filter(|effect| !matches!(effect.effect.input, EffectInput::PopupSource(_)))
            .filter(|effect| effect.effect.supports_popup_framebuffer_backdrop())
            .and_then(|effect| {
                let rect = expand_logical_rect(popup_rect, effect.outsets);
                let stable_key =
                    format!("{}@popup-behind-framebuffer@{}", popup_id, output.name());
                let popup_source = if effect.effect.uses_popup_source_input() {
                    let mut tracker =
                        smithay::backend::renderer::damage::OutputDamageTracker::new(
                            (0, 0),
                            1.0,
                            Transform::Normal,
                        );
                    capture_snapshot_from_output_elements(
                        renderer,
                        output_geo,
                        rect,
                        scale,
                        None,
                        &mut tracker,
                        &popup_elements,
                    )
                    .ok()
                    .flatten()
                    .map(|snapshot| snapshot.texture)
                } else {
                    None
                };
                if effect.effect.uses_popup_source_input() && popup_source.is_none() {
                    return None;
                }
                crate::backend::shader_effect::framebuffer_backdrop_element_for_output_rects_with_popup_source(
                    renderer,
                    popup_framebuffer_effect_states
                        .entry(stable_key)
                        .or_default(),
                    &[rect],
                    effect.effect.clone(),
                    output_geo,
                    scale,
                    1.0,
                    popup_source,
                )
                .inspect_err(|error| {
                    warn!(popup_id, ?error, "failed to build popup behind effect");
                })
                .ok()
                .flatten()
            })
            .map(|element| {
                vec![TtyRenderElements::Decoration(
                    decoration::DecorationSceneElements::Backdrop(element),
                )]
            })
            .unwrap_or_default();

        let mut elements = Vec::new();
        elements.extend(in_front);
        if replacement.is_empty() {
            elements.extend(popup_elements);
        } else {
            elements.extend(replacement);
        }
        elements.extend(behind_root);
        elements.extend(behind_popup_source);
        elements.extend(behind_backdrop);
        elements
    }
}

fn expand_logical_rect(
    rect: crate::ssd::LogicalRect,
    outsets: crate::ssd::EffectOutsets,
) -> crate::ssd::LogicalRect {
    crate::ssd::LogicalRect::new(
        rect.x.saturating_sub(outsets.left),
        rect.y.saturating_sub(outsets.top),
        rect.width
            .saturating_add(outsets.left)
            .saturating_add(outsets.right),
        rect.height
            .saturating_add(outsets.top)
            .saturating_add(outsets.bottom),
    )
}

fn backdrop_shader_elements_for_window(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    _window_commit_times: &std::collections::HashMap<smithay::desktop::Window, std::time::Duration>,
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    windows_top_to_bottom: &[smithay::desktop::Window],
    // What the plan draws below the window stack, nearest first.
    below: &[crate::backend::composition::BackdropItem],
    // The stack was picked by id: hidden windows in it still show.
    force_visible: bool,
    window_index: usize,
    window: &smithay::desktop::Window,
    alpha: f32,
    has_backdrop_source: bool,
    apply_visual_transform: bool,
    prefer_framebuffer_backdrops: bool,
) -> Vec<(
    usize,
    crate::backend::shader_effect::StableBackdropTextureElement,
    bool,
)> {
    if !has_backdrop_source {
        let Some(decoration) = window_decorations.get(window) else {
            return Vec::new();
        };
        if !decoration.shader_buffers.iter().any(|cached| {
            cached.shader.is_texture_backed()
                && (!prefer_framebuffer_backdrops || !cached.shader.supports_framebuffer_backdrop())
        }) {
            return Vec::new();
        }
    }
    let Some(decoration) = window_decorations.get(window).cloned() else {
        return Vec::new();
    };
    let lower_windows = windows_top_to_bottom
        .iter()
        .skip(window_index + 1)
        .cloned()
        .collect::<Vec<_>>();
    let lower = crate::backend::composition::BackdropItem::Windows {
        windows: lower_windows,
        output_origin: output_geo.loc,
        force_visible,
    };
    let backdrop_items: Vec<&crate::backend::composition::BackdropItem> =
        std::iter::once(&lower).chain(below).collect();
    let xray_below = crate::backend::composition::xray_items(&backdrop_items);

    decoration
        .shader_buffers
        .clone()
        .iter()
        .filter(|cached| {
            cached.shader.is_texture_backed()
                && (!prefer_framebuffer_backdrops
                    || !cached.shader.supports_framebuffer_backdrop())
        })
        .filter_map(|cached| {
            let cache_key = format!(
                "{}@{}@{}",
                cached.stable_key,
                output.name(),
                if apply_visual_transform {
                    "visual"
                } else {
                    "raw"
                }
            );
            let uses_backdrop = cached.shader.uses_backdrop_input();
            let uses_xray = cached.shader.uses_xray_backdrop_input();
            let render_as_backdrop = uses_backdrop || uses_xray;
            let root_rect = decoration.layout.root.rect;
            let mut hasher = SignatureHasher::default();
            cached.stable_key.hash(&mut hasher);
            let display_rect = if apply_visual_transform {
                crate::backend::visual::transformed_rect(
                    cached.rect,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                )
            } else {
                cached.rect
            };
            let display_rect_precise = cached
                .rect_precise
                .map(|rect| {
                    if apply_visual_transform {
                        crate::backend::visual::transformed_precise_rect(
                            rect,
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        )
                    } else {
                        rect
                    }
                })
                .or_else(|| {
                    Some(crate::backend::visual::precise_rect_from_logical(
                        display_rect,
                    ))
                });
            // Keep the effect sampling space aligned with the geometry space used for the element
            // itself. In snapshot mode `display_rect` is intentionally left raw so the complete
            // window can be captured once and transformed once; continuing to sample backdrop
            // input from a separately transformed rect here reintroduces the old per-element
            // transform path and causes subtle wobble/tearing on shader-backed nodes.
            let source_effect_rect = display_rect;
            let source_effect_rect_precise = display_rect_precise.unwrap_or_else(|| {
                crate::backend::visual::precise_rect_from_logical(source_effect_rect)
            });
            (
                source_effect_rect.x,
                source_effect_rect.y,
                source_effect_rect.width,
                source_effect_rect.height,
                output_geo.loc.x,
                output_geo.loc.y,
                output_geo.size.w,
                output_geo.size.h,
            )
                .hash(&mut hasher);
            let blur_padding = cached.shader.capture_padding.max(0);
            (blur_padding, cached.clip_radius).hash(&mut hasher);
            hash_debug(&mut hasher, &cached.shader);
            let capture_geo = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    source_effect_rect.x - blur_padding,
                    source_effect_rect.y - blur_padding,
                )),
                (
                    source_effect_rect.width + blur_padding * 2,
                    source_effect_rect.height + blur_padding * 2,
                )
                    .into(),
            );
            let actual_capture_geo = capture_geo.intersection(output_geo).unwrap_or(capture_geo);
            let capture_origin_physical =
                crate::backend::visual::logical_point_to_physical_point_global_edges(
                    actual_capture_geo.loc,
                    output_geo.loc,
                    scale,
                );
            (
                actual_capture_geo.loc.x,
                actual_capture_geo.loc.y,
                actual_capture_geo.size.w,
                actual_capture_geo.size.h,
                capture_origin_physical.x,
                capture_origin_physical.y,
            )
                .hash(&mut hasher);
            if uses_backdrop || uses_xray {
                hash_backdrop_items(
                    &mut hasher,
                    space,
                    window_decorations,
                    output,
                    if uses_backdrop { &backdrop_items } else { xray_below },
                    source_effect_rect,
                );
            }
            let signature = hasher.finish();
            let source_damage_entries = {
                let mut entries = Vec::new();
                if uses_backdrop || uses_xray {
                    entries.extend(collect_backdrop_item_damage(
                        window_decorations,
                        if uses_backdrop { &backdrop_items } else { xray_below },
                        window_source_damage,
                        lower_layer_source_damage,
                        upper_layer_source_damage,
                    ));
                }
                entries
            };
            if crate::env_flag!("SHOJI_SOURCE_DAMAGE_DEBUG") && (uses_backdrop || uses_xray) && !source_damage_entries.is_empty() {
                tracing::info!(
                    stable_key = %cached.stable_key,
                    source_effect_rect = ?source_effect_rect,
                    uses_backdrop,
                    uses_xray,
                    source_damage_count = source_damage_entries.len(),
                    owners = ?source_damage_entries.iter().map(|e| &e.owner).collect::<Vec<_>>(),
                    rects = ?source_damage_entries.iter().map(|e| &e.rect).collect::<Vec<_>>(),
                    "window-backdrop on-source-damage-box check [tty]"
                );
            }
            let source_damage_hit = crate::backend::shader_effect::source_damage_intersects_rect(
                &cached.shader,
                smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((source_effect_rect.x, source_effect_rect.y)),
                    (source_effect_rect.width, source_effect_rect.height).into(),
                ),
                &source_damage_entries,
            );
            if crate::env_flag!("SHOJI_SOURCE_DAMAGE_DEBUG") && (uses_backdrop || uses_xray) && !source_damage_entries.is_empty() {
                tracing::info!(
                    stable_key = %cached.stable_key,
                    source_damage_hit,
                    "window-backdrop on-source-damage-box result [tty]"
                );
            }
            let existing_cache = window_decorations
                .get(window)
                .and_then(|d| d.backdrop_cache.get(&cache_key))
                .cloned();

            if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
                tracing::info!(
                    window_id = %decoration.snapshot.id,
                    title = %decoration.snapshot.title,
                    app_id = ?decoration.snapshot.app_id,
                    stable_key = %cached.stable_key,
                    source_effect_rect = ?source_effect_rect,
                    source_effect_rect_precise = ?source_effect_rect_precise,
                    display_rect = ?display_rect,
                    display_rect_precise = ?display_rect_precise,
                    root_rect = ?root_rect,
                    output_geo = ?output_geo,
                    blur_padding,
                    capture_geo = ?capture_geo,
                    actual_capture_geo = ?actual_capture_geo,
                    capture_origin_physical = ?capture_origin_physical,
                    apply_visual_transform,
                    uses_backdrop,
                    uses_xray,
                    has_existing_cache = existing_cache.is_some(),
                    "backdrop debug: window shader rects"
                );
            }

            if !matches!(
                cached.shader.invalidate_policy(),
                crate::ssd::EffectInvalidationPolicy::Always
            ) && !source_damage_hit
                && let Some(existing) = existing_cache
                    .clone()
                    .filter(|existing| existing.signature == signature)
                {
                    let local_rect = smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            display_rect.x - root_rect.x,
                            display_rect.y - root_rect.y,
                        )),
                        (display_rect.width, display_rect.height).into(),
                    );
                    let clip_rect = {
                        let precise_clip = display_rect_precise
                            .zip(cached.clip_rect_precise.map(|clip| {
                                if apply_visual_transform {
                                    crate::backend::visual::transformed_precise_rect(
                                        clip,
                                        decoration.layout.root.rect,
                                        decoration.visual_transform,
                                    )
                                } else {
                                    clip
                                }
                            }))
                            .map(|(rect, clip)| {
                                crate::backend::visual::snapped_precise_logical_rect_in_root_frame_area_space(
                                    clip,
                                    rect,
                                    display_rect.width,
                                    display_rect.height,
                                    root_rect,
                                    decoration.root_subpixel_offset,
                                    output_geo,
                                    scale,
                                )
                            });
                        precise_clip.or_else(|| {
                            cached.clip_rect.map(|clip_rect| {
                                let clip = if apply_visual_transform {
                                    crate::backend::visual::transformed_rect(
                                        clip_rect,
                                        decoration.layout.root.rect,
                                        decoration.visual_transform,
                                    )
                                } else {
                                    clip_rect
                                };
                                let rect = display_rect_precise.unwrap_or_else(|| {
                                    crate::backend::visual::precise_rect_from_logical(display_rect)
                                });
                                crate::backend::visual::snapped_precise_logical_rect_in_root_frame_area_space(
                                    crate::backend::visual::precise_rect_from_logical(clip),
                                    rect,
                                    display_rect.width,
                                    display_rect.height,
                                    root_rect,
                                    decoration.root_subpixel_offset,
                                    output_geo,
                                    scale,
                                )
                            })
                        })
                    };
                    let local_sample_rect = smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            source_effect_rect.x - output_geo.loc.x,
                            source_effect_rect.y - output_geo.loc.y,
                        )),
                        (source_effect_rect.width, source_effect_rect.height).into(),
                    );
                    let local_capture_rect = local_sample_rect;
                    let sample_region =
                        crate::backend::visual::precise_logical_rect_to_physical_buffer_rect(
                            source_effect_rect_precise,
                            actual_capture_geo.loc,
                            scale,
                        );
                    let geometry = display_rect_precise
                        .map(|rect| {
                            crate::backend::visual::relative_physical_rect_from_root_precise(
                                rect,
                                root_rect,
                                decoration.root_subpixel_offset,
                                output_geo,
                                scale,
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::backend::visual::relative_physical_rect_from_root_global_origin_size(
                                display_rect,
                                root_rect,
                                output_geo,
                                scale,
                            )
                        });
                    let element =
                        crate::backend::shader_effect::backdrop_shader_element_with_geometry(
                            renderer,
                            existing.id.clone(),
                            existing.commit_counter,
                            existing.texture,
                            local_rect,
                            geometry,
                            local_sample_rect,
                            local_capture_rect,
                            &cached.shader,
                            alpha,
                            scale.x as f32,
                            [0.0, 0.0],
                            clip_rect,
                            cached
                                .clip_radius_precise
                                .unwrap_or(cached.clip_radius as f32),
                            format!(
                                "window-backdrop:{}:{}",
                                decoration.snapshot.id, cached.stable_key
                            ),
                        )
                        .ok()?;
                    if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
                        tracing::info!(
                            window_id = %decoration.snapshot.id,
                            title = %decoration.snapshot.title,
                            app_id = ?decoration.snapshot.app_id,
                            stable_key = %cached.stable_key,
                            local_rect = ?local_rect,
                            local_sample_rect = ?local_sample_rect,
                            local_capture_rect = ?local_capture_rect,
                            sample_region = ?sample_region,
                            geometry = ?geometry,
                            from_cache = true,
                            "backdrop debug: window shader element"
                        );
                    }
                    if crate::env_flag!("SHOJI_GAP_DEBUG") {
                        let geometry =
                            smithay::backend::renderer::element::Element::geometry(&element, scale);
                        let sample_region_screen = (
                            capture_origin_physical.x as f64 + sample_region.loc.x,
                            capture_origin_physical.y as f64 + sample_region.loc.y,
                            sample_region.size.w,
                            sample_region.size.h,
                        );
                        let backdrop_sample_key =
                            format!("{}:{}:{}", output.name(), decoration.snapshot.id, cached.stable_key);
                        let previous_backdrop_sample =
                            previous_backdrop_sample_state(
                                &backdrop_sample_key,
                                BackdropSampleFrameState {
                                    sample_screen_rect: Some(sample_region_screen),
                                },
                            );
                        let sample_screen_delta = previous_backdrop_sample
                            .and_then(|state| state.sample_screen_rect)
                            .map(|previous| {
                                (
                                    sample_region_screen.0 - previous.0,
                                    sample_region_screen.1 - previous.1,
                                    sample_region_screen.2 - previous.2,
                                    sample_region_screen.3 - previous.3,
                                )
                            });
                        tracing::info!(
                            stable_key = %cached.stable_key,
                            rect = ?cached.rect,
                            display_rect = ?display_rect,
                            local_rect = ?local_rect,
                            local_sample_rect = ?local_sample_rect,
                            local_capture_rect = ?local_capture_rect,
                            sample_region = ?sample_region,
                            sample_region_screen = ?sample_region_screen,
                            sample_screen_delta = ?sample_screen_delta,
                            clip_rect = ?cached.clip_rect,
                            geometry = ?geometry,
                            "gap debug window backdrop element"
                        );
                    }
                    return Some((cached.order, element, render_as_backdrop));
                }
            let mut backdrop_scene: Vec<TtyRenderElements> = Vec::new();
            let backdrop_texture = if uses_backdrop {
                backdrop_scene.extend(backdrop_items_capture_scene(
                    renderer,
                    space,
                    window_decorations,
                    output,
                    actual_capture_geo,
                    capture_origin_physical,
                    scale,
                    &backdrop_items,
                ));
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-window-backdrop",
                    actual_capture_geo,
                    scale,
                    &backdrop_scene,
                )
            } else {
                None
            };
            let mut xray_scene: Vec<TtyRenderElements> = Vec::new();
            let xray_texture = if uses_xray {
                xray_scene.extend(backdrop_items_capture_scene(
                    renderer,
                    space,
                    window_decorations,
                    output,
                    actual_capture_geo,
                    capture_origin_physical,
                    scale,
                    xray_below,
                ));
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-window-xray",
                    actual_capture_geo,
                    scale,
                    &xray_scene,
                )
            } else {
                None
            };
            let input_texture = backdrop_texture
                .clone()
                .or_else(|| xray_texture.clone())
                .or_else(|| crate::backend::shader_effect::solid_white_texture(renderer).ok())?;
            let geometry = display_rect_precise
                .map(|rect| {
                    crate::backend::visual::relative_physical_rect_from_root_precise(
                        rect,
                        root_rect,
                        decoration.root_subpixel_offset,
                        output_geo,
                        scale,
                    )
                })
                .unwrap_or_else(|| {
                    crate::backend::visual::relative_physical_rect_from_root_global_origin_size(
                        display_rect,
                        root_rect,
                        output_geo,
                        scale,
                    )
                });
            let root_origin_physical = crate::backend::visual::root_physical_origin_precise(
                root_rect,
                decoration.root_subpixel_offset,
                output_geo,
                scale,
            );
            let final_backdrop_screen_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    root_origin_physical.x + geometry.loc.x,
                    root_origin_physical.y + geometry.loc.y,
                )),
                geometry.size,
            );
            let sample_region = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    (final_backdrop_screen_rect.loc.x - capture_origin_physical.x) as f64,
                    (final_backdrop_screen_rect.loc.y - capture_origin_physical.y) as f64,
                )),
                (
                    final_backdrop_screen_rect.size.w as f64,
                    final_backdrop_screen_rect.size.h as f64,
                )
                    .into(),
            );
            if crate::env_flag!("SHOJI_GAP_SHADER_READBACK_DEBUG") {
                crate::backend::shader_effect::log_gap_texture_region_readback(
                    renderer,
                    &input_texture,
                    None,
                    crate::backend::visual::logical_size_to_physical_buffer_size(
                        actual_capture_geo.size.w,
                        actual_capture_geo.size.h,
                        scale,
                    ),
                    "shader-effect-capture-full",
                    &cached.stable_key,
                    &output.name(),
                    &cached.stable_key,
                );
            }
            if crate::env_flag!("SHOJI_GAP_DEBUG") {
                let (backdrop_union, backdrop_first) =
                    debug_scene_geometry_snapshot(&backdrop_scene, scale);
                let (xray_union, xray_first) = debug_scene_geometry_snapshot(&xray_scene, scale);
                tracing::info!(
                    window_id = %decoration.snapshot.id,
                    stable_key = %cached.stable_key,
                    source_effect_rect = ?source_effect_rect,
                    source_effect_rect_precise = ?source_effect_rect_precise,
                    actual_capture_geo = ?actual_capture_geo,
                    capture_origin_physical = ?capture_origin_physical,
                    final_backdrop_screen_rect = ?final_backdrop_screen_rect,
                    sample_region = ?sample_region,
                    backdrop_union = ?backdrop_union,
                    backdrop_first = ?backdrop_first,
                    xray_union = ?xray_union,
                    xray_first = ?xray_first,
                    "gap debug tty backdrop capture scene"
                );
            }
            let output_size = (
                final_backdrop_screen_rect.size.w,
                final_backdrop_screen_rect.size.h,
            );
            if crate::env_flag!("SHOJI_GAP_SHADER_READBACK_DEBUG") {
                crate::backend::shader_effect::log_gap_texture_region_readback(
                    renderer,
                    &input_texture,
                    Some(sample_region),
                    output_size,
                    "shader-effect-input",
                    &cached.stable_key,
                    &output.name(),
                    &cached.stable_key,
                );
            }
            let texture = crate::backend::shader_effect::apply_effect_pipeline_cached_for_key(
                renderer,
                format!(
                    "tty:window-backdrop:{}:{}",
                    decoration.snapshot.id, cache_key
                ),
                input_texture,
                xray_texture,
                crate::backend::visual::logical_size_to_physical_buffer_size(
                    actual_capture_geo.size.w,
                    actual_capture_geo.size.h,
                    scale,
                ),
                Some(sample_region),
                Some(output_size),
                &cached.shader,
                cached.node_shape.effect_frame(None, scale.x),
            )
            .ok()?;
            if crate::env_flag!("SHOJI_GAP_SHADER_READBACK_DEBUG") {
                crate::backend::shader_effect::log_gap_texture_region_readback(
                    renderer,
                    &texture,
                    None,
                    output_size,
                    "shader-effect-output",
                    &cached.stable_key,
                    &output.name(),
                    &cached.stable_key,
                );
            }
            let commit_counter = window_decorations
                .get(window)
                .and_then(|d| d.backdrop_cache.get(&cache_key))
                .map(|existing| {
                    let mut counter = existing.commit_counter;
                    counter.increment();
                    counter
                })
                .unwrap_or_default();
            if let Some(window_decoration) = window_decorations.get_mut(window) {
                window_decoration.backdrop_cache.insert(
                    cache_key.clone(),
                    crate::backend::shader_effect::CachedBackdropTexture {
                        signature,
                        texture: texture.clone(),
                        id: smithay::backend::renderer::element::Id::new(),
                        commit_counter,
                        sub_elements: std::collections::HashMap::new(),
                    },
                );
            }
            let local_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    display_rect.x - root_rect.x,
                    display_rect.y - root_rect.y,
                )),
                (display_rect.width, display_rect.height).into(),
            );
            let clip_rect = {
                let precise_clip = display_rect_precise
                    .zip(cached.clip_rect_precise.map(|clip| {
                        if apply_visual_transform {
                            crate::backend::visual::transformed_precise_rect(
                                clip,
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            )
                        } else {
                            clip
                        }
                    }))
                    .map(|(rect, clip)| {
                        crate::backend::visual::snapped_precise_logical_rect_in_root_frame_area_space(
                            clip,
                            rect,
                            display_rect.width,
                            display_rect.height,
                            root_rect,
                            decoration.root_subpixel_offset,
                            output_geo,
                            scale,
                        )
                    });
                precise_clip.or_else(|| {
                    cached.clip_rect.map(|clip_rect| {
                        let clip = if apply_visual_transform {
                            crate::backend::visual::transformed_rect(
                                clip_rect,
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            )
                        } else {
                            clip_rect
                        };
                        let rect = display_rect_precise.unwrap_or_else(|| {
                            crate::backend::visual::precise_rect_from_logical(display_rect)
                        });
                        crate::backend::visual::snapped_precise_logical_rect_in_root_frame_area_space(
                            crate::backend::visual::precise_rect_from_logical(clip),
                            rect,
                            display_rect.width,
                            display_rect.height,
                            root_rect,
                            decoration.root_subpixel_offset,
                            output_geo,
                            scale,
                        )
                    })
                })
            };
            let local_sample_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    source_effect_rect.x - output_geo.loc.x,
                    source_effect_rect.y - output_geo.loc.y,
                )),
                (source_effect_rect.width, source_effect_rect.height).into(),
            );
            let local_capture_rect = local_sample_rect;
            let element = crate::backend::shader_effect::backdrop_shader_element_with_geometry(
                renderer,
                window_decorations
                    .get(window)
                    .and_then(|d| d.backdrop_cache.get(&cache_key))
                    .map(|cached| cached.id.clone())
                    .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                window_decorations
                    .get(window)
                    .and_then(|d| d.backdrop_cache.get(&cache_key))
                    .map(|cached| cached.commit_counter)
                    .unwrap_or_default(),
                texture,
                local_rect,
                geometry,
                local_sample_rect,
                local_capture_rect,
                &cached.shader,
                alpha,
                scale.x as f32,
                [0.0, 0.0],
                clip_rect,
                cached
                    .clip_radius_precise
                    .unwrap_or(cached.clip_radius as f32),
                format!(
                    "window-backdrop:{}:{}",
                    decoration.snapshot.id, cached.stable_key
                ),
            )
            .ok()?;
            if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
                tracing::info!(
                    window_id = %decoration.snapshot.id,
                    title = %decoration.snapshot.title,
                    app_id = ?decoration.snapshot.app_id,
                    stable_key = %cached.stable_key,
                    local_rect = ?local_rect,
                    local_sample_rect = ?local_sample_rect,
                    local_capture_rect = ?local_capture_rect,
                    sample_region = ?sample_region,
                    final_backdrop_screen_rect = ?final_backdrop_screen_rect,
                    geometry = ?geometry,
                    from_cache = false,
                    "backdrop debug: window shader element"
                );
            }
            if crate::env_flag!("SHOJI_GAP_DEBUG") {
                let geometry =
                    smithay::backend::renderer::element::Element::geometry(&element, scale);
                let sample_region_screen = (
                    capture_origin_physical.x as f64 + sample_region.loc.x,
                    capture_origin_physical.y as f64 + sample_region.loc.y,
                    sample_region.size.w,
                    sample_region.size.h,
                );
                let backdrop_sample_key =
                    format!("{}:{}:{}", output.name(), decoration.snapshot.id, cached.stable_key);
                let previous_backdrop_sample = previous_backdrop_sample_state(
                    &backdrop_sample_key,
                    BackdropSampleFrameState {
                        sample_screen_rect: Some(sample_region_screen),
                    },
                );
                let sample_screen_delta = previous_backdrop_sample
                    .and_then(|state| state.sample_screen_rect)
                    .map(|previous| {
                        (
                            sample_region_screen.0 - previous.0,
                            sample_region_screen.1 - previous.1,
                            sample_region_screen.2 - previous.2,
                            sample_region_screen.3 - previous.3,
                        )
                    });
                tracing::info!(
                    stable_key = %cached.stable_key,
                    rect = ?cached.rect,
                    display_rect = ?display_rect,
                    local_rect = ?local_rect,
                    local_sample_rect = ?local_sample_rect,
                    local_capture_rect = ?local_capture_rect,
                    sample_region = ?sample_region,
                    sample_region_screen = ?sample_region_screen,
                    sample_screen_delta = ?sample_screen_delta,
                    clip_rect = ?cached.clip_rect,
                    geometry = ?geometry,
                    "gap debug window backdrop element"
                );
            }
            Some((cached.order, element, render_as_backdrop))
        })
        .collect()
}

fn protocol_background_effect_rects_for_window(
    window: &smithay::desktop::Window,
    decoration: &crate::ssd::WindowDecorationState,
) -> Vec<crate::ssd::LogicalRect> {
    let smithay::desktop::WindowSurface::Wayland(surface) = window.underlying_surface() else {
        return Vec::new();
    };
    let wl_surface = surface.wl_surface();
    let blur_region = compositor::with_states(wl_surface, |states| {
        let mut cached = states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>();
        cached.current().blur_region.clone()
    });
    let Some(region) = blur_region else {
        return Vec::new();
    };

    let rects = crate::backend::window::region_rects_within_bounds(
        &region,
        crate::ssd::LogicalRect::new(
            0,
            0,
            decoration.client_rect.width,
            decoration.client_rect.height,
        ),
    )
    .into_iter()
    .map(|rect| {
        crate::ssd::LogicalRect::new(
            decoration.client_rect.x + rect.x,
            decoration.client_rect.y + rect.y,
            rect.width,
            rect.height,
        )
    })
    .collect::<Vec<_>>();

    if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
        let (surface_geometry, buffer_scale, buffer_delta) =
            compositor::with_states(wl_surface, |states| {
                let geometry = states
                    .cached_state
                    .get::<smithay::wayland::shell::xdg::SurfaceCachedState>()
                    .current()
                    .geometry;
                let mut attrs = states
                    .cached_state
                    .get::<smithay::wayland::compositor::SurfaceAttributes>();
                let attrs = attrs.current();
                (geometry, attrs.buffer_scale, attrs.buffer_delta)
            });
        tracing::info!(
            window_id = %decoration.snapshot.id,
            title = %decoration.snapshot.title,
            app_id = ?decoration.snapshot.app_id,
            client_rect = ?decoration.client_rect,
            root_rect = ?decoration.layout.root.rect,
            surface_geometry = ?surface_geometry,
            buffer_scale,
            buffer_delta = ?buffer_delta,
            blur_region_rects = ?rects,
            "backdrop debug: protocol window rects"
        );
    }

    rects
}

fn protocol_background_effect_rects_for_layer(
    output: &Output,
    layer_surface: &smithay::desktop::LayerSurface,
) -> Vec<crate::ssd::LogicalRect> {
    let wl_surface = layer_surface.wl_surface();
    let blur_region = compositor::with_states(wl_surface, |states| {
        let mut cached = states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>();
        cached.current().blur_region.clone()
    });
    let Some(region) = blur_region else {
        return Vec::new();
    };
    let layer_output = crate::output_mirror::content_output(output);
    let map = layer_map_for_output(&layer_output);
    let Some(layer_geo) = map.layer_geometry(layer_surface) else {
        return Vec::new();
    };
    drop(map);
    let output_loc = output.current_location();

    let rects = crate::backend::window::region_rects_within_bounds(
        &region,
        crate::ssd::LogicalRect::new(0, 0, layer_geo.size.w, layer_geo.size.h),
    )
    .into_iter()
    .map(|rect| {
        crate::ssd::LogicalRect::new(
            output_loc.x + layer_geo.loc.x + rect.x,
            output_loc.y + layer_geo.loc.y + rect.y,
            rect.width,
            rect.height,
        )
    })
    .collect::<Vec<_>>();

    if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
        tracing::info!(
            layer_surface = ?layer_surface.wl_surface().id(),
            output = %output.name(),
            layer_geo = ?layer_geo,
            output_loc = ?output_loc,
            blur_region_rects = ?rects,
            "backdrop debug: protocol layer rects"
        );
    }

    rects
}

fn collect_window_source_damage(
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    windows: impl IntoIterator<Item = smithay::desktop::Window>,
    source_damage: &[crate::state::OwnedDamageRect],
) -> Vec<crate::state::OwnedDamageRect> {
    let owners = windows
        .into_iter()
        .filter_map(|window| {
            window_decorations
                .get(&window)
                .map(|decoration| decoration.snapshot.id.clone())
        })
        .collect::<std::collections::HashSet<_>>();
    source_damage
        .iter()
        .filter(|entry| owners.contains(&entry.owner))
        .cloned()
        .collect()
}

fn collect_layer_source_damage(
    layers: impl IntoIterator<Item = smithay::desktop::LayerSurface>,
    source_damage: &[crate::state::OwnedDamageRect],
) -> Vec<crate::state::OwnedDamageRect> {
    let owners = layers
        .into_iter()
        .map(|layer| layer.wl_surface().id().protocol_id().to_string())
        .collect::<std::collections::HashSet<_>>();
    source_damage
        .iter()
        .filter(|entry| owners.contains(&entry.owner))
        .cloned()
        .collect()
}

fn logical_rects_intersect(lhs: crate::ssd::LogicalRect, rhs: crate::ssd::LogicalRect) -> bool {
    let left = lhs.x.max(rhs.x);
    let top = lhs.y.max(rhs.y);
    let right = (lhs.x + lhs.width).min(rhs.x + rhs.width);
    let bottom = (lhs.y + lhs.height).min(rhs.y + rhs.height);
    right > left && bottom > top
}

fn contributor_window_scene_rect(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    window: &smithay::desktop::Window,
) -> Option<(String, crate::ssd::LogicalRect)> {
    if let Some(decoration) = window_decorations.get(window) {
        return Some((
            decoration.snapshot.id.clone(),
            transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform),
        ));
    }
    let location = space.element_location(window)?;
    let bbox = window.bbox();
    Some((
        window
            .toplevel()
            .map(|surface| surface.wl_surface().id().protocol_id().to_string())
            .unwrap_or_else(|| "unknown".into()),
        crate::ssd::LogicalRect::new(
            location.x + bbox.loc.x,
            location.y + bbox.loc.y,
            bbox.size.w,
            bbox.size.h,
        ),
    ))
}

fn hash_window_scene_contributors(
    hasher: &mut SignatureHasher,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    windows: &[smithay::desktop::Window],
    effect_rect: crate::ssd::LogicalRect,
) {
    for window in windows {
        let Some((window_id, rect)) =
            contributor_window_scene_rect(space, window_decorations, window)
        else {
            continue;
        };
        if !logical_rects_intersect(rect, effect_rect) {
            continue;
        }
        window_id.hash(hasher);
        (rect.x, rect.y, rect.width, rect.height).hash(hasher);
    }
}

fn hash_layer_scene_contributors(
    hasher: &mut SignatureHasher,
    output: &Output,
    layers: &[smithay::desktop::LayerSurface],
    effect_rect: crate::ssd::LogicalRect,
) {
    let layer_output = crate::output_mirror::content_output(output);
    let map = layer_map_for_output(&layer_output);
    let output_loc = output.current_location();
    for layer in layers {
        let Some(geo) = map.layer_geometry(layer) else {
            continue;
        };
        let rect = crate::ssd::LogicalRect::new(
            output_loc.x + geo.loc.x,
            output_loc.y + geo.loc.y,
            geo.size.w,
            geo.size.h,
        );
        if !logical_rects_intersect(rect, effect_rect) {
            continue;
        }
        layer.wl_surface().id().protocol_id().hash(hasher);
        (rect.x, rect.y, rect.width, rect.height).hash(hasher);
    }
}

/// Hash what `items` show over `effect_rect`, for backdrop cache signatures.
fn hash_backdrop_items(
    hasher: &mut SignatureHasher,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    output: &Output,
    items: &[&crate::backend::composition::BackdropItem],
    effect_rect: crate::ssd::LogicalRect,
) {
    use crate::backend::composition::BackdropItem;
    for item in items {
        match item {
            BackdropItem::Windows { windows, .. } => hash_window_scene_contributors(
                hasher,
                space,
                window_decorations,
                windows,
                effect_rect,
            ),
            BackdropItem::Layers { surfaces, .. } => {
                hash_layer_scene_contributors(hasher, output, surfaces, effect_rect)
            }
            BackdropItem::Composited(composited) => composited.signature.hash(hasher),
        }
    }
}

/// Source damage of the windows and layers in `items`. What a plan composes
/// itself has none: its signature changes instead.
fn collect_backdrop_item_damage(
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    items: &[&crate::backend::composition::BackdropItem],
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
) -> Vec<crate::state::OwnedDamageRect> {
    use crate::backend::composition::BackdropItem;
    let mut entries = Vec::new();
    for item in items {
        match item {
            BackdropItem::Windows { windows, .. } => entries.extend(collect_window_source_damage(
                window_decorations,
                windows.iter().cloned(),
                window_source_damage,
            )),
            BackdropItem::Layers { surfaces, upper } => {
                entries.extend(collect_layer_source_damage(
                    surfaces.iter().cloned(),
                    if *upper {
                        upper_layer_source_damage
                    } else {
                        lower_layer_source_damage
                    },
                ))
            }
            BackdropItem::Composited(_) => {}
        }
    }
    entries
}

/// Front-to-back capture elements of `items` for a backdrop capture of
/// `capture_geo`, whose top-left corner is `capture_origin_physical`.
fn backdrop_items_capture_scene(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    output: &Output,
    capture_geo: smithay::utils::Rectangle<i32, Logical>,
    capture_origin_physical: Point<i32, smithay::utils::Physical>,
    scale: smithay::utils::Scale<f64>,
    items: &[&crate::backend::composition::BackdropItem],
) -> Vec<TtyRenderElements> {
    use crate::backend::composition::{BackdropItem, CompositedElement};
    let output_name = output.name();
    let mut scene = Vec::new();
    for item in items {
        match item {
            BackdropItem::Windows {
                windows,
                output_origin,
                force_visible,
            } => {
                for window in windows {
                    if let Ok(mut elements) = window_scene_elements_for_capture(
                        renderer,
                        space,
                        window_decorations,
                        *output_origin,
                        capture_geo,
                        capture_origin_physical,
                        scale,
                        window,
                        force_visible.then_some(output_name.as_str()),
                    ) {
                        scene.append(&mut elements);
                    }
                }
            }
            BackdropItem::Layers { surfaces, .. } => {
                for layer in surfaces {
                    if let Ok(mut elements) = layer_surface_scene_elements_for_capture(
                        renderer,
                        output,
                        capture_geo,
                        capture_origin_physical,
                        scale,
                        layer,
                        true,
                    ) {
                        scene.append(&mut elements);
                    }
                }
            }
            BackdropItem::Composited(composited) => {
                scene.push(
                    match composited.capture_element(renderer, capture_origin_physical) {
                        CompositedElement::Texture(element) => {
                            TtyRenderElements::Composited(element)
                        }
                        CompositedElement::Solid(element) => TtyRenderElements::Blink(element),
                        CompositedElement::Paint(element) => TtyRenderElements::Decoration(
                            crate::backend::decoration::DecorationSceneElements::Paint(element),
                        ),
                    },
                );
            }
        }
    }
    scene
}

fn layer_surface_scene_elements_for_capture(
    renderer: &mut GlesRenderer,
    output: &Output,
    _capture_geo: smithay::utils::Rectangle<i32, Logical>,
    capture_origin_physical: Point<i32, smithay::utils::Physical>,
    scale: smithay::utils::Scale<f64>,
    layer_surface: &smithay::desktop::LayerSurface,
    // A backdrop mask wants the layer's own silhouette: its popups carry
    // their own behind effect and are composited above it.
    include_popups: bool,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let capture_visual = WindowVisualState {
        origin: smithay::utils::Point::from((0, 0)),
        scale: smithay::utils::Scale::from((1.0, 1.0)),
        translation: crate::backend::visual::logical_point_to_relative_physical_point_from_origin(
            output.current_location(),
            output.current_location(),
            capture_origin_physical,
            scale,
        ),
        opacity: 1.0,
    };
    Ok(transform_window_elements(
        if include_popups {
            window_render::layer_surface_elements(renderer, output, layer_surface, scale, 1.0)
        } else {
            window_render::layer_surface_root_elements(renderer, output, layer_surface, scale, 1.0)
        },
        capture_visual,
        TtyRenderElements::Window,
        TtyRenderElements::TransformedWindow,
    ))
}

fn configured_background_effect_elements_for_layer(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    // What the plan draws below the layers of this pass, nearest first.
    below: &[crate::backend::composition::BackdropItem],
    // Top/Overlay layers stacked below `layer_surface` (front-to-back). They
    // sit above all toplevel windows, so backdrop captures must include them
    // or an overlay's blur would miss any overlay/top layer behind it.
    upper_layers_below: &[smithay::desktop::LayerSurface],
    layer_surface: &smithay::desktop::LayerSurface,
    alpha: f32,
    layer_backdrop_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::CachedBackdropTexture,
    >,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
    custom_background: Option<&crate::ssd::WindowEffectSlot>,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let layer_id = crate::ssd::layer_runtime_id(layer_surface);
    let Some(backdrop_effect) = custom_background
        .map(|slot| &slot.effect)
        .or(configured_background_effect.map(|config| &config.effect))
    else {
        return Ok(Vec::new());
    };
    let rects = if let Some(effect) = custom_background {
        layer_surface_logical_rect(output, layer_surface)
            .and_then(|rect| {
                window_render::layer_effect_region_bounds(layer_surface, rect, effect.region)
            })
            .map(|rect| vec![expand_logical_rect(rect, effect.outsets)])
            .unwrap_or_default()
    } else {
        protocol_background_effect_rects_for_layer(output, layer_surface)
    };
    if rects.is_empty() {
        return Ok(Vec::new());
    }

    let Some(effect_rect) = crate::backend::window::bounding_box_for_rects(&rects) else {
        return Ok(Vec::new());
    };
    let blur_padding = backdrop_effect.capture_padding.max(0);
    let capture_geo = smithay::utils::Rectangle::new(
        smithay::utils::Point::from((effect_rect.x - blur_padding, effect_rect.y - blur_padding)),
        (
            effect_rect.width + blur_padding * 2,
            effect_rect.height + blur_padding * 2,
        )
            .into(),
    );
    let actual_capture_geo = capture_geo.intersection(output_geo).unwrap_or(capture_geo);
    let capture_origin_physical =
        crate::backend::visual::logical_point_to_physical_point_global_edges(
            actual_capture_geo.loc,
            output_geo.loc,
            scale,
        );
    let below: Vec<&crate::backend::composition::BackdropItem> = below.iter().collect();
    let xray_below = crate::backend::composition::xray_items(&below);
    let uses_backdrop = backdrop_effect.uses_backdrop_input();
    let uses_xray = backdrop_effect.uses_xray_backdrop_input();
    if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
        tracing::info!(
            layer_surface = ?layer_surface.wl_surface().id(),
            layer_id = %layer_id,
            output = %output.name(),
            effect_rect = ?effect_rect,
            output_geo = ?output_geo,
            blur_padding,
            capture_geo = ?capture_geo,
            actual_capture_geo = ?actual_capture_geo,
            capture_origin_physical = ?capture_origin_physical,
            scale = ?scale,
            uses_backdrop,
            uses_xray,
            "backdrop debug: layer effect rects"
        );
    }
    let relevant_source_damage = {
        let mut entries = Vec::new();
        if uses_backdrop || uses_xray {
            entries.extend(collect_backdrop_item_damage(
                window_decorations,
                if uses_backdrop { &below } else { xray_below },
                window_source_damage,
                lower_layer_source_damage,
                upper_layer_source_damage,
            ));
        }
        if uses_backdrop {
            entries.extend(collect_layer_source_damage(
                upper_layers_below.iter().cloned(),
                upper_layer_source_damage,
            ));
        }
        if backdrop_effect.uses_layer_source_input() {
            entries.extend(collect_layer_source_damage(
                std::iter::once(layer_surface.clone()),
                upper_layer_source_damage,
            ));
        }
        entries
    };
    let stable_key = format!(
        "__layer_background_effect_{}_{}_top_{}x{}",
        output.name(),
        layer_id,
        effect_rect.width,
        effect_rect.height
    );
    let mut hasher = SignatureHasher::default();
    stable_key.hash(&mut hasher);
    if uses_backdrop || uses_xray {
        hash_backdrop_items(
            &mut hasher,
            space,
            window_decorations,
            output,
            if uses_backdrop { &below } else { xray_below },
            effect_rect,
        );
    }
    if uses_backdrop {
        hash_layer_scene_contributors(&mut hasher, output, upper_layers_below, effect_rect);
    }
    hash_debug(&mut hasher, &backdrop_effect);
    (
        effect_rect.x,
        effect_rect.y,
        effect_rect.width,
        effect_rect.height,
        capture_geo.loc.x,
        capture_geo.loc.y,
        capture_geo.size.w,
        capture_geo.size.h,
    )
        .hash(&mut hasher);
    let signature = hasher.finish();
    let source_damage_hit = crate::backend::shader_effect::source_damage_intersects_rect(
        backdrop_effect,
        smithay::utils::Rectangle::new(
            smithay::utils::Point::from((effect_rect.x, effect_rect.y)),
            (effect_rect.width, effect_rect.height).into(),
        ),
        &relevant_source_damage,
    );
    let captured_local_rect = smithay::utils::Rectangle::new(
        smithay::utils::Point::from((
            effect_rect.x - output_geo.loc.x,
            effect_rect.y - output_geo.loc.y,
        )),
        (effect_rect.width, effect_rect.height).into(),
    );
    let mut elements = Vec::new();
    if !matches!(
        backdrop_effect.invalidate_policy(),
        crate::ssd::EffectInvalidationPolicy::Always
    ) && !source_damage_hit
        && let Some(existing) = layer_backdrop_cache
            .get(&stable_key)
            .filter(|existing| existing.signature == signature)
            .cloned()
    {
        for rect in rects {
            let rect_key = format!(
                "{}:{}:{}:{}:{}",
                stable_key, rect.x, rect.y, rect.width, rect.height
            );
            let rect_local = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((rect.x - output_geo.loc.x, rect.y - output_geo.loc.y)),
                (rect.width, rect.height).into(),
            );
            if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
                tracing::info!(
                    layer_surface = ?layer_surface.wl_surface().id(),
                    output = %output.name(),
                    rect = ?rect,
                    rect_local = ?rect_local,
                    captured_local_rect = ?captured_local_rect,
                    from_cache = true,
                    "backdrop debug: layer effect element"
                );
            }
            elements.push(TtyRenderElements::Backdrop(
                crate::backend::shader_effect::backdrop_shader_element(
                    renderer,
                    existing
                        .sub_elements
                        .get(&rect_key)
                        .map(|entry| entry.id.clone())
                        .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                    existing
                        .sub_elements
                        .get(&rect_key)
                        .map(|entry| entry.commit_counter)
                        .unwrap_or_default(),
                    existing.texture.clone(),
                    rect_local,
                    rect_local,
                    captured_local_rect,
                    backdrop_effect,
                    alpha,
                    scale.x as f32,
                    None,
                    0.0,
                    format!("layer-top:{}:{}", output.name(), rect_key),
                )?,
            ));
        }
        return Ok(elements);
    }
    let backdrop_texture = if backdrop_effect.uses_backdrop_input() {
        let mut backdrop_scene: Vec<TtyRenderElements> = Vec::new();
        // Upper layers below this one render above every toplevel window, so
        // they go first in the front-to-back capture scene.
        for upper_layer in upper_layers_below {
            if let Ok(mut layer_elements) = layer_surface_scene_elements_for_capture(
                renderer,
                output,
                actual_capture_geo,
                capture_origin_physical,
                scale,
                upper_layer,
                true,
            ) {
                backdrop_scene.append(&mut layer_elements);
            }
        }
        backdrop_scene.extend(backdrop_items_capture_scene(
            renderer,
            space,
            window_decorations,
            output,
            actual_capture_geo,
            capture_origin_physical,
            scale,
            &below,
        ));
        capture_scene_texture_for_effect(
            renderer,
            "tty-layer-top-backdrop",
            actual_capture_geo,
            scale,
            &backdrop_scene,
        )
    } else {
        None
    };
    let xray_texture = if backdrop_effect.uses_xray_backdrop_input() {
        let xray_scene = backdrop_items_capture_scene(
            renderer,
            space,
            window_decorations,
            output,
            actual_capture_geo,
            capture_origin_physical,
            scale,
            xray_below,
        );
        capture_scene_texture_for_effect(
            renderer,
            "tty-layer-top-xray",
            actual_capture_geo,
            scale,
            &xray_scene,
        )
    } else {
        None
    };
    let Some(input_texture) = backdrop_texture
        .clone()
        .or_else(|| xray_texture.clone())
        .or_else(|| crate::backend::shader_effect::solid_white_texture(renderer).ok())
    else {
        return Ok(Vec::new());
    };
    let layer_source_capture = if backdrop_effect.uses_layer_source_input() {
        let layer_source_geo = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((effect_rect.x, effect_rect.y)),
            (effect_rect.width, effect_rect.height).into(),
        );
        let layer_source_origin =
            crate::backend::visual::logical_point_to_physical_point_global_edges(
                layer_source_geo.loc,
                output_geo.loc,
                scale,
            );
        let scene = layer_surface_scene_elements_for_capture(
            renderer,
            output,
            layer_source_geo,
            layer_source_origin,
            scale,
            layer_surface,
            false,
        )?;
        // The signature (element ids, commit counters, geometry) is what
        // `renderToIfDirty({ dependsOn: [layerSource()] })` compares.
        let signature = crate::backend::snapshot::render_element_scene_signature(&scene, scale);
        capture_scene_texture_for_effect(
            renderer,
            "tty-layer-top-source",
            layer_source_geo,
            scale,
            &scene,
        )
        .map(|texture| (texture, signature))
    } else {
        None
    };
    let layer_source_signature = layer_source_capture
        .as_ref()
        .map(|(_, signature)| *signature);
    let layer_source_texture = layer_source_capture.map(|(texture, _)| texture);
    // Layer source capture can legitimately come up empty (first frame after
    // the surface maps, zero-sized geometry during animations, capture
    // failure). Running the pipeline without it would fail inside
    // resolve_effect_input, so skip the effect for this frame instead.
    if backdrop_effect.uses_layer_source_input() && layer_source_texture.is_none() {
        return Ok(Vec::new());
    }
    // Built on the backdrop key so its size and stack-position variants can be
    // evicted together with the backdrop texture that aliases this pipeline's output.
    let cache_key = format!("tty:layer-top:{}", stable_key);
    let input_size = crate::backend::visual::logical_size_to_physical_buffer_size(
        actual_capture_geo.size.w,
        actual_capture_geo.size.h,
        scale,
    );
    let sample_region = Some(
        crate::backend::visual::logical_rect_to_physical_buffer_rect_f64(
            effect_rect,
            actual_capture_geo.loc,
            scale,
        ),
    );
    let output_size = Some(
        crate::backend::visual::logical_size_to_physical_buffer_size(
            effect_rect.width,
            effect_rect.height,
            scale,
        ),
    );
    let texture = if let Some(layer_source_texture) = layer_source_texture {
        crate::backend::shader_effect::apply_effect_pipeline_cached_for_key_with_layer_source(
            renderer,
            cache_key,
            input_texture,
            xray_texture,
            layer_source_texture,
            layer_source_signature,
            input_size,
            sample_region,
            output_size,
            backdrop_effect,
            crate::backend::shader_effect::EffectFrame::plain(None, scale.x),
        )?
    } else {
        crate::backend::shader_effect::apply_effect_pipeline_cached_for_key(
            renderer,
            cache_key,
            input_texture,
            xray_texture,
            input_size,
            sample_region,
            output_size,
            backdrop_effect,
            crate::backend::shader_effect::EffectFrame::plain(None, scale.x),
        )?
    };
    if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
        tracing::info!(
            layer_surface = ?layer_surface.wl_surface().id(),
            output = %output.name(),
            effect_rect = ?effect_rect,
            sample_region = ?crate::backend::visual::logical_rect_to_physical_buffer_rect_f64(
                effect_rect,
                actual_capture_geo.loc,
                scale,
            ),
            output_size = ?crate::backend::visual::logical_size_to_physical_buffer_size(
                effect_rect.width,
                effect_rect.height,
                scale,
            ),
            captured_local_rect = ?smithay::utils::Rectangle::<i32, Logical>::new(
                smithay::utils::Point::from((
                    effect_rect.x - output_geo.loc.x,
                    effect_rect.y - output_geo.loc.y,
                )),
                (effect_rect.width, effect_rect.height).into(),
            ),
            from_cache = false,
            "backdrop debug: layer effect texture"
        );
    }
    let mut sub_elements = layer_backdrop_cache
        .get(&stable_key)
        .map(|existing| existing.sub_elements.clone())
        .unwrap_or_default();
    let had_existing = layer_backdrop_cache.contains_key(&stable_key);
    for rect in &rects {
        let rect_key = format!(
            "{}:{}:{}:{}:{}",
            stable_key, rect.x, rect.y, rect.width, rect.height
        );
        let entry = sub_elements.entry(rect_key).or_default();
        if had_existing {
            entry.commit_counter.increment();
        }
    }
    crate::backend::shader_effect::evict_stale_backdrop_variants(layer_backdrop_cache, &stable_key);
    layer_backdrop_cache.insert(
        stable_key.clone(),
        crate::backend::shader_effect::CachedBackdropTexture {
            signature,
            texture: texture.clone(),
            id: layer_backdrop_cache
                .get(&stable_key)
                .map(|cached| cached.id.clone())
                .unwrap_or_else(smithay::backend::renderer::element::Id::new),
            commit_counter: layer_backdrop_cache
                .get(&stable_key)
                .map(|existing| {
                    let mut counter = existing.commit_counter;
                    counter.increment();
                    counter
                })
                .unwrap_or_default(),
            sub_elements,
        },
    );
    for rect in rects {
        let rect_key = format!(
            "{}:{}:{}:{}:{}",
            stable_key, rect.x, rect.y, rect.width, rect.height
        );
        let rect_local = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((rect.x - output_geo.loc.x, rect.y - output_geo.loc.y)),
            (rect.width, rect.height).into(),
        );
        if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
            tracing::info!(
                layer_surface = ?layer_surface.wl_surface().id(),
                output = %output.name(),
                rect = ?rect,
                rect_local = ?rect_local,
                captured_local_rect = ?captured_local_rect,
                from_cache = false,
                "backdrop debug: layer effect element"
            );
        }
        elements.push(TtyRenderElements::Backdrop(
            crate::backend::shader_effect::backdrop_shader_element(
                renderer,
                layer_backdrop_cache
                    .get(&stable_key)
                    .and_then(|cached| cached.sub_elements.get(&rect_key))
                    .map(|entry| entry.id.clone())
                    .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                layer_backdrop_cache
                    .get(&stable_key)
                    .and_then(|cached| cached.sub_elements.get(&rect_key))
                    .map(|entry| entry.commit_counter)
                    .unwrap_or_default(),
                texture.clone(),
                rect_local,
                rect_local,
                captured_local_rect,
                backdrop_effect,
                alpha,
                scale.x as f32,
                None,
                0.0,
                format!("layer-top:{}:{}", output.name(), rect_key),
            )?,
        ));
    }
    Ok(elements)
}

fn lower_layer_scene_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    effect_config: Option<&crate::ssd::BackgroundEffectConfig>,
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
    layer_backdrop_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::CachedBackdropTexture,
    >,
    configured_layer_effects: &std::collections::HashMap<String, crate::ssd::WindowEffectConfig>,
    layer_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
    // Front to back; Bottom and Background by default.
    layer_kinds: &[smithay::wayland::shell::wlr_layer::Layer],
    // What the plan draws below these layers, nearest first.
    below: &[crate::backend::composition::BackdropItem],
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let lower_layers = window_render::layer_surfaces_on(output, layer_kinds);
    let mut elements = Vec::new();
    for (index, layer_surface) in lower_layers.iter().enumerate() {
        let layer_id = crate::ssd::layer_runtime_id(layer_surface);
        let root_elements =
            window_render::layer_surface_root_elements(renderer, output, layer_surface, scale, 1.0)
                .into_iter()
                .map(TtyRenderElements::Window)
                .collect::<Vec<_>>();
        if let (Some(effects), Some(layer_rect)) = (
            configured_layer_effects.get(&layer_id),
            layer_surface_logical_rect(output, layer_surface),
        ) {
            let capture_elements =
                window_render::layer_surface_elements(renderer, output, layer_surface, scale, 1.0)
                    .into_iter()
                    .map(TtyRenderElements::Window)
                    .collect::<Vec<_>>();
            elements.extend(layer_source_effect_elements(
                renderer,
                output,
                output_geo,
                scale,
                &layer_id,
                layer_rect,
                effects,
                root_elements,
                &capture_elements,
                layer_effect_cache,
            ));
        } else {
            elements.extend(root_elements);
        }
        let custom_background = configured_layer_effects
            .get(&layer_id)
            .and_then(|effects| effects.behind.as_ref())
            .filter(|effect| effect.effect.is_backdrop());
        let Some(backdrop_effect) = custom_background
            .map(|slot| &slot.effect)
            .or(effect_config.map(|config| &config.effect))
        else {
            continue;
        };
        let rects = if let Some(effect) = custom_background {
            layer_surface_logical_rect(output, layer_surface)
                .and_then(|rect| {
                    window_render::layer_effect_region_bounds(layer_surface, rect, effect.region)
                })
                .map(|rect| vec![expand_logical_rect(rect, effect.outsets)])
                .unwrap_or_default()
        } else {
            protocol_background_effect_rects_for_layer(output, layer_surface)
        };
        let Some(effect_rect) = crate::backend::window::bounding_box_for_rects(&rects) else {
            continue;
        };
        // The layers of this pass behind this one, then what the plan draws below.
        let behind = crate::backend::composition::BackdropItem::Layers {
            surfaces: lower_layers[index + 1..].to_vec(),
            upper: false,
        };
        let backdrop_items: Vec<&crate::backend::composition::BackdropItem> =
            std::iter::once(&behind).chain(below).collect();
        {
            let stable_key = format!(
                "__layer_background_effect_{}_{}_{}_{}x{}",
                output.name(),
                layer_id,
                index,
                effect_rect.width,
                effect_rect.height
            );
            let blur_padding = backdrop_effect.capture_padding.max(0);
            let capture_geo = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    effect_rect.x - blur_padding,
                    effect_rect.y - blur_padding,
                )),
                (
                    effect_rect.width + blur_padding * 2,
                    effect_rect.height + blur_padding * 2,
                )
                    .into(),
            );
            let mut hasher = SignatureHasher::default();
            stable_key.hash(&mut hasher);
            // What lies below this one; content changes arrive as source damage.
            hash_backdrop_items(
                &mut hasher,
                space,
                window_decorations,
                output,
                &backdrop_items,
                effect_rect,
            );
            hash_debug(&mut hasher, &backdrop_effect);
            (
                effect_rect.x,
                effect_rect.y,
                effect_rect.width,
                effect_rect.height,
                capture_geo.loc.x,
                capture_geo.loc.y,
                capture_geo.size.w,
                capture_geo.size.h,
            )
                .hash(&mut hasher);
            let signature = hasher.finish();
            let mut relevant_source_damage = collect_backdrop_item_damage(
                window_decorations,
                &backdrop_items,
                window_source_damage,
                lower_layer_source_damage,
                upper_layer_source_damage,
            );
            if backdrop_effect.uses_layer_source_input() {
                relevant_source_damage.extend(collect_layer_source_damage(
                    std::iter::once(layer_surface.clone()),
                    lower_layer_source_damage,
                ));
            }
            let source_damage_hit = crate::backend::shader_effect::source_damage_intersects_rect(
                backdrop_effect,
                smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((effect_rect.x, effect_rect.y)),
                    (effect_rect.width, effect_rect.height).into(),
                ),
                &relevant_source_damage,
            );
            let actual_capture_geo = capture_geo.intersection(output_geo).unwrap_or(capture_geo);
            let capture_origin_physical =
                crate::backend::visual::logical_point_to_physical_point_global_edges(
                    actual_capture_geo.loc,
                    output_geo.loc,
                    scale,
                );
            let captured_local_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    effect_rect.x - output_geo.loc.x,
                    effect_rect.y - output_geo.loc.y,
                )),
                (effect_rect.width, effect_rect.height).into(),
            );
            if !matches!(
                backdrop_effect.invalidate_policy(),
                crate::ssd::EffectInvalidationPolicy::Always
            ) && !source_damage_hit
                && let Some(existing) = layer_backdrop_cache
                    .get(&stable_key)
                    .filter(|existing| existing.signature == signature)
                    .cloned()
            {
                for rect in rects {
                    let rect_key = format!(
                        "{}:{}:{}:{}:{}",
                        stable_key, rect.x, rect.y, rect.width, rect.height
                    );
                    let rect_local = smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            rect.x - output_geo.loc.x,
                            rect.y - output_geo.loc.y,
                        )),
                        (rect.width, rect.height).into(),
                    );
                    elements.push(TtyRenderElements::Backdrop(
                        crate::backend::shader_effect::backdrop_shader_element(
                            renderer,
                            existing
                                .sub_elements
                                .get(&rect_key)
                                .map(|entry| entry.id.clone())
                                .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                            existing
                                .sub_elements
                                .get(&rect_key)
                                .map(|entry| entry.commit_counter)
                                .unwrap_or_default(),
                            existing.texture.clone(),
                            rect_local,
                            rect_local,
                            captured_local_rect,
                            backdrop_effect,
                            1.0,
                            scale.x as f32,
                            None,
                            0.0,
                            format!("layer-lower:{}:{}", output.name(), rect_key),
                        )?,
                    ));
                }
                continue;
            }
            let backdrop_scene = backdrop_items_capture_scene(
                renderer,
                space,
                window_decorations,
                output,
                actual_capture_geo,
                capture_origin_physical,
                scale,
                &backdrop_items,
            );
            if backdrop_scene.is_empty() {
                continue;
            }
            let mut backdrop_tracker = smithay::backend::renderer::damage::OutputDamageTracker::new(
                (0, 0),
                1.0,
                Transform::Normal,
            );
            let capture_size = crate::backend::visual::logical_size_to_physical_buffer_size(
                actual_capture_geo.size.w,
                actual_capture_geo.size.h,
                scale,
            );
            crate::backend::shader_effect::record_snapshot_fallback(
                "tty-layer-lower",
                capture_size,
                backdrop_scene.len(),
            );
            let snapshot = crate::backend::shader_effect::with_gpu_timing_renderer_span(
                renderer,
                "backdrop-scene-capture",
                capture_size,
                |renderer| {
                    crate::backend::snapshot::capture_snapshot(
                        renderer,
                        None,
                        &mut backdrop_tracker,
                        crate::ssd::LogicalRect::new(
                            actual_capture_geo.loc.x,
                            actual_capture_geo.loc.y,
                            actual_capture_geo.size.w,
                            actual_capture_geo.size.h,
                        ),
                        0,
                        true,
                        scale,
                        &backdrop_scene,
                    )
                },
            )?
            .ok_or("missing backdrop snapshot")?;
            let backdrop_texture = if backdrop_effect.uses_backdrop_input() {
                Some(snapshot.texture.clone())
            } else {
                None
            };
            let xray_texture = if backdrop_effect.uses_xray_backdrop_input() {
                Some(snapshot.texture.clone())
            } else {
                None
            };
            let layer_source_capture = if backdrop_effect.uses_layer_source_input() {
                let layer_source_geo = smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((effect_rect.x, effect_rect.y)),
                    (effect_rect.width, effect_rect.height).into(),
                );
                let layer_source_origin =
                    crate::backend::visual::logical_point_to_physical_point_global_edges(
                        layer_source_geo.loc,
                        output_geo.loc,
                        scale,
                    );
                let scene = layer_surface_scene_elements_for_capture(
                    renderer,
                    output,
                    layer_source_geo,
                    layer_source_origin,
                    scale,
                    layer_surface,
                    false,
                )?;
                // The signature (element ids, commit counters, geometry) is what
                // `renderToIfDirty({ dependsOn: [layerSource()] })` compares.
                let signature =
                    crate::backend::snapshot::render_element_scene_signature(&scene, scale);
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-layer-lower-source",
                    layer_source_geo,
                    scale,
                    &scene,
                )
                .map(|texture| (texture, signature))
            } else {
                None
            };
            let layer_source_signature = layer_source_capture
                .as_ref()
                .map(|(_, signature)| *signature);
            let layer_source_texture = layer_source_capture.map(|(texture, _)| texture);
            // Skip the effect this frame when the layer source could not be
            // captured (empty scene / zero-sized geometry); running the
            // pipeline without it would fail inside resolve_effect_input.
            if backdrop_effect.uses_layer_source_input() && layer_source_texture.is_none() {
                continue;
            }
            let input_texture = backdrop_texture
                .clone()
                .or_else(|| xray_texture.clone())
                .ok_or("missing backdrop snapshot")?;
            let input_size = crate::backend::visual::logical_size_to_physical_buffer_size(
                actual_capture_geo.size.w,
                actual_capture_geo.size.h,
                scale,
            );
            let sample_region = Some(
                crate::backend::visual::logical_rect_to_physical_buffer_rect_f64(
                    effect_rect,
                    actual_capture_geo.loc,
                    scale,
                ),
            );
            let output_size = Some(
                crate::backend::visual::logical_size_to_physical_buffer_size(
                    effect_rect.width,
                    effect_rect.height,
                    scale,
                ),
            );
            let texture = if let Some(layer_source_texture) = layer_source_texture {
                crate::backend::shader_effect::apply_effect_pipeline_cached_for_key_with_layer_source(
                    renderer,
                    format!("tty:layer-lower:{}", stable_key),
                    input_texture,
                    xray_texture,
                    layer_source_texture,
                    layer_source_signature,
                    input_size,
                    sample_region,
                    output_size,
                    backdrop_effect,
                    crate::backend::shader_effect::EffectFrame::plain(None, scale.x),
                )?
            } else {
                crate::backend::shader_effect::apply_effect_pipeline_cached_for_key(
                    renderer,
                    format!("tty:layer-lower:{}", stable_key),
                    input_texture,
                    xray_texture,
                    input_size,
                    sample_region,
                    output_size,
                    backdrop_effect,
                    crate::backend::shader_effect::EffectFrame::plain(None, scale.x),
                )?
            };
            let mut sub_elements = layer_backdrop_cache
                .get(&stable_key)
                .map(|existing| existing.sub_elements.clone())
                .unwrap_or_default();
            let had_existing = layer_backdrop_cache.contains_key(&stable_key);
            for rect in &rects {
                let rect_key = format!(
                    "{}:{}:{}:{}:{}",
                    stable_key, rect.x, rect.y, rect.width, rect.height
                );
                let entry = sub_elements.entry(rect_key).or_default();
                if had_existing {
                    entry.commit_counter.increment();
                }
            }
            crate::backend::shader_effect::evict_stale_backdrop_variants(
                layer_backdrop_cache,
                &stable_key,
            );
            layer_backdrop_cache.insert(
                stable_key.clone(),
                crate::backend::shader_effect::CachedBackdropTexture {
                    signature,
                    texture: texture.clone(),
                    id: layer_backdrop_cache
                        .get(&stable_key)
                        .map(|cached| cached.id.clone())
                        .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                    commit_counter: layer_backdrop_cache
                        .get(&stable_key)
                        .map(|existing| {
                            let mut counter = existing.commit_counter;
                            counter.increment();
                            counter
                        })
                        .unwrap_or_default(),
                    sub_elements,
                },
            );
            for rect in rects {
                let rect_key = format!(
                    "{}:{}:{}:{}:{}",
                    stable_key, rect.x, rect.y, rect.width, rect.height
                );
                let rect_local = smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((
                        rect.x - output_geo.loc.x,
                        rect.y - output_geo.loc.y,
                    )),
                    (rect.width, rect.height).into(),
                );
                elements.push(TtyRenderElements::Backdrop(
                    crate::backend::shader_effect::backdrop_shader_element(
                        renderer,
                        layer_backdrop_cache
                            .get(&stable_key)
                            .and_then(|cached| cached.sub_elements.get(&rect_key))
                            .map(|entry| entry.id.clone())
                            .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                        layer_backdrop_cache
                            .get(&stable_key)
                            .and_then(|cached| cached.sub_elements.get(&rect_key))
                            .map(|entry| entry.commit_counter)
                            .unwrap_or_default(),
                        texture.clone(),
                        rect_local,
                        rect_local,
                        captured_local_rect,
                        backdrop_effect,
                        1.0,
                        scale.x as f32,
                        None,
                        0.0,
                        format!("layer-lower:{}:{}", output.name(), rect_key),
                    )?,
                ));
            }
        }
    }
    Ok(elements)
}

/// DEBUG (kinetic judder): one line per rendered frame with the frame's predicted
/// presentation time, whether it ticked the runtime scheduler, and where each visible
/// managed window sits (TS-declared x, and the physical x rendering will use).
fn log_motion_trace_frame(state: &ShojiWM, output: &Output, frame_tick: Option<(f64, bool)>) {
    let scale = output.current_scale().fractional_scale();
    let output_x = state
        .space
        .output_geometry(output)
        .map(|geo| geo.loc.x)
        .unwrap_or_default();
    let mut windows = state
        .window_decorations
        .values()
        .filter(|decoration| decoration.managed_window.visible && !decoration.managed_window.idle)
        .filter_map(|decoration| {
            let rect = decoration.managed_window.rect.as_ref()?;
            let root_x =
                decoration.layout.root.rect.x as f64 + decoration.root_subpixel_offset.left;
            Some(format!(
                "{}:ts={:.3}:root={:.3}:phys={:.2}",
                decoration.snapshot.id,
                rect.x,
                root_x,
                (root_x - output_x as f64) * scale,
            ))
        })
        .collect::<Vec<_>>();
    windows.sort();
    info!(
        output = %output.name(),
        frame_time_ms = ?frame_tick.map(|(time, _)| time),
        ticked = ?frame_tick.map(|(_, ticked)| ticked),
        wall_ms = Duration::from(state.clock.now()).as_secs_f64() * 1000.0,
        windows = %windows.join(" "),
        "motion trace: frame"
    );
}

fn upper_layer_scene_elements(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
    configured_layer_effects: &std::collections::HashMap<String, crate::ssd::WindowEffectConfig>,
    configured_background_effect: Option<&crate::ssd::BackgroundEffectConfig>,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    // What the plan draws below these layers, nearest first.
    below: &[crate::backend::composition::BackdropItem],
    // Front to back; Overlay and Top by default. The fullscreen fast path
    // keeps only Overlay: a fullscreen window stacks above Top.
    layer_kinds: &[smithay::wayland::shell::wlr_layer::Layer],
    layer_backdrop_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::CachedBackdropTexture,
    >,
    layer_framebuffer_effect_states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    layer_effect_cache: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::WindowEffectElementState,
    >,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let layer_output = crate::output_mirror::content_output(output);
    let map = layer_map_for_output(&layer_output);
    let upper_layers: Vec<_> = layer_kinds
        .iter()
        .flat_map(|layer| map.layers_on(*layer).rev().cloned())
        .filter(crate::backend::window::layer_surface_is_mapped)
        .collect();
    drop(map);

    let mut elements = Vec::new();
    for (layer_index, layer_surface) in upper_layers.iter().enumerate() {
        let layer_surface = layer_surface.clone();
        // Upper layers stacked below this one (the list is front-to-back);
        // backdrop captures must see them since they draw above all windows.
        let upper_layers_below = &upper_layers[layer_index + 1..];
        let root_elements = window_render::layer_surface_root_elements(
            renderer,
            output,
            &layer_surface,
            scale,
            1.0,
        )
        .into_iter()
        .map(TtyRenderElements::Window)
        .collect::<Vec<_>>();
        let layer_id = crate::ssd::layer_runtime_id(&layer_surface);
        if let (Some(effects), Some(layer_rect)) = (
            configured_layer_effects.get(&layer_id),
            layer_surface_logical_rect(output, &layer_surface),
        ) {
            // layerSource() "full" captures keep seeing popups, so build the
            // capture scene with them included (display passthrough stays
            // root-only — popups are already displayed above).
            let capture_elements =
                window_render::layer_surface_elements(renderer, output, &layer_surface, scale, 1.0)
                    .into_iter()
                    .map(TtyRenderElements::Window)
                    .collect::<Vec<_>>();
            elements.extend(layer_source_effect_elements(
                renderer,
                output,
                output_geo,
                scale,
                &layer_id,
                layer_rect,
                effects,
                root_elements,
                &capture_elements,
                layer_effect_cache,
            ));
        } else {
            elements.extend(root_elements);
        }
        let custom_background = configured_layer_effects
            .get(&layer_id)
            .and_then(|effects| effects.behind.as_ref())
            .filter(|effect| effect.effect.is_backdrop());
        let effect_config = configured_background_effect;
        if let Some(custom_background) =
            custom_background.filter(|slot| slot.effect.supports_layer_framebuffer_backdrop())
        {
            // Sampled from the frame being composited, so it shows everything
            // drawn below the layer (other effects included), unlike a
            // capture of `below` redrawn on its own.
            elements.extend(custom_background_framebuffer_effect_elements_for_layer(
                renderer,
                output,
                output_geo,
                scale,
                &layer_surface,
                1.0,
                layer_framebuffer_effect_states,
                custom_background,
            )?);
        } else if custom_background.is_none()
            && let Some(effect_config) =
                effect_config.filter(|config| config.effect.supports_framebuffer_backdrop())
        {
            elements.extend(configured_background_framebuffer_effect_elements_for_layer(
                renderer,
                output,
                output_geo,
                scale,
                &layer_surface,
                1.0,
                layer_framebuffer_effect_states,
                effect_config,
            )?);
        } else {
            elements.extend(configured_background_effect_elements_for_layer(
                renderer,
                space,
                window_decorations,
                window_source_damage,
                lower_layer_source_damage,
                upper_layer_source_damage,
                output,
                output_geo,
                scale,
                below,
                upper_layers_below,
                &layer_surface,
                1.0,
                layer_backdrop_cache,
                configured_background_effect,
                custom_background,
            )?);
        }
    }
    Ok(elements)
}

fn configured_background_framebuffer_effect_elements_for_layer(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    layer_surface: &smithay::desktop::LayerSurface,
    alpha: f32,
    states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    effect_config: &crate::ssd::BackgroundEffectConfig,
) -> Result<Vec<TtyRenderElements>, crate::backend::shader_effect::ShaderEffectError> {
    let layer_id = crate::ssd::layer_runtime_id(layer_surface);
    // `{id}@` first, so the live-layer sweep and layer_destroyed can drop it.
    let stable_key = format!("{}@layer-top-framebuffer@{}", layer_id, output.name());
    Ok(
        crate::backend::shader_effect::framebuffer_backdrop_element_for_output_rects(
            renderer,
            states.entry(stable_key).or_default(),
            &protocol_background_effect_rects_for_layer(output, layer_surface),
            effect_config.effect.clone(),
            output_geo,
            scale,
            alpha,
        )?
        .map(|element| {
            vec![TtyRenderElements::Decoration(
                decoration::DecorationSceneElements::Backdrop(element),
            )]
        })
        .unwrap_or_default(),
    )
}

fn custom_background_framebuffer_effect_elements_for_layer(
    renderer: &mut GlesRenderer,
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    layer_surface: &smithay::desktop::LayerSurface,
    alpha: f32,
    states: &mut std::collections::HashMap<
        String,
        crate::backend::shader_effect::ShaderEffectElementState,
    >,
    slot: &crate::ssd::WindowEffectSlot,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let Some(rect) = layer_surface_logical_rect(output, layer_surface)
        .and_then(|rect| {
            window_render::layer_effect_region_bounds(layer_surface, rect, slot.region)
        })
        .map(|rect| expand_logical_rect(rect, slot.outsets))
    else {
        return Ok(Vec::new());
    };
    let layer_id = crate::ssd::layer_runtime_id(layer_surface);
    // `{id}@` first, so the live-layer sweep and layer_destroyed can drop it.
    let stable_key = format!("{}@layer-behind-framebuffer@{}", layer_id, output.name());
    let state = states.entry(stable_key).or_default();
    if matches!(
        slot.effect.invalidate_policy(),
        crate::ssd::EffectInvalidationPolicy::Always
    ) {
        state.invalidate();
    }
    if slot.effect.uses_layer_source_input() {
        let layer_source_geo = smithay::utils::Rectangle::new(
            smithay::utils::Point::from((rect.x, rect.y)),
            (rect.width, rect.height).into(),
        );
        let layer_source_origin =
            crate::backend::visual::logical_point_to_physical_point_global_edges(
                layer_source_geo.loc,
                output_geo.loc,
                scale,
            );
        let scene = layer_surface_scene_elements_for_capture(
            renderer,
            output,
            layer_source_geo,
            layer_source_origin,
            scale,
            layer_surface,
            false,
        )?;
        // Element ids, commit counters and geometry: what
        // `renderToIfDirty({ dependsOn: [layerSource()] })` compares. The
        // capture is redone only when it changes.
        let signature = {
            let mut hasher = SignatureHasher::default();
            crate::backend::snapshot::render_element_scene_signature(&scene, scale)
                .hash(&mut hasher);
            (rect.x, rect.y, rect.width, rect.height, scale.x.to_bits()).hash(&mut hasher);
            hasher.finish()
        };
        if state.cached_layer_source(signature).is_none() {
            let uncopied = window_render::layer_surface_texture_as_captured(
                renderer,
                output,
                layer_surface,
                scale,
                &slot.effect,
                &scene,
                layer_source_geo.size,
            );
            match uncopied.or_else(|| {
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-layer-behind-source",
                    layer_source_geo,
                    scale,
                    &scene,
                )
            }) {
                Some(texture) => {
                    state.set_layer_source(signature, texture, &slot.effect, &scene, scale)
                }
                // Nothing to mask with yet (e.g. the first frame after the
                // layer maps): skip the effect for this frame.
                None => return Ok(Vec::new()),
            }
        }
    }
    Ok(
        crate::backend::shader_effect::framebuffer_backdrop_element_for_layer(
            renderer,
            state,
            rect,
            slot.effect.clone(),
            output_geo,
            scale,
            alpha,
        )?
        .map(|(damage, element)| {
            vec![
                TtyRenderElements::Damage(damage),
                TtyRenderElements::Decoration(decoration::DecorationSceneElements::Backdrop(
                    element,
                )),
            ]
        })
        .unwrap_or_default(),
    )
}

fn configured_background_framebuffer_effect_elements_for_window(
    renderer: &mut GlesRenderer,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    window: &smithay::desktop::Window,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    alpha: f32,
    effect_config: &crate::ssd::BackgroundEffectConfig,
) -> Vec<(
    usize,
    crate::backend::shader_effect::StableBackdropFramebufferElement,
)> {
    let Some(decoration) = window_decorations.get(window) else {
        return Vec::new();
    };
    let rects = protocol_background_effect_rects_for_window(window, decoration);
    let Some(decoration) = window_decorations.get_mut(window) else {
        return Vec::new();
    };
    rects
        .into_iter()
        .enumerate()
        .filter_map(|(index, rect)| {
            crate::backend::decoration::framebuffer_backdrop_element_for_window_rect(
                renderer,
                decoration,
                format!("__protocol_background_effect_framebuffer_{}", index),
                rect,
                effect_config.effect.clone(),
                output_geo,
                scale,
                alpha,
            )
            .ok()
            .flatten()
            .map(|element| (index, element))
        })
        .collect()
}

fn configured_background_effect_elements_for_window(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    _window_commit_times: &std::collections::HashMap<smithay::desktop::Window, std::time::Duration>,
    window_source_damage: &[crate::state::OwnedDamageRect],
    lower_layer_source_damage: &[crate::state::OwnedDamageRect],
    upper_layer_source_damage: &[crate::state::OwnedDamageRect],
    output: &Output,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    windows_top_to_bottom: &[smithay::desktop::Window],
    // What the plan draws below the window stack, nearest first.
    below: &[crate::backend::composition::BackdropItem],
    // The stack was picked by id: hidden windows in it still show.
    force_visible: bool,
    window_index: usize,
    window: &smithay::desktop::Window,
    alpha: f32,
    effect_config: &crate::ssd::BackgroundEffectConfig,
    apply_visual_transform: bool,
) -> Vec<(
    usize,
    crate::backend::shader_effect::StableBackdropTextureElement,
)> {
    let Some(decoration) = window_decorations.get(window).cloned() else {
        return Vec::new();
    };
    let rects = protocol_background_effect_rects_for_window(window, &decoration);
    if rects.is_empty() {
        return Vec::new();
    }
    let lower_windows = windows_top_to_bottom
        .iter()
        .skip(window_index + 1)
        .cloned()
        .collect::<Vec<_>>();
    let lower = crate::backend::composition::BackdropItem::Windows {
        windows: lower_windows,
        output_origin: output_geo.loc,
        force_visible,
    };
    let backdrop_items: Vec<&crate::backend::composition::BackdropItem> =
        std::iter::once(&lower).chain(below).collect();
    let xray_below = crate::backend::composition::xray_items(&backdrop_items);

    rects
        .into_iter()
        .enumerate()
        .filter_map(|(index, rect)| {
            let uses_backdrop = effect_config.effect.uses_backdrop_input();
            let uses_xray = effect_config.effect.uses_xray_backdrop_input();
            let stable_key = format!("__protocol_background_effect_{}", index);
            let cache_key = format!("{}@{}", stable_key, output.name());
            let mut hasher = SignatureHasher::default();
            stable_key.hash(&mut hasher);
            let effect_rect = if apply_visual_transform {
                crate::backend::visual::transformed_rect(
                    rect,
                    decoration.layout.root.rect,
                    decoration.visual_transform,
                )
            } else {
                rect
            };
            (
                effect_rect.x,
                effect_rect.y,
                effect_rect.width,
                effect_rect.height,
                output_geo.loc.x,
                output_geo.loc.y,
                output_geo.size.w,
                output_geo.size.h,
            )
                .hash(&mut hasher);
            let blur_padding = effect_config.effect.capture_padding.max(0);
            blur_padding.hash(&mut hasher);
            hash_debug(&mut hasher, &effect_config.effect);
            let capture_geo = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    effect_rect.x - blur_padding,
                    effect_rect.y - blur_padding,
                )),
                (
                    effect_rect.width + blur_padding * 2,
                    effect_rect.height + blur_padding * 2,
                )
                    .into(),
            );
            (
                capture_geo.loc.x,
                capture_geo.loc.y,
                capture_geo.size.w,
                capture_geo.size.h,
            )
                .hash(&mut hasher);
            if uses_backdrop || uses_xray {
                hash_backdrop_items(
                    &mut hasher,
                    space,
                    window_decorations,
                    output,
                    if uses_backdrop { &backdrop_items } else { xray_below },
                    effect_rect,
                );
            }
            let signature = hasher.finish();
            let source_damage_hit = crate::backend::shader_effect::source_damage_intersects_rect(
                &effect_config.effect,
                smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((effect_rect.x, effect_rect.y)),
                    (effect_rect.width, effect_rect.height).into(),
                ),
                &{
                    let mut entries = Vec::new();
                    if uses_backdrop || uses_xray {
                        entries.extend(collect_backdrop_item_damage(
                            window_decorations,
                            if uses_backdrop { &backdrop_items } else { xray_below },
                            window_source_damage,
                            lower_layer_source_damage,
                            upper_layer_source_damage,
                        ));
                    }
                    entries
                },
            );
            let actual_capture_geo = capture_geo.intersection(output_geo).unwrap_or(capture_geo);
            let capture_origin_physical =
                crate::backend::visual::logical_point_to_physical_point_global_edges(
                    actual_capture_geo.loc,
                    output_geo.loc,
                    scale,
                );

            if !matches!(
                effect_config.effect.invalidate_policy(),
                crate::ssd::EffectInvalidationPolicy::Always
            ) && !source_damage_hit
                && let Some(existing) = window_decorations
                    .get(window)
                    .and_then(|d| d.backdrop_cache.get(&cache_key))
                    .filter(|existing| existing.signature == signature)
                    .cloned()
                {
                    let local_rect = smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            effect_rect.x - decoration.layout.root.rect.x,
                            effect_rect.y - decoration.layout.root.rect.y,
                        )),
                        (effect_rect.width, effect_rect.height).into(),
                    );
                    let sample_rect = smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            effect_rect.x - output_geo.loc.x,
                            effect_rect.y - output_geo.loc.y,
                        )),
                        (effect_rect.width, effect_rect.height).into(),
                    );
                    let geometry =
                        crate::backend::visual::relative_physical_rect_from_root_global_origin_size(
                            effect_rect,
                            decoration.layout.root.rect,
                            output_geo,
                            scale,
                        );
                    return crate::backend::shader_effect::backdrop_shader_element_with_geometry(
                        renderer,
                        existing.id.clone(),
                        existing.commit_counter,
                        existing.texture,
                        local_rect,
                        geometry,
                        sample_rect,
                        sample_rect,
                        &effect_config.effect,
                        alpha,
                        scale.x as f32,
                        [0.0, 0.0],
                        None,
                        0.0,
                        format!("protocol-window:{}:{}", decoration.snapshot.id, stable_key),
                    )
                    .ok()
                    .map(|element| (index, element));
                }

            let backdrop_texture = if uses_backdrop {
                let mut backdrop_scene: Vec<TtyRenderElements> = Vec::new();
                backdrop_scene.extend(backdrop_items_capture_scene(
                    renderer,
                    space,
                    window_decorations,
                    output,
                    actual_capture_geo,
                    capture_origin_physical,
                    scale,
                    &backdrop_items,
                ));
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-protocol-window-backdrop",
                    actual_capture_geo,
                    scale,
                    &backdrop_scene,
                )
            } else {
                None
            };
            let xray_texture = if uses_xray {
                let mut xray_scene: Vec<TtyRenderElements> = Vec::new();
                xray_scene.extend(backdrop_items_capture_scene(
                    renderer,
                    space,
                    window_decorations,
                    output,
                    actual_capture_geo,
                    capture_origin_physical,
                    scale,
                    xray_below,
                ));
                capture_scene_texture_for_effect(
                    renderer,
                    "tty-protocol-window-xray",
                    actual_capture_geo,
                    scale,
                    &xray_scene,
                )
            } else {
                None
            };
            let input_texture = backdrop_texture
                .clone()
                .or_else(|| xray_texture.clone())
                .or_else(|| crate::backend::shader_effect::solid_white_texture(renderer).ok())?;
            let sample_region = crate::backend::visual::logical_rect_to_physical_buffer_rect_f64(
                effect_rect,
                actual_capture_geo.loc,
                scale,
            );
            let output_size = crate::backend::visual::logical_size_to_physical_buffer_size(
                effect_rect.width,
                effect_rect.height,
                scale,
            );
            if crate::env_flag!("SHOJI_FIREFOX_BACKDROP_DEBUG") {
                tracing::info!(
                    window_id = %decoration.snapshot.id,
                    title = %decoration.snapshot.title,
                    app_id = ?decoration.snapshot.app_id,
                    stable_key = %stable_key,
                    effect_rect = ?effect_rect,
                    root_rect = ?decoration.layout.root.rect,
                    output_geo = ?output_geo,
                    blur_padding,
                    capture_geo = ?capture_geo,
                    actual_capture_geo = ?actual_capture_geo,
                    capture_origin_physical = ?capture_origin_physical,
                    sample_region = ?sample_region,
                    output_size = ?output_size,
                    local_rect = ?smithay::utils::Rectangle::<i32, Logical>::new(
                        smithay::utils::Point::from((
                            effect_rect.x - decoration.layout.root.rect.x,
                            effect_rect.y - decoration.layout.root.rect.y,
                        )),
                        (effect_rect.width, effect_rect.height).into(),
                    ),
                    sample_rect = ?smithay::utils::Rectangle::<i32, Logical>::new(
                        smithay::utils::Point::from((
                            effect_rect.x - output_geo.loc.x,
                            effect_rect.y - output_geo.loc.y,
                        )),
                        (effect_rect.width, effect_rect.height).into(),
                    ),
                    geometry = ?crate::backend::visual::relative_physical_rect_from_root_global_origin_size(
                        effect_rect,
                        decoration.layout.root.rect,
                        output_geo,
                        scale,
                    ),
                    "backdrop debug: protocol window element"
                );
            }
            if crate::env_flag!("SHOJI_GAP_SHADER_READBACK_DEBUG") {
                crate::backend::shader_effect::log_gap_texture_region_readback(
                    renderer,
                    &input_texture,
                    Some(sample_region),
                    output_size,
                    "shader-effect-input",
                    &cache_key,
                    &output.name(),
                    &cache_key,
                );
            }
            let texture = crate::backend::shader_effect::apply_effect_pipeline_cached_for_key(
                renderer,
                format!(
                    "tty:protocol-window:{}:{}",
                    decoration.snapshot.id, cache_key
                ),
                input_texture,
                xray_texture,
                crate::backend::visual::logical_size_to_physical_buffer_size(
                    actual_capture_geo.size.w,
                    actual_capture_geo.size.h,
                    scale,
                ),
                Some(sample_region),
                Some(output_size),
                &effect_config.effect,
                crate::backend::shader_effect::EffectFrame::plain(None, scale.x),
            )
            .ok()?;
            if crate::env_flag!("SHOJI_GAP_SHADER_READBACK_DEBUG") {
                crate::backend::shader_effect::log_gap_texture_region_readback(
                    renderer,
                    &texture,
                    None,
                    output_size,
                    "shader-effect-output",
                    &cache_key,
                    &output.name(),
                    &cache_key,
                );
            }
            let commit_counter = window_decorations
                .get(window)
                .and_then(|d| d.backdrop_cache.get(&cache_key))
                .map(|existing| {
                    let mut counter = existing.commit_counter;
                    counter.increment();
                    counter
                })
                .unwrap_or_default();
            if let Some(window_decoration) = window_decorations.get_mut(window) {
                window_decoration.backdrop_cache.insert(
                    cache_key.clone(),
                    crate::backend::shader_effect::CachedBackdropTexture {
                        signature,
                        texture: texture.clone(),
                        id: smithay::backend::renderer::element::Id::new(),
                        commit_counter,
                        sub_elements: std::collections::HashMap::new(),
                    },
                );
            }
            let local_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    effect_rect.x - decoration.layout.root.rect.x,
                    effect_rect.y - decoration.layout.root.rect.y,
                )),
                (effect_rect.width, effect_rect.height).into(),
            );
            let sample_rect = smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    effect_rect.x - output_geo.loc.x,
                    effect_rect.y - output_geo.loc.y,
                )),
                (effect_rect.width, effect_rect.height).into(),
            );
            let geometry =
                crate::backend::visual::relative_physical_rect_from_root_global_origin_size(
                    effect_rect,
                    decoration.layout.root.rect,
                    output_geo,
                    scale,
                );
            crate::backend::shader_effect::backdrop_shader_element_with_geometry(
                renderer,
                window_decorations
                    .get(window)
                    .and_then(|d| d.backdrop_cache.get(&cache_key))
                    .map(|cached| cached.id.clone())
                    .unwrap_or_else(smithay::backend::renderer::element::Id::new),
                window_decorations
                    .get(window)
                    .and_then(|d| d.backdrop_cache.get(&cache_key))
                    .map(|cached| cached.commit_counter)
                    .unwrap_or_default(),
                texture,
                local_rect,
                geometry,
                sample_rect,
                sample_rect,
                &effect_config.effect,
                alpha,
                scale.x as f32,
                [0.0, 0.0],
                None,
                0.0,
                format!("protocol-window:{}:{}", decoration.snapshot.id, stable_key),
            )
            .ok()
            .map(|element| (index, element))
        })
        .collect()
}

fn window_scene_elements_for_capture(
    renderer: &mut GlesRenderer,
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations: &std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    output_origin: Point<i32, Logical>,
    capture_geo: smithay::utils::Rectangle<i32, Logical>,
    capture_origin_physical: Point<i32, smithay::utils::Physical>,
    scale: smithay::utils::Scale<f64>,
    window: &smithay::desktop::Window,
    // Picked by id on this output: shown even while the config hides it.
    force_visible_on: Option<&str>,
) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
    let Some(window_location) = space.element_location(window) else {
        return Ok(Vec::new());
    };
    let preliminary_physical_location =
        crate::backend::visual::logical_point_to_relative_physical_point_from_origin(
            window_location,
            output_origin,
            capture_origin_physical,
            scale,
        );
    let client_physical_geometry = window_decorations.get(window).and_then(|decoration| {
        decoration.content_clip.map(|clip| {
            let root_origin =
                crate::backend::visual::precise_logical_point_to_relative_physical_point_from_origin(
                    Point::from((
                        decoration.layout.root.rect.x as f64
                            + decoration.root_subpixel_offset.left,
                        decoration.layout.root.rect.y as f64
                            + decoration.root_subpixel_offset.top,
                    )),
                    output_origin,
                    capture_origin_physical,
                    scale,
                );
            let local_geometry = crate::backend::visual::relative_physical_rect_from_root_precise(
                clip.rect_precise,
                decoration.layout.root.rect,
                decoration.root_subpixel_offset,
                smithay::utils::Rectangle::new(output_origin, (0, 0).into()),
                scale,
            );
            smithay::utils::Rectangle::new(
                smithay::utils::Point::from((
                    root_origin.x + local_geometry.loc.x,
                    root_origin.y + local_geometry.loc.y,
                )),
                local_geometry.size,
            )
        })
    });
    let physical_location = client_physical_geometry
        .map(|geometry| geometry.loc)
        .unwrap_or(preliminary_physical_location);
    let visual_state = window_decorations
        .get(window)
        .map(|decoration| {
            // A hidden window picked by id shows untransformed (see the live path).
            let forced = force_visible_on
                .is_some_and(|output| decoration.managed_window_hidden_on_output(output));
            let transform = if forced {
                crate::ssd::WindowTransform::default()
            } else {
                decoration.visual_transform
            };
            let rect = decoration.layout.root.rect;
            let logical_origin = Point::<f64, Logical>::from((
                rect.x as f64 + rect.width as f64 * transform.origin.x,
                rect.y as f64 + rect.height as f64 * transform.origin.y,
            ));
            WindowVisualState {
                origin: crate::backend::visual::precise_logical_point_to_relative_physical_point_from_origin(
                    logical_origin,
                    output_origin,
                    capture_origin_physical,
                    scale,
                ),
                scale: smithay::utils::Scale::from((
                    transform.scale_x.max(0.0),
                    transform.scale_y.max(0.0),
                )),
                translation: Point::<f64, Logical>::from((
                    transform.translate_x,
                    transform.translate_y,
                ))
                .to_physical_precise_round(scale),
                opacity: transform.opacity,
            }
        })
        .unwrap_or(WindowVisualState {
            origin: physical_location,
            scale: smithay::utils::Scale::from((1.0, 1.0)),
            translation: (0, 0).into(),
            opacity: 1.0,
        });

    let mut elements = Vec::new();

    if let Some(decoration) = window_decorations.get(window) {
        let root_origin =
            crate::backend::visual::precise_logical_point_to_relative_physical_point_from_origin(
                Point::from((
                    decoration.layout.root.rect.x as f64 + decoration.root_subpixel_offset.left,
                    decoration.layout.root.rect.y as f64 + decoration.root_subpixel_offset.top,
                )),
                output_origin,
                capture_origin_physical,
                scale,
            );
        let mut ordered_ui_elements: Vec<(usize, TtyRenderElements)> = Vec::new();
        let mut decoration = decoration.clone();
        if let Ok(backgrounds) = crate::backend::decoration::ordered_background_elements_for_window(
            renderer,
            &mut decoration,
            capture_geo,
            scale,
            visual_state.opacity,
        ) {
            for (order, element) in backgrounds {
                ordered_ui_elements.extend(
                    transform_decoration_elements(vec![element], root_origin, visual_state)?
                        .into_iter()
                        .map(|item| (order, item)),
                );
            }
        }
        if let Ok(icon_elements) = crate::backend::decoration::ordered_icon_elements_for_decoration(
            renderer,
            &decoration,
            capture_geo,
            scale,
            visual_state.opacity,
        ) {
            for (order, element) in icon_elements {
                ordered_ui_elements.extend(
                    transform_text_elements(vec![element], root_origin, visual_state)?
                        .into_iter()
                        .map(|item| (order, item)),
                );
            }
        }
        if let Ok(text_elements) = crate::backend::decoration::ordered_text_elements_for_decoration(
            renderer,
            &decoration,
            capture_geo,
            scale,
            visual_state.opacity,
        ) {
            for (order, element) in text_elements {
                ordered_ui_elements.extend(
                    transform_text_elements(vec![element], root_origin, visual_state)?
                        .into_iter()
                        .map(|item| (order, item)),
                );
            }
        }
        ordered_ui_elements.sort_by_key(|(order, _)| *order);
        elements.extend(ordered_ui_elements.into_iter().map(|(_, element)| element));
        if let Some(content_clip) = decoration.content_clip {
            // Surface elements are positioned in capture-local physical coordinates here.
            // The clipped-surface shader converts that geometry back to logical space via
            // `output_origin`, so use the capture rect origin rather than the real output
            // origin. Otherwise only the WindowSlot/client mask is evaluated in the wrong
            // coordinate space while SSD elements still appear correctly.
            let clipped = window_render::clipped_surface_elements(
                window,
                renderer,
                physical_location,
                client_physical_geometry,
                capture_geo.loc,
                scale,
                scale,
                visual_state.opacity,
                Some(content_clip),
                decoration.managed_window.force_rect_size,
            )
            .unwrap_or_default();
            let mut clipped_elements = Vec::new();
            let mut raw_elements = Vec::new();
            for element in clipped {
                match element {
                    window_render::WindowClipElement::Clipped(element)
                    | window_render::WindowClipElement::ColorConverted(element) => {
                        clipped_elements.push(element);
                    }
                    window_render::WindowClipElement::Raw(element) => {
                        raw_elements.push(element);
                    }
                }
            }
            elements.extend(transform_clipped_elements(clipped_elements, visual_state));
            elements.extend(transform_window_elements(
                raw_elements,
                visual_state,
                TtyRenderElements::Window,
                TtyRenderElements::TransformedWindow,
            ));
        } else {
            elements.extend(transform_window_elements(
                window_render::surface_elements(
                    window,
                    renderer,
                    physical_location,
                    scale,
                    visual_state.opacity,
                ),
                visual_state,
                TtyRenderElements::Window,
                TtyRenderElements::TransformedWindow,
            ));
        }
    }

    elements.extend(transform_window_elements(
        window_render::popup_elements(
            window,
            renderer,
            physical_location,
            scale,
            visual_state.opacity,
        ),
        visual_state,
        TtyRenderElements::Window,
        TtyRenderElements::TransformedWindow,
    ));

    Ok(elements)
}

fn capture_live_snapshot_for_window(
    renderer: &mut GlesRenderer,
    window: &smithay::desktop::Window,
    _window_location: smithay::utils::Point<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    z_index: usize,
    window_decorations: &mut std::collections::HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    >,
    live_window_snapshots: &mut std::collections::HashMap<
        String,
        crate::backend::snapshot::LiveWindowSnapshot,
    >,
    live_window_snapshot_trackers: &mut std::collections::HashMap<
        String,
        smithay::backend::renderer::damage::OutputDamageTracker,
    >,
) -> Result<(), smithay::backend::renderer::gles::GlesError> {
    let Some((snapshot_id, client_rect)) = window_decorations
        .get(window)
        .map(|decoration| (decoration.snapshot.id.clone(), decoration.client_rect))
    else {
        return Ok(());
    };
    // The close snapshot texture is client-rect-local. `surface_elements`
    // expects the same client-slot location that live rendering uses and
    // subtracts `window.geometry().loc` internally to place the root surface.
    // Passing `window_location - client_rect.loc` here applies that geometry
    // offset twice for CSD/GTK windows, which shifts the frozen client image.
    let physical_location = smithay::utils::Point::<i32, smithay::utils::Physical>::from((0, 0));

    let surface_elements =
        window_render::surface_elements(window, renderer, physical_location, scale, 1.0);
    if surface_elements.is_empty() {
        return Ok(());
    }
    let has_client_content = !surface_elements.is_empty();
    let elements = surface_elements
        .into_iter()
        .map(TtyRenderElements::Window)
        .collect::<Vec<_>>();

    let existing = live_window_snapshots.remove(&snapshot_id);
    let live_tracker = live_window_snapshot_trackers
        .entry(snapshot_id.clone())
        .or_insert_with(|| {
            smithay::backend::renderer::damage::OutputDamageTracker::new(
                (0, 0),
                1.0,
                Transform::Normal,
            )
        });
    if let Some(snapshot) = snapshot::capture_snapshot(
        renderer,
        existing,
        live_tracker,
        client_rect,
        z_index,
        has_client_content,
        scale,
        &elements,
    )? {
        live_window_snapshots.insert(snapshot_id.clone(), snapshot);
    }

    Ok(())
}

pub(crate) fn capture_live_snapshot_for_close(
    state: &mut ShojiWM,
    window: &smithay::desktop::Window,
) -> Result<bool, smithay::backend::renderer::gles::GlesError> {
    let Some(window_location) = state.space.element_location(window) else {
        return Ok(false);
    };
    let Some(snapshot_id) = state
        .window_decorations
        .get(window)
        .map(|decoration| decoration.snapshot.id.clone())
    else {
        return Ok(false);
    };
    let preferred_output_name = state.primary_output_name_for_window(window);
    let output = preferred_output_name
        .as_ref()
        .and_then(|name| {
            state
                .space
                .outputs()
                .find(|output| output.name() == *name)
                .cloned()
        })
        .or_else(|| state.space.outputs_for_element(window).first().cloned())
        .or_else(|| state.space.outputs().next().cloned());
    let Some(output) = output else {
        return Ok(false);
    };
    let output_name = output.name();
    let scale = Scale::from(output.current_scale().fractional_scale());
    // Every output's scene is rendered on the GPU clients render with (outputs of other GPUs
    // through `CrossGpuTarget`), so its snapshots are taken there too.
    let backend_node = state
        .tty_render_node
        .filter(|node| state.tty_backends.contains_key(node))
        .or_else(|| {
            state.tty_backends.iter().find_map(|(node, backend)| {
                backend
                    .surfaces
                    .values()
                    .any(|surface| surface.output.name() == output_name)
                    .then_some(*node)
            })
        })
        .or_else(|| state.tty_backends.keys().next().copied());
    let Some(backend_node) = backend_node else {
        return Ok(false);
    };

    let ShojiWM {
        tty_backends,
        window_decorations,
        live_window_snapshots,
        live_window_snapshot_trackers,
        ..
    } = state;
    let Some(backend) = tty_backends.get_mut(&backend_node) else {
        return Ok(false);
    };
    capture_live_snapshot_for_window(
        &mut backend.renderer,
        window,
        window_location,
        scale,
        0,
        window_decorations,
        live_window_snapshots,
        live_window_snapshot_trackers,
    )?;

    Ok(live_window_snapshots.contains_key(&snapshot_id))
}

fn closing_snapshot_elements(
    renderer: &mut GlesRenderer,
    output: &Output,
    closing_snapshots: &[crate::backend::snapshot::ClosingWindowSnapshot],
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
) -> Vec<TtyRenderElements> {
    let close_debug = crate::env_flag!("SHOJI_CLOSE_DEBUG");
    closing_snapshots
        .iter()
        .flat_map(|snapshot| {
            if close_debug {
                tracing::info!(
                    window_id = %snapshot.window_id,
                    live_rect = ?snapshot.live.rect,
                    root_rect = ?snapshot.decoration.layout.root.rect,
                    transform_scale_x = snapshot.transform.scale_x,
                    transform_scale_y = snapshot.transform.scale_y,
                    transform_opacity = snapshot.transform.opacity,
                    "close debug: rendering closing snapshot element"
                );
            }
            let visual = window_visual_state(
                snapshot.decoration.layout.root.rect,
                snapshot.transform,
                output_geo,
                scale,
            );
            let root_origin =
                root_physical_origin(snapshot.decoration.layout.root.rect, output_geo, scale);

            let root_surface_source_elements =
                closing_root_surface_source_elements(renderer, snapshot, output_geo, scale, visual);
            let full_window_source_elements = closing_full_window_source_elements(
                renderer,
                snapshot,
                output_geo,
                scale,
                root_origin,
                visual,
            );

            let replace_effects = if let Some(effect) = snapshot
                .decoration
                .window_effects
                .as_ref()
                .and_then(|effects| effects.replace.as_ref())
            {
                let (rect, source_elements): (_, &[TtyRenderElements]) = match &effect.effect.input
                {
                    EffectInput::WindowSource(WindowSourceInclude::Full) => (
                        transformed_root_rect(
                            snapshot.decoration.layout.root.rect,
                            snapshot.transform,
                        ),
                        &full_window_source_elements,
                    ),
                    EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                        transformed_rect(
                            snapshot.decoration.client_rect,
                            snapshot.decoration.layout.root.rect,
                            snapshot.transform,
                        ),
                        &root_surface_source_elements,
                    ),
                    _ => (
                        transformed_root_rect(
                            snapshot.decoration.layout.root.rect,
                            snapshot.transform,
                        ),
                        &full_window_source_elements,
                    ),
                };
                window_effect_elements(
                    renderer,
                    output,
                    output_geo,
                    scale,
                    &snapshot.window_id,
                    "closing-replace",
                    smithay::backend::renderer::element::Id::new(),
                    Default::default(),
                    rect,
                    effect,
                    window_effect_frame_shape(Some(&snapshot.decoration), effect),
                    source_elements,
                )
                .inspect_err(|error| {
                    warn!(
                        window_id = %snapshot.window_id,
                        ?error,
                        "failed to build closing replacement window effect"
                    );
                })
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let replacement_source_elements = if replace_effects.is_empty() {
                None
            } else {
                Some(replace_effects.as_slice())
            };

            let in_front_effects = snapshot
                .decoration
                .window_effects
                .as_ref()
                .and_then(|effects| effects.in_front.as_ref())
                .and_then(|effect| {
                    let (rect, source_elements): (_, &[TtyRenderElements]) =
                        match &effect.effect.input {
                            EffectInput::WindowSource(WindowSourceInclude::Full) => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &full_window_source_elements,
                            ),
                            EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                                transformed_rect(
                                    snapshot.decoration.client_rect,
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &root_surface_source_elements,
                            ),
                            _ => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                replacement_source_elements.unwrap_or(&full_window_source_elements),
                            ),
                        };
                    window_effect_elements(
                        renderer,
                        output,
                        output_geo,
                        scale,
                        &snapshot.window_id,
                        "closing-in-front",
                        smithay::backend::renderer::element::Id::new(),
                        Default::default(),
                        rect,
                        effect,
                        window_effect_frame_shape(Some(&snapshot.decoration), effect),
                        source_elements,
                    )
                    .inspect_err(|error| {
                        warn!(
                            window_id = %snapshot.window_id,
                            ?error,
                            "failed to build closing in-front window effect"
                        );
                    })
                    .ok()
                });
            let behind_root_surface_effects = snapshot
                .decoration
                .window_effects
                .as_ref()
                .and_then(|effects| effects.behind_root_surface.as_ref())
                .and_then(|effect| {
                    if effect.effect.supports_framebuffer_backdrop() {
                        let mut states = snapshot
                            .backdrop_effect_states
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        return window_backdrop_effect_elements(
                            renderer,
                            states
                                .entry(format!("behind-root-surface@{}", output.name()))
                                .or_default(),
                            output_geo,
                            scale,
                            transformed_root_rect(
                                snapshot.decoration.layout.root.rect,
                                snapshot.transform,
                            ),
                            effect,
                            window_effect_frame_shape(Some(&snapshot.decoration), effect),
                            visual.opacity,
                        )
                        .inspect_err(|error| {
                            warn!(
                                window_id = %snapshot.window_id,
                                ?error,
                                "failed to build closing backdrop window behind effect"
                            );
                        })
                        .ok();
                    }
                    let (rect, source_elements): (_, &[TtyRenderElements]) =
                        match &effect.effect.input {
                            EffectInput::WindowSource(WindowSourceInclude::Full) => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &full_window_source_elements,
                            ),
                            EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                                transformed_rect(
                                    snapshot.decoration.client_rect,
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &root_surface_source_elements,
                            ),
                            _ => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &full_window_source_elements,
                            ),
                        };
                    window_effect_elements(
                        renderer,
                        output,
                        output_geo,
                        scale,
                        &snapshot.window_id,
                        "closing-behind-root-surface",
                        smithay::backend::renderer::element::Id::new(),
                        Default::default(),
                        rect,
                        effect,
                        window_effect_frame_shape(Some(&snapshot.decoration), effect),
                        source_elements,
                    )
                    .inspect_err(|error| {
                        warn!(
                            window_id = %snapshot.window_id,
                            ?error,
                            "failed to build closing root-surface window behind effect"
                        );
                    })
                    .ok()
                });
            let behind_effects = snapshot
                .decoration
                .window_effects
                .as_ref()
                .and_then(|effects| effects.behind.as_ref())
                .and_then(|effect| {
                    if effect.effect.supports_framebuffer_backdrop() {
                        let mut states = snapshot
                            .backdrop_effect_states
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        return window_backdrop_effect_elements(
                            renderer,
                            states
                                .entry(format!("behind@{}", output.name()))
                                .or_default(),
                            output_geo,
                            scale,
                            transformed_root_rect(
                                snapshot.decoration.layout.root.rect,
                                snapshot.transform,
                            ),
                            effect,
                            window_effect_frame_shape(Some(&snapshot.decoration), effect),
                            visual.opacity,
                        )
                        .inspect_err(|error| {
                            warn!(
                                window_id = %snapshot.window_id,
                                ?error,
                                "failed to build closing backdrop window behind effect"
                            );
                        })
                        .ok();
                    }
                    let (rect, source_elements): (_, &[TtyRenderElements]) =
                        match &effect.effect.input {
                            EffectInput::WindowSource(WindowSourceInclude::Full) => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &full_window_source_elements,
                            ),
                            EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                                transformed_rect(
                                    snapshot.decoration.client_rect,
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                &root_surface_source_elements,
                            ),
                            _ => (
                                transformed_root_rect(
                                    snapshot.decoration.layout.root.rect,
                                    snapshot.transform,
                                ),
                                replacement_source_elements.unwrap_or(&full_window_source_elements),
                            ),
                        };
                    window_effect_elements(
                        renderer,
                        output,
                        output_geo,
                        scale,
                        &snapshot.window_id,
                        "closing-behind",
                        smithay::backend::renderer::element::Id::new(),
                        Default::default(),
                        rect,
                        effect,
                        window_effect_frame_shape(Some(&snapshot.decoration), effect),
                        source_elements,
                    )
                    .inspect_err(|error| {
                        warn!(
                            window_id = %snapshot.window_id,
                            ?error,
                            "failed to build closing window behind effect"
                        );
                    })
                    .ok()
                });

            let mut elements = Vec::new();
            if let Some(in_front_effects) = in_front_effects {
                elements.extend(in_front_effects);
            }
            if replace_effects.is_empty() {
                elements.extend(full_window_source_elements);
            } else {
                elements.extend(replace_effects);
            }
            if let Some(behind_root_surface_effects) = behind_root_surface_effects {
                elements.extend(behind_root_surface_effects);
            }
            if let Some(behind_effects) = behind_effects {
                elements.extend(behind_effects);
            }
            elements
        })
        .collect()
}

fn closing_decoration_elements(
    renderer: &mut GlesRenderer,
    decoration: &crate::ssd::WindowDecorationState,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    root_origin: Point<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    let mut elements = Vec::new();
    // Render compositor-drawn decorations through the normal pipeline. The snapshot
    // texture contains only the client area (live_window_snapshot), so decorations
    // are always rendered separately here — same as the live loop.
    if let Ok(icon_elements) = crate::backend::icon::icon_elements_for_decoration(
        renderer,
        decoration,
        output_geo,
        scale,
        visual.opacity,
    ) && let Ok(transformed) = transform_text_elements(icon_elements, root_origin, visual)
    {
        elements.extend(transformed);
    }
    if let Ok(text_elements) = crate::backend::text::text_elements_for_decoration(
        renderer,
        decoration,
        output_geo,
        scale,
        visual.opacity,
    ) && let Ok(transformed) = transform_text_elements(text_elements, root_origin, visual)
    {
        elements.extend(transformed);
    }
    let mut decoration = decoration.clone();
    if let Ok(background_elements) = decoration::background_elements_for_window(
        renderer,
        &mut decoration,
        output_geo,
        scale,
        visual.opacity,
    ) && let Ok(transformed) =
        transform_decoration_elements(background_elements, root_origin, visual)
    {
        elements.extend(transformed);
    }
    elements
}

fn closing_full_window_source_elements(
    renderer: &mut GlesRenderer,
    snapshot: &crate::backend::snapshot::ClosingWindowSnapshot,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    root_origin: Point<i32, smithay::utils::Physical>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    let mut elements = closing_decoration_elements(
        renderer,
        &snapshot.decoration,
        output_geo,
        scale,
        root_origin,
        visual,
    );
    elements.extend(closing_root_surface_source_elements(
        renderer, snapshot, output_geo, scale, visual,
    ));
    elements
}

fn closing_root_surface_source_elements(
    renderer: &GlesRenderer,
    snapshot: &crate::backend::snapshot::ClosingWindowSnapshot,
    output_geo: smithay::utils::Rectangle<i32, Logical>,
    scale: smithay::utils::Scale<f64>,
    visual: WindowVisualState,
) -> Vec<TtyRenderElements> {
    // Render the frozen client-area snapshot as the window content.
    if let Some(element) =
        snapshot::live_snapshot_element(renderer, &snapshot.live, output_geo, scale, visual.opacity)
        && let Ok(transformed) = transform_snapshot_elements(vec![element], visual)
    {
        return transformed;
    }
    Vec::new()
}

/// True for NVIDIA block-linear DRM format modifiers that request lossless framebuffer
/// compression.
///
/// Why we filter these out of the dmabuf *scanout* feedback tranche: on NVIDIA the kernel
/// advertises these compressed modifiers as plane-capable, so a client (e.g. a game) happily
/// allocates a compressed buffer and we hand it the "scanout" hint. But the subsequent atomic
/// commit that would put that buffer directly on the primary plane is *rejected* by the driver,
/// so we silently fall back to compositing it through GL. With a tearing/high-FPS client the
/// allocator does not pick the same modifier every frame, so the buffer keeps flipping between
/// "directly scannable" and "needs GL fallback". Direct Scanout therefore engages and disengages
/// every few frames, which both tanks performance and — because the fast path and the fallback
/// path have visibly different latency/cadence — makes the pointer/view feel stuttery and
/// unresponsive. Never advertising the compressed modifiers for scanout keeps the client on a
/// modifier we can actually flip, so Direct Scanout stays engaged steadily.
///
/// Compression is encoded in bits 25:23 of the modifier; the vendor is the top byte.
fn is_nvidia_compressed_modifier(modifier: smithay::backend::allocator::Modifier) -> bool {
    const NVIDIA_VENDOR: u64 = 0x03;
    const BLOCK_LINEAR_2D: u64 = 0x10;
    const COMPRESSION_MASK: u64 = 0x7 << 23;

    let modifier = u64::from(modifier);
    modifier >> 56 == NVIDIA_VENDOR
        && modifier & BLOCK_LINEAR_2D != 0
        && modifier & COMPRESSION_MASK != 0
}

fn surface_dmabuf_feedback(
    drm_output: &GbmDrmOutput,
    render_formats: FormatSet,
    scanout_node: DrmNode,
) -> Result<SurfaceDmabufFeedback, Box<dyn std::error::Error>> {
    let scanout_formats = render_formats
        .iter()
        .filter(|format| !is_nvidia_compressed_modifier(format.modifier))
        .copied()
        .collect::<FormatSet>();
    let (primary_formats, primary_or_overlay_formats) = drm_output.with_compositor(|compositor| {
        let drm_surface = compositor.surface();
        let primary_formats = drm_surface.plane_info().formats.clone();
        let primary_or_overlay_formats = primary_formats
            .iter()
            .chain(
                drm_surface
                    .planes()
                    .overlay
                    .iter()
                    .flat_map(|plane| plane.formats.iter()),
            )
            .copied()
            .collect::<FormatSet>();
        (primary_formats, primary_or_overlay_formats)
    });

    let primary_scanout_formats = primary_formats
        .intersection(&scanout_formats)
        .copied()
        .collect::<Vec<_>>();
    let primary_or_overlay_scanout_formats = primary_or_overlay_formats
        .intersection(&scanout_formats)
        .copied()
        .collect::<Vec<_>>();

    info!(
        ?scanout_node,
        render_feedback_format_count = render_formats.iter().count(),
        scanout_feedback_format_count = scanout_formats.iter().count(),
        filtered_nvidia_compressed_formats =
            render_formats.iter().count() - scanout_formats.iter().count(),
        primary_scanout_format_count = primary_scanout_formats.len(),
        primary_or_overlay_scanout_format_count = primary_or_overlay_scanout_formats.len(),
        "built tty output dmabuf scanout feedback"
    );

    let render = DmabufFeedbackBuilder::new(scanout_node.dev_id(), render_formats).build()?;
    let scanout = DmabufFeedbackBuilder::new(scanout_node.dev_id(), scanout_formats)
        .add_preference_tranche(
            scanout_node.dev_id(),
            TrancheFlags::Scanout,
            primary_scanout_formats,
            4u32..=6,
        )
        .add_preference_tranche(
            scanout_node.dev_id(),
            TrancheFlags::Scanout,
            primary_or_overlay_scanout_formats,
            4u32..=6,
        )
        .build()?;

    Ok(SurfaceDmabufFeedback { render, scanout })
}

/// A connector whose `connector_connected` failed and still owes us an output.
///
/// This queue exists because the DRM scanner cannot re-offer the connector.
/// `scan_connectors` commits the connector to its map as `Connected` *before*
/// returning the event, so once a connect attempt has been handed out, every
/// later scan compares `(Connected, Connected)` with an unchanged mode list and
/// emits nothing at all. A rescan -- including the belt-and-braces rescan in
/// `resume_tty_session` -- therefore cannot repair a connector whose first
/// modeset was rejected. Recovery has to be owned here instead.
pub struct PendingConnectorRetry {
    pub node: DrmNode,
    pub crtc: crtc::Handle,
    pub connector: connector::Info,
    pub attempts: u32,
    pub next_attempt_at: Instant,
}

/// Bounded, for the same reason `reset_surface_after_commit_failure` is bounded:
/// a configuration the kernel *always* rejects must not be retried forever.
/// Eight attempts cover the post-resume window where the display engine is
/// still settling, then give up loudly. They are at least half a second apart;
/// the maintenance tick that drives them runs about once a second when the
/// session is idle, so the window is then closer to eight seconds.
const CONNECTOR_RETRY_MAX_ATTEMPTS: u32 = 8;
const CONNECTOR_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Undo the output `connector_connected` publishes before the CRTC exists.
///
/// `initialize_output` is the first call that can fail, and by then the
/// `wl_output` global has been advertised and mapped into the space: clients
/// already see the output and lay windows out on it. Leaving that behind is
/// strictly worse than never having connected -- the panel is dark while every
/// client believes it is usable, which is exactly how one rejected post-resume
/// modeset turns into a blank ScreenPad with windows stranded on it.
///
/// `connector_disconnected` cannot do this job: it keys off
/// `backend.surfaces.remove(&crtc)` and returns immediately when that is empty,
/// which is precisely the state a failure leaves behind.
fn unwind_half_connected_output(
    state: &mut ShojiWM,
    node: DrmNode,
    output: &Output,
    output_name: &str,
) {
    // Remove unconditionally, then destroy the blob if there was one: the
    // kernel only frees property blobs when the DRM fd closes, and this device
    // stays open across hotplugs, so a retry loop would otherwise leak one blob
    // per attempt.
    let color_state = state.output_color.remove(output_name);
    if let Some(blob) = color_state.and_then(|color| color.hdr_metadata_blob)
        && let Some(backend) = state.tty_backends.get(&node)
    {
        crate::color::drm_metadata::destroy_metadata_blob(
            backend.drm_output_manager.device(),
            blob,
        );
    }
    state.space.unmap_output(output);
    state.remove_output_global(output);
    state.screencopy_state.remove_output(output);
    state.output_capture_mirrors.remove(output_name);
}

/// Record a connector whose connect attempt failed, so it can be retried.
fn queue_connector_retry(
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
    connector: connector::Info,
) {
    let next_attempt_at = Instant::now() + CONNECTOR_RETRY_INTERVAL;
    if let Some(existing) = state
        .pending_connector_retries
        .iter_mut()
        .find(|pending| pending.node == node && pending.crtc == crtc)
    {
        // Keep the attempt count: repeated failures on one CRTC must still
        // reach the give-up bound rather than resetting it every scan.
        existing.connector = connector;
        existing.next_attempt_at = next_attempt_at;
        return;
    }
    state.pending_connector_retries.push(PendingConnectorRetry {
        node,
        crtc,
        connector,
        attempts: 0,
        next_attempt_at,
    });
}

/// Re-attempt connectors whose first `connector_connected` failed.
///
/// Driven from the tty maintenance tick and forced once from
/// `resume_tty_session`. Without this nothing re-arms a connector that lost its
/// first modeset -- see `PendingConnectorRetry` for why a rescan cannot.
pub fn retry_pending_connectors(state: &mut ShojiWM) {
    if state.pending_connector_retries.is_empty() || !state.tty_session_active {
        return;
    }
    let now = Instant::now();
    let pending = std::mem::take(&mut state.pending_connector_retries);
    let mut keep = Vec::with_capacity(pending.len());
    for mut entry in pending {
        if entry.next_attempt_at > now {
            keep.push(entry);
            continue;
        }
        // Something else already built this CRTC (a real hotplug, or a
        // `resume_tty_session` rescan that did see a topology change). Nothing
        // left to owe.
        if state
            .tty_backends
            .get(&entry.node)
            .is_some_and(|backend| backend.surfaces.contains_key(&entry.crtc))
        {
            continue;
        }
        entry.attempts += 1;
        match connector_connected(state, entry.node, entry.crtc, entry.connector.clone()) {
            Ok(()) => {
                info!(
                    node = ?entry.node,
                    crtc = ?entry.crtc,
                    attempts = entry.attempts,
                    "recovered tty output after retry",
                );
                state.notify_runtime_outputs_changed();
            }
            Err(err) if entry.attempts < CONNECTOR_RETRY_MAX_ATTEMPTS => {
                debug!(
                    node = ?entry.node,
                    crtc = ?entry.crtc,
                    attempts = entry.attempts,
                    ?err,
                    "tty output retry failed; will try again",
                );
                entry.next_attempt_at = now + CONNECTOR_RETRY_INTERVAL;
                keep.push(entry);
            }
            Err(err) => {
                error!(
                    node = ?entry.node,
                    crtc = ?entry.crtc,
                    attempts = entry.attempts,
                    ?err,
                    "giving up on tty output after repeated failures; panel stays dark",
                );
            }
        }
    }
    // A retry can itself queue work, so merge rather than overwrite.
    state.pending_connector_retries.extend(keep);
}

fn connector_connected(
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
    connector: connector::Info,
) -> Result<(), Box<dyn std::error::Error>> {
    let output_name = format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id()
    );
    if !state.display_config.tty_output_allowed(&output_name) {
        info!(
            ?node,
            ?crtc,
            output = %output_name,
            "skipping tty output because it is filtered out"
        );
        return Ok(());
    }

    let mode = select_output_mode(&connector, &state.display_config.default_mode);

    // Resolve the output's color pipeline before the DRM surface exists so
    // the connector properties (max bpc / Colorspace / HDR_OUTPUT_METADATA)
    // are already part of the connector state when initialize_output performs
    // the first atomic commit on this CRTC.
    // Note: at startup and on hotplug the connector connects before the
    // TypeScript config evaluates, so a config-side `hdr: true` usually
    // isn't visible here yet — refresh_tty_output_color_modes re-resolves
    // once the display config update lands.
    let hdr_requested = state
        .runtime_output_configs
        .get(&output_name)
        .and_then(|config| config.hdr.as_ref())
        .is_some_and(|hdr| hdr.enabled())
        || crate::color::hdr_output_requested_via_env(&output_name);
    // Same lookup as `hdr_requested`: the config may not have arrived yet at
    // connect time, in which case this is empty and refresh_tty_output_color_modes
    // re-resolves with the real values once the display config lands.
    let hdr_luminance_override = output_hdr_luminance_override(state, &output_name);
    let color_state = {
        let backend = state.tty_backends.get(&node).unwrap();
        let device = backend.drm_output_manager.device();
        let edid_hdr = crate::color::drm_metadata::read_edid_hdr(device, &connector);
        let hdmi_link = crate::color::drm_metadata::read_edid_hdmi_link(device, &connector);
        let color_mode = if hdr_render_supports_fp16(state, node) {
            crate::color::resolve_output_mode(
                &output_name,
                hdr_requested,
                edid_hdr.as_ref(),
                hdr_luminance_override,
            )
        } else {
            // The PQ encode pass composites through an fp16 intermediate;
            // without renderable fp16 targets HDR10 cannot be driven.
            if hdr_requested {
                warn!(
                    output = %output_name,
                    "HDR requested but GPU lacks fp16 render targets; staying SDR"
                );
            }
            crate::color::OutputColorMode::Sdr
        };
        // Whatever the previous DRM master left in the colour pipeline would
        // otherwise apply under every frame (see reset_inherited_color_state).
        crate::color::drm_metadata::reset_inherited_color_state(device, crtc, &connector);
        let hdr_metadata_blob = match color_mode {
            crate::color::OutputColorMode::Hdr10 { .. } => {
                match crate::color::drm_metadata::apply_hdr_connector_state(
                    device,
                    &connector,
                    &color_mode,
                ) {
                    Ok(blob) => blob,
                    Err(error) => {
                        warn!(
                            output = %output_name,
                            ?error,
                            "failed to apply HDR connector state; falling back to SDR signaling"
                        );
                        None
                    }
                }
            }
            crate::color::OutputColorMode::Sdr => {
                // Clear leftovers from a previous session so the sink drops
                // out of HDR mode.
                crate::color::drm_metadata::reset_hdr_connector_state(device, &connector);
                None
            }
        };
        crate::color::OutputColorState::new(color_mode, edid_hdr, hdmi_link, hdr_metadata_blob)
    };
    info!(
        output = %output_name,
        mode = ?color_state.mode,
        edid_hdr = ?color_state.edid_hdr,
        "resolved output color mode"
    );
    state.output_color.insert(output_name.clone(), color_state);

    let available_modes = connector
        .modes()
        .iter()
        .map(|candidate| {
            let wl_mode = WlMode::from(*candidate);
            format!(
                "{}x{}@{}(drm:{} wl:{})",
                candidate.size().0,
                candidate.size().1,
                candidate.name().to_string_lossy(),
                candidate.vrefresh(),
                wl_mode.refresh,
            )
        })
        .collect::<Vec<_>>();

    // Configs tell monitors apart by these, so take them from the EDID and
    // keep "Unknown" only for what it does not carry.
    let identity = {
        let backend = state.tty_backends.get(&node).unwrap();
        crate::color::drm_metadata::read_edid_identity(
            backend.drm_output_manager.device(),
            &connector,
        )
    };
    let (make, model, serial_number) = match identity {
        Some(identity) => (
            identity.make,
            identity.model,
            identity.serial.unwrap_or_else(|| "Unknown".into()),
        ),
        None => ("Unknown".into(), "Unknown".into(), "Unknown".into()),
    };

    let output = Output::new(
        output_name,
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: connector.subpixel().into(),
            make,
            model,
            serial_number,
        },
    );
    let wl_mode = WlMode::from(mode);
    let frame_duration = Duration::from_secs_f64(1_000f64 / wl_mode.refresh as f64);
    output.set_preferred(wl_mode);
    output.change_current_state(Some(wl_mode), None, None, Some((0, 0).into()));
    state.seed_xwayland_refresh_override_from_output(&output, "tty-output-connected");
    state.create_output_global(&output);
    state.space.map_output(&output, (0, 0));
    info!(
        ?node,
        ?crtc,
        output = %output.name(),
        size = ?wl_mode.size,
        refresh_mhz = wl_mode.refresh,
        available_modes = ?available_modes,
        "connected tty output"
    );

    // An output of a GPU other than the one clients render with is rendered on the latter and
    // copied over (see `CrossGpuTarget`). Its clients are then best served buffers for the
    // render GPU, not for this one.
    let cross_gpu_render = state
        .tty_render_node
        .filter(|render_node| *render_node != node)
        .and_then(|render_node| {
            state.tty_backends.get(&render_node).map(|render_backend| {
                (
                    render_node,
                    render_backend.gbm.clone(),
                    render_backend.renderer.dmabuf_formats(),
                )
            })
        });

    // Scoped so the `backend` borrow ends before the failure path touches
    // `state` again. Everything published above this point is undone on error
    // rather than propagated as-is -- see `unwind_half_connected_output`.
    let initialized = {
        let backend = state.tty_backends.get_mut(&node).unwrap();
        // Bind this to its own statement so the `drm_output_manager` guard is dropped at
        // the semicolon. It must NOT be the scrutinee of the `match` below: a match keeps
        // its scrutinee temporaries alive for the whole match, and `surface_dmabuf_feedback`
        // calls `drm_output.with_compositor`, which locks the same manager. Holding the
        // guard across it self-deadlocks on a non-reentrant mutex -- the compositor hangs
        // during startup with no error logged at all, right after smithay's
        // "Failed to destroy old mode property blob" warning.
        let initialize = backend
            .drm_output_manager
            .lock()
            .initialize_output::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                crtc,
                mode,
                &[connector.handle()],
                &output,
                None,
                &mut backend.renderer,
                &DrmOutputRenderElements::default(),
            );
        match initialize {
            Err(err) => Err(Box::<dyn std::error::Error>::from(err)),
            Ok(drm_output) => {
                let feedback = match &cross_gpu_render {
                    Some((render_node, _, render_formats)) => {
                        DmabufFeedbackBuilder::new(render_node.dev_id(), render_formats.clone())
                            .build()
                            .map(|render| SurfaceDmabufFeedback {
                                scanout: render.clone(),
                                render,
                            })
                            .map_err(Into::into)
                    }
                    None => surface_dmabuf_feedback(
                        &drm_output,
                        backend.renderer.dmabuf_formats(),
                        node,
                    ),
                };
                feedback.map(|feedback| (drm_output, feedback))
            }
        }
    };

    let (drm_output, dmabuf_feedback) = match initialized {
        Ok(pair) => pair,
        Err(err) => {
            unwind_half_connected_output(state, node, &output, &output.name());
            return Err(err);
        }
    };

    let cross_gpu = cross_gpu_render.and_then(|(render_node, gbm, _)| {
        info!(
            ?node,
            ?render_node,
            output = %output.name(),
            "output is on another gpu than clients render with; rendering it there and copying"
        );
        let render_backend = state.tty_backends.get(&render_node)?;
        Some(CrossGpuTarget::new(&gbm, &render_backend.renderer, &output))
    });

    let backend = state.tty_backends.get_mut(&node).unwrap();

    let supports_async_flip = drm_output.supports_async_page_flip();
    info!(
        ?node,
        ?crtc,
        output = %output.name(),
        supports_async_flip,
        "tty surface async page-flip (tearing) capability"
    );
    let mut surface = SurfaceData::new(
        output.clone(),
        SurfaceTarget::Drm(drm_output),
        connector.modes().to_vec(),
        dmabuf_feedback,
        frame_duration,
        supports_async_flip,
        cross_gpu,
    );
    surface.vrr_capable = crate::color::drm_metadata::read_vrr_capable(
        backend.drm_output_manager.device(),
        &connector,
    );
    backend.surfaces.insert(crtc, surface);
    debug!(?node, ?crtc, "stored tty surface");
    if let Some(surface) = backend.surfaces.get_mut(&crtc) {
        surface.redraw_state = TtyRedrawState::Queued;
    }
    // An unchanged display config is not sent again on hotplug, so this is
    // where a profile configured for this output starts applying, and where an
    // output already known to run HDR gets its 10-bit buffers.
    sync_output_scanout_formats(state);
    announce_output_icc_profiles(state);
    state.apply_runtime_display_configuration();
    state.notify_runtime_outputs_changed();
    state.schedule_redraw();
    Ok(())
}

/// Drop what the compositor keeps for an output that went away. Its display
/// configuration stays, see below.
pub(crate) fn forget_output(state: &mut ShojiWM, output: &Output) {
    let output_name = output.name();
    state.output_color.remove(&output_name);
    state.forget_output_gamma(output);
    state.space.unmap_output(output);
    state.remove_output_global(output);
    state.screencopy_state.remove_output(output);
    state.output_capture_mirrors.remove(&output_name);
    // Output configuration belongs to the connector name, not to this short-lived Output
    // instance. Keep it across hot-unplug so a reconnected connector receives its mode, scale,
    // and position immediately. The TS runtime suppresses unchanged configuration payloads, so
    // deleting the Rust-side entry here would otherwise leave the new Output at scale 1.
    state.hdr_pipelines.remove(&output_name);
    state.hdr_cursor_caches.remove(&output_name);
    state.cursor_transform_caches.remove(&output_name);
    state.runtime_animation_outputs.remove(&output_name);
    state.damage_blink_visible.remove(&output_name);
    state.damage_blink_pending.remove(&output_name);
    state.damage_blink_catching_up.remove(&output_name);
    state.pending_decoration_damage.clear();
    announce_output_icc_profiles(state);
    state.apply_runtime_display_configuration();
    state.notify_runtime_outputs_changed();
}

fn connector_disconnected(
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
    connector: connector::Info,
) {
    let output_name = format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id()
    );
    let Some(backend) = state.tty_backends.get_mut(&node) else {
        return;
    };
    let Some(surface) = backend.surfaces.remove(&crtc) else {
        return;
    };
    if let Some(color_state) = state.output_color.remove(&output_name)
        && let Some(blob) = color_state.hdr_metadata_blob
    {
        // The kernel only frees property blobs when the DRM fd closes,
        // and this device stays open across hotplugs — destroy explicitly
        // so replug cycles don't leak blobs.
        crate::color::drm_metadata::destroy_metadata_blob(
            backend.drm_output_manager.device(),
            blob,
        );
    }
    forget_output(state, &surface.output);
    info!(
        ?node,
        ?crtc,
        output = %output_name,
        "disconnected tty output"
    );
}

pub fn device_changed(
    state: &mut ShojiWM,
    node: DrmNode,
) -> Result<(), Box<dyn std::error::Error>> {
    let scan_result = {
        let Some(backend) = state.tty_backends.get_mut(&node) else {
            return Ok(());
        };
        backend
            .drm_scanner
            .scan_connectors(backend.drm_output_manager.device())?
    };

    let mut changed = false;
    for scan in scan_result {
        debug!(?node, ?scan, "connector scan event");
        match scan {
            DrmScanEvent::Connected {
                connector,
                crtc: Some(crtc),
            } => {
                // Deliberately not `?`. `scan_connectors` has already recorded
                // this connector as connected, so an error that unwinds out of
                // this loop is unrecoverable: every later scan sees an
                // unchanged topology and emits nothing, and the panel stays
                // dark for the rest of the session even though the kernel has
                // it lit. Propagating would also abandon the connectors still
                // queued in this same scan result. Hand it to the retry queue.
                if let Err(err) = connector_connected(state, node, crtc, connector.clone()) {
                    warn!(
                        ?node,
                        ?crtc,
                        ?err,
                        "connector failed to initialize; queueing retry",
                    );
                    queue_connector_retry(state, node, crtc, connector);
                } else {
                    changed = true;
                }
            }
            DrmScanEvent::Disconnected {
                connector,
                crtc: Some(crtc),
            } => {
                // Drop any retry still owed for this CRTC. The panel is
                // genuinely gone, so retrying would republish and unwind its
                // `wl_output` global once per attempt -- visible output churn
                // for a connector that no longer exists.
                state
                    .pending_connector_retries
                    .retain(|pending| !(pending.node == node && pending.crtc == crtc));
                connector_disconnected(state, node, crtc, connector);
                changed = true;
            }
            DrmScanEvent::Changed {
                connector,
                crtc: Some(crtc),
            } => {
                if let Some(backend) = state.tty_backends.get_mut(&node)
                    && let Some(surface) = backend.surfaces.get_mut(&crtc)
                {
                    surface.available_modes = connector.modes().to_vec();
                    surface.vrr_capable = crate::color::drm_metadata::read_vrr_capable(
                        backend.drm_output_manager.device(),
                        &connector,
                    );
                }
                state.apply_runtime_display_configuration();
                changed = true;
            }
            _ => {}
        }
    }

    if changed {
        state.notify_runtime_outputs_changed();
    }
    Ok(())
}

/// Rebuild one CRTC's DRM surface after the kernel rejected its screen
/// configuration (`DrmError::TestFailed` from a render/queue commit). This is
/// the expected shape of the first post-resume frame when the connector
/// topology changed during sleep: the stale surface carries state the new
/// topology cannot satisfy, so tear it down and reconnect the output through
/// the normal hotplug path instead of exiting the session.
///
/// Returns `Err` only when the same CRTC keeps failing in a tight window —
/// the last-resort fatal path so a configuration the kernel
/// always rejects cannot spin the render loop forever.
fn reset_surface_after_commit_failure(
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
) -> Result<(), Box<dyn std::error::Error>> {
    const MAX_RESETS_PER_WINDOW: u32 = 3;
    const RESET_WINDOW: Duration = Duration::from_secs(10);

    let Some(backend) = state.tty_backends.get_mut(&node) else {
        return Ok(());
    };
    let now = Instant::now();
    let entry = backend
        .surface_reset_attempts
        .entry(crtc)
        .or_insert((now, 0));
    if now.duration_since(entry.0) > RESET_WINDOW {
        *entry = (now, 0);
    }
    entry.1 += 1;
    if entry.1 > MAX_RESETS_PER_WINDOW {
        return Err(format!(
            "giving up on crtc {crtc:?}: {MAX_RESETS_PER_WINDOW} surface resets within \
             {RESET_WINDOW:?} did not produce a working configuration"
        )
        .into());
    }

    let connector = backend
        .drm_scanner
        .crtcs()
        .find(|(_, scanned_crtc)| *scanned_crtc == crtc)
        .map(|(info, _)| info.clone());
    let Some(connector) = connector else {
        // The scanner no longer maps a connector to this CRTC — the surface
        // is left over from a change that never fully applied. A rescan emits
        // the missing disconnect/connect events through the hotplug path.
        warn!(
            ?node,
            ?crtc,
            "no connector mapped to failing crtc; rescanning device"
        );
        return device_changed(state, node);
    };

    info!(
        ?node,
        ?crtc,
        connector = %format!(
            "{}-{}",
            connector.interface().as_str(),
            connector.interface_id()
        ),
        "resetting tty surface after failed atomic commit test"
    );
    connector_disconnected(state, node, crtc, connector.clone());
    if let Err(err) = connector_connected(state, node, crtc, connector.clone()) {
        // Leave this output disconnected rather than killing the session:
        // other outputs keep working. Do not rely on a later hotplug event
        // to retry: the scanner already holds this connector as connected,
        // so no rescan will offer it again (the same trap `device_changed`
        // documents for its connect path). The usual cause here is
        // transient -- the first post-resume commit runs before DRM master
        // is fully back and fails with EACCES, which smithay reports as a
        // test failure -- so hand the connector to the retry queue, which
        // re-attempts from the maintenance tick, a bounded number of times
        // (`CONNECTOR_RETRY_MAX_ATTEMPTS`).
        warn!(
            ?node,
            ?crtc,
            ?err,
            "failed to reconnect output after surface reset; queueing retry",
        );
        queue_connector_retry(state, node, crtc, connector);
    }
    state.request_full_damage();
    Ok(())
}

pub fn device_removed(state: &mut ShojiWM, node: DrmNode) {
    let crtcs = {
        let Some(backend) = state.tty_backends.get_mut(&node) else {
            return;
        };
        backend
            .drm_scanner
            .crtcs()
            .map(|(connector, crtc)| (connector.clone(), crtc))
            .collect::<Vec<_>>()
    };

    for (connector, crtc) in crtcs {
        connector_disconnected(state, node, crtc, connector);
    }

    state
        .pending_connector_retries
        .retain(|pending| pending.node != node);
    if let Some(backend) = state.tty_backends.remove(&node) {
        state.loop_handle.remove(backend.drm_events);
    }
    state.notify_runtime_outputs_changed();
    info!(?node, "removed tty drm device");
}

/// Available modes paired with their DRM pixel clock in kHz.
///
/// `WlMode` carries only size and refresh, and the clock cannot be recovered
/// from those — blanking is real transmitted time, so 3840x2160@60 clocks at
/// 594 MHz rather than the 497.7 MHz its active pixels imply. Anything
/// reasoning about link bandwidth has to start here.
pub fn tty_output_available_mode_clocks(
    state: &crate::state::ShojiWM,
    output_name: &str,
) -> Option<Vec<(WlMode, u32)>> {
    for backend in state.tty_backends.values() {
        for surface in backend.surfaces.values() {
            if surface.output.name() == output_name {
                return Some(
                    surface
                        .available_modes
                        .iter()
                        .map(|mode| (WlMode::from(*mode), mode.clock()))
                        .collect(),
                );
            }
        }
    }
    None
}

/// Whether the monitor of `output_name` takes a variable refresh rate.
pub fn tty_output_vrr_capable(state: &crate::state::ShojiWM, output_name: &str) -> bool {
    state
        .tty_backends
        .values()
        .flat_map(|backend| backend.surfaces.values())
        .any(|surface| surface.vrr_capable && surface.output.name() == output_name)
}

pub fn tty_output_available_modes(
    state: &crate::state::ShojiWM,
    output_name: &str,
) -> Option<Vec<WlMode>> {
    for backend in state.tty_backends.values() {
        for surface in backend.surfaces.values() {
            if surface.output.name() == output_name {
                return Some(
                    surface
                        .available_modes
                        .iter()
                        .copied()
                        .map(WlMode::from)
                        .collect(),
                );
            }
        }
    }
    None
}

/// The display config's HDR luminance settings for `output_name`, with SDR
/// white following the panel backlight unless the config fixes it.
fn output_hdr_luminance_override(
    state: &crate::state::ShojiWM,
    output_name: &str,
) -> crate::color::HdrLuminanceOverride {
    use crate::config::{RuntimeSdrLuminance, RuntimeSdrLuminanceKeyword};
    let options = state
        .runtime_output_configs
        .get(output_name)
        .and_then(|config| config.hdr.as_ref())
        .and_then(|hdr| hdr.options());
    let sdr_luminance = options.and_then(|options| options.sdr_luminance);
    let (sdr_white, follow_backlight) = match sdr_luminance {
        Some(RuntimeSdrLuminance::Nits(nits)) => (Some(nits), false),
        Some(RuntimeSdrLuminance::Keyword(RuntimeSdrLuminanceKeyword::Backlight)) | None => {
            (None, true)
        }
    };
    crate::color::HdrLuminanceOverride {
        max: options.and_then(|options| options.max_luminance),
        min: options.and_then(|options| options.min_luminance),
        sdr_white,
        backlight_fraction: follow_backlight
            .then(|| crate::backlight::for_output(output_name))
            .flatten()
            .and_then(|backlight| backlight.fraction()),
        sdr_native_gamut: options
            .and_then(|options| options.sdr_gamut)
            .is_none_or(|gamut| gamut == crate::config::RuntimeSdrGamut::Native),
    }
}

/// Put the connector's HDR signaling back to what `color` says it is. A fresh
/// metadata blob replaces the old one, which is destroyed.
fn reapply_hdr_connector_state(
    device: &DrmDevice,
    connector: &connector::Info,
    output_name: &str,
    color: &mut crate::color::OutputColorState,
) {
    match color.mode {
        crate::color::OutputColorMode::Hdr10 { .. } => {
            if let Some(blob) = color.hdr_metadata_blob.take() {
                crate::color::drm_metadata::destroy_metadata_blob(device, blob);
            }
            match crate::color::drm_metadata::apply_hdr_connector_state(
                device,
                connector,
                &color.mode,
            ) {
                Ok(blob) => color.hdr_metadata_blob = blob,
                Err(error) => warn!(
                    output = %output_name,
                    ?error,
                    "failed to reapply HDR connector state"
                ),
            }
        }
        crate::color::OutputColorMode::Sdr => {
            crate::color::drm_metadata::reset_hdr_connector_state(device, connector);
        }
    }
}

/// Whether the GPU that renders the frames of `node`'s outputs can render into
/// fp16 targets. That is the render GPU for a cross-GPU output (see
/// `CrossGpuTarget`), since the HDR intermediate is composited where the scene is.
fn hdr_render_supports_fp16(state: &crate::state::ShojiWM, node: DrmNode) -> bool {
    let render_node = state
        .tty_render_node
        .filter(|render_node| *render_node != node && state.tty_backends.contains_key(render_node))
        .unwrap_or(node);
    state
        .tty_backends
        .get(&render_node)
        .is_some_and(|backend| backend.supports_fp16)
}

/// Re-resolve every connected output's color mode against the current
/// runtime display config (`hdr: true` opt-in). Outputs connect before the
/// TypeScript config evaluates — both at session startup and on hotplug —
/// so this is where a config-side HDR request actually takes effect. It is
/// a live switch: the connector properties persist across smithay's
/// commits (legacy SET_PROPERTY), and the render path re-reads
/// `output_color` every frame to engage or drop the PQ encode pass. Returns
/// whether any output's color mode changed.
pub fn refresh_tty_output_color_modes(state: &mut crate::state::ShojiWM) -> bool {
    let mut changed_outputs = Vec::new();
    let icc_changed = refresh_output_icc_profiles(state);
    for (&node, backend) in state.tty_backends.iter() {
        let connectors = backend
            .drm_scanner
            .crtcs()
            .map(|(info, crtc)| (info.clone(), crtc))
            .collect::<Vec<_>>();
        for (connector, crtc) in connectors {
            if !backend.surfaces.contains_key(&crtc) {
                continue;
            }
            let output_name = format!(
                "{}-{}",
                connector.interface().as_str(),
                connector.interface_id(),
            );
            let Some(current) = state.output_color.get(&output_name).copied() else {
                continue;
            };
            let hdr_requested = state
                .runtime_output_configs
                .get(&output_name)
                .and_then(|config| config.hdr.as_ref())
                .is_some_and(|hdr| hdr.enabled())
                || crate::color::hdr_output_requested_via_env(&output_name);
            let hdr_luminance_override = output_hdr_luminance_override(state, &output_name);
            let desired_mode = if hdr_render_supports_fp16(state, node) {
                crate::color::resolve_output_mode(
                    &output_name,
                    hdr_requested,
                    current.edid_hdr.as_ref(),
                    hdr_luminance_override,
                )
            } else {
                crate::color::OutputColorMode::Sdr
            };
            if desired_mode == current.mode {
                continue;
            }
            if desired_mode.same_signal(&current.mode) {
                // SDR white alone moved (the backlight, or `hdr.sdrLuminance`):
                // only the encode changes; the connector keeps its state.
                changed_outputs.push(output_name.clone());
                state.output_color.insert(
                    output_name,
                    crate::color::OutputColorState::new(
                        desired_mode,
                        current.edid_hdr,
                        current.hdmi_link,
                        current.hdr_metadata_blob,
                    ),
                );
                continue;
            }

            let device = backend.drm_output_manager.device();
            crate::color::drm_metadata::reset_inherited_color_state(device, crtc, &connector);
            if let Some(blob) = current.hdr_metadata_blob {
                crate::color::drm_metadata::destroy_metadata_blob(device, blob);
            }
            let (mode, hdr_metadata_blob) = match desired_mode {
                crate::color::OutputColorMode::Hdr10 { .. } => {
                    match crate::color::drm_metadata::apply_hdr_connector_state(
                        device,
                        &connector,
                        &desired_mode,
                    ) {
                        Ok(blob) => (desired_mode, blob),
                        Err(error) => {
                            warn!(
                                output = %output_name,
                                ?error,
                                "failed to apply HDR connector state; staying SDR"
                            );
                            crate::color::drm_metadata::reset_hdr_connector_state(
                                device, &connector,
                            );
                            (crate::color::OutputColorMode::Sdr, None)
                        }
                    }
                }
                crate::color::OutputColorMode::Sdr => {
                    crate::color::drm_metadata::reset_hdr_connector_state(device, &connector);
                    (crate::color::OutputColorMode::Sdr, None)
                }
            };
            if mode == current.mode {
                continue;
            }
            info!(
                output = %output_name,
                ?mode,
                "output color mode changed by runtime display config"
            );
            changed_outputs.push(output_name.clone());
            state.output_color.insert(
                output_name,
                crate::color::OutputColorState::new(
                    mode,
                    current.edid_hdr,
                    current.hdmi_link,
                    hdr_metadata_blob,
                ),
            );
        }
    }
    if !changed_outputs.is_empty() {
        // The colour mode change cleared the CRTC's gamma LUT with the rest
        // of its colour state.
        state.reapply_gamma();
    }
    let format_changed = sync_output_scanout_formats(state);
    announce_output_icc_profiles(state);
    if !changed_outputs.is_empty() || icc_changed || format_changed {
        for output in state.space.outputs() {
            if changed_outputs.contains(&output.name()) {
                state
                    .color_management_state
                    .output_description_changed(output);
            }
        }
        // Force a full repaint on every output so the first frame after the
        // switch is (de)PQ-encoded; the render path picks the pipeline from
        // `output_color` per frame.
        for output in state.space.outputs() {
            if let Some(geometry) = state.space.output_geometry(output) {
                state
                    .pending_decoration_damage
                    .add(crate::ssd::LogicalRect::new(
                        geometry.loc.x,
                        geometry.loc.y,
                        geometry.size.w,
                        geometry.size.h,
                    ));
            }
        }
        state.schedule_redraw();
    }
    !changed_outputs.is_empty()
}

/// Load the monitor ICC profiles the display config names (`icc`) into
/// `state.output_icc`. Unchanged files keep their LUT (`icc::IccCache`).
/// Returns whether any output's profile changed.
fn refresh_output_icc_profiles(state: &mut crate::state::ShojiWM) -> bool {
    let mut desired = HashMap::new();
    for (name, config) in &state.runtime_output_configs {
        let Some(path) = config.icc.as_deref().filter(|path| !path.trim().is_empty()) else {
            continue;
        };
        let path = crate::color::icc::expand_path(path.trim());
        let lut = crate::color::icc::cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&path);
        if let Some(lut) = lut {
            desired.insert(name.clone(), lut);
        }
    }
    let changed = desired.len() != state.output_icc.len()
        || desired.iter().any(|(name, lut)| {
            state
                .output_icc
                .get(name)
                .is_none_or(|current| current.id != lut.id)
        });
    if changed {
        state.output_icc = desired;
    }
    changed
}

/// Where a configured monitor ICC profile stands, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IccProfileStatus {
    Applied,
    /// The output is driven as HDR10, where profiles are not used.
    IgnoredHdr,
    /// No connected output has this name (yet).
    NotConnected,
}

/// Log each configured profile's status whenever it changes, so the log says
/// "applied" only for an output that is actually connected and running SDR.
fn announce_output_icc_profiles(state: &mut crate::state::ShojiWM) {
    let connected = tty_connected_outputs(state)
        .iter()
        .map(|output| output.name())
        .collect::<std::collections::HashSet<_>>();
    let mut statuses = HashMap::new();
    for (name, lut) in &state.output_icc {
        let status = if !connected.contains(name) {
            IccProfileStatus::NotConnected
        } else if matches!(
            state.output_color.get(name).map(|color| color.mode),
            Some(crate::color::OutputColorMode::Hdr10 { .. })
        ) {
            IccProfileStatus::IgnoredHdr
        } else {
            IccProfileStatus::Applied
        };
        if state.output_icc_status.get(name) != Some(&(lut.id, status)) {
            let path = lut.path.display();
            match status {
                IccProfileStatus::Applied => {
                    info!(output = %name, %path, "monitor ICC profile applied")
                }
                IccProfileStatus::IgnoredHdr => info!(
                    output = %name,
                    %path,
                    "monitor ICC profile not applied: the output runs HDR"
                ),
                IccProfileStatus::NotConnected => info!(
                    output = %name,
                    %path,
                    "monitor ICC profile configured for an output that is not connected; it applies once the output connects"
                ),
            }
        }
        statuses.insert(name.clone(), (lut.id, status));
    }
    state.output_icc_status = statuses;
}

pub fn tty_connected_outputs(state: &crate::state::ShojiWM) -> Vec<Output> {
    let mut outputs = Vec::new();
    for backend in state.tty_backends.values() {
        for surface in backend.surfaces.values() {
            outputs.push(surface.output.clone());
        }
    }
    outputs
}

pub fn apply_tty_output_mode(
    state: &mut crate::state::ShojiWM,
    output_name: &str,
    mode: WlMode,
) -> Result<bool, Box<dyn std::error::Error>> {
    for backend in state.tty_backends.values_mut() {
        for surface in backend.surfaces.values_mut() {
            if surface.output.name() != output_name {
                continue;
            }
            let Some(drm_mode) = surface.available_modes.iter().copied().find(|candidate| {
                let candidate_mode = WlMode::from(*candidate);
                candidate_mode.size == mode.size && candidate_mode.refresh == mode.refresh
            }) else {
                return Ok(false);
            };
            let SurfaceTarget::Drm(drm_output) = &mut surface.target else {
                return Ok(false);
            };
            drm_output.use_mode::<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>(
                drm_mode,
                &mut backend.renderer,
                &DrmOutputRenderElements::default(),
            )?;
            surface.frame_duration = Duration::from_secs_f64(1_000f64 / mode.refresh as f64);
            if surface.powered_off {
                // The new mode applies at power-on. `use_mode` itself may commit (smithay's
                // modeset bandwidth fallback), so make sure the panel stays dark.
                if !surface.frame_pending {
                    clear_powered_off_surface(surface);
                }
                return Ok(true);
            }
            // A frame rendered ahead is sized for the old mode.
            drop_ahead_frame(surface);
            if surface.deferred_submit.take().is_some() {
                // Staged for a deadline commit but not committed: nothing is in flight. Drop it
                // (its timer sees the new generation and returns) and render the new mode now,
                // instead of committing a frame sized for the old one.
                surface.deferred_submit_generation =
                    surface.deferred_submit_generation.wrapping_add(1);
                surface.frame_pending = false;
                surface.redraw_state = TtyRedrawState::Queued;
            } else if surface.frame_pending {
                // A committed frame is still waiting for its flip. Rendering now would put a
                // second frame in flight, which `frame_pending` and `held_client_buffers` both
                // assume never happens; `frame_finish` redraws once it has flipped.
                surface.redraw_state = TtyRedrawState::WaitingForVBlank {
                    redraw_needed: true,
                };
            } else {
                surface.redraw_state = TtyRedrawState::Queued;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn select_output_mode(
    connector: &connector::Info,
    preference: &DisplayModePreference,
) -> smithay::reexports::drm::control::Mode {
    match preference {
        // Rank the connector's PREFERRED *resolution* (the panel's native
        // timing) above raw pixel area: kernel `video=` parameters inject
        // synthetic modes into every connector, and on panels like the UX482
        // ScreenPad (native 1920x515) a synthetic 1920x1080 would otherwise
        // win and drive the panel at a timing it cannot display. Compare
        // sizes only, not the PREFERRED flag itself: the flag typically
        // marks the native resolution at 60Hz, and ranking by the flag would
        // pin such panels to 60Hz even when higher-refresh modes at the same
        // resolution exist. The trailing refresh keys pick the fastest one.
        DisplayModePreference::Auto => {
            let preferred_size = connector
                .modes()
                .iter()
                .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
                .map(|mode| mode.size());
            connector
                .modes()
                .iter()
                .copied()
                .max_by_key(|mode| {
                    let wl_mode = WlMode::from(*mode);
                    (
                        Some(mode.size()) == preferred_size,
                        i64::from(wl_mode.size.w) * i64::from(wl_mode.size.h),
                        mode.vrefresh(),
                        wl_mode.refresh,
                    )
                })
                .unwrap_or(connector.modes()[0])
        }
        DisplayModePreference::Exact {
            width,
            height,
            refresh_mhz,
        } => {
            let exact = connector
                .modes()
                .iter()
                .copied()
                .filter(|mode| mode.size() == (*width, *height))
                .collect::<Vec<_>>();

            if exact.is_empty() {
                return select_output_mode(connector, &DisplayModePreference::Auto);
            }

            match refresh_mhz {
                Some(refresh_mhz) => exact
                    .into_iter()
                    .min_by_key(|mode| {
                        (i64::from(WlMode::from(*mode).refresh) - i64::from(*refresh_mhz)).abs()
                    })
                    .unwrap_or(connector.modes()[0]),
                None => exact
                    .into_iter()
                    .max_by_key(|mode| (mode.vrefresh(), WlMode::from(*mode).refresh))
                    .unwrap_or(connector.modes()[0]),
            }
        }
    }
}

fn schedule_estimated_vblank_callback(
    loop_handle: &LoopHandle<'_, ShojiWM>,
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
    frame_time: Duration,
) {
    let Some(backend) = state.tty_backends.get_mut(&node) else {
        return;
    };
    let Some(surface) = backend.surfaces.get_mut(&crtc) else {
        return;
    };
    let generation = match surface.redraw_state {
        TtyRedrawState::WaitingForEstimatedVBlank { generation, .. } => generation,
        _ => return,
    };
    if surface.frame_callback_timer_armed {
        if animation_gap_debug_enabled() {
            info!(
                output = %surface.output.name(),
                generation,
                frame_duration_ms = surface.frame_duration.as_secs_f64() * 1000.0,
                "animation gap: tty estimated-vblank already armed"
            );
        }
        return;
    }

    let delay = surface.frame_duration;
    surface.frame_callback_timer_armed = true;
    let output = surface.output.clone();

    if loop_handle
        .insert_source(Timer::from_duration(delay), move |_, _, state| {
            let outcome = {
                let Some(backend) = state.tty_backends.get_mut(&node) else {
                    return TimeoutAction::Drop;
                };
                let Some(surface) = backend.surfaces.get_mut(&crtc) else {
                    return TimeoutAction::Drop;
                };
                // This timer is the surface's only estimated-vblank timer
                // (`schedule_estimated_vblank_callback` refuses to arm a second
                // one while `frame_callback_timer_armed` is set), so it is
                // spent the moment it fires — regardless of what state the
                // surface has moved to since. It used to stay `true` when the
                // guard below didn't match (generation bumped by a real frame,
                // or the state had left `WaitingForEstimatedVBlank`): from then
                // on no estimated-vblank callback could ever be armed again,
                // and the next time damage dried up the surface parked in
                // `WaitingForEstimatedVBlank { queued: true }` forever — the
                // whole output stopped producing frames until an unrelated
                // client commit restarted the flip cycle. A Chromium window
                // minimizing itself hits exactly that pattern (it stops
                // committing the moment it sends `set_minimized`), which froze
                // the minimize fade as a stuck full-opacity ghost.
                surface.frame_callback_timer_armed = false;
                match surface.redraw_state {
                    TtyRedrawState::WaitingForEstimatedVBlank { queued, .. } => {
                        surface.frame_callback_sequence =
                            surface.frame_callback_sequence.wrapping_add(1);
                        let sequence = surface.frame_callback_sequence;
                        if queued {
                            surface.redraw_state = TtyRedrawState::Queued;
                            Some((sequence, true))
                        } else {
                            surface.redraw_state = TtyRedrawState::Idle;
                            Some((sequence, false))
                        }
                    }
                    _ => None,
                }
            };
            let Some((sequence, should_redraw)) = outcome else {
                return TimeoutAction::Drop;
            };
            let callback_time = frame_time.saturating_add(delay);
            if animation_gap_debug_enabled() {
                info!(
                    output = %output.name(),
                    generation,
                    sequence,
                    should_redraw,
                    callback_time_ms = callback_time.as_secs_f64() * 1000.0,
                    "animation gap: tty estimated-vblank fired"
                );
            }
            if should_redraw {
                if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                    tracing::info!(
                        output = %output.name(),
                        queued = true,
                        generation,
                        callback_time = ?callback_time,
                        "transform snapshot tty estimated vblank fired"
                    );
                }
                if frame_liveness_debug_enabled() {
                    tracing::info!(
                        output = %output.name(),
                        queued = true,
                        generation,
                        sequence,
                        callback_time = ?callback_time,
                        "tty frame liveness: estimated vblank queued redraw",
                    );
                }
                state.schedule_redraw();
            } else {
                if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                    tracing::info!(
                        output = %output.name(),
                        queued = false,
                        generation,
                        callback_time = ?callback_time,
                        "transform snapshot tty estimated vblank fired"
                    );
                }
                if frame_liveness_debug_enabled() {
                    tracing::info!(
                        output = %output.name(),
                        queued = false,
                        generation,
                        sequence,
                        callback_time = ?callback_time,
                        "tty frame liveness: estimated vblank sending primary-only callbacks",
                    );
                }
                // A latching deadline passed with nothing to repaint: the FIFO barriers
                // of what the output shows clear all the same, else a client whose
                // frame brought no damage waits for them until something else repaints.
                state.signal_post_repaint_barriers(&output);
                state.send_primary_frame_callbacks_for_output(
                    &output,
                    callback_time,
                    Some(sequence),
                );
                let _ = state.display_handle.flush_clients();
            }
            TimeoutAction::Drop
        })
        .is_err()
    {
        surface.frame_callback_timer_armed = false;
        warn!(
            ?node,
            ?crtc,
            "failed to schedule tty estimated vblank callback"
        );
    }
}

fn schedule_commit_timing_timer(
    loop_handle: &LoopHandle<'_, ShojiWM>,
    state: &mut ShojiWM,
    node: DrmNode,
    crtc: crtc::Handle,
) {
    let Some(output) = state
        .tty_backends
        .get(&node)
        .and_then(|backend| backend.surfaces.get(&crtc))
        .map(|surface| surface.output.clone())
    else {
        return;
    };
    let Some(next_deadline) = state.next_commit_timing_deadline_for_output(&output) else {
        return;
    };
    let Some(backend) = state.tty_backends.get_mut(&node) else {
        return;
    };
    let Some(surface) = backend.surfaces.get_mut(&crtc) else {
        return;
    };

    if surface.frame_pending
        || matches!(
            surface.redraw_state,
            TtyRedrawState::Queued | TtyRedrawState::WaitingForVBlank { .. }
        )
    {
        return;
    }
    if surface.commit_timing_timer_armed {
        return;
    }

    let now = Duration::from(state.clock.now());
    let delay = next_deadline.saturating_sub(now);
    let generation = surface.commit_timing_timer_generation.wrapping_add(1);
    surface.commit_timing_timer_generation = generation;
    surface.commit_timing_timer_armed = true;

    let insert_loop_handle = loop_handle.clone();
    let callback_loop_handle = loop_handle.clone();
    if mpv_frame_debug_enabled() && output_has_visible_mpv(state, &output) {
        info!(
            output = %output.name(),
            generation,
            now_ms = now.as_secs_f64() * 1000.0,
            next_deadline_ms = next_deadline.as_secs_f64() * 1000.0,
            delay_ms = delay.as_secs_f64() * 1000.0,
            "mpv frame debug: commit timing timer armed"
        );
    }

    if insert_loop_handle
        .insert_source(Timer::from_duration(delay), move |_, _, state| {
            let timer_is_current = {
                let Some(backend) = state.tty_backends.get_mut(&node) else {
                    return TimeoutAction::Drop;
                };
                let Some(surface) = backend.surfaces.get_mut(&crtc) else {
                    return TimeoutAction::Drop;
                };
                if !surface.commit_timing_timer_armed
                    || surface.commit_timing_timer_generation != generation
                {
                    return TimeoutAction::Drop;
                }
                surface.commit_timing_timer_armed = false;
                true
            };
            if !timer_is_current {
                return TimeoutAction::Drop;
            }

            let now = Duration::from(state.clock.now());
            let signaled = state.signal_commit_timing_barriers_for_output(&output, now.into());
            let _ = state.display_handle.flush_clients();

            if mpv_frame_debug_enabled() && output_has_visible_mpv(state, &output) {
                info!(
                    output = %output.name(),
                    generation,
                    now_ms = now.as_secs_f64() * 1000.0,
                    requested_deadline_ms = next_deadline.as_secs_f64() * 1000.0,
                    signaled,
                    "mpv frame debug: commit timing timer fired"
                );
            }

            schedule_commit_timing_timer(&callback_loop_handle, state, node, crtc);
            TimeoutAction::Drop
        })
        .is_err()
    {
        if let Some(surface) = state
            .tty_backends
            .get_mut(&node)
            .and_then(|backend| backend.surfaces.get_mut(&crtc))
        {
            surface.commit_timing_timer_armed = false;
        }
        warn!(?node, ?crtc, "failed to schedule tty commit timing timer");
    }
}

/// Re-arm the commit-timing timers on every tty output.
///
/// `schedule_commit_timing_timer` otherwise only runs from `frame_finish` when an
/// output goes idle — but a commit-timing client (Mesa's Vulkan WSI paces every
/// frame through wp_commit_timer timestamps) submits its next timestamped commit a
/// few milliseconds *after* that check, once the presentation feedback sent by
/// that same `frame_finish` reaches it. The commit then sits blocked on its
/// timestamp barrier with no timer armed, and since the blocked commit holds the
/// only pending damage, no render ever runs `pre_repaint` to signal it: the
/// client wedges until an unrelated redraw (cursor motion, a shell clock tick)
/// happens to repaint. Calling this whenever a timestamped commit arrives keeps
/// the deadline covered; `schedule_commit_timing_timer` is a no-op for outputs
/// that are rendering or already have a timer armed.
pub fn arm_commit_timing_timers(state: &mut ShojiWM, loop_handle: &LoopHandle<'_, ShojiWM>) {
    let targets: Vec<(DrmNode, crtc::Handle)> = state
        .tty_backends
        .iter()
        .flat_map(|(node, backend)| backend.surfaces.keys().map(move |crtc| (*node, *crtc)))
        .collect();
    for (node, crtc) in targets {
        schedule_commit_timing_timer(loop_handle, state, node, crtc);
    }
}

fn blend_render_duration(previous: Duration, current: Duration) -> Duration {
    if previous.is_zero() {
        return current;
    }

    Duration::from_secs_f64(previous.as_secs_f64() * 0.75 + current.as_secs_f64() * 0.25)
}

/// Counters the window stack accumulates over a frame, for diagnostics.
#[derive(Debug, Default)]
struct TtyWindowLoopStats {
    frame_had_transform_snapshot_damage: bool,
    frame_transform_snapshot_window_count: usize,
    frame_snapshot_damage_window_count: usize,
    snapshot_capture_count: usize,
    snapshot_capture_elapsed_ms: f64,
    window_loop_elapsed_ms: f64,
    max_window_elapsed_ms: f64,
    max_window_id: Option<String>,
    upper_layers_elapsed_ms: f64,
    closing_snapshots_elapsed_ms: f64,
    lower_layers_elapsed_ms: f64,
}

/// Runtime state the scene reads, borrowed from `ShojiWM` for one frame. The
/// field names match `ShojiWM`'s so the scene code reads like it always did.
struct TtySceneState<'a> {
    window_commit_times: &'a HashMap<smithay::desktop::Window, Duration>,
    window_source_damage: &'a Vec<crate::state::OwnedDamageRect>,
    lower_layer_source_damage: &'a Vec<crate::state::OwnedDamageRect>,
    upper_layer_source_damage: &'a Vec<crate::state::OwnedDamageRect>,
    configured_background_effect: &'a Option<crate::ssd::BackgroundEffectConfig>,
    configured_layer_effects: &'a HashMap<String, crate::ssd::WindowEffectConfig>,
    configured_popup_effects: &'a HashMap<String, crate::ssd::WindowEffectConfig>,
    configured_popup_surface_policies: &'a HashMap<String, crate::ssd::SurfacePolicy>,
    layer_backdrop_cache:
        &'a mut HashMap<String, crate::backend::shader_effect::CachedBackdropTexture>,
    layer_framebuffer_effect_states:
        &'a mut HashMap<String, crate::backend::shader_effect::ShaderEffectElementState>,
    layer_effect_cache:
        &'a mut HashMap<String, crate::backend::shader_effect::WindowEffectElementState>,
    popup_effect_cache:
        &'a mut HashMap<String, crate::backend::shader_effect::WindowEffectElementState>,
    popup_framebuffer_effect_states:
        &'a mut HashMap<String, crate::backend::shader_effect::ShaderEffectElementState>,
}

/// One output frame's scene content: what the composition plan's layer,
/// window and popup nodes draw.
struct TtyScene<'a> {
    renderer: &'a mut GlesRenderer,
    output: &'a Output,
    space: &'a smithay::desktop::Space<smithay::desktop::Window>,
    window_decorations:
        &'a mut HashMap<smithay::desktop::Window, crate::ssd::WindowDecorationState>,
    windows_ready_for_decoration: &'a mut std::collections::HashSet<String>,
    live_window_snapshots: &'a mut HashMap<String, crate::backend::snapshot::LiveWindowSnapshot>,
    live_window_snapshot_trackers:
        &'a mut HashMap<String, smithay::backend::renderer::damage::OutputDamageTracker>,
    complete_window_snapshots:
        &'a mut HashMap<String, crate::backend::snapshot::LiveWindowSnapshot>,
    complete_window_snapshot_trackers:
        &'a mut HashMap<String, smithay::backend::renderer::damage::OutputDamageTracker>,
    closing_window_snapshots: &'a HashMap<String, crate::backend::snapshot::ClosingWindowSnapshot>,
    closing_snapshots: &'a [crate::backend::snapshot::ClosingWindowSnapshot],
    snapshot_dirty_window_ids: &'a mut std::collections::HashSet<String>,
    transform_snapshot_window_ids: &'a mut std::collections::HashSet<String>,
    state: TtySceneState<'a>,
    /// The windows the output shows, top to bottom.
    windows_top_to_bottom: &'a [smithay::desktop::Window],
    /// Every window, top to bottom, for plans that pick windows by id.
    all_windows_top_to_bottom: &'a [(smithay::desktop::Window, Option<crate::ssd::LogicalRect>)],
    /// The window of the fullscreen fast path (drawn as a bare surface tree).
    fullscreen_window: Option<&'a smithay::desktop::Window>,
    /// The fullscreen window that hides Top, the lower layers and the windows
    /// below it; the fast path's one, or one on an encoded output drawn
    /// through the normal path.
    fullscreen_stack_window: Option<&'a smithay::desktop::Window>,
    /// The topmost window is fullscreen (`fullscreen_window_above_top`), even
    /// when it does not own the stack: Top layers go behind it.
    fullscreen_above_top: bool,
    extra_damage: &'a mut crate::backend::damage::PendingDamage,
    newly_ready_initial_focus_window_ids: &'a mut Vec<String>,
    /// Windows a plan picked by id this frame; they get frame callbacks.
    composition_windows: &'a mut std::collections::HashSet<String>,
    scope_caches: &'a mut crate::backend::composition_caches::ScopeCaches,
    stats: TtyWindowLoopStats,
    spike_threshold_ms: f64,
    close_debug: bool,
}

impl TtyScene<'_> {
    /// Windows of `selection`, top to bottom.
    /// Windows picked by id are kept only where they reach into `area`, the
    /// composition being built (the output stack is culled the same way).
    fn selected_windows(
        &self,
        selection: crate::backend::composition::WindowSelection<'_>,
        area: Rectangle<i32, Logical>,
    ) -> Vec<smithay::desktop::Window> {
        use crate::backend::composition::WindowSelection;
        match selection {
            WindowSelection::Output => match self.fullscreen_stack_window {
                Some(window) => vec![window.clone()],
                None => self.windows_top_to_bottom.to_vec(),
            },
            WindowSelection::Ids(ids) => self
                .all_windows_top_to_bottom
                .iter()
                .filter(|(window, bounds)| {
                    self.window_decorations
                        .get(window)
                        .is_some_and(|decoration| ids.contains(&decoration.snapshot.id))
                        && bounds.is_none_or(|bounds| {
                            crate::state::logical_rect_intersects_output(bounds, area)
                        })
                })
                .map(|(window, _)| window.clone())
                .collect(),
            WindowSelection::None => Vec::new(),
        }
    }

    /// The windows, layers and composited content of `below` for backdrops.
    fn backdrop_items(
        &self,
        ctx: &crate::backend::composition::SceneContext,
        below: &[crate::backend::composition::BelowNode<'_>],
    ) -> Vec<crate::backend::composition::BackdropItem> {
        crate::backend::composition::resolve_below(below, ctx, self.output, |selection, area| {
            self.selected_windows(selection, area)
        })
    }
}

impl crate::backend::composition::CompositionScene for TtyScene<'_> {
    type Element = TtyRenderElements;

    fn renderer(&mut self) -> &mut GlesRenderer {
        self.renderer
    }

    fn layers(
        &mut self,
        ctx: &crate::backend::composition::SceneContext,
        kinds: &[crate::backend::composition::LayerKind],
        below: &[crate::backend::composition::BelowNode<'_>],
    ) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
        let started_at = Instant::now();
        let layer_kinds: Vec<_> = kinds.iter().map(|kind| kind.wlr()).collect();
        let below = self.backdrop_items(ctx, below);
        let elements = if kinds.first().is_some_and(|kind| kind.is_upper()) {
            timescope::scope!("tty upper layer scene");
            let elements = upper_layer_scene_elements(
                self.renderer,
                self.space,
                self.window_decorations,
                self.state.window_source_damage,
                self.state.lower_layer_source_damage,
                self.state.upper_layer_source_damage,
                self.state.configured_layer_effects,
                self.state.configured_background_effect.as_ref(),
                self.output,
                ctx.output_geo,
                ctx.scale,
                &below,
                &layer_kinds,
                self.state.layer_backdrop_cache,
                self.state.layer_framebuffer_effect_states,
                self.state.layer_effect_cache,
            )?;
            self.stats.upper_layers_elapsed_ms += started_at.elapsed().as_secs_f64() * 1000.0;
            elements
        } else {
            timescope::scope!("tty lower layer scene");
            let elements = lower_layer_scene_elements(
                self.renderer,
                self.output,
                ctx.output_geo,
                ctx.scale,
                self.space,
                self.window_decorations,
                self.state.configured_background_effect.as_ref(),
                self.state.window_source_damage,
                self.state.lower_layer_source_damage,
                self.state.upper_layer_source_damage,
                self.state.layer_backdrop_cache,
                self.state.configured_layer_effects,
                self.state.layer_effect_cache,
                &layer_kinds,
                &below,
            )?;
            self.stats.lower_layers_elapsed_ms += started_at.elapsed().as_secs_f64() * 1000.0;
            elements
        };
        Ok(elements)
    }

    fn layer_popups(
        &mut self,
        ctx: &crate::backend::composition::SceneContext,
        kinds: &[crate::backend::composition::LayerKind],
    ) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
        timescope::scope!("tty layer popup scene");
        Ok(layer_popup_scene_elements(
            self.renderer,
            self.output,
            ctx.output_geo,
            ctx.scale,
            kinds,
            self.state.configured_popup_effects,
            self.state.configured_popup_surface_policies,
            self.state.popup_effect_cache,
            self.state.popup_framebuffer_effect_states,
            self.state.configured_background_effect.as_ref(),
        ))
    }

    fn windows(
        &mut self,
        ctx: &crate::backend::composition::SceneContext,
        selection: crate::backend::composition::WindowSelection<'_>,
        below: &[crate::backend::composition::BelowNode<'_>],
    ) -> Result<Vec<TtyRenderElements>, Box<dyn std::error::Error>> {
        use crate::backend::composition::WindowSelection;
        let below = self.backdrop_items(ctx, below);
        let mut elements = Vec::new();
        match selection {
            WindowSelection::None => {}
            WindowSelection::Output => {
                let windows = match self.fullscreen_stack_window {
                    Some(window) => std::slice::from_ref(window),
                    None => self.windows_top_to_bottom,
                };
                if self.fullscreen_stack_window.is_none() {
                    timescope::scope!("tty ssd popups");
                    let started_at = Instant::now();
                    elements.extend(ssd_popup_scene_elements(
                        self.renderer,
                        self.window_decorations,
                        windows,
                        self.output,
                        ctx.output_geo,
                        ctx.scale,
                        PopupLayer::Top,
                    ));
                    self.stats.upper_layers_elapsed_ms +=
                        started_at.elapsed().as_secs_f64() * 1000.0;
                }
                {
                    timescope::scope!("tty closing snapshots");
                    let started_at = Instant::now();
                    elements.extend(closing_snapshot_elements(
                        self.renderer,
                        self.output,
                        self.closing_snapshots,
                        ctx.output_geo,
                        ctx.scale,
                    ));
                    self.stats.closing_snapshots_elapsed_ms +=
                        started_at.elapsed().as_secs_f64() * 1000.0;
                }
                let fullscreen_window = self.fullscreen_window;
                tty_window_stack_elements(
                    self,
                    ctx,
                    windows,
                    fullscreen_window,
                    false,
                    &below,
                    &mut elements,
                )?;
            }
            WindowSelection::Ids(_) => {
                let windows = self.selected_windows(selection, ctx.output_geo);
                // Only windows actually drawn keep getting frame callbacks.
                let drawn_ids: Vec<String> = windows
                    .iter()
                    .filter_map(|window| {
                        self.window_decorations
                            .get(window)
                            .map(|decoration| decoration.snapshot.id.clone())
                    })
                    .collect();
                self.composition_windows.extend(drawn_ids);
                elements.extend(ssd_popup_scene_elements(
                    self.renderer,
                    self.window_decorations,
                    &windows,
                    self.output,
                    ctx.output_geo,
                    ctx.scale,
                    PopupLayer::Top,
                ));
                tty_window_stack_elements(self, ctx, &windows, None, true, &below, &mut elements)?;
            }
        }
        Ok(elements)
    }

    fn fullscreen_active(&self) -> bool {
        self.fullscreen_stack_window.is_some()
    }

    fn fullscreen_above_top(&self) -> bool {
        self.fullscreen_above_top
    }

    fn offscreen_damage(
        &mut self,
        ctx: &crate::backend::composition::SceneContext,
        nodes: &[crate::backend::composition::CompositionNode],
    ) -> Vec<TtyRenderElements> {
        damage::elements_for_texture(self.extra_damage, nodes, ctx.output_geo)
            .into_iter()
            .map(TtyRenderElements::Damage)
            .collect()
    }

    fn enter_scope(&mut self, scope: &str) {
        let mut layers = crate::backend::composition_caches::LayerCaches {
            layer_backdrop_cache: self.state.layer_backdrop_cache,
            layer_framebuffer_effect_states: self.state.layer_framebuffer_effect_states,
            layer_effect_cache: self.state.layer_effect_cache,
            popup_effect_cache: self.state.popup_effect_cache,
            popup_framebuffer_effect_states: self.state.popup_framebuffer_effect_states,
        };
        self.scope_caches.enter(
            scope,
            self.output.name().as_str(),
            self.window_decorations,
            &mut layers,
        );
    }

    fn leave_scope(&mut self, scope: &str) {
        let mut layers = crate::backend::composition_caches::LayerCaches {
            layer_backdrop_cache: self.state.layer_backdrop_cache,
            layer_framebuffer_effect_states: self.state.layer_framebuffer_effect_states,
            layer_effect_cache: self.state.layer_effect_cache,
            popup_effect_cache: self.state.popup_effect_cache,
            popup_framebuffer_effect_states: self.state.popup_framebuffer_effect_states,
        };
        self.scope_caches.leave(
            scope,
            self.output.name().as_str(),
            self.window_decorations,
            &mut layers,
        );
    }

    fn texture(
        &self,
        element: crate::backend::exact_texture::ExactTextureElement,
    ) -> TtyRenderElements {
        TtyRenderElements::Composited(element)
    }

    fn solid(
        &self,
        element: smithay::backend::renderer::element::solid::SolidColorRenderElement,
    ) -> TtyRenderElements {
        TtyRenderElements::Blink(element)
    }

    fn paint(&self, element: crate::backend::paint::StablePaintElement) -> TtyRenderElements {
        TtyRenderElements::Decoration(crate::backend::decoration::DecorationSceneElements::Paint(
            element,
        ))
    }
}

/// The window stack: for each window (top to bottom) its decorations,
/// effects, client surfaces and popups, front to back into `scene_elements`.
/// `force_visible` draws windows the config hides (a plan picked them by id).
fn tty_window_stack_elements(
    scene: &mut TtyScene<'_>,
    ctx: &crate::backend::composition::SceneContext,
    windows_top_to_bottom: &[smithay::desktop::Window],
    fullscreen_window: Option<&smithay::desktop::Window>,
    force_visible: bool,
    // What the plan draws below the stack, nearest first.
    below: &[crate::backend::composition::BackdropItem],
    scene_elements: &mut Vec<TtyRenderElements>,
) -> Result<(), Box<dyn std::error::Error>> {
    let primary = ctx.primary;
    let output_geo = ctx.output_geo;
    let scale = ctx.scale;
    let fullscreen_window = fullscreen_window.cloned();
    let TtyScene {
        renderer,
        output,
        space,
        window_decorations,
        windows_ready_for_decoration,
        live_window_snapshots,
        live_window_snapshot_trackers,
        complete_window_snapshots,
        complete_window_snapshot_trackers,
        closing_window_snapshots,
        snapshot_dirty_window_ids,
        transform_snapshot_window_ids,
        state,
        extra_damage,
        newly_ready_initial_focus_window_ids,
        stats,
        spike_threshold_ms,
        close_debug,
        ..
    } = scene;
    let renderer: &mut GlesRenderer = renderer;
    let output: &Output = output;
    let space: &smithay::desktop::Space<smithay::desktop::Window> = space;
    let window_decorations: &mut HashMap<
        smithay::desktop::Window,
        crate::ssd::WindowDecorationState,
    > = window_decorations;
    let windows_ready_for_decoration: &mut std::collections::HashSet<String> =
        windows_ready_for_decoration;
    let live_window_snapshots: &mut HashMap<String, crate::backend::snapshot::LiveWindowSnapshot> =
        live_window_snapshots;
    let live_window_snapshot_trackers: &mut HashMap<
        String,
        smithay::backend::renderer::damage::OutputDamageTracker,
    > = live_window_snapshot_trackers;
    let complete_window_snapshots: &mut HashMap<
        String,
        crate::backend::snapshot::LiveWindowSnapshot,
    > = complete_window_snapshots;
    let complete_window_snapshot_trackers: &mut HashMap<
        String,
        smithay::backend::renderer::damage::OutputDamageTracker,
    > = complete_window_snapshot_trackers;
    let closing_window_snapshots: &HashMap<
        String,
        crate::backend::snapshot::ClosingWindowSnapshot,
    > = closing_window_snapshots;
    let snapshot_dirty_window_ids: &mut std::collections::HashSet<String> =
        snapshot_dirty_window_ids;
    let transform_snapshot_window_ids: &mut std::collections::HashSet<String> =
        transform_snapshot_window_ids;
    let extra_damage: &mut crate::backend::damage::PendingDamage = extra_damage;
    let newly_ready_initial_focus_window_ids: &mut Vec<String> =
        newly_ready_initial_focus_window_ids;
    let spike_threshold_ms = *spike_threshold_ms;
    let close_debug = *close_debug;
    let mut frame_had_transform_snapshot_damage = stats.frame_had_transform_snapshot_damage;
    let mut frame_transform_snapshot_window_count = stats.frame_transform_snapshot_window_count;
    let mut frame_snapshot_damage_window_count = stats.frame_snapshot_damage_window_count;
    let mut snapshot_capture_count = stats.snapshot_capture_count;
    let mut snapshot_capture_elapsed_ms = stats.snapshot_capture_elapsed_ms;
    let mut window_loop_elapsed_ms = stats.window_loop_elapsed_ms;
    let mut max_window_elapsed_ms = stats.max_window_elapsed_ms;
    let mut max_window_id = stats.max_window_id.take();
    {
        timescope::scope!("tty window loop");
        for (_window_index, window) in windows_top_to_bottom.iter().enumerate() {
            timescope::scope!("tty window");
            // Fullscreen fast path: every other window is fully occluded;
            // the fullscreen window itself renders as a bare surface tree +
            // popups (no decorations, no effects) so the frame can collapse
            // to a single scanout-capable element.
            if let Some(fullscreen_fast_path_window) = fullscreen_window.as_ref() {
                if window != fullscreen_fast_path_window {
                    continue;
                }
                let Some(window_location) = space.element_location(window) else {
                    continue;
                };
                let physical_location =
                    (window_location - output_geo.loc).to_physical_precise_round(scale);
                let popup_elements = window_render::popup_elements(
                    window,
                    &mut *renderer,
                    physical_location,
                    scale,
                    1.0,
                );
                let surface_elements = window_render::surface_elements(
                    window,
                    &mut *renderer,
                    physical_location,
                    scale,
                    1.0,
                );
                scene_elements.extend(popup_elements.into_iter().map(TtyRenderElements::Window));
                scene_elements.extend(surface_elements.into_iter().map(TtyRenderElements::Window));
                continue;
            }
            let window_started_at = Instant::now();
            let mut window_timing = TtyWindowTimingMetrics::default();
            let Some(window_location) = space.element_location(window) else {
                continue;
            };
            let Some(window_id) = window_decorations
                .get(window)
                .map(|decoration| decoration.snapshot.id.clone())
            else {
                continue;
            };
            if let Some(decoration) = window_decorations.get(window) {
                let render_allowed =
                    decoration.managed_window_allows_render_on_output(output.name().as_str());
                if !render_allowed && !force_visible {
                    log_kinetic_window_render_state_debug(
                        "live-skip-render",
                        &output.name(),
                        decoration,
                        output_geo,
                        scale,
                        None,
                        render_allowed,
                    );
                    continue;
                }
                log_kinetic_window_render_state_debug(
                    "live-before-visual",
                    &output.name(),
                    decoration,
                    output_geo,
                    scale,
                    None,
                    render_allowed,
                );
            } else {
                continue;
            }
            if closing_window_snapshots.contains_key(&window_id) {
                if close_debug {
                    tracing::info!(
                        output = %output.name(),
                        window_id = %window_id,
                        "close debug: live loop skipping window (in closing_window_snapshots)"
                    );
                }
                continue;
            }
            let preliminary_physical_location =
                (window_location - output_geo.loc).to_physical_precise_round(scale);
            let visual_state = window_decorations
                .get(window)
                .map(|decoration| {
                    window_visual_state(
                        decoration.layout.root.rect,
                        decoration.visual_transform,
                        output_geo,
                        scale,
                    )
                })
                .unwrap_or(WindowVisualState {
                    origin: preliminary_physical_location,
                    scale: smithay::utils::Scale::from((1.0, 1.0)),
                    translation: (0, 0).into(),
                    opacity: 1.0,
                });
            if let Some(decoration) = window_decorations.get(window) {
                log_kinetic_window_render_state_debug(
                    "live-after-visual",
                    &output.name(),
                    decoration,
                    output_geo,
                    scale,
                    Some(visual_state),
                    true,
                );
            }
            // Hiding a window also zeroes its opacity and may leave it transformed
            // (a minimize animation's end pose); a plan that picks a hidden window by
            // id (another workspace, a minimized window) shows it as it would look
            // shown, untransformed at its rect.
            let visual_state = match window_decorations.get(window).filter(|decoration| {
                force_visible && decoration.managed_window_hidden_on_output(output.name().as_str())
            }) {
                Some(decoration) => window_visual_state(
                    decoration.layout.root.rect,
                    crate::ssd::WindowTransform::default(),
                    output_geo,
                    scale,
                ),
                None => visual_state,
            };
            let snap_scale = Scale::from((
                scale.x * visual_state.scale.x.max(0.0),
                scale.y * visual_state.scale.y.max(0.0),
            ));
            let client_physical_geometry = window_decorations.get(window).and_then(|decoration| {
                decoration.content_clip.map(|clip| {
                    let root_origin = root_physical_origin_precise(
                        decoration.layout.root.rect,
                        decoration.root_subpixel_offset,
                        output_geo,
                        scale,
                    );
                    let local_geometry =
                        crate::backend::visual::relative_physical_rect_from_root_precise(
                            clip.rect_precise,
                            decoration.layout.root.rect,
                            decoration.root_subpixel_offset,
                            output_geo,
                            scale,
                        );
                    smithay::utils::Rectangle::new(
                        smithay::utils::Point::from((
                            root_origin.x + local_geometry.loc.x,
                            root_origin.y + local_geometry.loc.y,
                        )),
                        local_geometry.size,
                    )
                })
            });
            let physical_location = client_physical_geometry
                .map(|geometry| geometry.loc)
                .unwrap_or(preliminary_physical_location);
            let direct_surface_lookup_started_at = Instant::now();
            let direct_surface_count = window_render::surface_elements(
                window,
                &mut *renderer,
                physical_location,
                scale,
                1.0,
            )
            .len();
            window_timing.direct_surface_lookup_ms =
                direct_surface_lookup_started_at.elapsed().as_secs_f64() * 1000.0;
            if crate::env_flag!("SHOJI_SOURCE_DAMAGE_DEBUG") {
                let title = window_decorations
                    .get(window)
                    .map(|d| d.snapshot.title.clone())
                    .unwrap_or_default();
                let has_backdrop_source_probe = direct_surface_count > 0
                    || live_window_snapshots.contains_key(&window_id)
                    || complete_window_snapshots.contains_key(&window_id);
                let decoration_ready_probe = windows_ready_for_decoration.contains(&window_id);
                tracing::info!(
                    output = %output.name(),
                    window_id = %window_id,
                    title = %title,
                    direct_surface_count,
                    skipping = direct_surface_count == 0,
                    has_backdrop_source = has_backdrop_source_probe,
                    decoration_ready = decoration_ready_probe,
                    "per-window loop direct_surface_count probe"
                );
            }
            if direct_surface_count == 0 {
                if close_debug {
                    tracing::info!(
                        output = %output.name(),
                        window_id = %window_id,
                        "close debug: live loop skipping window (direct_surface_count==0)"
                    );
                }
                if output_render_debug_enabled() {
                    let title = window_decorations
                        .get(window)
                        .map(|d| d.snapshot.title.as_str());
                    tracing::info!(
                        output = %output.name(),
                        window_id = %window_id,
                        title = ?title,
                        physical_location = ?physical_location,
                        "output_render_debug: SKIPPED (direct_surface_count==0)"
                    );
                }
                continue;
            }
            if close_debug {
                tracing::info!(
                    output = %output.name(),
                    window_id = %window_id,
                    direct_surface_count,
                    "close debug: live loop rendering window"
                );
            }
            let has_backdrop_source = direct_surface_count > 0
                || live_window_snapshots.contains_key(&window_id)
                || complete_window_snapshots.contains_key(&window_id);
            let decoration_ready = windows_ready_for_decoration.contains(&window_id);
            if !has_backdrop_source {
                continue;
            }
            let use_full_window_snapshot = requires_full_window_snapshot(visual_state);
            let used_transform_snapshot_last_frame =
                transform_snapshot_window_ids.contains(&window_id);
            if use_full_window_snapshot {
                frame_transform_snapshot_window_count =
                    frame_transform_snapshot_window_count.saturating_add(1);
            }
            let snapshot_id = window_decorations
                .get(window)
                .map(|decoration| decoration.snapshot.id.clone());
            let window_has_snapshot_damage = snapshot_id
                .as_ref()
                .is_some_and(|snapshot_id| snapshot_dirty_window_ids.contains(snapshot_id));
            if frame_liveness_debug_enabled() {
                let snapshot = window_decorations
                    .get(window)
                    .map(|decoration| &decoration.snapshot);
                tracing::info!(
                    output = %output.name(),
                    window_id = %window_id,
                    title = ?snapshot.map(|snapshot| snapshot.title.as_str()),
                    app_id = ?snapshot.and_then(|snapshot| snapshot.app_id.as_deref()),
                    direct_surface_count,
                    use_full_window_snapshot,
                    used_transform_snapshot_last_frame,
                    window_has_snapshot_damage,
                    translation_x = visual_state.translation.x,
                    translation_y = visual_state.translation.y,
                    scale_x = visual_state.scale.x,
                    scale_y = visual_state.scale.y,
                    opacity = visual_state.opacity,
                    "tty frame liveness: window snapshot decision",
                );
            }
            if use_full_window_snapshot && window_has_snapshot_damage {
                frame_snapshot_damage_window_count =
                    frame_snapshot_damage_window_count.saturating_add(1);
            }
            // Only the output's own frame tracks how a window was drawn last
            // time; a render texture showing it too must not flip that state.
            if primary
                && ((use_full_window_snapshot != used_transform_snapshot_last_frame)
                    || (use_full_window_snapshot && window_has_snapshot_damage))
                && let Some(decoration) = window_decorations.get(window)
            {
                if use_full_window_snapshot && window_has_snapshot_damage {
                    frame_had_transform_snapshot_damage = true;
                }
                extra_damage.add_window(
                    &decoration.snapshot.id,
                    transformed_root_rect(decoration.layout.root.rect, decoration.visual_transform),
                );
            }
            if !primary {
            } else if use_full_window_snapshot {
                transform_snapshot_window_ids.insert(window_id.clone());
            } else {
                transform_snapshot_window_ids.remove(&window_id);
                complete_window_snapshot_trackers.remove(&window_id);
            }
            let mut ordered_ui_elements: Vec<(usize, TtyRenderElements)> = Vec::new();
            let mut ordered_backdrop_elements: Vec<(usize, TtyRenderElements)> = Vec::new();
            let mut snapshot_ui_items: Vec<(usize, TtyRenderElements)> = Vec::new();
            let mut snapshot_backdrop_items: Vec<(usize, TtyRenderElements)> = Vec::new();
            let mut debug_background_geometries: Vec<(
                usize,
                String,
                &'static str,
                smithay::utils::Rectangle<i32, smithay::utils::Physical>,
            )> = Vec::new();
            let mut debug_background_pre_geometries: Vec<(
                usize,
                String,
                &'static str,
                smithay::utils::Rectangle<i32, smithay::utils::Physical>,
            )> = Vec::new();
            let mut debug_ui_geometries: Vec<(
                usize,
                String,
                &'static str,
                smithay::utils::Rectangle<i32, smithay::utils::Physical>,
            )> = Vec::new();
            let mut debug_ui_pre_geometries: Vec<(
                usize,
                String,
                &'static str,
                smithay::utils::Rectangle<i32, smithay::utils::Physical>,
            )> = Vec::new();
            let root_origin = window_decorations.get(window).map(|decoration| {
                root_physical_origin_precise(
                    decoration.layout.root.rect,
                    decoration.root_subpixel_offset,
                    output_geo,
                    scale,
                )
            });
            let composition_visual = if use_full_window_snapshot {
                WindowVisualState {
                    origin: Point::from((0, 0)),
                    scale: Scale::from((1.0, 1.0)),
                    translation: Point::from((0, 0)),
                    opacity: 1.0,
                }
            } else {
                visual_state
            };
            let decoration_phase_started_at = Instant::now();
            if decoration_ready {
                let backdrop_started_at = Instant::now();
                let mut backdrop_items = backdrop_shader_elements_for_window(
                    &mut *renderer,
                    space,
                    window_decorations,
                    state.window_commit_times,
                    state.window_source_damage,
                    state.lower_layer_source_damage,
                    state.upper_layer_source_damage,
                    output,
                    output_geo,
                    scale,
                    windows_top_to_bottom,
                    below,
                    force_visible,
                    _window_index,
                    window,
                    if use_full_window_snapshot {
                        1.0
                    } else {
                        visual_state.opacity
                    },
                    decoration_ready,
                    false,
                    !use_full_window_snapshot,
                );
                if let Some(effect_config) = state.configured_background_effect.as_ref()
                    && (use_full_window_snapshot
                        || !effect_config.effect.supports_framebuffer_backdrop())
                {
                    backdrop_items.extend(
                        configured_background_effect_elements_for_window(
                            &mut *renderer,
                            space,
                            window_decorations,
                            state.window_commit_times,
                            state.window_source_damage,
                            state.lower_layer_source_damage,
                            state.upper_layer_source_damage,
                            output,
                            output_geo,
                            scale,
                            windows_top_to_bottom,
                            below,
                            force_visible,
                            _window_index,
                            window,
                            if use_full_window_snapshot {
                                1.0
                            } else {
                                visual_state.opacity
                            },
                            effect_config,
                            false,
                        )
                        .into_iter()
                        .map(|(order, element)| (order, element, true)),
                    );
                }
                window_timing.backdrop_ms = backdrop_started_at.elapsed().as_secs_f64() * 1000.0;
                let background_started_at = Instant::now();
                for (order, element, render_as_backdrop) in backdrop_items.drain(..) {
                    if let Some(root_origin) = root_origin {
                        let items = transform_backdrop_elements(
                            vec![element],
                            root_origin,
                            composition_visual,
                        )?;
                        if crate::env_flag!("SHOJI_GAP_READBACK_DEBUG")
                            && !use_full_window_snapshot
                            && let Some(first_geometry) = items.first().map(|item| {
                                smithay::backend::renderer::element::Element::geometry(item, scale)
                            })
                        {
                            log_gap_readback_edge_probes(
                                &mut *renderer,
                                scale,
                                &items,
                                first_geometry,
                                "decoration-backdrop",
                                &output.name(),
                                &window_id,
                            );
                        }
                        if use_full_window_snapshot {
                            if render_as_backdrop {
                                snapshot_backdrop_items
                                    .extend(items.into_iter().map(|item| (order, item)));
                            } else {
                                snapshot_ui_items
                                    .extend(items.into_iter().map(|item| (order, item)));
                            }
                        } else {
                            let transformed = items.into_iter().map(|item| (order, item));
                            if render_as_backdrop {
                                ordered_backdrop_elements.extend(transformed);
                            } else {
                                ordered_ui_elements.extend(transformed);
                            }
                        }
                    }
                }
                if !use_full_window_snapshot
                    && let Some(effect_config) = state.configured_background_effect.as_ref()
                    && effect_config.effect.supports_framebuffer_backdrop()
                {
                    for (order, element) in
                        configured_background_framebuffer_effect_elements_for_window(
                            &mut *renderer,
                            window_decorations,
                            window,
                            output_geo,
                            scale,
                            visual_state.opacity,
                            effect_config,
                        )
                    {
                        if let Some(root_origin) = root_origin {
                            ordered_backdrop_elements.extend(
                                transform_decoration_elements(
                                    vec![decoration::DecorationSceneElements::Backdrop(element)],
                                    root_origin,
                                    composition_visual,
                                )?
                                .into_iter()
                                .map(|item| (order, item)),
                            );
                        }
                    }
                }
                if let Some(decoration_state) = window_decorations.get_mut(window) {
                    let mut ordered_background_items =
                    decoration::ordered_background_elements_for_window_with_framebuffer_backdrops(
                        &mut *renderer,
                        decoration_state,
                        output_geo,
                        if use_full_window_snapshot {
                            scale
                        } else {
                            snap_scale
                        },
                        if use_full_window_snapshot {
                            1.0
                        } else {
                            visual_state.opacity
                        },
                        !use_full_window_snapshot,
                    )
                    .inspect_err(|error| {
                        warn!(?error, "failed to build decoration background elements");
                    })
                    .unwrap_or_default();
                    ordered_background_items.sort_by_key(|(order, _)| *order);
                    for (order, element) in ordered_background_items {
                        if let Some(root_origin) = root_origin {
                            let render_as_backdrop =
                                matches!(element, decoration::DecorationSceneElements::Backdrop(_));
                            let debug_stable = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                                decoration_state
                                    .buffers
                                    .iter()
                                    .find(|buffer| buffer.order == order)
                                    .map(|buffer| (buffer.stable_key.clone(), buffer.source_kind))
                            } else {
                                None
                            };
                            let pre_transform_geometry =
                                if std::env::var_os("SHOJI_GAP_DEBUG").is_some() {
                                    Some(smithay::backend::renderer::element::Element::geometry(
                                        &element, scale,
                                    ))
                                } else {
                                    None
                                };
                            let items = transform_decoration_elements(
                                vec![element],
                                root_origin,
                                composition_visual,
                            )?;
                            if let (Some((stable_key, source_kind)), Some(pre_transform_geometry)) =
                                (debug_stable, pre_transform_geometry)
                            {
                                let post_transform_geometry = items.first().map(|item| {
                                    smithay::backend::renderer::element::Element::geometry(
                                        item, scale,
                                    )
                                });
                                debug_background_pre_geometries.push((
                                    order,
                                    stable_key.clone(),
                                    source_kind,
                                    pre_transform_geometry,
                                ));
                                if let Some(post_transform_geometry) = post_transform_geometry {
                                    debug_background_geometries.push((
                                        order,
                                        stable_key.clone(),
                                        source_kind,
                                        post_transform_geometry,
                                    ));
                                }
                                tracing::info!(
                                    output = %output.name(),
                                    window_id = %window_id,
                                    stable_key = %stable_key,
                                    source_kind = %source_kind,
                                    order,
                                    root_origin = ?root_origin,
                                    visual_origin = ?composition_visual.origin,
                                    visual_scale = ?composition_visual.scale,
                                    visual_translation = ?composition_visual.translation,
                                    pre_transform_geometry = ?pre_transform_geometry,
                                    post_transform_geometry = ?post_transform_geometry,
                                    "gap debug tty transformed decoration geometry"
                                );
                            }
                            if crate::env_flag!("SHOJI_GAP_READBACK_DEBUG")
                                && !use_full_window_snapshot
                                && let Some(first_geometry) = items.first().map(|item| {
                                    smithay::backend::renderer::element::Element::geometry(
                                        item, scale,
                                    )
                                })
                            {
                                log_gap_readback_edge_probes(
                                    &mut *renderer,
                                    scale,
                                    &items,
                                    first_geometry,
                                    "decoration-background",
                                    &output.name(),
                                    &window_id,
                                );
                            }
                            if use_full_window_snapshot {
                                if render_as_backdrop {
                                    snapshot_backdrop_items
                                        .extend(items.into_iter().map(|item| (order, item)));
                                } else {
                                    snapshot_ui_items
                                        .extend(items.into_iter().map(|item| (order, item)));
                                }
                            } else if render_as_backdrop {
                                ordered_backdrop_elements
                                    .extend(items.into_iter().map(|item| (order, item)));
                            } else {
                                ordered_ui_elements
                                    .extend(items.into_iter().map(|item| (order, item)));
                            }
                        }
                    }
                }
                window_timing.background_ms =
                    background_started_at.elapsed().as_secs_f64() * 1000.0;

                let icon_started_at = Instant::now();
                for (order, element) in decoration::ordered_icon_elements_for_window(
                    &mut *renderer,
                    window_decorations,
                    window,
                    output_geo,
                    scale,
                    if use_full_window_snapshot {
                        1.0
                    } else {
                        visual_state.opacity
                    },
                )? {
                    if let Some(root_origin) = root_origin {
                        let debug_stable = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                            Some(
                                window_decorations
                                    .get(window)
                                    .and_then(|decoration| {
                                        decoration
                                            .icon_buffers
                                            .iter()
                                            .find(|buffer| buffer.order == order)
                                            .map(|buffer| buffer.stable_key.clone())
                                    })
                                    .unwrap_or_else(|| format!("icon-order-{order}")),
                            )
                        } else {
                            None
                        };
                        let pre_transform_geometry = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                            Some(smithay::backend::renderer::element::Element::geometry(
                                &element, scale,
                            ))
                        } else {
                            None
                        };
                        let items = transform_text_elements(
                            vec![element],
                            root_origin,
                            composition_visual,
                        )?;
                        if let (Some(stable_key), Some(pre_transform_geometry)) =
                            (debug_stable, pre_transform_geometry)
                        {
                            let post_transform_geometry = items.first().map(|item| {
                                smithay::backend::renderer::element::Element::geometry(item, scale)
                            });
                            debug_ui_pre_geometries.push((
                                order,
                                stable_key.clone(),
                                "app-icon",
                                pre_transform_geometry,
                            ));
                            if let Some(post_transform_geometry) = post_transform_geometry {
                                debug_ui_geometries.push((
                                    order,
                                    stable_key.clone(),
                                    "app-icon",
                                    post_transform_geometry,
                                ));
                            }
                            tracing::info!(
                                output = %output.name(),
                                window_id = %window_id,
                                stable_key = %stable_key,
                                source_kind = %"app-icon",
                                order,
                                root_origin = ?root_origin,
                                visual_origin = ?composition_visual.origin,
                                visual_scale = ?composition_visual.scale,
                                visual_translation = ?composition_visual.translation,
                                pre_transform_geometry = ?pre_transform_geometry,
                                post_transform_geometry = ?post_transform_geometry,
                                "gap debug tty transformed decoration geometry"
                            );
                        }
                        if use_full_window_snapshot {
                            snapshot_ui_items.extend(items.into_iter().map(|item| (order, item)));
                        } else {
                            ordered_ui_elements.extend(items.into_iter().map(|item| (order, item)));
                        }
                    }
                }
                window_timing.icon_ms = icon_started_at.elapsed().as_secs_f64() * 1000.0;

                let text_started_at = Instant::now();
                for (order, element) in decoration::ordered_text_elements_for_window(
                    &mut *renderer,
                    window_decorations,
                    window,
                    output_geo,
                    scale,
                    if use_full_window_snapshot {
                        1.0
                    } else {
                        visual_state.opacity
                    },
                )? {
                    if let Some(root_origin) = root_origin {
                        let debug_stable = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                            Some(
                                window_decorations
                                    .get(window)
                                    .and_then(|decoration| {
                                        decoration
                                            .text_buffers
                                            .iter()
                                            .find(|buffer| buffer.order == order)
                                            .map(|buffer| buffer.stable_key.clone())
                                    })
                                    .unwrap_or_else(|| format!("label-order-{order}")),
                            )
                        } else {
                            None
                        };
                        let pre_transform_geometry = if crate::env_flag!("SHOJI_GAP_DEBUG") {
                            Some(smithay::backend::renderer::element::Element::geometry(
                                &element, scale,
                            ))
                        } else {
                            None
                        };
                        let items = transform_text_elements(
                            vec![element],
                            root_origin,
                            composition_visual,
                        )?;
                        if let (Some(stable_key), Some(pre_transform_geometry)) =
                            (debug_stable, pre_transform_geometry)
                        {
                            let post_transform_geometry = items.first().map(|item| {
                                smithay::backend::renderer::element::Element::geometry(item, scale)
                            });
                            debug_ui_pre_geometries.push((
                                order,
                                stable_key.clone(),
                                "label",
                                pre_transform_geometry,
                            ));
                            if let Some(post_transform_geometry) = post_transform_geometry {
                                debug_ui_geometries.push((
                                    order,
                                    stable_key.clone(),
                                    "label",
                                    post_transform_geometry,
                                ));
                            }
                            tracing::info!(
                                output = %output.name(),
                                window_id = %window_id,
                                stable_key = %stable_key,
                                source_kind = %"label",
                                order,
                                root_origin = ?root_origin,
                                visual_origin = ?composition_visual.origin,
                                visual_scale = ?composition_visual.scale,
                                visual_translation = ?composition_visual.translation,
                                pre_transform_geometry = ?pre_transform_geometry,
                                post_transform_geometry = ?post_transform_geometry,
                                "gap debug tty transformed decoration geometry"
                            );
                        }
                        if use_full_window_snapshot {
                            snapshot_ui_items.extend(items.into_iter().map(|item| (order, item)));
                        } else {
                            ordered_ui_elements.extend(items.into_iter().map(|item| (order, item)));
                        }
                    }
                }
                window_timing.text_ms = text_started_at.elapsed().as_secs_f64() * 1000.0;

                ordered_ui_elements.sort_by_key(|(order, _)| *order);
                ordered_backdrop_elements.sort_by_key(|(order, _)| *order);
                snapshot_ui_items.sort_by_key(|(order, _)| *order);
                snapshot_backdrop_items.sort_by_key(|(order, _)| *order);
                if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                    let first_backdrop = ordered_backdrop_elements.first().map(|(_, element)| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    });
                    let first_snapshot_backdrop =
                        snapshot_backdrop_items.first().map(|(_, element)| {
                            smithay::backend::renderer::element::Element::geometry(element, scale)
                        });
                    let first_ui = ordered_ui_elements.first().map(|(_, element)| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    });
                    let first_snapshot_item = snapshot_ui_items.first().map(|(_, element)| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    });
                    tracing::info!(
                        window_id = %window_id,
                        use_full_window_snapshot,
                        visual_state = ?visual_state,
                        backdrop_count = ordered_backdrop_elements.len(),
                        ui_count = ordered_ui_elements.len(),
                        snapshot_scene_count = snapshot_ui_items.len() + snapshot_backdrop_items.len(),
                        first_backdrop = ?first_backdrop,
                        first_snapshot_backdrop = ?first_snapshot_backdrop,
                        first_ui = ?first_ui,
                        first_snapshot_item = ?first_snapshot_item,
                        "transform snapshot tty branch composition"
                    );
                }
                if crate::env_flag!("SHOJI_GAP_DEBUG") {
                    let first_backdrop = ordered_backdrop_elements.first().map(|(_, element)| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    });
                    let first_fill = debug_background_geometries
                        .iter()
                        .filter(|(_, stable_key, source_kind, geometry)| {
                            *source_kind == "fill"
                                && stable_key.ends_with(":fill")
                                && geometry.size.w > 200
                        })
                        .min_by_key(|(order, _, _, _)| *order)
                        .map(|(_, _, _, geometry)| *geometry);
                    let backdrop_fill_delta =
                        first_backdrop.zip(first_fill).map(|(backdrop, fill)| {
                            (
                                backdrop.loc.x - fill.loc.x,
                                backdrop.loc.y - fill.loc.y,
                                backdrop.size.w - fill.size.w,
                                backdrop.size.h - fill.size.h,
                            )
                        });
                    tracing::info!(
                        window_id = %window_id,
                        first_backdrop = ?first_backdrop,
                        first_fill = ?first_fill,
                        backdrop_fill_delta = ?backdrop_fill_delta,
                        "gap debug tty backdrop/fill compare"
                    );
                }
            }
            window_timing.decoration_phase_ms =
                decoration_phase_started_at.elapsed().as_secs_f64() * 1000.0;

            let content_clip = window_decorations
                .get(window)
                .and_then(|decoration| decoration.content_clip);
            let clip_all_client_surfaces = window_decorations
                .get(window)
                .is_some_and(|decoration| decoration.managed_window.force_rect_size);
            if let Some(decoration) = window_decorations.get(window) {
                log_managed_rect_physical_debug(
                    &window_id,
                    &output.name(),
                    decoration.layout.root.rect,
                    decoration.root_subpixel_offset,
                    content_clip,
                    output_geo,
                    scale,
                );
            }

            let client_phase_started_at = Instant::now();
            let client_elements = if use_full_window_snapshot {
                let full_snapshot_scene_started_at = Instant::now();
                let mut snapshot_scene = Vec::new();
                if let Some(content_clip) = content_clip.filter(|clip| clip.clips_surface) {
                    let clipped = window_render::clipped_surface_elements(
                        window,
                        &mut *renderer,
                        physical_location,
                        client_physical_geometry,
                        output_geo.loc,
                        scale,
                        scale,
                        1.0,
                        Some(content_clip),
                        clip_all_client_surfaces,
                    )
                    .unwrap_or_default();
                    let mut root_raw_element = None;
                    for element in clipped {
                        match element {
                            window_render::WindowClipElement::Clipped(element) => {
                                snapshot_scene.push(TtyRenderElements::Clipped(element));
                                if !clip_all_client_surfaces {
                                    break;
                                }
                            }
                            window_render::WindowClipElement::Raw(element)
                                if root_raw_element.is_none() =>
                            {
                                root_raw_element = Some(element);
                            }
                            window_render::WindowClipElement::Raw(_) => {}
                            // A subsurface; only scenes that take every client
                            // surface include it, as with the clipped ones.
                            window_render::WindowClipElement::ColorConverted(element) => {
                                if clip_all_client_surfaces {
                                    snapshot_scene.push(TtyRenderElements::Clipped(element));
                                }
                            }
                        }
                    }
                    if snapshot_scene.is_empty()
                        && let Some(element) = root_raw_element
                    {
                        snapshot_scene.push(TtyRenderElements::Window(element));
                    }
                } else {
                    snapshot_scene.extend(
                        window_render::root_surface_elements(
                            window,
                            &mut *renderer,
                            physical_location,
                            scale,
                            1.0,
                        )
                        .into_iter()
                        .map(TtyRenderElements::Window),
                    );
                }
                let _client_end_len = snapshot_scene.len();
                snapshot_scene.extend(snapshot_ui_items.into_iter().map(|(_, element)| element));
                snapshot_scene.extend(
                    snapshot_backdrop_items
                        .into_iter()
                        .map(|(_, element)| element),
                );
                let full_rect = window_decorations.get(window).map(|decoration| {
                    window_render::snapshot_bounds(
                        window,
                        window_location,
                        decoration.layout.root.rect,
                        decoration.content_clip,
                        decoration.buffers.iter().map(|buffer| buffer.rect),
                    )
                });
                let snapshot_scene_signature =
                    crate::backend::snapshot::render_element_scene_signature(
                        &snapshot_scene,
                        scale,
                    );
                window_timing.full_snapshot_scene_ms =
                    full_snapshot_scene_started_at.elapsed().as_secs_f64() * 1000.0;
                full_rect
                .and_then(|full_rect| {
                    if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                        let existing_signature = complete_window_snapshots
                            .get(&window_id)
                            .map(|snapshot| snapshot.scene_signature);
                        tracing::info!(
                            window_id = %window_id,
                            full_rect = ?full_rect,
                            use_full_window_snapshot,
                            window_has_snapshot_damage,
                            snapshot_scene_signature,
                            existing_signature = ?existing_signature,
                            "transform snapshot tty complete snapshot decision"
                        );
                    }
                    if !window_has_snapshot_damage
                        && let Some(mut existing) = complete_window_snapshots
                            .get(&window_id)
                            .cloned()
                            .filter(|snapshot| {
                                snapshot.scene_signature == snapshot_scene_signature
                            })
                        {
                            // The texture content is still valid (same scene), but the
                            // window may have moved to a different output since the snapshot
                            // was captured. Update the rect so that live_snapshot_element
                            // can compute the correct position relative to the new output_geo
                            // and passes the intersection check.
                            existing.rect = full_rect;
                            complete_window_snapshots.insert(window_id.clone(), existing.clone());
                            if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                                let commit = existing.damage.lock().unwrap().current_commit();
                                tracing::info!(
                                    window_id = %window_id,
                                    commit = ?commit,
                                    rect = ?full_rect,
                                    "transform snapshot tty complete snapshot cache hit (rect updated)"
                                );
                            }
                            return Some(existing);
                        }
                    let existing_complete = complete_window_snapshots.remove(&window_id);
                    if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                        let first_snapshot_geometry = snapshot_scene.first().map(|element| {
                            smithay::backend::renderer::element::Element::geometry(
                                element, scale,
                            )
                        });
                        let prev_commit = existing_complete.as_ref()
                            .map(|s| s.damage.lock().unwrap().current_commit());
                        tracing::info!(
                            window_id = %window_id,
                            full_rect = ?full_rect,
                            snapshot_scene_count = snapshot_scene.len(),
                            first_snapshot_geometry = ?first_snapshot_geometry,
                            prev_commit = ?prev_commit,
                            window_has_snapshot_damage,
                            "transform snapshot tty assembled current-frame scene"
                        );
                    }
                    let capture_started_at = Instant::now();
                    let captured = {
                        let tracker = complete_window_snapshot_trackers
                            .entry(window_id.clone())
                            .or_insert_with(|| {
                                smithay::backend::renderer::damage::OutputDamageTracker::new(
                                    (0, 0),
                                    1.0,
                                    Transform::Normal,
                                )
                            });
                        capture_snapshot_from_output_elements(
                            &mut *renderer,
                            output_geo,
                            full_rect,
                            scale,
                            existing_complete,
                            tracker,
                            &snapshot_scene,
                        )
                    };
                    window_timing.full_snapshot_capture_ms +=
                        capture_started_at.elapsed().as_secs_f64() * 1000.0;
                    captured.ok().flatten().map(|mut snapshot| {
                        if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                            let commit = snapshot.damage.lock().unwrap().current_commit();
                            tracing::info!(
                                window_id = %window_id,
                                commit = ?commit,
                                "transform snapshot tty complete snapshot rebuilt"
                            );
                        }
                        snapshot.scene_signature = snapshot_scene_signature;
                        complete_window_snapshots.insert(window_id.clone(), snapshot.clone());
                        snapshot
                    })
                })
                .and_then(|snapshot| {
                    if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                        let commit = snapshot.damage.lock().unwrap().current_commit();
                        tracing::info!(
                            window_id = %window_id,
                            commit = ?commit,
                            "transform snapshot tty creating live element from snapshot"
                        );
                    }
                    snapshot::live_snapshot_element(
                        &*renderer,
                        &snapshot,
                        output_geo,
                        scale,
                        visual_state.opacity,
                    )
                })
                .and_then(|element| {
                    transform_snapshot_elements(vec![element], visual_state).ok()
                })
                .unwrap_or_default()
            } else if let Some(content_clip) = content_clip {
                let clipped = window_render::clipped_surface_elements(
                    window,
                    &mut *renderer,
                    physical_location,
                    client_physical_geometry,
                    output_geo.loc,
                    scale,
                    snap_scale,
                    visual_state.opacity,
                    Some(content_clip),
                    clip_all_client_surfaces,
                )
                .inspect_err(|error| {
                    warn!(?error, "failed to build clipped surface elements");
                })
                .unwrap_or_default();
                let bypass_clip = crate::env_flag!("SHOJI_GAP_BYPASS_CLIP");
                if crate::env_flag!("SHOJI_GAP_DEBUG") {
                    let first_geometry = clipped.first().map(|element| match element {
                        window_render::WindowClipElement::Clipped(element)
                        | window_render::WindowClipElement::ColorConverted(element) => {
                            smithay::backend::renderer::element::Element::geometry(element, scale)
                        }
                        window_render::WindowClipElement::Raw(element) => {
                            smithay::backend::renderer::element::Element::geometry(element, scale)
                        }
                    });
                    let window_geometry = window.geometry();
                    let decoration_client_rect = window_decorations
                        .get(window)
                        .map(|decoration| decoration.client_rect);
                    let edge_delta = if let (Some(decoration), Some(first_geometry)) =
                        (window_decorations.get(window), first_geometry)
                    {
                        let snap_scale = Scale::from((
                            scale.x * visual_state.scale.x.max(0.0),
                            scale.y * visual_state.scale.y.max(0.0),
                        ));
                        let snapped_clip =
                            crate::backend::visual::snapped_logical_rect_relative_with_mode(
                                crate::ssd::LogicalRect::new(
                                    decoration.content_clip.unwrap().rect.loc.x,
                                    decoration.content_clip.unwrap().rect.loc.y,
                                    decoration.content_clip.unwrap().rect.size.w,
                                    decoration.content_clip.unwrap().rect.size.h,
                                ),
                                output_geo.loc,
                                snap_scale,
                                decoration.content_clip.unwrap().snap_mode,
                            );
                        let expected_left = (snapped_clip.x as f64 * scale.x).round() as i32;
                        let expected_top = (snapped_clip.y as f64 * scale.y).round() as i32;
                        let expected_right =
                            ((snapped_clip.x + snapped_clip.width) as f64 * scale.x).round() as i32;
                        let expected_bottom = ((snapped_clip.y + snapped_clip.height) as f64
                            * scale.y)
                            .round() as i32;
                        Some((
                            first_geometry.loc.x - expected_left,
                            first_geometry.loc.y - expected_top,
                            (first_geometry.loc.x + first_geometry.size.w) - expected_right,
                            (first_geometry.loc.y + first_geometry.size.h) - expected_bottom,
                        ))
                    } else {
                        None
                    };
                    tracing::info!(
                        output = %output.name(),
                        window_id = %window_id,
                        window_geometry = ?window_geometry,
                        decoration_client_rect = ?decoration_client_rect,
                        window_bbox = ?window.bbox(),
                        physical_location = ?physical_location,
                        clipped_count = clipped.len(),
                        first_geometry = ?first_geometry,
                        edge_delta = ?edge_delta,
                        "gap debug tty clipped surface elements"
                    );
                    if !debug_background_geometries.is_empty() {
                        let mut titlebar_fills = debug_background_geometries
                            .iter()
                            .filter(|(_, stable_key, source_kind, geometry)| {
                                *source_kind == "fill"
                                    && stable_key.ends_with(":fill")
                                    && geometry.size.w > 200
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        titlebar_fills.sort_by_key(|(order, _, _, _)| *order);
                        let mut titlebar_pre_fills = debug_background_pre_geometries
                            .iter()
                            .filter(|(_, stable_key, source_kind, geometry)| {
                                *source_kind == "fill"
                                    && stable_key.ends_with(":fill")
                                    && geometry.size.w > 200
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        titlebar_pre_fills.sort_by_key(|(order, _, _, _)| *order);
                        let first_fill = titlebar_fills.first().cloned();
                        let second_fill = titlebar_fills.get(1).cloned();
                        let first_pre_fill = titlebar_pre_fills.first().cloned();
                        let second_pre_fill = titlebar_pre_fills.get(1).cloned();
                        let first_pre_fill_geometry =
                            first_pre_fill.as_ref().map(|(_, _, _, geometry)| *geometry);
                        let second_pre_fill_geometry = second_pre_fill
                            .as_ref()
                            .map(|(_, _, _, geometry)| *geometry);
                        let fill_frame_key = format!("{}:{}", output.name(), window_id);
                        let previous_fill_state = previous_titlebar_fill_state(
                            &fill_frame_key,
                            TitlebarFillFrameState {
                                first_pre_fill: first_pre_fill_geometry,
                                second_pre_fill: second_pre_fill_geometry,
                            },
                        );
                        let fill_delta = |current: Option<
                            Rectangle<i32, smithay::utils::Physical>,
                        >,
                                          previous: Option<
                            Rectangle<i32, smithay::utils::Physical>,
                        >| {
                            current.zip(previous).map(|(current, previous)| {
                                (
                                    current.loc.x - previous.loc.x,
                                    current.loc.y - previous.loc.y,
                                    current.size.w - previous.size.w,
                                    current.size.h - previous.size.h,
                                )
                            })
                        };
                        let first_pre_fill_delta = fill_delta(
                            first_pre_fill_geometry,
                            previous_fill_state.and_then(|state| state.first_pre_fill),
                        );
                        let second_pre_fill_delta = fill_delta(
                            second_pre_fill_geometry,
                            previous_fill_state.and_then(|state| state.second_pre_fill),
                        );
                        let sibling_gap = |upper: smithay::utils::Rectangle<
                            i32,
                            smithay::utils::Physical,
                        >,
                                           lower: smithay::utils::Rectangle<
                            i32,
                            smithay::utils::Physical,
                        >| {
                            (
                                lower.loc.x - upper.loc.x,
                                lower.loc.y - (upper.loc.y + upper.size.h),
                                (lower.loc.x + lower.size.w) - (upper.loc.x + upper.size.w),
                            )
                        };
                        let shader_to_shader_gap = first_fill
                            .as_ref()
                            .zip(second_fill.as_ref())
                            .map(|((_, _, _, first), (_, _, _, second))| {
                                sibling_gap(*first, *second)
                            });
                        let shader_to_client_gap =
                            second_fill.as_ref().and_then(|(_, _, _, second)| {
                                first_geometry.map(|client| sibling_gap(*second, client))
                            });
                        let fill_client_edge_delta =
                            second_fill.as_ref().and_then(|(_, _, _, fill)| {
                                first_geometry.map(|client| {
                                    (
                                        client.loc.x - fill.loc.x,
                                        client.loc.y - (fill.loc.y + fill.size.h),
                                        (client.loc.x + client.size.w) - (fill.loc.x + fill.size.w),
                                        client.size.w - fill.size.w,
                                    )
                                })
                            });
                        let content_clip_physical =
                            window_decorations.get(window).and_then(|decoration| {
                                let content_clip = decoration.content_clip?;
                                let root_origin = root_physical_origin_precise(
                                    decoration.layout.root.rect,
                                    decoration.root_subpixel_offset,
                                    output_geo,
                                    scale,
                                );
                                let local_geometry =
                                crate::backend::visual::relative_physical_rect_from_root_precise(
                                    content_clip.rect_precise,
                                    decoration.layout.root.rect,
                                    decoration.root_subpixel_offset,
                                    output_geo,
                                    scale,
                                );
                                Some(smithay::utils::Rectangle::new(
                                    smithay::utils::Point::from((
                                        root_origin.x + local_geometry.loc.x,
                                        root_origin.y + local_geometry.loc.y,
                                    )),
                                    local_geometry.size,
                                ))
                            });
                        let frame_key = format!("{}:{}", output.name(), window_id);
                        let previous_client_state = previous_client_frame_state(
                            &frame_key,
                            ClientFrameState {
                                client_geometry: first_geometry,
                                content_clip_physical,
                                fill_client_edge_delta,
                            },
                        );
                        let rect_delta = |current: Option<
                            Rectangle<i32, smithay::utils::Physical>,
                        >,
                                          previous: Option<
                            Rectangle<i32, smithay::utils::Physical>,
                        >| {
                            current.zip(previous).map(|(current, previous)| {
                                (
                                    current.loc.x - previous.loc.x,
                                    current.loc.y - previous.loc.y,
                                    current.size.w - previous.size.w,
                                    current.size.h - previous.size.h,
                                )
                            })
                        };
                        let client_geometry_delta = rect_delta(
                            first_geometry,
                            previous_client_state.and_then(|state| state.client_geometry),
                        );
                        let content_clip_physical_delta = rect_delta(
                            content_clip_physical,
                            previous_client_state.and_then(|state| state.content_clip_physical),
                        );
                        let fill_client_edge_delta_delta = fill_client_edge_delta
                            .zip(
                                previous_client_state
                                    .and_then(|state| state.fill_client_edge_delta),
                            )
                            .map(|(current, previous)| {
                                (
                                    current.0 - previous.0,
                                    current.1 - previous.1,
                                    current.2 - previous.2,
                                    current.3 - previous.3,
                                )
                            });
                        let matching_fill = |ui_key: &str,
                                             fills: &Vec<(
                            usize,
                            String,
                            &'static str,
                            smithay::utils::Rectangle<i32, smithay::utils::Physical>,
                        )>| {
                            fills
                                .iter()
                                .filter_map(|(order, fill_key, source_kind, geometry)| {
                                    let fill_base = fill_key.strip_suffix(":fill")?;
                                    (ui_key.starts_with(fill_base)
                                        && ui_key.as_bytes().get(fill_base.len()) == Some(&b'/'))
                                    .then_some((*order, fill_key.clone(), *source_kind, *geometry))
                                })
                                .max_by_key(|(_, fill_key, _, _)| fill_key.len())
                        };
                        let titlebar_ui_pre_transform_relative = Some(
                            debug_ui_pre_geometries
                                .iter()
                                .filter_map(|(order, key, source_kind, geometry)| {
                                    let (_, fill_key, _, fill) =
                                        matching_fill(key, &titlebar_pre_fills)?;
                                    Some((
                                        *order,
                                        key.clone(),
                                        *source_kind,
                                        fill_key,
                                        (
                                            geometry.loc.x - fill.loc.x,
                                            geometry.loc.y - fill.loc.y,
                                            geometry.size.w - fill.size.w,
                                            geometry.size.h - fill.size.h,
                                        ),
                                    ))
                                })
                                .collect::<Vec<_>>(),
                        );
                        let titlebar_ui_relative = Some(
                            debug_ui_geometries
                                .iter()
                                .filter_map(|(order, key, source_kind, geometry)| {
                                    let (_, fill_key, _, fill) =
                                        matching_fill(key, &titlebar_fills)?;
                                    Some((
                                        *order,
                                        key.clone(),
                                        *source_kind,
                                        fill_key,
                                        (
                                            geometry.loc.x - fill.loc.x,
                                            geometry.loc.y - fill.loc.y,
                                            geometry.size.w - fill.size.w,
                                            geometry.size.h - fill.size.h,
                                        ),
                                    ))
                                })
                                .collect::<Vec<_>>(),
                        );
                        tracing::info!(
                            output = %output.name(),
                            window_id = %window_id,
                            background_pre_geometries = ?debug_background_pre_geometries,
                            background_geometries = ?debug_background_geometries,
                            ui_pre_geometries = ?debug_ui_pre_geometries,
                            ui_geometries = ?debug_ui_geometries,
                            titlebar_pre_fills = ?titlebar_pre_fills,
                            titlebar_fills = ?titlebar_fills,
                            first_pre_fill = ?first_pre_fill,
                            first_pre_fill_delta = ?first_pre_fill_delta,
                            first_fill = ?first_fill,
                            second_pre_fill = ?second_pre_fill,
                            second_pre_fill_delta = ?second_pre_fill_delta,
                            second_fill = ?second_fill,
                            client_geometry = ?first_geometry,
                            client_geometry_delta = ?client_geometry_delta,
                            content_clip_physical = ?content_clip_physical,
                            content_clip_physical_delta = ?content_clip_physical_delta,
                            shader_to_shader_gap = ?shader_to_shader_gap,
                            shader_to_client_gap = ?shader_to_client_gap,
                            fill_client_edge_delta = ?fill_client_edge_delta,
                            fill_client_edge_delta_delta = ?fill_client_edge_delta_delta,
                            titlebar_ui_pre_transform_relative = ?titlebar_ui_pre_transform_relative,
                            titlebar_ui_relative = ?titlebar_ui_relative,
                            "gap debug tty sibling geometry summary"
                        );
                        tracing::info!(
                            output = %output.name(),
                            window_id = %window_id,
                            first_fill = ?first_fill.as_ref().map(|(_, stable_key, _, geometry)| (stable_key, geometry)),
                            second_fill = ?second_fill.as_ref().map(|(_, stable_key, _, geometry)| (stable_key, geometry)),
                            client_geometry = ?first_geometry,
                            client_geometry_delta = ?client_geometry_delta,
                            content_clip_physical = ?content_clip_physical,
                            content_clip_physical_delta = ?content_clip_physical_delta,
                            fill_client_edge_delta = ?fill_client_edge_delta,
                            fill_client_edge_delta_delta = ?fill_client_edge_delta_delta,
                            edge_delta = ?edge_delta,
                            "gap debug tty frame summary"
                        );
                    }
                }
                let transformed: Vec<TtyRenderElements> = if bypass_clip {
                    window_render::debug_surface_elements(
                        window,
                        &mut *renderer,
                        physical_location,
                        scale,
                        visual_state.opacity,
                    );
                    let raw_elements = window_render::surface_elements(
                        window,
                        &mut *renderer,
                        physical_location,
                        scale,
                        visual_state.opacity,
                    );
                    if crate::env_flag!("SHOJI_GAP_DEBUG") {
                        let first_geometry = raw_elements.first().map(|element| {
                            smithay::backend::renderer::element::Element::geometry(element, scale)
                        });
                        let first_src = raw_elements.first().map(|element| {
                            smithay::backend::renderer::element::Element::src(element)
                        });
                        let first_transform = raw_elements.first().map(|element| {
                            smithay::backend::renderer::element::Element::transform(element)
                        });
                        tracing::info!(
                            output = %output.name(),
                            window_id = %window_id,
                            physical_location = ?physical_location,
                            raw_count = raw_elements.len(),
                            first_geometry = ?first_geometry,
                            first_src = ?first_src,
                            first_transform = ?first_transform,
                            "gap debug tty raw surface elements"
                        );
                    }
                    let expand_px = std::env::var_os("SHOJI_GAP_EXPAND_RAW_EDGE")
                        .and_then(|value| {
                            value.to_str().and_then(|value| value.parse::<i32>().ok())
                        })
                        .unwrap_or(0)
                        .max(0);
                    if expand_px == 0 {
                        raw_elements
                            .into_iter()
                            .map(TtyRenderElements::Window)
                            .collect()
                    } else {
                        raw_elements
                            .into_iter()
                            .map(|element| {
                                let geometry =
                                    smithay::backend::renderer::element::Element::geometry(
                                        &element, scale,
                                    );
                                let scale_x = (geometry.size.w.saturating_add(expand_px).max(1)
                                    as f64)
                                    / geometry.size.w.max(1) as f64;
                                let scale_y = (geometry.size.h.saturating_add(expand_px).max(1)
                                    as f64)
                                    / geometry.size.h.max(1) as f64;
                                TtyRenderElements::TransformedWindow(
                                    RelocateRenderElement::from_element(
                                        RescaleRenderElement::from_element(
                                            element,
                                            geometry.loc,
                                            smithay::utils::Scale::from((scale_x, scale_y)),
                                        ),
                                        smithay::utils::Point::from((0, 0)),
                                        Relocate::Relative,
                                    ),
                                )
                            })
                            .collect()
                    }
                } else {
                    // In client-decoration mode `clips_surface` is false, so every
                    // surface element comes back Raw. Apply the window's surface
                    // policy here: `COMPOSITOR.rendering.surfacePolicy` can return
                    // `opaqueRegion: "ignore"` (e.g. for minimized Chromium, which
                    // commits transparent-black CSD margins declared fully opaque
                    // right after `set_minimized` — trusted, they render as an
                    // unblended black ring during the minimize animation).
                    let ignore_opaque = window_decorations
                        .get(window)
                        .and_then(|decoration| decoration.managed_window.surface_policy)
                        .is_some_and(|policy| {
                            policy.opaque_region == crate::ssd::OpaqueRegionPolicy::Ignore
                        });
                    clipped
                        .into_iter()
                        .flat_map(|element| match element {
                            window_render::WindowClipElement::Clipped(element)
                            | window_render::WindowClipElement::ColorConverted(element) => {
                                transform_clipped_elements(vec![element], visual_state)
                            }
                            window_render::WindowClipElement::Raw(element) => {
                                transform_policy_window_elements(
                                    vec![element],
                                    ignore_opaque,
                                    visual_state,
                                )
                            }
                        })
                        .collect()
                };
                if crate::env_flag!("SHOJI_GAP_READBACK_DEBUG")
                    && let Some(first_geometry) = transformed.first().map(|element| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    })
                {
                    log_gap_readback_edge_probes(
                        &mut *renderer,
                        scale,
                        &transformed,
                        first_geometry,
                        "client",
                        &output.name(),
                        &window_id,
                    );
                }
                transformed
            } else {
                let surfaces = window_render::surface_elements(
                    window,
                    &mut *renderer,
                    physical_location,
                    scale,
                    visual_state.opacity,
                );
                if crate::env_flag!("SHOJI_GAP_DEBUG") {
                    let first_geometry = surfaces.first().map(|element| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    });
                    let window_geometry = window.geometry();
                    let decoration_client_rect = window_decorations
                        .get(window)
                        .map(|decoration| decoration.client_rect);
                    tracing::info!(
                        output = %output.name(),
                        window_id = %window_id,
                        window_geometry = ?window_geometry,
                        decoration_client_rect = ?decoration_client_rect,
                        window_bbox = ?window.bbox(),
                        physical_location = ?physical_location,
                        surface_count = surfaces.len(),
                        first_geometry = ?first_geometry,
                        "gap debug tty raw surface elements"
                    );
                }
                let ignore_opaque = window_decorations
                    .get(window)
                    .and_then(|decoration| decoration.managed_window.surface_policy)
                    .is_some_and(|policy| {
                        policy.opaque_region == crate::ssd::OpaqueRegionPolicy::Ignore
                    });
                // Tagged non-sRGB surfaces need the color conversion even
                // without a clip; everything else stays a policy window element.
                let surfaces = window_render::color_converted_surface_elements(
                    window,
                    &mut *renderer,
                    surfaces,
                    scale,
                )
                .inspect_err(|error| {
                    warn!(?error, "failed to color convert window surface elements");
                })
                .unwrap_or_default();
                let transformed: Vec<TtyRenderElements> = surfaces
                    .into_iter()
                    .flat_map(|element| match element {
                        window_render::WindowClipElement::Clipped(element)
                        | window_render::WindowClipElement::ColorConverted(element) => {
                            transform_clipped_elements(vec![element], visual_state)
                        }
                        window_render::WindowClipElement::Raw(element) => {
                            transform_policy_window_elements(
                                vec![element],
                                ignore_opaque,
                                visual_state,
                            )
                        }
                    })
                    .collect();
                if crate::env_flag!("SHOJI_GAP_READBACK_DEBUG")
                    && let Some(first_geometry) = transformed.first().map(|element| {
                        smithay::backend::renderer::element::Element::geometry(element, scale)
                    })
                {
                    log_gap_readback_edge_probes(
                        &mut *renderer,
                        scale,
                        &transformed,
                        first_geometry,
                        "client",
                        &output.name(),
                        &window_id,
                    );
                }
                transformed
            };
            window_timing.client_phase_ms =
                client_phase_started_at.elapsed().as_secs_f64() * 1000.0;
            let mut current_window_elements: Vec<TtyRenderElements> = Vec::new();
            let popup_phase_started_at = Instant::now();
            if is_identity_visual_geometry(visual_state) {
                // Steady state: compose per-popup effects. Effect elements
                // cannot ride the window animation transform, so this path is
                // only taken when the visual transform is identity.
                current_window_elements.extend(composed_window_popup_scene_elements(
                    &mut *renderer,
                    output,
                    output_geo,
                    scale,
                    window,
                    physical_location,
                    visual_state.opacity,
                    state.configured_popup_effects,
                    state.popup_effect_cache,
                    state.popup_framebuffer_effect_states,
                    state.configured_background_effect.as_ref(),
                ));
            } else {
                let popup_elements = transform_window_elements(
                    window_render::popup_elements(
                        window,
                        &mut *renderer,
                        physical_location,
                        scale,
                        visual_state.opacity,
                    ),
                    visual_state,
                    TtyRenderElements::Window,
                    TtyRenderElements::TransformedWindow,
                );
                current_window_elements.extend(popup_elements);
            }
            window_timing.popup_phase_ms = popup_phase_started_at.elapsed().as_secs_f64() * 1000.0;
            if output_render_debug_enabled() {
                let title = window_decorations
                    .get(window)
                    .map(|d| d.snapshot.title.as_str());
                let root_rect = window_decorations.get(window).map(|d| d.layout.root.rect);
                let content_clip_rect = window_decorations
                    .get(window)
                    .and_then(|d| d.content_clip)
                    .map(|c| c.rect);
                tracing::info!(
                    output = %output.name(),
                    window_id = %window_id,
                    title = ?title,
                    use_full_window_snapshot,
                    direct_surface_count,
                    client_elements_count = client_elements.len(),
                    physical_location = ?physical_location,
                    output_geo = ?output_geo,
                    root_rect = ?root_rect,
                    content_clip_rect = ?content_clip_rect,
                    scale_x = scale.x,
                    scale_y = scale.y,
                    visual_scale_x = visual_state.scale.x,
                    visual_scale_y = visual_state.scale.y,
                    "output_render_debug: window rendered"
                );
            }
            // Full window sources include subsurfaces and SSD decorations, unless
            // `replaceSubsurfaces` / `behindSubsurfaces` take the subsurfaces out to
            // handle them over their own bounds. Popups remain independently composed above the window effect.
            let (replace_subsurfaces_slot, behind_subsurfaces_slot) = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .map(|effects| {
                    (
                        effects.replace_subsurfaces.clone(),
                        effects.behind_subsurfaces.clone(),
                    )
                })
                .unwrap_or_default();
            let separate_subsurfaces =
                replace_subsurfaces_slot.is_some() || behind_subsurfaces_slot.is_some();
            let source_clip_scale = if use_full_window_snapshot {
                scale
            } else {
                snap_scale
            };
            let (needs_root_surface_source, needs_full_window_source) = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .map(|effects| {
                    let slots = [
                        effects.behind.as_ref(),
                        effects.behind_root_surface.as_ref(),
                        effects.in_front.as_ref(),
                        effects.replace.as_ref(),
                    ];
                    let needs_full =
                        slots.iter().flatten().any(|effect| {
                            matches!(
                                &effect.effect.input,
                                EffectInput::WindowSource(WindowSourceInclude::Full)
                            )
                        }) || effects.behind_root_surface.as_ref().is_some_and(|effect| {
                            !matches!(
                                &effect.effect.input,
                                EffectInput::WindowSource(WindowSourceInclude::RootSurface)
                            )
                        });
                    let needs_root = needs_full
                        || slots.iter().flatten().any(|effect| {
                            matches!(
                                &effect.effect.input,
                                EffectInput::WindowSource(WindowSourceInclude::RootSurface)
                            )
                        });
                    (needs_root, needs_full)
                })
                .unwrap_or_default();
            let root_surface_source_elements = if needs_root_surface_source {
                window_surface_source_elements_for_window(
                    window,
                    &mut *renderer,
                    physical_location,
                    client_physical_geometry,
                    output_geo.loc,
                    scale,
                    source_clip_scale,
                    visual_state,
                    visual_state.opacity,
                    content_clip,
                    false,
                )
            } else {
                Vec::new()
            };
            let mut full_window_source_elements = if needs_full_window_source {
                window_surface_source_elements_for_window(
                    window,
                    &mut *renderer,
                    physical_location,
                    client_physical_geometry,
                    output_geo.loc,
                    scale,
                    source_clip_scale,
                    visual_state,
                    visual_state.opacity,
                    content_clip,
                    !separate_subsurfaces,
                )
            } else {
                Vec::new()
            };
            if needs_full_window_source
                && decoration_ready
                && let Some(root_origin) = root_origin
            {
                let source_alpha = visual_state.opacity;
                let mut source_ui_elements: Vec<(usize, TtyRenderElements)> = Vec::new();
                let mut source_backdrop_elements: Vec<(usize, TtyRenderElements)> = Vec::new();

                let mut source_backdrop_items = backdrop_shader_elements_for_window(
                    &mut *renderer,
                    space,
                    window_decorations,
                    state.window_commit_times,
                    state.window_source_damage,
                    state.lower_layer_source_damage,
                    state.upper_layer_source_damage,
                    output,
                    output_geo,
                    scale,
                    windows_top_to_bottom,
                    below,
                    force_visible,
                    _window_index,
                    window,
                    source_alpha,
                    decoration_ready,
                    false,
                    false,
                );
                if let Some(effect_config) = state.configured_background_effect.as_ref() {
                    source_backdrop_items.extend(
                        configured_background_effect_elements_for_window(
                            &mut *renderer,
                            space,
                            window_decorations,
                            state.window_commit_times,
                            state.window_source_damage,
                            state.lower_layer_source_damage,
                            state.upper_layer_source_damage,
                            output,
                            output_geo,
                            scale,
                            windows_top_to_bottom,
                            below,
                            force_visible,
                            _window_index,
                            window,
                            source_alpha,
                            effect_config,
                            false,
                        )
                        .into_iter()
                        .map(|(order, element)| (order, element, true)),
                    );
                }
                for (order, element, render_as_backdrop) in source_backdrop_items.drain(..) {
                    let items =
                        transform_backdrop_elements(vec![element], root_origin, visual_state)?;
                    if render_as_backdrop {
                        source_backdrop_elements
                            .extend(items.into_iter().map(|item| (order, item)));
                    } else {
                        source_ui_elements.extend(items.into_iter().map(|item| (order, item)));
                    }
                }

                if let Some(decoration_state) = window_decorations.get_mut(window) {
                    let mut source_background_items =
                        decoration::ordered_background_elements_for_window(
                            &mut *renderer,
                            decoration_state,
                            output_geo,
                            source_clip_scale,
                            source_alpha,
                        )
                        .inspect_err(|error| {
                            warn!(
                                ?error,
                                "failed to build window effect source decoration backgrounds"
                            );
                        })
                        .unwrap_or_default();
                    source_background_items.sort_by_key(|(order, _)| *order);
                    for (order, element) in source_background_items {
                        source_ui_elements.extend(
                            transform_decoration_elements(
                                vec![element],
                                root_origin,
                                visual_state,
                            )?
                            .into_iter()
                            .map(|item| (order, item)),
                        );
                    }
                }

                for (order, element) in decoration::ordered_icon_elements_for_window(
                    &mut *renderer,
                    window_decorations,
                    window,
                    output_geo,
                    scale,
                    source_alpha,
                )? {
                    source_ui_elements.extend(
                        transform_text_elements(vec![element], root_origin, visual_state)?
                            .into_iter()
                            .map(|item| (order, item)),
                    );
                }

                for (order, element) in decoration::ordered_text_elements_for_window(
                    &mut *renderer,
                    window_decorations,
                    window,
                    output_geo,
                    scale,
                    source_alpha,
                )? {
                    source_ui_elements.extend(
                        transform_text_elements(vec![element], root_origin, visual_state)?
                            .into_iter()
                            .map(|item| (order, item)),
                    );
                }

                source_ui_elements.sort_by_key(|(order, _)| *order);
                source_backdrop_elements.sort_by_key(|(order, _)| *order);
                full_window_source_elements
                    .extend(source_ui_elements.into_iter().map(|(_, element)| element));
                full_window_source_elements.extend(
                    source_backdrop_elements
                        .into_iter()
                        .map(|(_, element)| element),
                );
            }

            let (subsurfaces_above, subsurfaces_below, client_elements) = if separate_subsurfaces {
                let groups = subsurface_groups_for_window(
                    window,
                    &mut *renderer,
                    physical_location,
                    scale,
                    visual_state,
                    visual_state.opacity,
                );
                let client_elements = client_elements
                    .into_iter()
                    .filter(|element| {
                        !groups
                            .ids
                            .contains(smithay::backend::renderer::element::Element::id(element))
                    })
                    .collect::<Vec<_>>();
                // Each group: its (replaced) subsurfaces, then its behind effect.
                let mut render_group =
                    |group: Vec<TtyRenderElements>, placements: [&'static str; 2]| {
                        let Some(decoration) = window_decorations.get_mut(window) else {
                            return group;
                        };
                        let behind = behind_subsurfaces_slot
                            .as_ref()
                            .and_then(|effect| {
                                subsurface_effect_elements(
                                    &mut *renderer,
                                    output,
                                    output_geo,
                                    scale,
                                    &window_id,
                                    placements[1],
                                    decoration,
                                    effect,
                                    &group,
                                )
                                .ok()
                            })
                            .unwrap_or_default();
                        let mut elements = match replace_subsurfaces_slot.as_ref() {
                            Some(effect) => subsurface_effect_elements(
                                &mut *renderer,
                                output,
                                output_geo,
                                scale,
                                &window_id,
                                placements[0],
                                decoration,
                                effect,
                                &group,
                            )
                            .unwrap_or(group),
                            None => group,
                        };
                        elements.extend(behind);
                        elements
                    };
                let above = render_group(
                    groups.above,
                    ["replace-subsurfaces-above", "behind-subsurfaces-above"],
                );
                let below = render_group(
                    groups.below,
                    ["replace-subsurfaces-below", "behind-subsurfaces-below"],
                );
                (above, below, client_elements)
            } else {
                (Vec::new(), Vec::new(), client_elements)
            };
            // Subsurfaces below the root belong between the client and its SSD.
            let client_element_count = client_elements.len();
            let mut original_window_body_elements: Vec<TtyRenderElements> = Vec::new();
            original_window_body_elements.extend(client_elements);
            original_window_body_elements
                .extend(ordered_ui_elements.into_iter().map(|(_, element)| element));
            original_window_body_elements.extend(
                ordered_backdrop_elements
                    .into_iter()
                    .map(|(_, element)| element),
            );
            if let Some(decoration) = window_decorations.get(window) {
                log_gap_final_composite_readback(
                    &mut *renderer,
                    scale,
                    &original_window_body_elements,
                    decoration,
                    output_geo,
                    visual_state,
                    &output.name(),
                    &window_id,
                );
            }
            let replace_effect_slot = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .and_then(|effects| effects.replace.as_ref())
                .cloned();
            let replace_effects = replace_effect_slot.as_ref()
            .and_then(|effect| {
                let decoration = window_decorations.get(window)?;
                let (rect, source_elements): (_, &[TtyRenderElements]) =
                    match &effect.effect.input {
                        EffectInput::WindowSource(WindowSourceInclude::Full) => (
                            transformed_root_rect(
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            ),
                            &full_window_source_elements,
                        ),
                        EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                            transformed_rect(
                                decoration.client_rect,
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            ),
                            &root_surface_source_elements,
                        ),
                        _ => (
                            transformed_root_rect(
                                decoration.layout.root.rect,
                                decoration.visual_transform,
                            ),
                            &original_window_body_elements,
                        ),
                    };
                let signature = window_effect_signature(
                    "replace",
                    rect,
                    effect,
                    scale,
                    source_elements,
                );
                let (element_id, commit_counter) = window_decorations
                    .get_mut(window)
                    .map(|decoration| {
                        window_effect_element_state(
                            decoration,
                            format!("replace@{}", output.name()),
                            signature,
                        )
                    })?;
                window_effect_elements(
                    &mut *renderer,
                    output,
                    output_geo,
                    scale,
                    &window_id,
                    "replace",
                    element_id,
                    commit_counter,
                    rect,
                    effect,
                    window_effect_frame_shape(window_decorations.get(window), effect),
                    source_elements,
                )
                .inspect_err(|error| {
                    warn!(window_id = %window_id, ?error, "failed to build replacement window effect");
                })
                .ok()
        });
            if let Some(replace_effects) = replace_effects {
                // Full replacement owns subsurfaces too (e.g. OBS's video preview).
                // Drawing them again here bypasses the shader's visibility mask.
                if !separate_subsurfaces
                    && !matches!(
                        replace_effect_slot
                            .as_ref()
                            .map(|effect| &effect.effect.input),
                        Some(EffectInput::WindowSource(WindowSourceInclude::Full))
                    )
                {
                    current_window_elements.extend(non_root_surface_elements_for_window(
                        window,
                        &mut *renderer,
                        physical_location,
                        client_physical_geometry,
                        output_geo.loc,
                        scale,
                        source_clip_scale,
                        visual_state,
                        visual_state.opacity,
                        content_clip,
                    ));
                }
                current_window_elements.extend(subsurfaces_above);
                current_window_elements.extend(replace_effects);
                current_window_elements.extend(subsurfaces_below);
            } else {
                if use_full_window_snapshot && !separate_subsurfaces {
                    current_window_elements.extend(non_root_surface_elements_for_window(
                        window,
                        &mut *renderer,
                        physical_location,
                        client_physical_geometry,
                        output_geo.loc,
                        scale,
                        scale,
                        visual_state,
                        visual_state.opacity,
                        content_clip,
                    ));
                }
                current_window_elements.extend(subsurfaces_above);
                original_window_body_elements.splice(
                    client_element_count..client_element_count,
                    subsurfaces_below,
                );
                current_window_elements.extend(original_window_body_elements);
            }
            if window_effect_debug_enabled() {
                let effect_summary = window_decorations.get(window).map(|decoration| {
                    decoration.window_effects.as_ref().map(|effects| {
                        (
                            effects.behind.is_some(),
                            effects.behind_root_surface.is_some(),
                            effects.in_front.is_some(),
                            effects.replace.is_some(),
                            effects
                                .behind_root_surface
                                .as_ref()
                                .or(effects.behind.as_ref())
                                .map(|effect| effect.outsets),
                        )
                    })
                });
                info!(
                    output = %output.name(),
                    window_id = %window_id,
                    use_full_window_snapshot,
                    current_window_element_count = current_window_elements.len(),
                    effect_summary = ?effect_summary,
                    "window effect debug: window render effect state"
                );
            }
            let behind_root_surface_effect_slot = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .and_then(|effects| effects.behind_root_surface.as_ref())
                .cloned();
            let behind_root_surface_effects =
                behind_root_surface_effect_slot.as_ref().and_then(|effect| {
                    let decoration = window_decorations.get(window)?;
                    if effect.effect.supports_framebuffer_backdrop() {
                        let rect = transformed_root_rect(
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        );
                        let frame_shape = window_effect_frame_shape(Some(decoration), effect);
                        let decoration = window_decorations.get_mut(window)?;
                        let state = decoration
                            .shader_cache
                            .entry(format!(
                                "window-effect:behind-root-surface@{}",
                                output.name()
                            ))
                            .or_default();
                        return window_backdrop_effect_elements(
                            &mut *renderer,
                            state,
                            output_geo,
                            scale,
                            rect,
                            effect,
                            frame_shape,
                            visual_state.opacity,
                        )
                        .inspect_err(|error| {
                            warn!(
                                window_id = %window_id,
                                ?error,
                                "failed to build backdrop window behind-root-surface effect"
                            );
                        })
                        .ok();
                    }
                    let (rect, source_elements): (_, &[TtyRenderElements]) =
                        match &effect.effect.input {
                            EffectInput::WindowSource(WindowSourceInclude::Full) => (
                                transformed_root_rect(
                                    decoration.layout.root.rect,
                                    decoration.visual_transform,
                                ),
                                &full_window_source_elements,
                            ),
                            EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                                transformed_rect(
                                    decoration.client_rect,
                                    decoration.layout.root.rect,
                                    decoration.visual_transform,
                                ),
                                &root_surface_source_elements,
                            ),
                            _ => (
                                transformed_root_rect(
                                    decoration.layout.root.rect,
                                    decoration.visual_transform,
                                ),
                                &full_window_source_elements,
                            ),
                        };
                    let signature = window_effect_signature(
                        "behind-root-surface",
                        rect,
                        effect,
                        scale,
                        source_elements,
                    );
                    let (element_id, commit_counter) =
                        window_decorations.get_mut(window).map(|decoration| {
                            window_effect_element_state(
                                decoration,
                                format!("behind-root-surface@{}", output.name()),
                                signature,
                            )
                        })?;
                    window_effect_elements(
                        &mut *renderer,
                        output,
                        output_geo,
                        scale,
                        &window_id,
                        "behind-root-surface",
                        element_id,
                        commit_counter,
                        rect,
                        effect,
                        window_effect_frame_shape(window_decorations.get(window), effect),
                        source_elements,
                    )
                    .inspect_err(|error| {
                        warn!(
                            window_id = %window_id,
                            ?error,
                            "failed to build root-surface window behind effect"
                        );
                    })
                    .ok()
                });
            let behind_effect_slot = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .and_then(|effects| effects.behind.as_ref())
                .cloned();
            let behind_effects = behind_effect_slot.as_ref().and_then(|effect| {
                let decoration = window_decorations.get(window)?;
                if effect.effect.supports_framebuffer_backdrop() {
                    let rect = transformed_root_rect(
                        decoration.layout.root.rect,
                        decoration.visual_transform,
                    );
                    let frame_shape = window_effect_frame_shape(Some(decoration), effect);
                    let decoration = window_decorations.get_mut(window)?;
                    let state = decoration
                        .shader_cache
                        .entry(format!("window-effect:behind@{}", output.name()))
                        .or_default();
                    return window_backdrop_effect_elements(
                        &mut *renderer,
                        state,
                        output_geo,
                        scale,
                        rect,
                        effect,
                        frame_shape,
                        visual_state.opacity,
                    )
                    .inspect_err(|error| {
                        warn!(
                            window_id = %window_id,
                            ?error,
                            "failed to build backdrop window behind effect"
                        );
                    })
                    .ok();
                }
                let (rect, source_elements): (_, &[TtyRenderElements]) = match &effect.effect.input
                {
                    EffectInput::WindowSource(WindowSourceInclude::Full) => (
                        transformed_root_rect(
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &full_window_source_elements,
                    ),
                    EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                        transformed_rect(
                            decoration.client_rect,
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &root_surface_source_elements,
                    ),
                    _ => (
                        transformed_root_rect(
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &current_window_elements,
                    ),
                };
                let signature =
                    window_effect_signature("behind", rect, effect, scale, source_elements);
                let (element_id, commit_counter) =
                    window_decorations.get_mut(window).map(|decoration| {
                        window_effect_element_state(
                            decoration,
                            format!("behind@{}", output.name()),
                            signature,
                        )
                    })?;
                window_effect_elements(
                    &mut *renderer,
                    output,
                    output_geo,
                    scale,
                    &window_id,
                    "behind",
                    element_id,
                    commit_counter,
                    rect,
                    effect,
                    window_effect_frame_shape(window_decorations.get(window), effect),
                    source_elements,
                )
                .inspect_err(|error| {
                    warn!(window_id = %window_id, ?error, "failed to build window behind effect");
                })
                .ok()
            });
            let in_front_effect_slot = window_decorations
                .get(window)
                .and_then(|decoration| decoration.window_effects.as_ref())
                .and_then(|effects| effects.in_front.as_ref())
                .cloned();
            let in_front_effects = in_front_effect_slot.as_ref().and_then(|effect| {
                let decoration = window_decorations.get(window)?;
                let (rect, source_elements): (_, &[TtyRenderElements]) = match &effect.effect.input
                {
                    EffectInput::WindowSource(WindowSourceInclude::Full) => (
                        transformed_root_rect(
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &full_window_source_elements,
                    ),
                    EffectInput::WindowSource(WindowSourceInclude::RootSurface) => (
                        transformed_rect(
                            decoration.client_rect,
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &root_surface_source_elements,
                    ),
                    _ => (
                        transformed_root_rect(
                            decoration.layout.root.rect,
                            decoration.visual_transform,
                        ),
                        &current_window_elements,
                    ),
                };
                let signature =
                    window_effect_signature("in-front", rect, effect, scale, source_elements);
                let (element_id, commit_counter) =
                    window_decorations.get_mut(window).map(|decoration| {
                        window_effect_element_state(
                            decoration,
                            format!("in-front@{}", output.name()),
                            signature,
                        )
                    })?;
                window_effect_elements(
                    &mut *renderer,
                    output,
                    output_geo,
                    scale,
                    &window_id,
                    "in-front",
                    element_id,
                    commit_counter,
                    rect,
                    effect,
                    window_effect_frame_shape(window_decorations.get(window), effect),
                    source_elements,
                )
                .inspect_err(|error| {
                    warn!(
                        window_id = %window_id,
                        ?error,
                        "failed to build in-front window effect"
                    );
                })
                .ok()
            });

            // Smithay renders render elements in reverse order, so this vector is
            // ordered front-to-back. Front effects go before the window elements;
            // behind effects go after them but still above lower windows.
            if !use_full_window_snapshot {
                scene_elements.extend(ssd_popup_scene_elements(
                    &mut *renderer,
                    window_decorations,
                    std::slice::from_ref(window),
                    output,
                    output_geo,
                    scale,
                    PopupLayer::Window,
                ));
            }
            if let Some(in_front_effects) = in_front_effects {
                if window_effect_debug_enabled() {
                    info!(
                        output = %output.name(),
                        window_id = %window_id,
                        in_front_effect_count = in_front_effects.len(),
                        "window effect debug: appending in-front effects"
                    );
                }
                scene_elements.extend(in_front_effects);
            }
            scene_elements.extend(current_window_elements);
            if let Some(behind_effects) = behind_root_surface_effects {
                if window_effect_debug_enabled() {
                    info!(
                        output = %output.name(),
                        window_id = %window_id,
                        behind_effect_count = behind_effects.len(),
                        "window effect debug: appending root-surface behind effects"
                    );
                }
                scene_elements.extend(behind_effects);
            }
            if let Some(behind_effects) = behind_effects {
                if window_effect_debug_enabled() {
                    info!(
                        output = %output.name(),
                        window_id = %window_id,
                        behind_effect_count = behind_effects.len(),
                        "window effect debug: appending behind effects"
                    );
                }
                scene_elements.extend(behind_effects);
            }

            if primary && windows_ready_for_decoration.insert(window_id.clone()) {
                newly_ready_initial_focus_window_ids.push(window_id.clone());
            }

            if primary
                && let Some(decoration) = window_decorations.get(window)
                && let Some(live_snapshot) = live_window_snapshots.get_mut(&decoration.snapshot.id)
            {
                snapshot::retarget_snapshot_rect(live_snapshot, decoration.client_rect);
            }
            let should_seed_close_snapshot = primary
                && window_decorations
                    .get(window)
                    .map(|decoration| {
                        live_window_snapshots
                            .get(&decoration.snapshot.id)
                            .map(|snapshot| {
                                snapshot.rect.width != decoration.client_rect.width
                                    || snapshot.rect.height != decoration.client_rect.height
                            })
                            .unwrap_or(true)
                    })
                    .unwrap_or(false);
            if should_seed_close_snapshot {
                let snapshot_capture_started_at = Instant::now();
                timescope::scope!("tty live snapshot capture");
                if capture_live_snapshot_for_window(
                    &mut *renderer,
                    window,
                    window_location,
                    scale,
                    0,
                    window_decorations,
                    live_window_snapshots,
                    live_window_snapshot_trackers,
                )
                .is_ok()
                {
                    snapshot_capture_count = snapshot_capture_count.saturating_add(1);
                }
                let elapsed_ms = snapshot_capture_started_at.elapsed().as_secs_f64() * 1000.0;
                snapshot_capture_elapsed_ms += elapsed_ms;
                window_timing.live_snapshot_refresh_ms += elapsed_ms;
            }

            // Content dirtiness is consumed by the transform-snapshot path above. The close
            // backup is seeded only when missing or resized, so client commits and workspace
            // movement do not maintain a second full client texture. It is brought up to date
            // right before the content can go away instead: on a close request, an unmap and
            // the destruction of the window's surfaces (`backend::capture_live_snapshot_for_close`).
            if let Some(snapshot_id) = snapshot_id.as_ref() {
                snapshot_dirty_window_ids.remove(snapshot_id);
            }
            let window_elapsed_ms = window_started_at.elapsed().as_secs_f64() * 1000.0;
            if animation_timing_debug_enabled() && window_elapsed_ms >= spike_threshold_ms {
                warn!(
                    output = %output.name(),
                    window_id = %window_id,
                    use_full_window_snapshot,
                    direct_surface_count,
                    direct_surface_lookup_ms = window_timing.direct_surface_lookup_ms,
                    decoration_phase_ms = window_timing.decoration_phase_ms,
                    backdrop_ms = window_timing.backdrop_ms,
                    background_ms = window_timing.background_ms,
                    icon_ms = window_timing.icon_ms,
                    text_ms = window_timing.text_ms,
                    client_phase_ms = window_timing.client_phase_ms,
                    popup_phase_ms = window_timing.popup_phase_ms,
                    full_snapshot_scene_ms = window_timing.full_snapshot_scene_ms,
                    full_snapshot_capture_ms = window_timing.full_snapshot_capture_ms,
                    live_snapshot_refresh_ms = window_timing.live_snapshot_refresh_ms,
                    window_elapsed_ms,
                    window_has_snapshot_damage,
                    "animation timing: tty window spike"
                );
            }
            window_loop_elapsed_ms += window_elapsed_ms;
            if window_elapsed_ms > max_window_elapsed_ms {
                max_window_elapsed_ms = window_elapsed_ms;
                max_window_id = Some(window_id);
            }
        }
    }
    stats.frame_had_transform_snapshot_damage = frame_had_transform_snapshot_damage;
    stats.frame_transform_snapshot_window_count = frame_transform_snapshot_window_count;
    stats.frame_snapshot_damage_window_count = frame_snapshot_damage_window_count;
    stats.snapshot_capture_count = snapshot_capture_count;
    stats.snapshot_capture_elapsed_ms = snapshot_capture_elapsed_ms;
    stats.window_loop_elapsed_ms = window_loop_elapsed_ms;
    stats.max_window_elapsed_ms = max_window_elapsed_ms;
    stats.max_window_id = max_window_id;
    Ok(())
}

/// Cross-GPU frames on real GPUs: what the output's GPU reads must match what it would have
/// rendered itself. Needs two GPUs: `SHOJI_TEST_RENDER_NODE` (the render GPU, e.g. NVIDIA's
/// `/dev/dri/renderD129`) and `SHOJI_TEST_SCANOUT_NODE` (the output's GPU).
#[cfg(test)]
mod cross_gpu_hardware_tests {
    use super::*;
    use smithay::{
        backend::renderer::element::solid::SolidColorRenderElement,
        output::{PhysicalProperties, Subpixel},
        utils::DeviceFd,
    };

    const SIZE: (i32, i32) = (640, 400);

    fn open(variable: &str) -> (Device<DrmDeviceFd>, GlesRenderer) {
        let path = std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let fd = DrmDeviceFd::new(DeviceFd::from(std::os::fd::OwnedFd::from(file)));
        let gbm = Device::new(fd).unwrap();
        let egl = unsafe { EGLDisplay::new(gbm.clone()) }.unwrap();
        let renderer = unsafe { GlesRenderer::new(EGLContext::new(&egl).unwrap()) }.unwrap();
        (gbm, renderer)
    }

    fn output() -> Output {
        let output = Output::new(
            "cross-gpu-test".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        let mode = WlMode {
            size: SIZE.into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(smithay::output::Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output
    }

    /// `elements` rendered on `renderer`, read back row by row.
    fn read_back<E: RenderElement<GlesRenderer>>(
        renderer: &mut GlesRenderer,
        elements: &[E],
    ) -> Vec<u8> {
        let size = Size::<i32, Buffer>::from(SIZE);
        let mut texture =
            Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, size).unwrap();
        let mut framebuffer = renderer.bind(&mut texture).unwrap();
        let mut tracker = OutputDamageTracker::new(SIZE, 1.0, Transform::Normal);
        tracker
            .render_output(
                renderer,
                &mut framebuffer,
                0,
                elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )
            .unwrap();
        let mapping = renderer
            .copy_framebuffer(&framebuffer, Rectangle::from_size(size), Fourcc::Abgr8888)
            .unwrap();
        renderer.map_texture(&mapping).unwrap().to_vec()
    }

    fn scene(square_x: i32, commit: &mut CommitCounter, id: &Id) -> Vec<SolidColorRenderElement> {
        commit.increment();
        vec![
            // A red square near the top, over a blue bottom half: wrong way up or left
            // behind where the square was, it shows.
            SolidColorRenderElement::new(
                id.clone(),
                Rectangle::new((square_x, 20).into(), (100, 100).into()),
                *commit,
                Color32F::new(1.0, 0.0, 0.0, 1.0),
                Kind::Unspecified,
            ),
            SolidColorRenderElement::new(
                Id::new(),
                Rectangle::new((0, SIZE.1 / 2).into(), (SIZE.0, SIZE.1 / 2).into()),
                CommitCounter::default(),
                Color32F::new(0.0, 0.0, 1.0, 1.0),
                Kind::Unspecified,
            ),
        ]
    }

    fn differing_pixels(a: &[u8], b: &[u8]) -> usize {
        a.chunks(4)
            .zip(b.chunks(4))
            .filter(|(a, b)| a.iter().zip(b.iter()).any(|(a, b)| a.abs_diff(*b) > 2))
            .count()
    }

    #[test]
    #[ignore = "needs two GPUs (SHOJI_TEST_RENDER_NODE, SHOJI_TEST_SCANOUT_NODE)"]
    fn cross_gpu_frames_match_rendering_on_the_output_gpu() {
        let (render_gbm, mut render) = open("SHOJI_TEST_RENDER_NODE");
        let (_scanout_gbm, mut scanout) = open("SHOJI_TEST_SCANOUT_NODE");
        let output = output();
        let mut target = CrossGpuTarget::new(&render_gbm, &render, &output);
        eprintln!(
            "buffers: {}",
            match target.buffers {
                CrossGpuBuffers::Swapchain { .. } => "LINEAR swapchain",
                CrossGpuBuffers::Window(_) => "LINEAR gbm window",
            }
        );
        let id = Id::new();
        let mut commit = CommitCounter::default();
        for (frame, square_x) in [0, 300, 300, 120].into_iter().enumerate() {
            let elements = scene(square_x, &mut commit, &id);
            let expected = read_back(&mut scanout, &elements);
            let (prepared, _) = prepare_cross_gpu_frame(
                &mut target,
                &mut render,
                &mut scanout,
                &output,
                &elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )
            .unwrap();
            if let CrossGpuFrame::Pending(sync) = prepared {
                // The event loop waits on the exported fence; here the CPU does.
                assert!(
                    sync.export().is_some(),
                    "the frame's fence cannot be exported"
                );
                sync.wait().unwrap();
            }
            let element = target.frame_element(&mut scanout, &output).unwrap();
            let actual = read_back(&mut scanout, &[element]);
            let differing = differing_pixels(&expected, &actual);
            let row = |pixels: &[u8], y: i32| {
                let offset = ((y * SIZE.0 + 50) * 4) as usize;
                pixels[offset..offset + 4].to_vec()
            };
            eprintln!(
                "frame {frame}: {differing} pixels differ; at x=50 y=50 expected {:?} got {:?}, \
                 y=350 expected {:?} got {:?}",
                row(&expected, 50),
                row(&actual, 50),
                row(&expected, 350),
                row(&actual, 350),
            );
            assert_eq!(differing, 0, "frame {frame}");
        }
    }
}

/// The DRM CRTC that scans out `output`, with its device.
fn output_crtc<'a>(state: &'a ShojiWM, output: &Output) -> Option<(&'a DrmDevice, crtc::Handle)> {
    state.tty_backends.values().find_map(|backend| {
        backend.surfaces.iter().find_map(|(crtc, surface)| {
            (surface.output == *output).then(|| (backend.drm_output_manager.device(), *crtc))
        })
    })
}

/// Entries per channel of `output`'s gamma LUT; `None` for an output with no
/// CRTC (nested) or a driver without one.
pub fn output_gamma_size(state: &ShojiWM, output: &Output) -> Option<u32> {
    let (device, crtc) = output_crtc(state, output)?;
    crate::color::gamma_lut::crtc_gamma_size(device, crtc)
}

/// Load `ramps` into `output`'s gamma LUT, or its default for `None`.
pub fn set_output_gamma(state: &ShojiWM, output: &Output, ramps: Option<&[u16]>) -> bool {
    let Some((device, crtc)) = output_crtc(state, output) else {
        return false;
    };
    match crate::color::gamma_lut::set_crtc_gamma(device, crtc, ramps) {
        Ok(()) => {
            debug!(
                output = %output.name(),
                entries = ramps.map_or(0, |ramps| ramps.len() / 3),
                "applied gamma"
            );
            true
        }
        Err(error) => {
            warn!(output = %output.name(), ?error, "could not set gamma");
            false
        }
    }
}

/// Bring each DRM output's variable refresh rate in line with its `vrr`
/// setting. A connector that does not report `vrr_capable` keeps it off.
pub fn sync_output_vrr(state: &mut ShojiWM) {
    let mut changed = false;
    for backend in state.tty_backends.values_mut() {
        let connectors: HashMap<crtc::Handle, connector::Handle> = backend
            .drm_scanner
            .crtcs()
            .map(|(info, crtc)| (crtc, info.handle()))
            .collect();
        for (crtc, surface) in backend.surfaces.iter_mut() {
            let SurfaceTarget::Drm(drm_output) = &surface.target else {
                continue;
            };
            let Some(&connector) = connectors.get(crtc) else {
                continue;
            };
            let name = surface.output.name();
            let wanted = state
                .runtime_output_configs
                .get(&name)
                .and_then(|config| config.vrr)
                .unwrap_or(false);
            let enabled = drm_output.with_compositor(|compositor| {
                if compositor.vrr_enabled() == wanted {
                    return wanted;
                }
                if wanted {
                    match compositor.vrr_supported(connector) {
                        Ok(VrrSupport::Supported | VrrSupport::RequiresModeset) => {}
                        Ok(VrrSupport::NotSupported) => {
                            warn!(output = %name, "vrr requested, but the connector is not vrr_capable");
                            return false;
                        }
                        Err(error) => {
                            warn!(output = %name, ?error, "could not read the connector's vrr support");
                            return false;
                        }
                    }
                }
                match compositor.use_vrr(wanted) {
                    Ok(()) => info!(output = %name, vrr = wanted, "variable refresh rate set"),
                    Err(error) => warn!(output = %name, vrr = wanted, ?error, "could not set vrr"),
                }
                compositor.vrr_enabled()
            });
            if surface.vrr != enabled {
                surface.vrr = enabled;
                changed = true;
            }
        }
    }
    // The switch rides on the next commit (a modeset where the driver needs one); an idle
    // output would not make one by itself.
    if changed {
        state.schedule_redraw();
    }
}
