//! Per-row cache of the terminal grid's text vertices.
//!
//! Building a row's glyph and decoration quads means shaping, atlas lookups
//! and color resolution for every cell. Most frames change a row or two (an
//! echoed key, a ticking status line), so each draw keeps the vertices it
//! built per row and rebuilds only rows whose inputs changed.
//!
//! A row's vertices are reused only when the row's cells and graphemes
//! equal the ones they were built from, and nothing else they depend on
//! changed. Comparing content rather than trusting dirty flags or version
//! counters keeps this correct across everything that swaps what a screen
//! row shows without the grid noticing: scrolling back through history, the
//! alternate screen, and panes that share one renderer.

use super::{ColorScheme, Vertex};
use crate::grid::{Row, RowView, Selection, Terminal};

/// Identity and mutation counters of the terminal view a cache was built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BufferStamp {
    pub terminal_uid: u64,
    pub is_alt_screen: bool,
    pub scroll_offset: usize,
    pub screen_top_line: usize,
    pub content_version: u64,
    pub rewrite_count: u64,
}

impl BufferStamp {
    pub fn of(terminal: &Terminal) -> Self {
        let buffer = terminal.buffer();
        Self {
            terminal_uid: terminal.uid(),
            is_alt_screen: terminal.is_alternate_screen(),
            scroll_offset: buffer.scroll_offset(),
            screen_top_line: buffer.screen_top_line(),
            content_version: buffer.grid().content_version(),
            rewrite_count: buffer.rewrite_count(),
        }
    }

    pub fn can_use_row_versions(self, prev: Self) -> bool {
        self.terminal_uid == prev.terminal_uid
            && self.is_alt_screen == prev.is_alt_screen
            && self.scroll_offset == 0
            && prev.scroll_offset == 0
            && self.screen_top_line == prev.screen_top_line
            && self.rewrite_count == prev.rewrite_count
    }
}

/// Everything outside a row's own content that its vertices depend on.
/// When any of it changes, every cached row of the draw is stale.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct GridTextKey {
    pub scheme: ColorScheme,
    pub cell_size: (f32, f32),
    pub origin: (f32, f32),
    /// [`super::atlas::GlyphAtlas::epoch`]: glyph UVs are only valid within
    /// one epoch.
    pub atlas_epoch: u64,
    pub ligatures: bool,
    /// [`super::text::TextRenderer`]'s font generation: changes with the
    /// families, size and features the vertices were shaped with.
    pub font_generation: u64,
}

/// The cached text vertices of one draw (one terminal or pane).
#[derive(Default)]
pub(super) struct GridTextCache {
    key: Option<GridTextKey>,
    rows: Vec<CachedRow>,
    version: u64,
    last_stamp: Option<BufferStamp>,
    last_block_cursor: Option<(u16, u16)>,
    last_selection: Option<Selection>,
}

#[derive(Default)]
struct CachedRow {
    /// The content the vertices were built from; `None` until built.
    content: Option<Row>,
    /// Column of the block cursor on this row, whose glyph is drawn in an
    /// inverted color.
    cursor_col: Option<u16>,
    /// Columns (first, last) of the selection on this row, whose glyphs are
    /// drawn in the selection's text colour.
    selected: Option<(u16, u16)>,
    vertices: Vec<Vertex>,
}

impl CachedRow {
    fn is_built_from(
        &self,
        row: &RowView<'_>,
        cursor_col: Option<u16>,
        selected: Option<(u16, u16)>,
    ) -> bool {
        self.cursor_col == cursor_col
            && self.selected == selected
            && self
                .content
                .as_ref()
                .is_some_and(|content| row.eq_row(content))
    }
}

impl GridTextCache {
    /// Monotonic version bumped whenever any cached row changes, shifts, or
    /// is invalidated.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Start a draw of `rows` rows comparing against `scheme` by reference so
    /// steady frames avoid cloning [`ColorScheme`].
    #[allow(clippy::too_many_arguments)]
    pub fn begin_ref(
        &mut self,
        scheme: &ColorScheme,
        cell_size: (f32, f32),
        origin: (f32, f32),
        atlas_epoch: u64,
        ligatures: bool,
        font_generation: u64,
        rows: u16,
    ) -> bool {
        let key_matches = self.key.as_ref().is_some_and(|k| {
            k.atlas_epoch == atlas_epoch
                && k.ligatures == ligatures
                && k.font_generation == font_generation
                && k.cell_size == cell_size
                && k.origin == origin
                && k.scheme == *scheme
        });
        if key_matches && self.rows.len() == rows as usize {
            return false;
        }
        self.begin(
            GridTextKey {
                scheme: scheme.clone(),
                cell_size,
                origin,
                atlas_epoch,
                ligatures,
                font_generation,
            },
            rows,
        )
    }

