use cgmath::{ElementWise, Matrix3, Vector2, Vector3};
use smithay::{
    backend::renderer::{
        Texture,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
        },
        gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
};

use crate::backend::visual::{
    PreciseLogicalRect, SnappedLogicalRect, snapped_precise_logical_rect_for_element,
};
use crate::ssd::ContentClip;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SampleUvCompensation {
    uv_tl: [f32; 2],
    uv_br: [f32; 2],
    adjusted_uv_br: [f32; 2],
    buffer_size: [f32; 2],
    snap_axes: [f32; 2],
    sampled_texels: [f32; 2],
    projected_pixels: [f32; 2],
    misalignment: [f32; 2],
    enabled: bool,
}

fn compute_sample_uv_compensation(
    src_loc: Vector2<f32>,
    src_size: Vector2<f32>,
    buffer_size: Vector2<f32>,
    sampled_pixels: Vector2<f32>,
    projected_pixels: Vector2<f32>,
) -> SampleUvCompensation {
    let safe_buffer = Vector2::new(buffer_size.x.max(1.0), buffer_size.y.max(1.0));
    let uv_tl = src_loc.div_element_wise(safe_buffer);
    let uv_br = (src_loc + src_size).div_element_wise(safe_buffer);
    let uv_range = uv_br - uv_tl;
    let misalignment = sampled_pixels - projected_pixels;
    let absolute_misalignment = Vector2::new(misalignment.x.abs(), misalignment.y.abs());
    let compensation_min = 0.5;
    let compensation_max = 2.0;
    // Activate snap in both directions for small raster-grid rounding drift
    // (|misalignment| in [0.5, 2.0] px). Larger differences indicate
    // intentional scaling and must stay on bilinear.
    let snap_x = (absolute_misalignment.x >= compensation_min
        && absolute_misalignment.x <= compensation_max) as i32 as f32;
    let snap_y = (absolute_misalignment.y >= compensation_min
        && absolute_misalignment.y <= compensation_max) as i32 as f32;
    // Use SIGNED (projected - sampled), not absolute, so that the adjustment
    // goes the right way on each side:
    //   * projected > sampled (e.g. 1919 tx -> 1920 px): extend adjusted_uv_br
    //     past uv_br. Snap + clamp-to-edge repeats the last texel to fill the
    //     extra output column, closing the 1 px edge gap.
    //   * projected < sampled (e.g. 1000 tx -> 999 px): shrink adjusted_uv_br
    //     below uv_br. Each output pixel N then lands squarely on texel N and
    //     the extra source texel simply falls off the right edge — cleanly,
    //     without the middle-column drop that absolute misalignment caused
    //     and without the bilinear softness that skipping snap caused.
    let signed_effective = Vector2::new(
        if snap_x > 0.5 {
            projected_pixels.x - sampled_pixels.x
        } else {
            0.0
        },
        if snap_y > 0.5 {
            projected_pixels.y - sampled_pixels.y
        } else {
            0.0
        },
    );
    let safe_projected_pixels =
        Vector2::new(projected_pixels.x.max(1.0), projected_pixels.y.max(1.0));
    let adjusted_uv_br = uv_br
        + signed_effective
            .div_element_wise(safe_projected_pixels)
            .mul_element_wise(uv_range);
    let enabled = snap_x > 0.5 || snap_y > 0.5;

    SampleUvCompensation {
        uv_tl: [uv_tl.x, uv_tl.y],
        uv_br: [uv_br.x, uv_br.y],
        adjusted_uv_br: [adjusted_uv_br.x, adjusted_uv_br.y],
        buffer_size: [safe_buffer.x, safe_buffer.y],
        snap_axes: [snap_x, snap_y],
        sampled_texels: [sampled_pixels.x, sampled_pixels.y],
        projected_pixels: [projected_pixels.x, projected_pixels.y],
        misalignment: [misalignment.x, misalignment.y],
        enabled,
    }
}

/// Where the surface's own geometry lies in the quad that is drawn, in the
/// quad's 0..1 coordinates: `buffer = quad * scale - offset`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SampleFit {
    scale: [f32; 2],
    offset: [f32; 2],
    enabled: bool,
}

/// A forced slot larger than the client's buffer (a window that grows faster
/// than its client draws) makes the drawn quad larger than the surface. The
/// buffer keeps its own size in that quad, as the client drew it, and its
/// edge texels fill the rest until a buffer of the new size arrives: mapping
/// the quad's coordinates straight onto the buffer would stretch it.
fn compute_sample_fit(
    element: Rectangle<i32, Physical>,
    drawn: Rectangle<i32, Physical>,
    transform: Transform,
) -> SampleFit {
    let enabled = drawn != element
        && transform == Transform::Normal
        && element.size.w > 0
        && element.size.h > 0;
    if !enabled {
        return SampleFit {
            scale: [1.0, 1.0],
            offset: [0.0, 0.0],
            enabled: false,
        };
    }
    let (width, height) = (element.size.w as f32, element.size.h as f32);
    SampleFit {
        scale: [drawn.size.w as f32 / width, drawn.size.h as f32 / height],
        offset: [
            (element.loc.x - drawn.loc.x) as f32 / width,
            (element.loc.y - drawn.loc.y) as f32 / height,
        ],
        enabled: true,
    }
}

/// Texels per logical pixel of a surface's buffer: its buffer scale, taken
/// from the texture so that it holds whatever the transform. A solid-color
/// buffer has no texels to align to.
fn buffer_texel_scale(
    inner: &WaylandSurfaceRenderElement<GlesRenderer>,
    logical: smithay::utils::Size<i32, Logical>,
) -> f32 {
    let WaylandSurfaceTexture::Texture(texture) = inner.texture() else {
        return 1.0;
    };
    let texels = texture.size();
    if logical.w <= 0 || logical.h <= 0 || texels.w <= 0 || texels.h <= 0 {
        return 1.0;
    }
    ((f64::from(texels.w) * f64::from(texels.h)) / (f64::from(logical.w) * f64::from(logical.h)))
        .sqrt() as f32
}

/// Far enough outside 0..1 to leave texture coordinates unclamped.
const UNCLAMPED: f32 = 1.0e6;

/// How the drawn quad samples the buffer, per axis in texture coordinates:
/// `v_coords * scale + offset`, moved to the centre of its texel on
/// `snap_axes` (nearest-neighbour), then clamped to `clamp_min..clamp_max`.
///
/// One affine map carries both corrections, applied in this order:
/// - the sample fit (`compute_sample_fit`): a quad larger than the surface
///   keeps the buffer at the surface's own size;
/// - the UV compensation (`compute_sample_uv_compensation`): a buffer a pixel
///   or two off the surface's rounded size repeats or drops its last texel
///   instead of being resampled.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SampleMapping {
    scale: [f32; 2],
    offset: [f32; 2],
    snap_axes: [f32; 2],
    /// The buffer's size in texels, the grid `snap_axes` snaps to.
    texels: [f32; 2],
    clamp_min: [f32; 2],
    clamp_max: [f32; 2],
}

impl SampleMapping {
    const IDENTITY: Self = Self {
        scale: [1.0; 2],
        offset: [0.0; 2],
        snap_axes: [0.0; 2],
        texels: [1.0; 2],
        clamp_min: [-UNCLAMPED; 2],
        clamp_max: [UNCLAMPED; 2],
    };
}

