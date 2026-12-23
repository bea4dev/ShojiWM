//! Render path for wlr-screencopy frames.
//!
//! Given the elements that were just built for an output's normal render, this
//! produces a copy of the output (or a sub-region of it) into a client-provided
//! SHM or DMA-BUF buffer.

use std::ptr;

use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::RenderElement;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Color32F, ExportMem, Offscreen};
use smithay::output::Output;
use smithay::reexports::calloop::LoopHandle;
use smithay::utils::{Physical, Rectangle, Scale, Size, Transform};
use smithay::wayland::shm;

use crate::protocols::screencopy::{
    Screencopy, ScreencopyBuffer, ScreencopyManagerState, screencopy_shm_buffer_range,
};
use crate::state::ShojiWM;

/// Render and submit all queued screencopies that target `output`.
///
/// For with-damage screencopies, the per-queue damage tracker is consulted and
/// only submits when there's something new. Without-damage screencopies are
/// always rendered and submitted.
/// Render queued screencopies for `output`.
///
/// `content_elements` is the output's normal render minus the cursor;
/// `cursor_elements` is the cursor stack. `present_at` is the vblank this
/// frame was rendered for. The cursor is composited on top of
/// content only when the client requested `overlay_cursor=1`. That gives us
/// HIDDEN vs EMBEDDED cursor modes for output captures, since our compositor's
/// normal render path always includes the cursor.
///
/// Returns whether a copy was left queued because its client already has the
/// frame for `present_at`: it needs another render even if nothing changes on
/// screen until then.
pub fn process_screencopy_queue_for_output<E: RenderElement<GlesRenderer>>(
    screencopy_state: &mut ScreencopyManagerState,
    loop_handle: &LoopHandle<'_, ShojiWM>,
    renderer: &mut GlesRenderer,
    output: &Output,
    content_elements: &[E],
    cursor_elements: &[E],
    present_at: Option<std::time::Duration>,
) -> bool {
    timescope::scope!("screencopy queue output");
    let profile = crate::env_flag!("SHOJI_SCREENCOPY_PROFILE");
    let entry_at = std::time::Instant::now();
    let mut processed = 0usize;
    let mut waited = 0usize;
    let mut left_for_next_vblank = false;
    let output_name = output.name();

    screencopy_state.with_queues_mut(|queue| {
        loop {
            // A client that keeps several copies queued gets one frame per
            // render, each `ready` held back to the vblank that frame is shown
            // on: frames arrive at a steady display cadence with the content
            // shown at that moment. A client with a single copy in flight gets
            // `ready` right away instead — holding it back would make its next
            // request miss the render-ahead frame and halve its frame rate.
            let pipelined = queue.is_pipelined();
            if pipelined && present_at.is_some() && queue.last_served_target == present_at {
                if ShojiWM::motion_trace_enabled() {
                    tracing::info!(
                        output = %output_name,
                        present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                        "motion trace: screencopy skipped, vblank already served"
                    );
                }
                left_for_next_vblank |= queue
                    .split()
                    .1
                    .is_some_and(|screencopy| screencopy.output() == output);
                return;
            }
            let queue_output = queue.last_output.clone();
            let (damage_tracker, front) = queue.split();
            let Some(front) = front else {
                if pipelined
                    && processed == 0
                    && queue_output.as_ref() == Some(output)
                    && ShojiWM::motion_trace_enabled()
                {
                    tracing::info!(
                        output = %output_name,
                        present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                        "motion trace: screencopy starved, no copy queued"
                    );
                }
                return;
            };
            if front.output() != output {
                return;
            }
            let with_damage = front.with_damage();

            let buffer_kind = match front.buffer() {
                ScreencopyBuffer::Dmabuf(_) => "dmabuf",
                ScreencopyBuffer::Shm(_) => "shm",
            };
            let render_started_at = std::time::Instant::now();
            // Compose a per-frame element list by reference (render elements
            // aren't Clone-able as a whole). Cursor is included only when the
            // client requested overlay_cursor (= EMBEDDED in portal terms).
            let composed_refs: Vec<&E> = if front.overlay_cursor() {
                cursor_elements
                    .iter()
                    .chain(content_elements.iter())
                    .collect()
            } else {
                content_elements.iter().collect()
            };
            let render_result = {
                timescope::scope!("screencopy render frame");
                render_for_screencopy(renderer, output, &composed_refs, damage_tracker, front)
            };
            let render_elapsed = render_started_at.elapsed();

            match render_result {
                Ok((sync, damages)) => match damages {
                    Some(damages) => {
                        if with_damage {
                            let transform = output.current_transform();
                            let physical_size = transform.transform_size(front.buffer_size());
                            let damages = damages
                                .iter()
                                .map(|dmg| {
                                    dmg.to_logical(1).to_buffer(
                                        1,
                                        transform.invert(),
                                        &physical_size.to_logical(1),
                                    )
                                })
                                .collect::<Vec<_>>();
                            front.damage(damages.into_iter());
                        }
                        let has_sync = sync.is_some();
                        let screencopy = queue.pop();
                        let ready_at = if pipelined { present_at } else { None };
                        screencopy.submit_after_sync(false, sync, ready_at, loop_handle);
                        if ShojiWM::motion_trace_enabled() {
                            let now = std::time::Duration::from(
                                smithay::utils::Clock::<smithay::utils::Monotonic>::new().now(),
                            );
                            tracing::info!(
                                output = %output_name,
                                present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                                lead_ms = present_at
                                    .map(|t| (t.as_secs_f64() - now.as_secs_f64()) * 1000.0),
                                last_served_ms = queue
                                    .last_served_target
                                    .map(|t| t.as_secs_f64() * 1000.0),
                                pipelined,
                                "motion trace: screencopy served"
                            );
                        }
                        queue.last_served_target = present_at;
                        queue.last_output = Some(output.clone());
                        processed += 1;
                        if profile {
                            tracing::info!(
                                output = %output_name,
                                buffer_kind,
                                render_ms = render_elapsed.as_secs_f64() * 1000.0,
                                has_sync,
                                with_damage,
                                "screencopy: submitted frame"
                            );
                        }
                        if pipelined {
                            return;
                        }
                    }
                    None => {
                        waited += 1;
                        if profile {
                            tracing::info!(
                                output = %output_name,
                                buffer_kind,
                                render_ms = render_elapsed.as_secs_f64() * 1000.0,
                                "screencopy: no damage, deferring"
                            );
                        }
                        return;
                    }
                },
                Err(err) => {
                    tracing::warn!("error rendering for screencopy: {err:?}");
                    *damage_tracker = OutputDamageTracker::new((0, 0), 1.0, Transform::Normal);
                    let _ = queue.pop();
                }
            }
        }
    });

    if profile && (processed > 0 || waited > 0) {
        tracing::info!(
            output = %output_name,
            processed,
            waited,
            total_ms = entry_at.elapsed().as_secs_f64() * 1000.0,
            "screencopy: queue drain done"
        );
    }
    left_for_next_vblank
}