    /// Start a draw of `rows` rows with `key`; a changed key drops every
    /// cached row. Returns `true` when the whole cache was invalidated.
    pub fn begin(&mut self, key: GridTextKey, rows: u16) -> bool {
        let mut invalidated = false;
        if self.key.as_ref() != Some(&key) {
            self.rows.iter_mut().for_each(|row| {
                row.content = None;
                row.vertices.clear();
            });
            self.key = Some(key);
            invalidated = true;
        }
        let target = rows as usize;
        if self.rows.len() != target {
            self.rows.resize_with(target, CachedRow::default);
            invalidated = true;
        }
        if invalidated {
            self.last_stamp = None;
            self.last_block_cursor = None;
            self.last_selection = None;
            self.version = self.version.wrapping_add(1).max(1);
        }
        invalidated
    }

    /// Whether the entire cached frame still matches `stamp`, `block_cursor`,
    /// and `selection` without inspecting any rows.
    pub fn matches_unchanged(
        &self,
        stamp: BufferStamp,
        block_cursor: Option<(u16, u16)>,
        selection: Option<&Selection>,
    ) -> bool {
        self.last_stamp == Some(stamp)
            && self.last_block_cursor == block_cursor
            && self.last_selection.as_ref() == selection
    }

    /// Previous buffer stamp, if this cache holds a complete valid frame.
    pub fn last_stamp(&self) -> Option<BufferStamp> {
        self.last_stamp
    }

    /// Whether row `index` is already built and matches `cursor_col` and
    /// `selected` (for callers that already verified content via `row_versions`).
    pub fn row_matches_meta(
        &self,
        index: u16,
        cursor_col: Option<u16>,
        selected: Option<(u16, u16)>,
    ) -> bool {
        self.rows.get(index as usize).is_some_and(|cached| {
            cached.content.is_some()
                && cached.cursor_col == cursor_col
                && cached.selected == selected
        })
    }

    /// Record the buffer stamp, cursor, and selection for the completed frame.
    pub fn record_stamp(
        &mut self,
        stamp: BufferStamp,
        block_cursor: Option<(u16, u16)>,
        selection: Option<&Selection>,
    ) {
        self.last_stamp = Some(stamp);
        self.last_block_cursor = block_cursor;
        if self.last_selection.as_ref() != selection {
            self.last_selection = selection.cloned();
        }
    }

    /// Detect a small vertical scroll (`1..=4` rows up or down) and shift
    /// retained cached row vertices in place instead of rebuilding every row.
    pub fn try_shift_scroll(
        &mut self,
        buffer: &crate::grid::Buffer,
        rows: u16,
        cell_height: f32,
    ) -> bool {
        let count = rows as usize;
        if count < 5 || self.rows.len() < count || cell_height.fract() != 0.0 {
            return false;
        }
        let zero_probes = [0usize, 1, count / 2, count - 2];
        let mut zero_matches = 0usize;
        for probe in zero_probes {
            if let Some(row) = buffer.visible_row(probe as u16) {
                if self.row_matches_cached(probe, &row) {
                    zero_matches += 1;
                }
            }
        }
        if zero_matches >= 2 {
            return false;
        }
        for shift in 1..=4usize {
            if shift + 3 >= count {
                break;
            }
            if self.matches_scroll_up(buffer, count, shift) {
                let dy = -(shift as f32) * cell_height;
                self.rows[..count].rotate_left(shift);
                for row in &mut self.rows[..count - shift] {
                    if row.cursor_col.is_some() || row.selected.is_some() {
                        row.content = None;
                        row.cursor_col = None;
                        row.selected = None;
                        row.vertices.clear();
                    } else {
                        for vertex in &mut row.vertices {
                            vertex.position[1] += dy;
                        }
                    }
                }
                for row in &mut self.rows[count - shift..count] {
                    row.content = None;
                    row.cursor_col = None;
                    row.selected = None;
                    row.vertices.clear();
                }
                self.version = self.version.wrapping_add(1).max(1);
                return true;
            }
            if self.matches_scroll_down(buffer, count, shift) {
                let dy = (shift as f32) * cell_height;
                self.rows[..count].rotate_right(shift);
                for row in &mut self.rows[shift..count] {
                    if row.cursor_col.is_some() || row.selected.is_some() {
                        row.content = None;
                        row.cursor_col = None;
                        row.selected = None;
                        row.vertices.clear();
                    } else {
                        for vertex in &mut row.vertices {
                            vertex.position[1] += dy;
                        }
                    }
                }
                for row in &mut self.rows[..shift] {
                    row.content = None;
                    row.cursor_col = None;
                    row.selected = None;
                    row.vertices.clear();
                }
                self.version = self.version.wrapping_add(1).max(1);
                return true;
            }
        }
        false
    }