fn compose_sample_mapping(compensation: &SampleUvCompensation, fit: &SampleFit) -> SampleMapping {
    let mut mapping = SampleMapping::IDENTITY;
    mapping.texels = compensation.buffer_size;
    for axis in 0..2 {
        let tl = f64::from(compensation.uv_tl[axis]);
        let br = f64::from(compensation.uv_br[axis]);
        let range = (br - tl).max(0.000001);
        // v_coords spans tl..br over the quad. The fit moves a quad
        // coordinate onto the surface's own 0..1 range...
        let (fit_scale, fit_offset) = if fit.enabled {
            (f64::from(fit.scale[axis]), f64::from(fit.offset[axis]))
        } else {
            (1.0, 0.0)
        };
        // ...which the compensation spreads over its adjusted texel span.
        let span = if compensation.enabled {
            f64::from(compensation.adjusted_uv_br[axis]) - tl
        } else {
            br - tl
        };
        let scale = fit_scale / range * span;
        mapping.scale[axis] = scale as f32;
        mapping.offset[axis] = (tl - tl * scale - fit_offset * span) as f32;

        let half_texel = 0.5 / f64::from(compensation.buffer_size[axis]).max(1.0);
        let (mut low, mut high) = (-f64::from(UNCLAMPED), f64::from(UNCLAMPED));
        if compensation.enabled {
            // Snapped axes stop at the first and last texel centres, as
            // GL_CLAMP_TO_EDGE would; the others at the texture's edges.
            let snap = f64::from(compensation.snap_axes[axis]).clamp(0.0, 1.0);
            mapping.snap_axes[axis] = snap as f32;
            low = half_texel * snap;
            high = 1.0 + (br - half_texel - 1.0) * snap;
        }
        if fit.enabled {
            // Past the buffer: its edge texels, not the opposite side or a
            // blend. Clamping the range above into this one is the same as
            // clamping by one and then the other.
            let (edge_low, edge_high) = (tl + half_texel, br - half_texel);
            low = low.max(edge_low).min(edge_high);
            high = high.max(edge_low).min(edge_high);
        }
        mapping.clamp_min[axis] = low as f32;
        mapping.clamp_max[axis] = high as f32;
    }
    mapping
}

/// The surface's damage, relative to its own geometry, as damage on the quad
/// that is drawn, which can start before it when it also covers the client's
/// slot. With the fit (see `compute_sample_fit`), damage that reaches an edge
/// of the surface also reaches that edge of the quad: the rest of the quad
/// repeats the edge texels, so they change with them.
fn fitted_damage(
    damage: impl IntoIterator<Item = Rectangle<i32, Physical>>,
    element: Rectangle<i32, Physical>,
    drawn: Rectangle<i32, Physical>,
    fit: bool,
) -> DamageSet<i32, Physical> {
    // A pixel of slack: damage rounded to the physical grid may stop one short
    // of an edge it covers, and damaging the fill once too often costs little.
    const EDGE_SLACK: i32 = 1;
    let offset = element.loc - drawn.loc;
    damage
        .into_iter()
        .map(|rect| {
            if !fit {
                return Rectangle::new(rect.loc + offset, rect.size);
            }
            let mut left = rect.loc.x + offset.x;
            let mut top = rect.loc.y + offset.y;
            let mut right = rect.loc.x + rect.size.w + offset.x;
            let mut bottom = rect.loc.y + rect.size.h + offset.y;
            if rect.loc.x <= EDGE_SLACK {
                left = 0;
            }
            if rect.loc.y <= EDGE_SLACK {
                top = 0;
            }
            if rect.loc.x + rect.size.w >= element.size.w - EDGE_SLACK {
                right = drawn.size.w;
            }
            if rect.loc.y + rect.size.h >= element.size.h - EDGE_SLACK {
                bottom = drawn.size.h;
            }
            Rectangle::new(
                Point::from((left, top)),
                ((right - left).max(0), (bottom - top).max(0)).into(),
            )
        })
        .collect()
}

fn union_physical_rect(
    a: Rectangle<i32, Physical>,
    b: Rectangle<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let left = a.loc.x.min(b.loc.x);
    let top = a.loc.y.min(b.loc.y);
    let right = (a.loc.x + a.size.w).max(b.loc.x + b.size.w);
    let bottom = (a.loc.y + a.size.h).max(b.loc.y + b.size.h);
    Rectangle::new(
        Point::from((left, top)),
        ((right - left).max(0), (bottom - top).max(0)).into(),
    )
}

fn snapped_physical_rect_in_element_space(
    rect: Rectangle<i32, Physical>,
    element_geometry: Rectangle<i32, Physical>,
    output_scale: Scale<f64>,
) -> SnappedLogicalRect {
    let scale_x = output_scale.x.abs().max(0.0001) as f32;
    let scale_y = output_scale.y.abs().max(0.0001) as f32;
    SnappedLogicalRect {
        x: (rect.loc.x - element_geometry.loc.x) as f32 / scale_x,
        y: (rect.loc.y - element_geometry.loc.y) as f32 / scale_y,
        width: rect.size.w.max(0) as f32 / scale_x,
        height: rect.size.h.max(0) as f32 / scale_y,
    }
}

#[derive(Debug)]
enum ClippedSurfaceInner {
    Mapped(WaylandSurfaceRenderElement<GlesRenderer>),
}

#[derive(Debug)]
pub struct ClippedSurfaceElement {
    inner: ClippedSurfaceInner,
    geometry: Rectangle<i32, Physical>,
    program: GlesTexProgram,
    debug_label: Option<String>,
    slot_rect: SnappedLogicalRect,
    mask_rect: SnappedLogicalRect,
    corner_radius: [f32; 4],
    rect_bounds_enabled: f32,
    output_scale: f32,
    clip_scale: f32,
    sample_mapping: SampleMapping,
    /// Whether the quad is larger than the surface with the buffer kept at its
    /// own size, for `fitted_damage`.
    sample_fit: bool,
    /// Per-surface color management, resolved once at element construction.
    /// `src_transfer == 0.0` is the untagged fast path and makes the shader
    /// skip the conversion entirely, so nothing changes for sRGB clients.
    color: SurfaceColor,
}

/// The shader's color-management uniforms for one surface.
#[derive(Debug, Clone, Copy)]
struct SurfaceColor {
    /// See [`COLOR_UNIFORM_NAMES`] for the layout.
    scalars: [f32; COLOR_UNIFORM_NAMES.len()],
    /// Content primaries -> sRGB-relative compositing values, column-major.
    src_to_compositing: [f32; 9],
}

#[derive(Debug)]
struct ClippedSurfaceProgram(GlesTexProgram);

/// The shader's color-management uniforms, in the order `color_uniforms`
/// returns them.
const COLOR_UNIFORM_NAMES: [&str; 7] = [
    "src_transfer",
    "src_ref_nits",
    "src_pq_lo",
    "src_pq_hi",
    "dst_pq_hi",
    "dst_headroom",
    "encode_gamma",
];

