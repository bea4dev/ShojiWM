use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        gles::{GlesError, GlesFrame, GlesRenderer},
        utils::{CommitCounter, DamageBag, DamageSet, DamageSnapshot, OpaqueRegions},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale},
};

use super::composition::CompositionNode;
use crate::ssd::LogicalRect;

/// Areas (global logical pixels) the next frame repaints although no drawn
/// element reports a change there, such as decoration updates.
///
/// Most belong to one window. An output draws everything at its place, so
/// only the areas matter there. A render texture of a composition draws some
/// windows, wherever it likes: it repaints for those windows only.
#[derive(Debug, Clone, Default)]
pub struct PendingDamage {
    entries: Vec<(Option<std::sync::Arc<str>>, LogicalRect)>,
}

impl PendingDamage {
    /// An area nobody owns, such as a whole output. Render textures repaint
    /// completely for it.
    pub fn add(&mut self, rect: LogicalRect) {
        self.entries.push((None, rect));
    }

    /// An area of window `window_id`.
    pub fn add_window(&mut self, window_id: &str, rect: LogicalRect) {
        self.extend_window(window_id, [rect]);
    }

    pub fn extend_window(&mut self, window_id: &str, rects: impl IntoIterator<Item = LogicalRect>) {
        // One window's areas come in a row.
        let mut owner = self
            .entries
            .last()
            .and_then(|(owner, _)| owner.clone())
            .filter(|owner| **owner == *window_id);
        for rect in rects {
            let owner = owner.get_or_insert_with(|| window_id.into()).clone();
            self.entries.push((Some(owner), rect));
        }
    }

    pub fn rects(&self) -> impl Iterator<Item = LogicalRect> + '_ {
        self.entries.iter().map(|(_, rect)| *rect)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[derive(Debug, Clone)]
pub struct DamageOnlyElement {
    id: Id,
    rect: Rectangle<i32, Logical>,
    recorded: Option<(Rectangle<i32, Physical>, DamageSnapshot<i32, Physical>)>,
}

/// Damage inside an area that is on screen for longer than one frame. Unlike
/// a [`DamageOnlyElement`] made for a frame, every output or capture that
/// shows its element repaints what was recorded since its own last frame.
#[derive(Debug)]
pub struct RecordedDamage {
    id: Id,
    damage: DamageBag<i32, Physical>,
}

impl Default for RecordedDamage {
    fn default() -> Self {
        Self {
            id: Id::new(),
            damage: DamageBag::default(),
        }
    }
}

impl RecordedDamage {
    /// Records `rects`, relative to the area.
    pub fn add(&mut self, rects: impl IntoIterator<Item = Rectangle<i32, Physical>>) {
        self.damage.add(rects);
    }