    fn row_matches_cached(&self, cached_idx: usize, row: &RowView<'_>) -> bool {
        self.rows
            .get(cached_idx)
            .and_then(|entry| entry.content.as_ref())
            .is_some_and(|content| row.eq_row(content))
    }

    fn matches_scroll_up(&self, buffer: &crate::grid::Buffer, count: usize, shift: usize) -> bool {
        let last_probe = (count - shift).saturating_sub(2);
        let probes = [0usize, 1, (count - shift) / 2, last_probe];
        let mut saw_non_empty = false;
        for probe in probes {
            let Some(row) = buffer.visible_row(probe as u16) else {
                return false;
            };
            let cached_idx = probe + shift;
            if !self.row_matches_cached(cached_idx, &row) {
                return false;
            }
            if !self.rows[cached_idx].vertices.is_empty() {
                saw_non_empty = true;
            }
        }
        saw_non_empty
    }

    fn matches_scroll_down(
        &self,
        buffer: &crate::grid::Buffer,
        count: usize,
        shift: usize,
    ) -> bool {
        let probes = [shift, shift + 1, shift + (count - shift) / 2, count - 2];
        let mut saw_non_empty = false;
        for probe in probes {
            let Some(row) = buffer.visible_row(probe as u16) else {
                return false;
            };
            let cached_idx = probe - shift;
            if !self.row_matches_cached(cached_idx, &row) {
                return false;
            }
            if !self.rows[cached_idx].vertices.is_empty() {
                saw_non_empty = true;
            }
        }
        saw_non_empty
    }

    /// Forget every row, e.g. after a font change.
    pub fn clear(&mut self) {
        self.key = None;
        self.rows.clear();
        self.last_stamp = None;
        self.last_block_cursor = None;
        self.last_selection = None;
        self.version = self.version.wrapping_add(1).max(1);
    }

    /// Whether row `index`'s cached vertices were built from `row` with the
    /// block cursor at `cursor_col` and the columns `selected` highlighted.
    pub fn is_current(
        &self,
        index: u16,
        row: &RowView<'_>,
        cursor_col: Option<u16>,
        selected: Option<(u16, u16)>,
    ) -> bool {
        self.rows
            .get(index as usize)
            .is_some_and(|cached| cached.is_built_from(row, cursor_col, selected))
    }

    /// The vertex buffer of row `index`, emptied, to rebuild into and hand
    /// back through [`Self::store`]. Keeps its allocation.
    pub fn take_vertices(&mut self, index: u16) -> Vec<Vertex> {
        let mut vertices = self
            .rows
            .get_mut(index as usize)
            .map(|cached| std::mem::take(&mut cached.vertices))
            .unwrap_or_default();
        vertices.clear();
        vertices
    }

    /// Record that `vertices` were built for row `index` from `row`.
    pub fn store(
        &mut self,
        index: u16,
        row: &RowView<'_>,
        cursor_col: Option<u16>,
        selected: Option<(u16, u16)>,
        vertices: Vec<Vertex>,
    ) {
        let Some(cached) = self.rows.get_mut(index as usize) else {
            return;
        };
        match &mut cached.content {
            Some(content) => row.copy_into(content),
            None => cached.content = Some(row.to_row()),
        }
        cached.cursor_col = cursor_col;
        cached.selected = selected;
        cached.vertices = vertices;
        self.version = self.version.wrapping_add(1).max(1);
    }