/// The shader's color-management uniforms for a surface's image description,
/// converted for the output being rendered (`crate::color::render_color_target`);
/// see [`COLOR_UNIFORM_NAMES`]. `src_transfer == 0.0` is the passthrough
/// (untagged, or sRGB in sRGB primaries).
fn color_uniforms(image_description: Option<crate::color::ImageDescription>) -> SurfaceColor {
    let target = crate::color::render_color_target();
    // Into sRGB-relative values, whatever the compositing primaries are. The
    // compositing space treats its values as sRGB-relative content that the
    // encode then shows in `RenderColorTarget::primaries` — exact sRGB, or
    // stretched over the panel's native gamut. Converting tagged content
    // exactly into native primaries instead would leave it out of that
    // stretch, and Chrome, which hands over even its SDR UI as PQ/BT.2020 on
    // an HDR output, looked duller than every untagged window next to it. A
    // per-pixel guess at "SDR-looking" pixels cannot tell UI from video
    // midtones and bands at its threshold; one linear map for everything
    // cannot.
    let src_to_compositing = |primaries: crate::color::ColorPrimaries| {
        crate::color::colorimetry::to_gl_mat3(
            &crate::color::colorimetry::chromaticity_conversion_matrix(
                primaries.chromaticities(),
                crate::color::primaries::SRGB,
            ),
        )
    };
    match image_description {
        Some(description) => {
            let transfer = match description.tf {
                // sRGB in sRGB primaries is what untagged content is, so it
                // shares the untagged path — including being taken to be in
                // the compositing primaries. In a wider gamut it still needs
                // the matrix, so it takes the decode-only branch.
                crate::color::TransferCharacteristics::Srgb
                    if description.primaries == crate::color::ColorPrimaries::Srgb =>
                {
                    0.0
                }
                crate::color::TransferCharacteristics::Srgb => 3.0,
                crate::color::TransferCharacteristics::St2084Pq => 1.0,
                crate::color::TransferCharacteristics::ExtLinear => 2.0,
            };
            let luminances = description.effective_luminances();
            // MaxCLL, or the declared maximum when it is missing or 0
            // ("unknown"); see `ImageDescription::content_peak_nits`.
            let max_nits = description.content_peak_nits();
            // BT.2390 operates on PQ signals, so encode the knee here
            // rather than paying four pow() calls per fragment for values
            // that are constant across the surface.
            let to_pq = |nits: f32| crate::color::colorimetry::pq_inverse_eotf(nits as f64) as f32;
            SurfaceColor {
                scalars: [
                    transfer,
                    luminances.reference,
                    to_pq(luminances.min),
                    to_pq(max_nits),
                    // The content's reference white lands on compositing-space
                    // 1.0, so the target peak is that white times the headroom.
                    to_pq(luminances.reference * target.headroom),
                    target.headroom,
                    target.encode_gamma,
                ],
                src_to_compositing: src_to_compositing(description.primaries),
            }
        }
        None => SurfaceColor {
            scalars: [
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                target.headroom,
                target.encode_gamma,
            ],
            src_to_compositing: src_to_compositing(crate::color::ColorPrimaries::Srgb),
        },
    }
}

/// Whether content with this description needs converting into the
/// compositing space, i.e. is anything but untagged or plain sRGB.
pub fn needs_color_conversion(image_description: Option<crate::color::ImageDescription>) -> bool {
    color_uniforms(image_description).scalars[0] != 0.0
}

