//! A texture drawn where a composition plan says, to a fraction of a pixel.

use smithay::{
    backend::renderer::{
        ContextId, Renderer,
        element::{Element, Id, RenderElement, UnderlyingStorage},
        gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture, ffi},
        utils::{CommitCounter, DamageSet, DamageSnapshot, OpaqueRegions},
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

/// Where a texture is drawn: whole output pixels, and what part of the texture
/// lies under them.
///
/// Elements cover whole pixels. Rounding the edges of a texture that moves or
/// zooms would make it jump by a pixel and change its size from frame to
/// frame, each texture on its own. So the pixels it touches are drawn, and the
/// texture is sampled shifted by the fraction: `src` may reach past the
/// texture by less than a pixel, where its edge repeats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TexturePlacement {
    pub geometry: Rectangle<i32, Physical>,
    pub src: Rectangle<f64, Buffer>,
}

/// Edges closer than this to a whole pixel are on it (the noise of `f64` math).
const WHOLE_PIXEL: f64 = 1.0 / 256.0;

impl TexturePlacement {
    /// The whole of a `texture`-sized texture over `rect` (physical pixels);
    /// `None` when there is nothing to draw.
    pub fn new(rect: Rectangle<f64, Physical>, texture: Size<i32, Buffer>) -> Option<Self> {
        let snap = |edge: f64| {
            let whole = edge.round();
            if (edge - whole).abs() < WHOLE_PIXEL {
                whole
            } else {
                edge
            }
        };
        // (first pixel, pixels, src start, src length)
        let axis = |start: f64, length: f64, texels: i32| {
            let (low, high) = (snap(start), snap(start + length));
            if high <= low {
                return None;
            }
            let (first, end) = (low.floor(), high.ceil());
            let texels_per_pixel = f64::from(texels) / (high - low);
            Some((
                first as i32,
                (end - first) as i32,
                (first - low) * texels_per_pixel,
                (end - first) * texels_per_pixel,
            ))
        };
        let (x, w, src_x, src_w) = axis(rect.loc.x, rect.size.w, texture.w)?;
        let (y, h, src_y, src_h) = axis(rect.loc.y, rect.size.h, texture.h)?;
        Some(Self {
            geometry: Rectangle::new((x, y).into(), (w, h).into()),
            src: Rectangle::new((src_x, src_y).into(), (src_w, src_h).into()),
        })
    }

    /// The whole texture over whole pixels.
    pub fn whole(geometry: Rectangle<i32, Physical>, texture: Size<i32, Buffer>) -> Self {
        Self {
            geometry,
            src: Rectangle::from_size(texture.to_f64()),
        }
    }

    /// The output pixels, relative to `geometry`, that show `texels`.
    fn pixels(&self, texels: Rectangle<i32, Buffer>) -> Option<Rectangle<i32, Physical>> {
        let axis = |start: i32, length: i32, src: f64, src_length: f64, pixels: i32| {
            let per_texel = f64::from(pixels) / src_length;
            // Filtering spreads a texel over its neighbours.
            let low = (f64::from(start) - 1.0 - src) * per_texel;
            let high = (f64::from(start + length) + 1.0 - src) * per_texel;
            let low = (low.floor() as i32).clamp(0, pixels);
            let high = (high.ceil() as i32).clamp(0, pixels);
            (high > low).then_some((low, high - low))
        };
        let (src, size) = (self.src, self.geometry.size);
        let (x, w) = axis(texels.loc.x, texels.size.w, src.loc.x, src.size.w, size.w)?;
        let (y, h) = axis(texels.loc.y, texels.size.h, src.loc.y, src.size.h, size.h)?;
        Some(Rectangle::new((x, y).into(), (w, h).into()))
    }
}

/// See [`TexturePlacement`].
#[derive(Debug, Clone)]
pub struct ExactTextureElement {
    id: Id,
    context: ContextId<GlesTexture>,
    texture: GlesTexture,
    damage: DamageSnapshot<i32, Buffer>,
    placement: TexturePlacement,
    alpha: f32,
}

impl ExactTextureElement {
    pub fn new(
        renderer: &GlesRenderer,
        id: Id,
        texture: GlesTexture,
        damage: DamageSnapshot<i32, Buffer>,
        placement: TexturePlacement,
        alpha: f32,
    ) -> Self {
        Self {
            id,
            context: renderer.context_id(),
            texture,
            damage,
            placement,
            alpha,
        }
    }
}

impl Element for ExactTextureElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.damage.current_commit()
    }

    fn location(&self, _scale: Scale<f64>) -> Point<i32, Physical> {
        self.placement.geometry.loc
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.placement.geometry
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.placement.src
    }

    fn transform(&self) -> Transform {
        Transform::Normal
    }

    fn damage_since(
        &self,
        _scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self.damage.damage_since(commit) {
            Some(damage) => damage
                .into_iter()
                .filter_map(|texels| self.placement.pixels(texels))
                .collect(),
            None => DamageSet::from_slice(&[Rectangle::from_size(self.placement.geometry.size)]),
        }
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // What the plan rendered may be transparent anywhere.
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }
}

