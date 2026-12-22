//! Region node in the scene graph.

use ultty_protocol::{BorderType, Constraints, Content, RegionId, Semantics, Style};

/// A region in the scene graph.
pub struct Region {
    /// Unique identifier.
    pub id: RegionId,
    /// Parent region (None for root).
    pub parent: Option<RegionId>,
    /// Child regions.
    pub children: Vec<RegionId>,
    /// Layout constraints.
    pub constraints: Constraints,
    /// Computed layout (from Taffy).
    pub computed: ComputedLayout,
    /// Content.
    pub content: Content,
    /// Style.
    pub style: Style,
    /// Arbitrary metadata as key-value pairs.
    pub metadata: Vec<(String, String)>,
    /// Accessibility semantics as the app last set them (`SetSemantics`),
    /// boxed and absent until set: most regions never get any, and the
    /// struct is larger than the rest of the region. Read with
    /// [`Region::semantics`]; [`super::semantics::effective_semantics`]
    /// says what is exposed.
    semantics: Option<Box<Semantics>>,
    /// Whether the region has received `AppendContent`. Text regions that
    /// have are derived as `Log` rather than `Text`.
    pub appended: bool,
    /// Whether a stream (`StreamStart`, no `StreamEnd` yet) is open on the
    /// region: assistive technology is told it is busy (ADR 0021 §3).
    pub streaming: bool,
    /// Dirty flag for rendering.
    pub dirty: bool,
}

/// Computed layout after Taffy processing.
#[derive(Debug, Clone, Copy, Default)]
pub struct ComputedLayout {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub content_x: f32,
    pub content_y: f32,
    pub content_width: f32,
    pub content_height: f32,
}

impl Region {
    /// The box a region with `overflow` other than `Visible` clips its
    /// children to, as `(x, y, width, height)` in its layout's cells
    /// (spec section 5.7).
    ///
    /// A border is drawn in the outermost cells and takes no room in the
    /// layout, so on each edge with one the box stops short of it, by a
    /// cell or by the padding if that is less: children scrolled past the
    /// edge do not cover the border, and those laid out on it are shown.
    pub(crate) fn clip_box(&self) -> (f32, f32, f32, f32) {
        let layout = &self.computed;
        let border = &self.style.border;
        let inset = |drawn: bool, padding: f32| {
            if drawn && border.style != BorderType::None {
                padding.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let edges = &border.edges;
        let left = layout.content_x - layout.x;
        let top = layout.content_y - layout.y;
        let right = layout.width - layout.content_width - left;
        let bottom = layout.height - layout.content_height - top;
        let left = inset(edges.left, left);
        let top = inset(edges.top, top);
        (
            layout.x + left,
            layout.y + top,
            (layout.width - left - inset(edges.right, right)).max(0.0),
            (layout.height - top - inset(edges.bottom, bottom)).max(0.0),
        )
    }

    /// Create a new region.
    pub fn new(id: RegionId) -> Self {
        Self {
            id,
            parent: None,
            children: Vec::new(),
            constraints: Constraints::default(),
            computed: ComputedLayout::default(),
            content: Content::None,
            style: Style::default(),
            metadata: Vec::new(),
            semantics: None,
            appended: false,
            streaming: false,
            dirty: true,
        }
    }

    /// The semantics the app set, or the default (role `Auto`) if none.
    pub fn semantics(&self) -> &Semantics {
        static DEFAULT: std::sync::LazyLock<Semantics> =
            std::sync::LazyLock::new(Semantics::default);
        self.semantics.as_deref().unwrap_or(&DEFAULT)
    }

    /// Replace the semantics; the default is stored as nothing at all.
    pub fn set_semantics(&mut self, semantics: Semantics) {
        self.semantics = (semantics != Semantics::default()).then(|| Box::new(semantics));
    }

    /// Mutable semantics, allocated on first use.
    pub fn semantics_mut(&mut self) -> &mut Semantics {
        self.semantics.get_or_insert_with(Box::default)
    }

    /// Mark this region as dirty.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ultty_protocol::{Color, Content, Style, TextContent};

    #[test]
    fn new_region_has_correct_defaults() {
        let id = RegionId::new(42);
        let region = Region::new(id);

        assert_eq!(region.id, id);
        assert_eq!(region.parent, None);
        assert!(region.children.is_empty());
        assert_eq!(region.content, Content::None);
        assert_eq!(region.style, Style::default());
        assert!(region.metadata.is_empty());
        assert!(region.dirty, "newly created region should be dirty");
    }

    #[test]
    fn region_with_root_id() {
        let region = Region::new(RegionId::ROOT);
        assert_eq!(region.id, RegionId::ROOT);
        assert_eq!(region.id.0, 0);
    }

    #[test]
    fn computed_layout_default_is_zero() {
        let layout = ComputedLayout::default();
        assert_eq!(layout.x, 0.0);
        assert_eq!(layout.y, 0.0);
        assert_eq!(layout.width, 0.0);
        assert_eq!(layout.height, 0.0);
    }

    #[test]
    fn computed_layout_fields() {
        let layout = ComputedLayout {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 50.0,
            content_x: 12.0,
            content_y: 22.0,
            content_width: 96.0,
            content_height: 46.0,
        };
        assert_eq!(layout.x, 10.0);
        assert_eq!(layout.y, 20.0);
        assert_eq!(layout.width, 100.0);
        assert_eq!(layout.height, 50.0);
        assert_eq!(layout.content_x, 12.0);
        assert_eq!(layout.content_y, 22.0);
    }

    #[test]
    fn computed_layout_clone_and_copy() {
        let layout = ComputedLayout {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
            ..Default::default()
        };
        let cloned = layout;
        assert_eq!(cloned.x, layout.x);
        assert_eq!(cloned.width, layout.width);
    }

    #[test]
    fn set_region_content_text() {
        let mut region = Region::new(RegionId::new(1));
        region.content = Content::Text(TextContent::new("hello"));
        match &region.content {
            Content::Text(tc) => assert_eq!(tc.text, "hello"),
            _ => panic!("expected Text content"),
        }
    }

    #[test]
    fn set_region_content_none() {
        let region = Region::new(RegionId::new(1));
        assert_eq!(region.content, Content::None);
    }

    #[test]
    fn set_region_style() {
        let mut region = Region::new(RegionId::new(1));
        let style = Style::new().bold().fg(Color::RED);
        region.style = style.clone();
        assert!(region.style.bold);
        assert_eq!(region.style.fg, Some(Color::RED));
    }

    #[test]
    fn mark_dirty() {
        let mut region = Region::new(RegionId::new(1));
        region.dirty = false;
        region.mark_dirty();
        assert!(region.dirty);
    }

    #[test]
    fn parent_child_fields() {
        let mut region = Region::new(RegionId::new(5));
        region.parent = Some(RegionId::ROOT);
        region.children.push(RegionId::new(10));
        region.children.push(RegionId::new(11));

        assert_eq!(region.parent, Some(RegionId::ROOT));
        assert_eq!(region.children.len(), 2);
        assert_eq!(region.children[0], RegionId::new(10));
        assert_eq!(region.children[1], RegionId::new(11));
    }

    #[test]
    fn computed_layout_on_region() {
        let mut region = Region::new(RegionId::new(1));
        region.computed = ComputedLayout {
            x: 5.0,
            y: 10.0,
            width: 200.0,
            height: 100.0,
            ..Default::default()
        };
        assert_eq!(region.computed.x, 5.0);
        assert_eq!(region.computed.y, 10.0);
        assert_eq!(region.computed.width, 200.0);
        assert_eq!(region.computed.height, 100.0);
    }
}