fn clipped_uniforms_debug_enabled() -> bool {
    std::env::var_os("SHOJI_CLIPPED_UNIFORMS_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
        || std::env::var_os("SHOJI_GAP_DEBUG")
            .is_some_and(|value| value != "0" && !value.is_empty())
}

impl ClippedSurfaceElement {
    fn align_mask_shared_edges_to_slot(
        mut mask_rect: SnappedLogicalRect,
        mask_rect_precise: PreciseLogicalRect,
        slot_rect: SnappedLogicalRect,
        slot_rect_precise: PreciseLogicalRect,
        output_scale: Scale<f64>,
    ) -> SnappedLogicalRect {
        let epsilon_x = (1.0 / output_scale.x.abs().max(0.0001)) as f32;
        let epsilon_y = (1.0 / output_scale.y.abs().max(0.0001)) as f32;

        let shares_left = (mask_rect_precise.x - slot_rect_precise.x).abs() <= epsilon_x;
        let shares_top = (mask_rect_precise.y - slot_rect_precise.y).abs() <= epsilon_y;
        let shares_right = ((mask_rect_precise.x + mask_rect_precise.width)
            - (slot_rect_precise.x + slot_rect_precise.width))
            .abs()
            <= epsilon_x;
        let shares_bottom = ((mask_rect_precise.y + mask_rect_precise.height)
            - (slot_rect_precise.y + slot_rect_precise.height))
            .abs()
            <= epsilon_y;

        if shares_left {
            mask_rect.x = slot_rect.x;
        }
        if shares_top {
            mask_rect.y = slot_rect.y;
        }
        if shares_right {
            let slot_right = slot_rect.x + slot_rect.width;
            mask_rect.width = (slot_right - mask_rect.x).max(0.0);
        }
        if shares_bottom {
            let slot_bottom = slot_rect.y + slot_rect.height;
            mask_rect.height = (slot_bottom - mask_rect.y).max(0.0);
        }

        mask_rect
    }

    fn program(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, GlesError> {
        if renderer
            .egl_context()
            .user_data()
            .get::<ClippedSurfaceProgram>()
            .is_none()
        {
            let compiled = ClippedSurfaceProgram(renderer.compile_custom_texture_shader(
                include_str!("clipped_surface.frag"),
                &[
                    UniformName::new(
                        "clip_scale",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "slot_origin",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "slot_size",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "mask_origin",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "mask_size",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "corner_radius",
                        smithay::backend::renderer::gles::UniformType::_4f,
                    ),
                    UniformName::new(
                        "rect_bounds_enabled",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "input_to_local",
                        smithay::backend::renderer::gles::UniformType::Matrix3x3,
                    ),
                    UniformName::new(
                        "sample_scale",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_offset",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_snap_axes",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_texels",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_clamp_min",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_clamp_max",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "src_transfer",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_to_compositing",
                        smithay::backend::renderer::gles::UniformType::Matrix3x3,
                    ),
                    UniformName::new(
                        "src_ref_nits",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_pq_lo",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_pq_hi",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "dst_pq_hi",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "dst_headroom",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "encode_gamma",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                ],
            )?);
            renderer
                .egl_context()
                .user_data()
                .insert_if_missing(|| compiled);
        }

        Ok(renderer
            .egl_context()
            .user_data()
            .get::<ClippedSurfaceProgram>()
            .expect("clipped surface shader should be cached")
            .0
            .clone())
    }

    pub fn new(
        renderer: &mut GlesRenderer,
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        output_scale: Scale<f64>,
        clip_scale: Scale<f64>,
        output_origin: Point<i32, Logical>,
        clip: ContentClip,
        forced_geometry: Option<Rectangle<i32, Physical>>,
        debug_label: Option<String>,
        image_description: Option<crate::color::ImageDescription>,
    ) -> Result<Self, GlesError> {
        let program = Self::program(renderer)?;

        let element_geometry = inner.geometry(output_scale);
        // ContentClip callers pass forced_geometry when the compositor has an explicit
        // destination rectangle for the client slot. Draw the union of the actual surface
        // geometry and the forced slot geometry:
        //
        // - if the client is smaller than the slot, the quad expands to cover the missing edge;
        // - if the client is larger than the slot, the quad stays large and the shader clips it.
        //
        // Using forced_geometry directly would scale a stale, too-large client buffer down
        // instead of cropping it during fast TS-managed rect shrink.
        let render_geometry = forced_geometry
            .map(|forced| union_physical_rect(element_geometry, forced))
            .unwrap_or(element_geometry);
        let output_scale_x = output_scale.x.abs().max(0.0001) as f32;
        let output_scale_y = output_scale.y.abs().max(0.0001) as f32;
        // render_geometry.loc is in output-local physical coordinates.
        // clip.rect_precise is in global logical coordinates (derived from the decoration layout
        // which uses space.element_location as origin).
        // To subtract them correctly we must work in the same coordinate space.
        // Adding output_origin converts the output-local logical position to global logical,
        // so that (clip.x - element_rect_precise.x) gives the element-relative clip offset
        // on any output, not just on the primary output whose origin is (0, 0).
        let element_rect_precise = PreciseLogicalRect {
            x: render_geometry.loc.x as f32 / output_scale_x + output_origin.x as f32,
            y: render_geometry.loc.y as f32 / output_scale_y + output_origin.y as f32,
            width: render_geometry.size.w as f32 / output_scale_x,
            height: render_geometry.size.h as f32 / output_scale_y,
        };
        // element_rect_logical uses only width/height (size, not position), so it is not
        // affected by the global/output-local distinction.
        let element_rect_logical = SnappedLogicalRect {
            x: 0.0,
            y: 0.0,
            width: element_rect_precise.width,
            height: element_rect_precise.height,
        };
        let local_clip = Rectangle::new(
            Point::from((
                (clip.rect_precise.x - element_rect_precise.x).round() as i32,
                (clip.rect_precise.y - element_rect_precise.y).round() as i32,
            )),
            clip.rect.size,
        );
        let mut snapped_slot_rect = forced_geometry
            .map(|forced| {
                snapped_physical_rect_in_element_space(forced, render_geometry, output_scale)
            })
            .unwrap_or_else(|| {
                snapped_precise_logical_rect_for_element(
                    clip.rect_precise,
                    element_rect_precise,
                    output_origin,
                    output_scale,
                )
            });
        let snap_rect_with_output_origin = snapped_slot_rect;
        let clip_size_delta_px = (
            ((snapped_slot_rect.width - element_rect_logical.width) * output_scale_x).abs(),
            ((snapped_slot_rect.height - element_rect_logical.height) * output_scale_y).abs(),
        );
        // Only collapse exact matches back to the full draw quad. For forced
        // slots we derive the clip from the physical destination rectangle
        // above, so a 1 px mismatch is a real crop/extend request rather than
        // rounding noise. Expanding it back to the surface is what made
        // forceRectSize leak or leave a moving 1 px seam near client min-size.
        let allowed_clip_delta_px = 0.01;
        if clip_size_delta_px.0 <= allowed_clip_delta_px
            && clip_size_delta_px.1 <= allowed_clip_delta_px
        {
            snapped_slot_rect.x = element_rect_logical.x; // = 0.0: clip starts at element origin
            snapped_slot_rect.y = element_rect_logical.y; // = 0.0
            snapped_slot_rect.width = element_rect_logical.width;
            snapped_slot_rect.height = element_rect_logical.height;
        }
        let snapped_mask_rect = if forced_geometry.is_some() {
            // The slot above is anchored on the root-relative physical
            // geometry, which is independent of the window's global position.
            // Derive the mask from the slot plus the physically rounded
            // mask-to-slot edge deltas so the mask inherits that anchoring.
            // Snapping the mask in output-global space instead (the branch
            // below) makes it flip by ±1px with the window's position phase
            // at fractional scales, so the corner mask trembles against the
            // window while it moves.
            let elem_w_px = (element_rect_precise.width * output_scale_x)
                .round()
                .max(1.0);
            let elem_h_px = (element_rect_precise.height * output_scale_y)
                .round()
                .max(1.0);
            let logical_per_px_x = element_rect_precise.width.max(0.0001) / elem_w_px;
            let logical_per_px_y = element_rect_precise.height.max(0.0001) / elem_h_px;
            let left_px =
                ((clip.mask_rect_precise.x - clip.rect_precise.x) * output_scale_x).round();
            let top_px =
                ((clip.mask_rect_precise.y - clip.rect_precise.y) * output_scale_y).round();
            let right_px = (((clip.mask_rect_precise.x + clip.mask_rect_precise.width)
                - (clip.rect_precise.x + clip.rect_precise.width))
                * output_scale_x)
                .round();
            let bottom_px = (((clip.mask_rect_precise.y + clip.mask_rect_precise.height)
                - (clip.rect_precise.y + clip.rect_precise.height))
                * output_scale_y)
                .round();
            SnappedLogicalRect {
                x: snapped_slot_rect.x + left_px * logical_per_px_x,
                y: snapped_slot_rect.y + top_px * logical_per_px_y,
                width: (snapped_slot_rect.width + (right_px - left_px) * logical_per_px_x).max(0.0),
                height: (snapped_slot_rect.height + (bottom_px - top_px) * logical_per_px_y)
                    .max(0.0),
            }
        } else {
            Self::align_mask_shared_edges_to_slot(
                snapped_precise_logical_rect_for_element(
                    clip.mask_rect_precise,
                    element_rect_precise,
                    output_origin,
                    output_scale,
                ),
                clip.mask_rect_precise,
                snapped_slot_rect,
                clip.rect_precise,
                output_scale,
            )
        };
        let physical_left = (snapped_slot_rect.x * output_scale_x).round() as i32;
        let physical_top = (snapped_slot_rect.y * output_scale_y).round() as i32;
        let physical_right =
            ((snapped_slot_rect.x + snapped_slot_rect.width) * output_scale_x).round() as i32;
        let physical_bottom =
            ((snapped_slot_rect.y + snapped_slot_rect.height) * output_scale_y).round() as i32;
        let physical_clip: Rectangle<i32, Physical> = Rectangle::new(
            Point::from((physical_left, physical_top)),
            (
                (physical_right - physical_left).max(0),
                (physical_bottom - physical_top).max(0),
            )
                .into(),
        );
        // Measured in texels: smithay's buffer size and view are logical,
        // smaller than the buffer by its scale, which would put the texel grid
        // the compensation snaps to (and its pixel count) off the real one.
        let buffer_size = inner.buffer_size();
        let texel_scale = buffer_texel_scale(&inner, buffer_size);
        let buffer_size = Vector2::new(buffer_size.w as f32, buffer_size.h as f32) * texel_scale;
        let view = inner.view();
        let src_loc = Vector2::new(view.src.loc.x as f32, view.src.loc.y as f32) * texel_scale;
        let src_size = Vector2::new(view.src.size.w as f32, view.src.size.h as f32) * texel_scale;
        let sampled_pixels = if src_size.x > 0.0 && src_size.y > 0.0 {
            src_size
        } else {
            Vector2::new(
                element_geometry.size.w as f32,
                element_geometry.size.h as f32,
            )
        };
        let view_dst_pixels = Vector2::new(
            view.dst.w.max(0) as f32 * output_scale_x,
            view.dst.h.max(0) as f32 * output_scale_y,
        );
        // A quad larger than the surface keeps the buffer at the surface's own
        // geometry (see `compute_sample_fit`): the compensation then only
        // corrects the rounding between the buffer and that geometry. Without
        // the fit (a transformed buffer), it projects onto the whole quad so
        // that a quad 1 px larger repeats the last texel rather than blurring.
        let sample_fit = compute_sample_fit(element_geometry, render_geometry, inner.transform());
        let projected_geometry = if sample_fit.enabled {
            element_geometry
        } else {
            render_geometry
        };
        let projected_pixels = Vector2::new(
            projected_geometry.size.w as f32,
            projected_geometry.size.h as f32,
        );
        let sample_uv_compensation = compute_sample_uv_compensation(
            src_loc,
            src_size,
            buffer_size,
            sampled_pixels,
            projected_pixels,
        );
        let sample_mapping = compose_sample_mapping(&sample_uv_compensation, &sample_fit);
        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            tracing::info!(
                debug_label = ?debug_label,
                output_origin = ?output_origin,
                output_scale = ?output_scale,
                clip_scale = ?clip_scale,
                raw_geometry_output = ?element_geometry,
                raw_geometry_clip = ?inner.geometry(clip_scale),
                raw_src = ?inner.src(),
                raw_buffer_size = ?inner.buffer_size(),
                raw_view = ?inner.view(),
                raw_transform = ?inner.transform(),
                clip = ?clip,
                aligned_clip_rect_precise = ?snapped_slot_rect,
                aligned_clip_rect = ?snapped_slot_rect,
                aligned_clip_rect_output_origin = ?snap_rect_with_output_origin,
                aligned_mask_rect = ?snapped_mask_rect,
                element_rect_logical = ?element_rect_logical,
                slot_rect_precise = ?clip.rect_precise,
                mask_rect_precise = ?clip.mask_rect_precise,
                clip_size_delta_px = ?clip_size_delta_px,
                forced_geometry = ?forced_geometry,
                view_dst_pixels = ?view_dst_pixels,
                projected_pixels = ?projected_pixels,
                sample_uv_compensation = ?sample_uv_compensation,
                sample_fit = ?sample_fit,
                sample_mapping = ?sample_mapping,
                render_geometry = ?render_geometry,
                "gap debug clipped surface raw element"
            );
        }

        // Avoid CropRenderElement here.
        //
        // In the SSD client-slot path we observed CropRenderElement intersecting the
        // client geometry one pixel narrower than the intended clip rect, which in
        // turn shifted the source region by one pixel and produced the visible gap on
        // the right edge. Keeping clipping in the shader preserves the original
        // surface geometry and lets the rounded-rect clip operate on the same snapped
        // coordinates as the decoration pass.
        let inner = ClippedSurfaceInner::Mapped(inner);

        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            match &inner {
                ClippedSurfaceInner::Mapped(mapped) => {
                    tracing::info!(
                        local_clip = ?local_clip,
                        physical_clip = ?physical_clip,
                        render_geometry = ?render_geometry,
                        output_origin = ?output_origin,
                        output_scale = ?output_scale,
                        clip_scale = ?clip_scale,
                        mapped_geometry = ?mapped.geometry(output_scale),
                        element_geometry = ?render_geometry,
                        mapped_src = ?mapped.src(),
                        slot_rect = ?clip.rect,
                        slot_rect_precise = ?clip.rect_precise,
                        mask_rect = ?clip.mask_rect,
                        mask_rect_precise = ?clip.mask_rect_precise,
                        corner_radius = ?clip.corner_radii_precise,
                        "gap debug clipped surface mapped crop"
                    );
                }
            }
        }

        // Resolve the surface's color-management tag into shader uniforms once,
        // here, rather than per-fragment. `src_transfer == 0.0` is the untagged
        // path and makes the shader skip the conversion, so sRGB clients are
        // byte-identical to before.
        let color = color_uniforms(image_description);

        Ok(Self {
            inner,
            geometry: render_geometry,
            program,
            debug_label,
            slot_rect: snapped_slot_rect,
            mask_rect: snapped_mask_rect,
            corner_radius: {
                let scale_x = clip_scale.x.abs().max(0.0001) as f32;
                clip.corner_radii_precise
                    .map(|radius| ((radius * scale_x).round() / scale_x).max(0.0))
            },
            rect_bounds_enabled: 1.0,
            output_scale: output_scale.x as f32,
            clip_scale: clip_scale.x as f32,
            sample_mapping,
            sample_fit: sample_fit.enabled,
            color,
        })
    }

    /// The color-management conversion alone, for a tagged surface that is not
    /// clipped: an untransformed root surface with no ancestor clip, or a
    /// subsurface. Nothing is cropped — the slot and mask cover the whole
    /// element with square corners — so it draws like the raw surface element
    /// apart from the conversion.
    pub fn color_only(
        renderer: &mut GlesRenderer,
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        output_scale: Scale<f64>,
        image_description: crate::color::ImageDescription,
    ) -> Result<Self, GlesError> {
        let program = Self::program(renderer)?;
        let geometry = inner.geometry(output_scale);
        let output_scale = output_scale.x.abs().max(0.0001) as f32;
        let whole_element = SnappedLogicalRect {
            x: 0.0,
            y: 0.0,
            width: geometry.size.w as f32 / output_scale,
            height: geometry.size.h as f32 / output_scale,
        };
        let color = color_uniforms(Some(image_description));
        Ok(Self {
            inner: ClippedSurfaceInner::Mapped(inner),
            geometry,
            program,
            debug_label: None,
            slot_rect: whole_element,
            mask_rect: whole_element,
            corner_radius: [0.0; 4],
            rect_bounds_enabled: 0.0,
            output_scale,
            clip_scale: output_scale,
            sample_mapping: SampleMapping::IDENTITY,
            sample_fit: false,
            color,
        })
    }

    pub fn debug_label(&self) -> Option<&str> {
        self.debug_label.as_deref()
    }

    fn uniforms(&self) -> Vec<Uniform<'static>> {
        let (slot_origin, slot_size, mask_origin, mask_size, corner_radius, input_to_local_array) =
            match &self.inner {
                ClippedSurfaceInner::Mapped(inner) => {
                    let element_geometry = self.geometry;
                    let element_size = Vector2::new(
                        element_geometry.size.w as f32 / self.output_scale.max(0.0001),
                        element_geometry.size.h as f32 / self.output_scale.max(0.0001),
                    );

                    let slot_origin = Vector2::new(self.slot_rect.x, self.slot_rect.y);
                    let slot_size = Vector2::new(self.slot_rect.width, self.slot_rect.height);
                    let mask_origin = Vector2::new(self.mask_rect.x, self.mask_rect.y);
                    let mask_size = Vector2::new(self.mask_rect.width, self.mask_rect.height);

                    let buffer_size = inner.buffer_size();
                    let buffer_size = Vector2::new(buffer_size.w as f32, buffer_size.h as f32);

                    let view = inner.view();
                    let src_loc = Vector2::new(view.src.loc.x as f32, view.src.loc.y as f32);
                    let src_size = Vector2::new(view.src.size.w as f32, view.src.size.h as f32);

                    let transform = match inner.transform() {
                        Transform::_90 => Transform::_270,
                        Transform::_270 => Transform::_90,
                        other => other,
                    };

                    // smithay's Transform::matrix() returns a glam Affine2 since
                    // the cgmath -> glam migration; expand it back into the 3x3
                    // homogeneous cgmath matrix this clip pipeline works in.
                    let tm = transform.matrix();
                    let transform_matrix = Matrix3::from_translation(Vector2::new(0.5, 0.5))
                        * Matrix3::from_cols(
                            Vector3::new(tm.x_axis.x, tm.x_axis.y, 0.0),
                            Vector3::new(tm.y_axis.x, tm.y_axis.y, 0.0),
                            Vector3::new(tm.z_axis.x, tm.z_axis.y, 1.0),
                        )
                        * Matrix3::from_translation(Vector2::new(-0.5, -0.5));

                    let input_to_local = transform_matrix
                        * Matrix3::from_nonuniform_scale(element_size.x, element_size.y)
                        * Matrix3::from_nonuniform_scale(
                            buffer_size.x / src_size.x,
                            buffer_size.y / src_size.y,
                        )
                        * Matrix3::from_translation(-src_loc.div_element_wise(buffer_size));

                    (
                        slot_origin,
                        slot_size,
                        mask_origin,
                        mask_size,
                        self.corner_radius,
                        [
                            input_to_local.x.x,
                            input_to_local.x.y,
                            input_to_local.x.z,
                            input_to_local.y.x,
                            input_to_local.y.y,
                            input_to_local.y.z,
                            input_to_local.z.x,
                            input_to_local.z.y,
                            input_to_local.z.z,
                        ],
                    )
                }
            };

        if clipped_uniforms_debug_enabled() {
            let map_uv = |u: f32, v: f32| {
                let mapped = Matrix3::from_cols(
                    Vector3::new(
                        input_to_local_array[0],
                        input_to_local_array[1],
                        input_to_local_array[2],
                    ),
                    Vector3::new(
                        input_to_local_array[3],
                        input_to_local_array[4],
                        input_to_local_array[5],
                    ),
                    Vector3::new(
                        input_to_local_array[6],
                        input_to_local_array[7],
                        input_to_local_array[8],
                    ),
                ) * Vector3::new(u, v, 1.0);

                [mapped.x, mapped.y]
            };

            tracing::info!(
                debug_label = self.debug_label(),
                geometry = ?self.geometry,
                slot_rect = ?self.slot_rect,
                slot_origin = ?[slot_origin.x, slot_origin.y],
                slot_size = ?[slot_size.x, slot_size.y],
                mask_rect = ?self.mask_rect,
                mask_origin = ?[mask_origin.x, mask_origin.y],
                mask_size = ?[mask_size.x, mask_size.y],
                corner_radius = ?corner_radius,
                input_to_local = ?input_to_local_array,
                sample_mapping = ?self.sample_mapping,
                clip_coords_at_uv_00 = ?map_uv(0.0, 0.0),
                clip_coords_at_uv_10 = ?map_uv(1.0, 0.0),
                clip_coords_at_uv_01 = ?map_uv(0.0, 1.0),
                clip_coords_at_uv_11 = ?map_uv(1.0, 1.0),
                "clipped surface uniforms"
            );
        }

        vec![
            Uniform::new("clip_scale", self.clip_scale),
            Uniform::new("slot_origin", [slot_origin.x, slot_origin.y]),
            Uniform::new("slot_size", [slot_size.x, slot_size.y]),
            Uniform::new("mask_origin", [mask_origin.x, mask_origin.y]),
            Uniform::new("mask_size", [mask_size.x, mask_size.y]),
            Uniform::new("corner_radius", corner_radius),
            Uniform::new("rect_bounds_enabled", self.rect_bounds_enabled),
            Uniform::new(
                "input_to_local",
                smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
                    matrices: vec![input_to_local_array],
                    transpose: false,
                },
            ),
            Uniform::new("sample_scale", self.sample_mapping.scale),
            Uniform::new("sample_offset", self.sample_mapping.offset),
            Uniform::new("sample_snap_axes", self.sample_mapping.snap_axes),
            Uniform::new("sample_texels", self.sample_mapping.texels),
            Uniform::new("sample_clamp_min", self.sample_mapping.clamp_min),
            Uniform::new("sample_clamp_max", self.sample_mapping.clamp_max),
        ]
        .into_iter()
        .chain(
            COLOR_UNIFORM_NAMES
                .iter()
                .zip(self.color.scalars)
                .map(|(name, value)| Uniform::new(*name, value)),
        )
        .chain([Uniform::new(
            "src_to_compositing",
            smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
                matrices: vec![self.color.src_to_compositing],
                transpose: false,
            },
        )])
        .collect()
    }
}