impl RenderElement<GlesRenderer> for ExactTextureElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        use smithay::backend::renderer::Frame;
        if frame.context_id() != self.context {
            tracing::warn!("a composition texture belongs to another renderer");
            return Ok(());
        }
        // `src` may reach past the texture. One that was made to draw into
        // wraps around there unless told otherwise, and would show its
        // opposite edge.
        let texture = self.texture.tex_id();
        frame.with_context(|gl| unsafe {
            gl.BindTexture(ffi::TEXTURE_2D, texture);
            for side in [ffi::TEXTURE_WRAP_S, ffi::TEXTURE_WRAP_T] {
                gl.TexParameteri(ffi::TEXTURE_2D, side, ffi::CLAMP_TO_EDGE as i32);
            }
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        })?;
        frame.render_texture_from_to(
            &self.texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            self.alpha,
            None,
            &[],
        )
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(x: f64, y: f64, w: f64, h: f64) -> TexturePlacement {
        TexturePlacement::new(
            Rectangle::new((x, y).into(), (w, h).into()),
            (200, 100).into(),
        )
        .unwrap()
    }

    #[test]
    fn whole_pixels_show_the_texture_as_it_is() {
        let placement = place(10.0, 20.0 + 1e-9, 200.0, 100.0 - 1e-9);
        assert_eq!(
            placement,
            TexturePlacement::whole(
                Rectangle::new((10, 20).into(), (200, 100).into()),
                (200, 100).into()
            )
        );
    }

    /// Every texel stays where the exact rect puts it, whatever its fraction.
    #[test]
    fn a_fraction_shifts_the_sampling_instead_of_the_size() {
        for step in 0..64 {
            let (x, width) = (30.0 + f64::from(step) / 64.0, 80.0);
            let TexturePlacement { geometry, src } = place(x, 0.0, width, 100.0);
            let pixels_per_texel = f64::from(geometry.size.w) / src.size.w;
            let first_texel = f64::from(geometry.loc.x) - src.loc.x * pixels_per_texel;
            assert!((first_texel - x).abs() < 1e-9, "{x}: {first_texel}");
            assert!((pixels_per_texel - width / 200.0).abs() < 1e-9);
            assert!(f64::from(geometry.loc.x) <= x);
            assert!(f64::from(geometry.loc.x + geometry.size.w) >= x + width);
        }
    }

    #[test]
    fn nothing_to_draw_is_none() {
        let empty = Rectangle::new((5.0, 5.0).into(), (0.0, 10.0).into());
        assert_eq!(TexturePlacement::new(empty, (10, 10).into()), None);
    }

    #[test]
    fn damage_covers_the_pixels_a_texel_reaches() {
        let placement = place(10.5, 0.0, 100.0, 50.0);
        let damage = placement
            .pixels(Rectangle::new((100, 50).into(), (2, 2).into()))
            .unwrap();
        // The texels 99..103 are at 60.0..62.0 on the output, 50.0..52.0 from pixel 10.
        assert_eq!((damage.loc.x, damage.size.w), (50, 2));
        // All of it is all of it, with the pixels its edges only touch.
        assert_eq!(
            placement.pixels(Rectangle::from_size((200, 100).into())),
            Some(Rectangle::from_size(placement.geometry.size))
        );
        assert_eq!(
            placement.pixels(Rectangle::new((400, 0).into(), (5, 5).into())),
            None
        );
    }

    /// The pixels that a texture only partly covers show its own edge, not the
    /// opposite one (OpenGL wraps around unless told otherwise).
    #[test]
    #[ignore = "requires surfaceless EGL; renders only offscreen buffers"]
    fn an_edge_does_not_show_the_opposite_one() {
        use smithay::backend::{
            allocator::Fourcc,
            egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay},
            renderer::{Bind, Color32F, ExportMem, Frame, Offscreen},
        };
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.unwrap();
        let context = EGLContext::new(&display).unwrap();
        let mut renderer = unsafe { GlesRenderer::new(context) }.unwrap();
        let (red, blue) = (
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Color32F::new(0.0, 0.0, 1.0, 1.0),
        );
        // Red, with the last row and the last column blue.
        let mut texture: GlesTexture =
            Offscreen::create_buffer(&mut renderer, Fourcc::Abgr8888, (8, 8).into()).unwrap();
        {
            let mut target = renderer.bind(&mut texture).unwrap();
            let mut frame = renderer
                .render(&mut target, (8, 8).into(), Transform::Normal)
                .unwrap();
            frame
                .clear(blue, &[Rectangle::from_size((8, 8).into())])
                .unwrap();
            frame
                .clear(red, &[Rectangle::from_size((7, 7).into())])
                .unwrap();
            let _ = frame.finish().unwrap();
        }
        // The first pixels are covered by a tenth.
        let placement = TexturePlacement::new(
            Rectangle::new((3.9, 3.9).into(), (8.0, 8.0).into()),
            (8, 8).into(),
        )
        .unwrap();
        let element = ExactTextureElement::new(
            &renderer,
            Id::new(),
            texture,
            DamageSnapshot::empty(),
            placement,
            1.0,
        );
        let mut output: GlesTexture =
            Offscreen::create_buffer(&mut renderer, Fourcc::Abgr8888, (16, 16).into()).unwrap();
        let mut target = renderer.bind(&mut output).unwrap();
        let mut frame = renderer
            .render(&mut target, (16, 16).into(), Transform::Normal)
            .unwrap();
        let geometry = placement.geometry;
        element
            .draw(
                &mut frame,
                placement.src,
                geometry,
                &[Rectangle::from_size(geometry.size)],
                &[],
                None,
            )
            .unwrap();
        let _ = frame.finish().unwrap();
        let mapping = renderer
            .copy_framebuffer(
                &target,
                Rectangle::from_size((16, 16).into()),
                Fourcc::Abgr8888,
            )
            .unwrap();
        let pixels = renderer.map_texture(&mapping).unwrap().to_vec();
        drop(target);
        for (x, y) in [(3, 6), (6, 3), (3, 3)] {
            let at = (y * 16 + x) * 4;
            assert_eq!(pixels[at..at + 4], [255, 0, 0, 255], "pixel {x},{y}");
        }
    }
}