/// `(sync point, damage regions)` produced by a screencopy render pass.
type ScreencopyRenderResult =
    Result<(Option<SyncPoint>, Option<Vec<Rectangle<i32, Physical>>>), Box<dyn std::error::Error>>;

fn render_for_screencopy<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    output: &Output,
    elements: &[&E],
    damage_tracker: &mut OutputDamageTracker,
    screencopy: &Screencopy,
) -> ScreencopyRenderResult {
    use smithay::output::OutputModeSource;

    let OutputModeSource::Static {
        size: last_size,
        scale: last_scale,
        transform: last_transform,
    } = damage_tracker.mode().clone()
    else {
        return Err("damage tracker must have static mode".into());
    };

    let size = screencopy.buffer_size();
    let scale: Scale<f64> = output.current_scale().fractional_scale().into();
    let transform = output.current_transform();

    if size != last_size || scale != last_scale || transform != last_transform {
        *damage_tracker = OutputDamageTracker::new(size, scale, transform);
    }

    let region_loc = screencopy.region_loc();
    let relocated_elements = elements
        .iter()
        .map(|element| {
            // `element` is `&&E`; deref once so the wrapped type stays `&E`.
            RelocateRenderElement::from_element(
                *element,
                region_loc.upscale(-1),
                Relocate::Relative,
            )
        })
        .collect::<Vec<_>>();

    let (damages, _) = damage_tracker
        .damage_output(1, &relocated_elements)
        .map_err(|e| format!("damage_output error: {e:?}"))?;
    let Some(damages) = damages_to_send(damages.cloned(), screencopy.with_damage()) else {
        return Ok((None, None));
    };

    let sync = match screencopy.buffer() {
        ScreencopyBuffer::Dmabuf(dmabuf) => {
            let sync = render_to_dmabuf(
                renderer,
                dmabuf.clone(),
                size,
                scale,
                transform,
                &relocated_elements,
            )?;
            Some(sync)
        }
        ScreencopyBuffer::Shm(wl_buffer) => {
            render_to_shm(
                renderer,
                wl_buffer,
                size,
                scale,
                transform,
                &relocated_elements,
            )?;
            None
        }
    };

    Ok((sync, Some(damages)))
}

/// What a copy reports as changed, or `None` if it has to wait for a change:
/// only `copy_with_damage` does, a plain `copy` takes the screen as it is.
fn damages_to_send(
    damages: Option<Vec<Rectangle<i32, Physical>>>,
    with_damage: bool,
) -> Option<Vec<Rectangle<i32, Physical>>> {
    if with_damage {
        damages
    } else {
        Some(damages.unwrap_or_default())
    }
}