impl Element for ClippedSurfaceElement {
    fn id(&self) -> &Id {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.current_commit(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let _ = scale;
        self.geometry
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.src(),
        }
    }

    fn transform(&self) -> Transform {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.transform(),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        // The surface's damage is relative to the surface; this element can start
        // before it when it also covers the client's slot.
        let damage = match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => fitted_damage(
                inner.damage_since(scale, commit),
                inner.geometry(scale),
                self.geometry,
                self.sample_fit,
            ),
        };

        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            match &self.inner {
                ClippedSurfaceInner::Mapped(inner) => {
                    tracing::info!(
                        scale = ?scale,
                        commit = ?commit,
                        geometry = ?self.geometry,
                        inner_geometry = ?inner.geometry(scale),
                        damage = ?damage,
                        "gap debug clipped surface mapped damage"
                    );
                }
            }
        }

        damage
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.kind(),
        }
    }
}

impl RenderElement<GlesRenderer> for ClippedSurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), GlesError> {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => {
                let uniforms = self.uniforms();
                if std::env::var_os("SHOJI_GAP_DEBUG")
                    .is_some_and(|value| value != "0" && !value.is_empty())
                {
                    let view = inner.view();
                    let view_dst_pixels = (
                        view.dst.w.max(0) as f64 * self.output_scale as f64,
                        view.dst.h.max(0) as f64 * self.output_scale as f64,
                    );
                    let src_scale = (
                        dst.size.w as f64 / src.size.w.max(1.0),
                        dst.size.h as f64 / src.size.h.max(1.0),
                    );
                    let dst_vs_view = (
                        dst.size.w as f64 - view_dst_pixels.0,
                        dst.size.h as f64 - view_dst_pixels.1,
                    );
                    tracing::info!(
                        debug_label = self.debug_label(),
                        src = ?src,
                        dst = ?dst,
                        element_geometry = ?self.geometry,
                        inner_geometry = ?inner.geometry(Scale::from((1.0, 1.0))),
                        inner_src = ?inner.src(),
                        inner_view = ?view,
                        inner_transform = ?inner.transform(),
                        inner_alpha = inner.alpha(),
                        inner_kind = ?inner.kind(),
                        src_scale = ?src_scale,
                        view_dst_pixels = ?view_dst_pixels,
                        dst_minus_view_dst = ?dst_vs_view,
                        damage = ?damage,
                        opaque_regions = ?opaque_regions,
                        uniform_count = uniforms.len(),
                        "gap debug clipped surface draw begin"
                    );
                }
                frame.override_default_tex_program(self.program.clone(), uniforms);
                let result = RenderElement::<GlesRenderer>::draw(
                    inner,
                    frame,
                    src,
                    dst,
                    damage,
                    opaque_regions,
                    cache,
                );
                frame.clear_tex_program_override();
                if std::env::var_os("SHOJI_GAP_DEBUG")
                    .is_some_and(|value| value != "0" && !value.is_empty())
                {
                    tracing::info!(
                        debug_label = self.debug_label(),
                        src = ?src,
                        dst = ?dst,
                        result = ?result.as_ref().map(|_| ()),
                        "gap debug clipped surface draw end"
                    );
                }
                result
            }
        }
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SampleFit, SampleMapping, SampleUvCompensation, color_uniforms, compose_sample_mapping,
        compute_sample_fit, compute_sample_uv_compensation, fitted_damage, union_physical_rect,
    };
    use cgmath::Vector2;
    use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Transform};

    use crate::backend::visual::{
        PreciseLogicalRect, snapped_precise_logical_rect_for_element,
        snapped_precise_logical_rect_in_element_space,
    };

    #[test]
    fn leaves_matching_projection_unchanged() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
        );

        assert!(!compensation.enabled);
        assert_eq!(compensation.adjusted_uv_br, compensation.uv_br);
    }

    #[test]
    fn expands_sampling_when_projection_is_one_pixel_wider() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2647.0, 1586.0),
        );

        assert!(compensation.enabled);
        assert!(compensation.adjusted_uv_br[0] > compensation.uv_br[0]);
        assert_eq!(compensation.adjusted_uv_br[1], compensation.uv_br[1]);
    }

    #[test]
    fn shrinks_sampling_when_projection_is_one_pixel_shorter() {
        // projected_y < sampled_y by 1 px. Snap should activate and
        // adjusted_uv_br[1] should be BELOW uv_br[1] so that each output row
        // N lands cleanly on texel N (and the extra source texel falls off
        // the right edge). Expanding instead would make nearest-neighbor drop
        // a row in the middle — the kitty resize artifact.
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 795.0),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 1.0]);
        assert_eq!(compensation.adjusted_uv_br[0], compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] < compensation.uv_br[1]);
    }

    #[test]
    fn shrinks_sampling_for_fractional_projection_undershoot() {
        // projected_x slightly > sampled_x (0.2539, below min 0.5): no snap.
        // projected_y < sampled_y by 0.7441: snap activates, adjusted_uv_br[1]
        // shrinks so nearest-neighbor maps 1:1 instead of dropping a row.
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.2539, 1062.2559),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 1.0]);
        assert_eq!(compensation.adjusted_uv_br[0], compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] < compensation.uv_br[1]);
    }

    #[test]
    fn compensates_when_source_texels_are_one_pixel_shorter_on_both_axes() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1920.0, 1200.0),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [1.0, 1.0]);
        assert!(compensation.adjusted_uv_br[0] > compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] > compensation.uv_br[1]);
    }

    #[test]
    fn no_fit_when_the_quad_is_the_surface() {
        let geometry = Rectangle::<i32, Physical>::new(Point::from((10, 20)), (800, 600).into());
        let fit = compute_sample_fit(geometry, geometry, Transform::Normal);

        assert!(!fit.enabled);
        assert_eq!(fit.scale, [1.0, 1.0]);
        assert_eq!(fit.offset, [0.0, 0.0]);
    }

    #[test]
    fn a_grown_slot_keeps_the_buffer_at_its_size() {
        // The slot grew to 1000x750 before the client drew more than 800x600:
        // the buffer covers the top left 0.8 x 0.8 of the quad, not all of it.
        let element = Rectangle::<i32, Physical>::new(Point::from((10, 20)), (800, 600).into());
        let slot = Rectangle::<i32, Physical>::new(Point::from((10, 20)), (1000, 750).into());
        let drawn = union_physical_rect(element, slot);
        let fit = compute_sample_fit(element, drawn, Transform::Normal);

        assert!(fit.enabled);
        assert_eq!(fit.scale, [1.25, 1.25]);
        assert_eq!(fit.offset, [0.0, 0.0]);
        let buffer_at = |quad: f32, axis: usize| quad * fit.scale[axis] - fit.offset[axis];
        assert!((buffer_at(0.8, 0) - 1.0).abs() < 1e-6);
        assert!((buffer_at(0.8, 1) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_slot_grown_up_and_left_offsets_the_buffer() {
        // Resized from the top left edge: the slot starts 200 px before the surface.
        let element = Rectangle::<i32, Physical>::new(Point::from((200, 100)), (800, 600).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 700).into());
        let fit = compute_sample_fit(element, drawn, Transform::Normal);

        assert!(fit.enabled);
        let buffer_at = |quad: f32, axis: usize| quad * fit.scale[axis] - fit.offset[axis];
        assert!(buffer_at(0.2, 0).abs() < 1e-6);
        assert!((buffer_at(1.0, 0) - 1.0).abs() < 1e-6);
        assert!(buffer_at(100.0 / 700.0, 1).abs() < 1e-6);
    }

    #[test]
    fn a_transformed_buffer_is_not_fitted() {
        let element = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (800, 600).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 750).into());

        assert!(!compute_sample_fit(element, drawn, Transform::_90).enabled);
    }

    /// GLSL `clamp`, which unlike `f64::clamp` takes a min above the max.
    fn glsl_clamp(value: f64, low: f64, high: f64) -> f64 {
        value.max(low).min(high)
    }

    /// The shader before the two corrections became one map: the fit, then
    /// the compensation with its snap and clamp, then the fit's clamp.
    fn legacy_sample(
        v: f64,
        axis: usize,
        compensation: &SampleUvCompensation,
        fit: &SampleFit,
    ) -> f64 {
        let tl = f64::from(compensation.uv_tl[axis]);
        let br = f64::from(compensation.uv_br[axis]);
        let range = (br - tl).max(0.000001);
        let mut sample = v;
        if fit.enabled {
            let quad = (v - tl) / range;
            let fitted = quad * f64::from(fit.scale[axis]) - f64::from(fit.offset[axis]);
            sample = tl + (br - tl) * fitted;
        }
        let texels = f64::from(compensation.buffer_size[axis]).max(1.0);
        let texel = 1.0 / texels;
        if compensation.enabled {
            let range_coords = (sample - tl) / range;
            let adjusted = f64::from(compensation.adjusted_uv_br[axis]);
            sample = tl + (adjusted - tl) * range_coords;
            let index = glsl_clamp((sample * texels).floor(), 0.0, texels - 1.0);
            let snapped = (index + 0.5) * texel;
            let snap = f64::from(compensation.snap_axes[axis]).clamp(0.0, 1.0);
            sample += (snapped - sample) * snap;
            let low = texel * 0.5 * snap;
            let high = 1.0 + (br - texel * 0.5 - 1.0) * snap;
            sample = glsl_clamp(sample, low, high);
        }
        if fit.enabled {
            sample = glsl_clamp(sample, tl + texel * 0.5, br - texel * 0.5);
        }
        sample
    }

    /// The shader now, from the uniforms as the GPU gets them.
    fn mapped_sample(v: f64, axis: usize, mapping: &SampleMapping) -> f64 {
        let texels = f64::from(mapping.texels[axis]);
        let mut sample = v * f64::from(mapping.scale[axis]) + f64::from(mapping.offset[axis]);
        let index = glsl_clamp((sample * texels).floor(), 0.0, texels - 1.0);
        let snapped = (index + 0.5) / texels;
        sample += (snapped - sample) * f64::from(mapping.snap_axes[axis]);
        glsl_clamp(
            sample,
            f64::from(mapping.clamp_min[axis]),
            f64::from(mapping.clamp_max[axis]),
        )
    }

    #[test]
    fn the_one_map_samples_as_the_two_corrections_did() {
        let mut compared = 0usize;
        let mut snapped_cases = 0usize;
        let mut fitted_cases = 0usize;
        for surface in [640, 999, 1500, 1919] {
            for texel_delta in [-300, -2, -1, 0, 1, 2, 3, 300] {
                for grown in [0, 1, 2, 57] {
                    for grown_before in [false, true] {
                        for crop in [0.0f32, 7.0] {
                            for tail in [0.0f32, 3.0] {
                                for transform in [Transform::Normal, Transform::_90] {
                                    let element = Rectangle::<i32, Physical>::new(
                                        Point::from((if grown_before { grown } else { 0 }, 0)),
                                        (surface, 10).into(),
                                    );
                                    let drawn = Rectangle::<i32, Physical>::new(
                                        Point::from((0, 0)),
                                        (surface + grown, 10).into(),
                                    );
                                    let fit = compute_sample_fit(element, drawn, transform);
                                    let projected = if fit.enabled { element } else { drawn };
                                    let texels = (surface + texel_delta) as f32;
                                    let compensation = compute_sample_uv_compensation(
                                        Vector2::new(crop, 0.0),
                                        Vector2::new(texels, 10.0),
                                        Vector2::new(texels + crop + tail, 10.0),
                                        Vector2::new(texels, 10.0),
                                        Vector2::new(
                                            projected.size.w as f32,
                                            projected.size.h as f32,
                                        ),
                                    );
                                    let mapping = compose_sample_mapping(&compensation, &fit);
                                    snapped_cases += usize::from(compensation.snap_axes[0] > 0.5);
                                    fitted_cases += usize::from(fit.enabled);
                                    let tl = f64::from(compensation.uv_tl[0]);
                                    let br = f64::from(compensation.uv_br[0]);
                                    let buffer = f64::from(compensation.buffer_size[0]);
                                    let quad = f64::from(drawn.size.w);
                                    for pixel in 0..drawn.size.w {
                                        let u = (f64::from(pixel) + 0.5) / quad;
                                        let v = tl + u * (br - tl);
                                        let legacy = legacy_sample(v, 0, &compensation, &fit);
                                        let mapped = mapped_sample(v, 0, &mapping);
                                        assert!(
                                            ((legacy - mapped) * buffer).abs() < 1e-3,
                                            "surface {surface} texels {texels} grown {grown} \
                                             before {grown_before} crop {crop} tail {tail} \
                                             {transform:?} pixel {pixel}: legacy texel {} \
                                             mapped texel {}",
                                            legacy * buffer,
                                            mapped * buffer,
                                        );
                                        compared += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // The grid reaches every branch: snapped, fitted, and neither.
        assert!(compared > 1_000_000);
        assert!(snapped_cases > 0);
        assert!(fitted_cases > 0);
    }

    #[test]
    fn a_scale_2_buffer_clamps_half_a_real_texel_in() {
        // 800 logical px measured in texels at scale 2: 1600. Half a logical
        // pixel would clamp a whole texel in and blend the outermost two.
        let element = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1600, 1200).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (2000, 1500).into());
        let fit = compute_sample_fit(element, drawn, Transform::Normal);
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1600.0, 1200.0),
        );
        let mapping = compose_sample_mapping(&compensation, &fit);

        assert_eq!(mapping.clamp_min, [0.5 / 1600.0, 0.5 / 1200.0]);
        assert_eq!(mapping.clamp_max, [1.0 - 0.5 / 1600.0, 1.0 - 0.5 / 1200.0]);
    }

    #[test]
    fn a_scale_2_buffer_a_pixel_off_snaps_to_its_texels() {
        // At scale 2 the texel count, not the logical width, meets the pixels:
        // 1600 texels on 1601 px repeat the last texel rather than resample.
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1600.0, 1200.0),
            Vector2::new(1601.0, 1200.0),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [1.0, 0.0]);
        assert_eq!(compensation.buffer_size, [1600.0, 1200.0]);
    }

    #[test]
    fn the_identity_map_leaves_coordinates_alone() {
        let mapping = SampleMapping::IDENTITY;
        for v in [0.0, 0.25, 0.999, -0.5, 1.5] {
            assert_eq!(mapped_sample(v, 0, &mapping), v);
        }
    }

    #[test]
    fn damage_on_the_surface_moves_into_the_quad() {
        // Grown up and left: the surface starts 200 x 100 px into the quad.
        let element = Rectangle::<i32, Physical>::new(Point::from((200, 100)), (800, 600).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 700).into());
        let inside = Rectangle::<i32, Physical>::new(Point::from((10, 20)), (30, 40).into());

        let damage = fitted_damage([inside], element, drawn, true);

        assert_eq!(
            damage.to_vec(),
            vec![Rectangle::new(Point::from((210, 120)), (30, 40).into())]
        );
    }

    #[test]
    fn damage_on_an_edge_reaches_the_fill_beyond_it() {
        let element = Rectangle::<i32, Physical>::new(Point::from((200, 100)), (800, 600).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1100, 800).into());
        // The top left corner and the bottom right corner of the surface.
        let top_left = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (50, 50).into());
        let bottom_right =
            Rectangle::<i32, Physical>::new(Point::from((750, 550)), (50, 50).into());

        let damage = fitted_damage([top_left, bottom_right], element, drawn, true);

        assert_eq!(
            damage.to_vec(),
            vec![
                Rectangle::new(Point::from((0, 0)), (250, 150).into()),
                Rectangle::new(Point::from((950, 650)), (150, 150).into()),
            ]
        );
    }

    #[test]
    fn without_the_fit_damage_is_only_moved() {
        // A transformed buffer is stretched over the quad, not fitted: no fill.
        let element = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (800, 600).into());
        let drawn = Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 750).into());
        let edge = Rectangle::<i32, Physical>::new(Point::from((750, 0)), (50, 50).into());

        let damage = fitted_damage([edge], element, drawn, false);

        assert_eq!(damage.to_vec(), vec![edge]);
    }

    #[test]
    fn leaves_intentional_large_scaling_mismatch_unchanged() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(800.0, 600.0),
        );

        assert!(!compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 0.0]);
        assert_eq!(compensation.adjusted_uv_br, compensation.uv_br);
    }

    #[test]
    fn output_origin_aware_snap_rect_avoids_false_client_gap() {
        let output_scale = Scale::from((1.25, 1.25));
        let output_origin = Point::<i32, Logical>::from((1537, 0));
        let element_geometry =
            Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 750).into());
        let element_rect = PreciseLogicalRect {
            x: element_geometry.loc.x as f32 / output_scale.x as f32 + output_origin.x as f32,
            y: element_geometry.loc.y as f32 / output_scale.y as f32 + output_origin.y as f32,
            width: element_geometry.size.w as f32 / output_scale.x as f32,
            height: element_geometry.size.h as f32 / output_scale.y as f32,
        };
        let clip_rect = PreciseLogicalRect {
            x: 1537.32,
            y: 0.0,
            width: 799.36,
            height: 600.0,
        };

        let snapped_with_output_origin = snapped_precise_logical_rect_for_element(
            clip_rect,
            element_rect,
            output_origin,
            output_scale,
        );
        let snapped_with_absolute_global =
            snapped_precise_logical_rect_in_element_space(clip_rect, element_rect, output_scale);

        assert_eq!(snapped_with_output_origin.x, 0.0);
        assert_eq!(snapped_with_output_origin.y, 0.0);
        assert_eq!(snapped_with_output_origin.width, 800.0);
        assert_eq!(snapped_with_output_origin.height, 600.0);
        assert_eq!(snapped_with_absolute_global.x, 0.8);
        assert_eq!(snapped_with_absolute_global.y, 0.0);
        assert_eq!(snapped_with_absolute_global.width, 799.2);
        assert_eq!(snapped_with_absolute_global.height, 600.0);
    }

    /// Tagged content becomes sRGB-relative values on every target, so the
    /// native-gamut stretch reaches it as it reaches untagged windows.
    #[test]
    fn tagged_content_is_converted_to_srgb_relative_values_on_every_target() {
        use crate::color::colorimetry::{chromaticity_conversion_matrix, to_gl_mat3};
        use crate::color::primaries::{BT2020, Chromaticity, PrimariesChromaticities, SRGB};

        let pq_bt2020 = crate::color::ImageDescription {
            primaries: crate::color::ColorPrimaries::Bt2020,
            tf: crate::color::TransferCharacteristics::St2084Pq,
            luminances: None,
            max_cll: None,
            max_fall: None,
            target_luminance: None,
        };
        let expected = to_gl_mat3(&chromaticity_conversion_matrix(BT2020, SRGB));
        let native = PrimariesChromaticities {
            red: Chromaticity {
                x: 0.6826,
                y: 0.3164,
            },
            green: Chromaticity {
                x: 0.2451,
                y: 0.7139,
            },
            blue: Chromaticity {
                x: 0.1396,
                y: 0.0439,
            },
            white: Chromaticity {
                x: 0.3125,
                y: 0.3291,
            },
        };
        for primaries in [SRGB, native] {
            let _target =
                crate::color::RenderColorTargetGuard::new(crate::color::RenderColorTarget {
                    headroom: 3.0,
                    encode_gamma: 2.2,
                    primaries,
                });
            assert_eq!(color_uniforms(Some(pq_bt2020)).src_to_compositing, expected);
        }
    }
}