    /// The element for this frame, with the area at `geometry`.
    pub fn element(&self, geometry: Rectangle<i32, Physical>) -> DamageOnlyElement {
        DamageOnlyElement {
            id: self.id.clone(),
            rect: Rectangle::from_size((geometry.size.w, geometry.size.h).into()),
            recorded: Some((geometry, self.damage.snapshot())),
        }
    }
}

impl DamageOnlyElement {
    pub fn new(rect: Rectangle<i32, Logical>) -> Self {
        Self {
            id: Id::new(),
            rect,
            recorded: None,
        }
    }
}

impl Element for DamageOnlyElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.recorded
            .as_ref()
            .map(|(_, damage)| damage.current_commit())
            .unwrap_or_default()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(
            self.rect
                .size
                .to_f64()
                .to_buffer(1.0, smithay::utils::Transform::Normal),
        )
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match &self.recorded {
            Some((geometry, _)) => *geometry,
            None => self.rect.to_physical_precise_round(scale),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        let area = Rectangle::from_size(self.geometry(scale).size);
        let damage = match &self.recorded {
            Some((_, damage)) => damage.damage_since(commit),
            None if commit == Some(self.current_commit()) => Some(DamageSet::default()),
            None => None,
        };
        damage.map_or_else(
            || DamageSet::from_slice(&[area]),
            |damage| {
                damage
                    .into_iter()
                    .filter_map(|rect| rect.intersection(area))
                    .collect()
            },
        )
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        0.0
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for DamageOnlyElement {
    fn draw(
        &self,
        _frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), GlesError> {
        Ok(())
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

pub fn elements_for_output(
    rects: impl IntoIterator<Item = LogicalRect>,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<DamageOnlyElement> {
    rects
        .into_iter()
        .filter_map(|rect| {
            let left = rect.x.max(output_geo.loc.x);
            let top = rect.y.max(output_geo.loc.y);
            let right = (rect.x + rect.width).min(output_geo.loc.x + output_geo.size.w);
            let bottom = (rect.y + rect.height).min(output_geo.loc.y + output_geo.size.h);
            (right > left && bottom > top).then(|| {
                DamageOnlyElement::new(Rectangle::new(
                    Point::from((left - output_geo.loc.x, top - output_geo.loc.y)),
                    (right - left, bottom - top).into(),
                ))
            })
        })
        .collect()
}

/// The part of `damage` a render texture showing `nodes` repaints. `geo` is
/// the texture's place in the global space before the offset of each
/// `<Windows>` node.
pub fn elements_for_texture(
    damage: &PendingDamage,
    nodes: &[CompositionNode],
    geo: Rectangle<i32, Logical>,
) -> Vec<DamageOnlyElement> {
    if damage.entries.iter().any(|(owner, _)| owner.is_none()) {
        return vec![DamageOnlyElement::new(Rectangle::from_size(geo.size))];
    }
    let mut elements = Vec::new();
    for node in nodes {
        let CompositionNode::Windows {
            windows,
            offset_x,
            offset_y,
        } = node
        else {
            continue;
        };
        let mut rects: Vec<LogicalRect> = Vec::new();
        for (owner, rect) in &damage.entries {
            let shown = windows.as_ref().is_none_or(|ids| {
                owner
                    .as_ref()
                    .is_some_and(|owner| ids.iter().any(|id| **id == **owner))
            });
            if shown && !rects.contains(rect) {
                rects.push(*rect);
            }
        }
        let shown_from = geo.loc - Point::from((*offset_x, *offset_y));
        elements.extend(elements_for_output(
            rects,
            Rectangle::new(shown_from, geo.size),
        ));
    }
    elements
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalRect {
        LogicalRect::new(x, y, width, height)
    }

    fn windows(ids: Option<&[&str]>, offset_x: i32, offset_y: i32) -> CompositionNode {
        CompositionNode::Windows {
            windows: ids.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
            offset_x,
            offset_y,
        }
    }

    fn areas(
        damage: &PendingDamage,
        nodes: &[CompositionNode],
        geo: Rectangle<i32, Logical>,
    ) -> Vec<(i32, i32, i32, i32)> {
        elements_for_texture(damage, nodes, geo)
            .iter()
            .map(|element| {
                let rect = element.rect;
                (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h)
            })
            .collect()
    }

    /// The window switcher: one texture per window, framed with a margin.
    #[test]
    fn a_texture_repaints_only_for_the_windows_it_shows() {
        let mut damage = PendingDamage::default();
        damage.add_window("a", rect(2100, 200, 400, 300));
        damage.add_window("a", rect(2100, 200, 400, 300));
        damage.add_window("b", rect(2500, 200, 50, 20));
        // The output is at x = 2000 and the texture of "a" has a 48 px margin.
        let geo = Rectangle::new((2000, 0).into(), (496, 396).into());
        let offset = |x: i32, y: i32| (2000 - x + 48, 48 - y);
        let (x, y) = offset(2100, 200);
        assert_eq!(
            areas(&damage, &[windows(Some(&["a"]), x, y)], geo),
            [(48, 48, 400, 300)]
        );
        let (x, y) = offset(2500, 200);
        assert_eq!(
            areas(&damage, &[windows(Some(&["b"]), x, y)], geo),
            [(48, 48, 50, 20)]
        );
        assert!(areas(&damage, &[windows(Some(&["c"]), x, y)], geo).is_empty());
        assert!(areas(&damage, &[CompositionNode::LayerPopups], geo).is_empty());
        // The output's own stack shows all of them where they are.
        assert_eq!(
            areas(&damage, &[windows(None, 0, 0)], geo),
            [(100, 200, 396, 196)],
        );
        assert_eq!(damage.rects().count(), 3);
    }

    #[test]
    fn damage_of_no_window_repaints_every_texture() {
        let mut damage = PendingDamage::default();
        damage.add_window("a", rect(0, 0, 10, 10));
        damage.add(rect(0, 0, 1920, 1080));
        // Also beyond the output, which a texture may be larger than.
        let geo = Rectangle::new((0, 0).into(), (2016, 1176).into());
        for nodes in [
            vec![windows(Some(&["b"]), 48, 48)],
            vec![CompositionNode::LayerPopups],
        ] {
            assert_eq!(areas(&damage, &nodes, geo), [(0, 0, 2016, 1176)]);
        }
        damage.clear();
        assert!(damage.is_empty());
        assert!(areas(&damage, &[windows(None, 0, 0)], geo).is_empty());
    }
}