    /// Mark row `index` as having nothing to draw (no such row this frame).
    pub fn store_empty(&mut self, index: u16) {
        if let Some(cached) = self.rows.get_mut(index as usize) {
            if cached.content.is_some() || !cached.vertices.is_empty() {
                cached.content = None;
                cached.vertices.clear();
                self.version = self.version.wrapping_add(1).max(1);
            }
        }
    }

    /// Vertex count currently stored for `index`.
    pub fn row_vertex_len(&self, index: u16) -> usize {
        self.rows
            .get(index as usize)
            .map_or(0, |row| row.vertices.len())
    }

    /// Vertices for row `index`, if present.
    pub fn row_vertices(&self, index: usize) -> &[Vertex] {
        self.rows
            .get(index)
            .map_or(&[], |row| row.vertices.as_slice())
    }

    /// Total cached row slots.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Every row's vertices, top to bottom.
    pub fn vertices(&self) -> impl Iterator<Item = &[Vertex]> {
        self.rows.iter().map(|row| row.vertices.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{Cell, Color};

    fn key() -> GridTextKey {
        GridTextKey {
            scheme: ColorScheme::dark(),
            cell_size: (10.0, 20.0),
            origin: (0.0, 0.0),
            atlas_epoch: 0,
            ligatures: true,
            font_generation: 0,
        }
    }

    fn row_of(text: &str) -> Row {
        let mut row = Row::new(8);
        row.write_ascii(0, text.as_bytes(), Cell::default());
        row
    }

    fn vertex() -> Vertex {
        Vertex {
            position: [1.0, 2.0],
            tex_coord: [0.0, 0.0],
            color: [1.0; 4],
            is_color: 0,
        }
    }

    /// A cache with row 0 built from `row`, the cursor elsewhere.
    fn cache_with(row: &Row) -> GridTextCache {
        let mut cache = GridTextCache::default();
        cache.begin(key(), 2);
        cache.store(0, &RowView::from(row), None, None, vec![vertex()]);
        cache
    }

    #[test]
    fn an_unchanged_row_is_reused() {
        let row = row_of("ls -la");
        let mut cache = cache_with(&row);
        cache.begin(key(), 2);
        assert!(cache.is_current(0, &RowView::from(&row), None, None));
        let rows: Vec<usize> = cache.vertices().map(<[Vertex]>::len).collect();
        assert_eq!(rows, [1, 0]);
    }

    #[test]
    fn rows_never_built_are_not_current() {
        let row = row_of("ls");
        let cache = cache_with(&row);
        assert!(!cache.is_current(1, &RowView::from(&row), None, None));
        assert!(!cache.is_current(5, &RowView::from(&row), None, None));
    }

    #[test]
    fn a_changed_character_or_attribute_rebuilds_the_row() {
        let row = row_of("ls -la");
        let cache = cache_with(&row);

        assert!(!cache.is_current(0, &RowView::from(&row_of("ls -lb")), None, None));

        let mut recolored = row.clone();
        recolored.get_mut(1).unwrap().set_fg(Color::RED);
        assert!(!cache.is_current(0, &RowView::from(&recolored), None, None));
    }

    #[test]
    fn a_changed_grapheme_rebuilds_the_row() {
        let mut row = row_of("e");
        row.set_grapheme_extra(0, &['\u{301}']);
        let cache = cache_with(&row);
        assert!(cache.is_current(0, &RowView::from(&row), None, None));

        let mut other = row_of("e");
        other.set_grapheme_extra(0, &['\u{300}']);
        assert!(!cache.is_current(0, &RowView::from(&other), None, None));
    }

    #[test]
    fn the_block_cursor_entering_or_leaving_rebuilds_the_row() {
        let row = row_of("ls");
        let cache = cache_with(&row);
        assert!(!cache.is_current(0, &RowView::from(&row), Some(1), None));

        let mut cache = GridTextCache::default();
        cache.begin(key(), 1);
        cache.store(0, &RowView::from(&row), Some(1), None, Vec::new());
        assert!(!cache.is_current(0, &RowView::from(&row), None, None));
        assert!(!cache.is_current(0, &RowView::from(&row), Some(2), None));
        assert!(cache.is_current(0, &RowView::from(&row), Some(1), None));
    }

    #[test]
    fn a_changed_key_drops_every_row() {
        let row = row_of("ls");
        let changes: [fn(&mut GridTextKey); 6] = [
            |k| k.scheme = k.scheme.for_screen(true).into_owned(),
            |k| k.cell_size.0 += 1.0,
            |k| k.origin.1 += 20.0,
            |k| k.atlas_epoch += 1,
            |k| k.ligatures = false,
            |k| k.font_generation += 1,
        ];
        for change in changes {
            let mut cache = cache_with(&row);
            let mut changed = key();
            change(&mut changed);
            cache.begin(changed, 2);
            assert!(!cache.is_current(0, &RowView::from(&row), None, None));
        }
    }

    #[test]
    fn taking_vertices_for_a_rebuild_empties_them() {
        let row = row_of("ls");
        let mut cache = cache_with(&row);
        assert!(cache.take_vertices(0).is_empty());
        assert!(cache.take_vertices(9).is_empty());
    }

    #[test]
    fn an_empty_row_draws_nothing() {
        let row = row_of("ls");
        let mut cache = cache_with(&row);
        cache.store_empty(0);
        assert!(!cache.is_current(0, &RowView::from(&row), None, None));
        assert!(cache.vertices().all(<[Vertex]>::is_empty));
    }

    #[test]
    fn scroll_up_shifts_retained_rows_and_adjusts_y() {
        use crate::grid::{Dimensions, Terminal};

        let mut term = Terminal::new(Dimensions::new(16, 6));
        for row_idx in 0..6u16 {
            let line = format!("line-{row_idx:02}");
            let grid = term.buffer_mut().grid_mut();
            grid.set_cursor_position(row_idx + 1, 1);
            for ch in line.chars() {
                grid.write_char(ch);
            }
        }

        let mut cache = GridTextCache::default();
        cache.begin(key(), 6);
        for row_idx in 0..6u16 {
            let row = term.buffer().visible_row(row_idx).unwrap();
            cache.store(
                row_idx,
                &row,
                None,
                None,
                vec![Vertex {
                    position: [0.0, row_idx as f32 * 20.0],
                    tex_coord: [0.0, 0.0],
                    color: [1.0; 4],
                    is_color: 0,
                }],
            );
        }

        assert!(
            !cache.try_shift_scroll(term.buffer(), 6, 20.0),
            "unchanged screen must not shift"
        );

        term.buffer_mut().grid_mut().scroll_up(1);
        {
            let grid = term.buffer_mut().grid_mut();
            grid.set_cursor_position(6, 1);
            for ch in "line-06".chars() {
                grid.write_char(ch);
            }
        }

        assert!(cache.try_shift_scroll(term.buffer(), 6, 20.0));
        for row_idx in 0..5u16 {
            let row = term.buffer().visible_row(row_idx).unwrap();
            assert!(cache.is_current(row_idx, &row, None, None));
            assert_eq!(
                cache.row_vertices(row_idx as usize)[0].position[1],
                row_idx as f32 * 20.0
            );
        }
        let bottom = term.buffer().visible_row(5).unwrap();
        assert!(!cache.is_current(5, &bottom, None, None));
    }

    #[test]
    fn identical_steady_rows_do_not_trigger_scroll_shift() {
        use crate::grid::{Dimensions, Terminal};

        let mut term = Terminal::new(Dimensions::new(16, 6));
        for row_idx in 0..6u16 {
            let grid = term.buffer_mut().grid_mut();
            grid.set_cursor_position(row_idx + 1, 1);
            for _ in 0..16 {
                grid.write_char('X');
            }
        }

        let mut cache = GridTextCache::default();
        cache.begin(key(), 6);
        for row_idx in 0..6u16 {
            let row = term.buffer().visible_row(row_idx).unwrap();
            cache.store(
                row_idx,
                &row,
                None,
                None,
                vec![Vertex {
                    position: [0.0, row_idx as f32 * 20.0],
                    tex_coord: [0.0, 0.0],
                    color: [1.0; 4],
                    is_color: 0,
                }],
            );
        }
        assert!(!cache.try_shift_scroll(term.buffer(), 6, 20.0));
    }
}