fn render_to_dmabuf(
    renderer: &mut GlesRenderer,
    mut dmabuf: Dmabuf,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<SyncPoint, Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_to_dmabuf");
    let profile = crate::env_flag!("SHOJI_SCREENCOPY_PROFILE");
    let bind_at = std::time::Instant::now();
    let mut target = renderer.bind(&mut dmabuf)?;
    let bind_ms = bind_at.elapsed().as_secs_f64() * 1000.0;
    let render_at = std::time::Instant::now();
    let mut damage_tracker = OutputDamageTracker::new(size, scale, transform);
    let sync = {
        timescope::scope!("screencopy dmabuf render_output");
        damage_tracker
            .render_output(
                renderer,
                &mut target,
                0,
                elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )?
            .sync
    };
    let render_ms = render_at.elapsed().as_secs_f64() * 1000.0;
    if profile {
        tracing::info!(bind_ms, render_ms, "screencopy: dmabuf bind+render");
    }
    Ok(sync)
}

fn render_to_shm(
    renderer: &mut GlesRenderer,
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<(), Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_to_shm");
    shm::with_buffer_contents_mut(buffer, |shm_buffer, pool_len, buffer_data| {
        let Some(buffer_range) = screencopy_shm_buffer_range(pool_len, buffer_data, size) else {
            return Err::<(), Box<dyn std::error::Error>>("invalid shm buffer format/size".into());
        };
        let mapping =
            render_and_download(renderer, size, scale, transform, Fourcc::Xrgb8888, elements)?;
        let bytes = renderer.map_texture(&mapping)?;
        unsafe {
            copy_frame_to_shm(shm_buffer, pool_len, buffer_range, bytes)?;
        }
        Ok(())
    })??;
    Ok(())
}

unsafe fn copy_frame_to_shm(
    pool: *mut u8,
    pool_len: usize,
    buffer_range: std::ops::Range<usize>,
    frame: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    if buffer_range.start > buffer_range.end || buffer_range.end > pool_len {
        return Err("shm buffer lies outside its pool".into());
    }
    let buffer_len = buffer_range.end - buffer_range.start;
    if frame.len() < buffer_len {
        return Err("downloaded frame is smaller than the buffer".into());
    }
    unsafe {
        ptr::copy_nonoverlapping(frame.as_ptr(), pool.add(buffer_range.start), buffer_len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_copy_with_damage_waits_for_a_change() {
        let changed = vec![Rectangle::from_size((4, 4).into())];
        assert_eq!(damages_to_send(None, true), None);
        assert_eq!(damages_to_send(None, false), Some(Vec::new()));
        for with_damage in [true, false] {
            assert_eq!(
                damages_to_send(Some(changed.clone()), with_damage),
                Some(changed.clone())
            );
        }
    }

    #[test]
    fn shm_copy_leaves_bytes_outside_buffer_untouched() {
        let mut pool = vec![0xA5; 10];
        let frame = [1, 2, 3, 4];

        unsafe {
            copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), 3..7, &frame).unwrap();
        }

        assert_eq!(pool, [0xA5, 0xA5, 0xA5, 1, 2, 3, 4, 0xA5, 0xA5, 0xA5]);
    }

    #[test]
    fn shm_copy_rejects_a_short_frame_without_writing() {
        let mut pool = vec![0xA5; 10];

        let result = unsafe { copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), 3..7, &[1, 2, 3]) };

        assert!(result.is_err());
        assert_eq!(pool, [0xA5; 10]);
    }

    #[test]
    fn shm_copy_rejects_invalid_ranges_without_writing() {
        let mut pool = vec![0xA5; 10];
        let frame = [1, 2, 3, 4];
        let reversed_range = std::ops::Range { start: 7, end: 3 };

        for range in [8..12, reversed_range] {
            let result = unsafe { copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), range, &frame) };
            assert!(result.is_err());
        }
        assert_eq!(pool, [0xA5; 10]);
    }
}

fn render_and_download(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    fourcc: Fourcc,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<smithay::backend::renderer::gles::GlesMapping, Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_and_download");
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let mut texture: GlesTexture = renderer.create_buffer(fourcc, buffer_size)?;
    {
        let mut target = renderer.bind(&mut texture)?;
        let mut damage_tracker = OutputDamageTracker::new(size, scale, transform);
        let _ = {
            timescope::scope!("screencopy shm render_output");
            damage_tracker.render_output(
                renderer,
                &mut target,
                0,
                elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )?
        };
    }
    let target = renderer.bind(&mut texture)?;
    let mapping = {
        timescope::scope!("screencopy shm copy_framebuffer");
        renderer.copy_framebuffer(&target, Rectangle::from_size(buffer_size), fourcc)?
    };
    Ok(mapping)
}
