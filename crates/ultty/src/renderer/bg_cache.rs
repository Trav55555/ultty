//! Reusable GPU vertex/index buffers and per-row background/tab-bar caches.
//!
//! Eliminates per-frame GPU buffer allocation (`create_buffer_init`), collapses
//! the three full-grid background/block/powerline passes into one scan per dirty
//! row, shifts retained rows across small scrolls, and caches static tab-bar
//! geometry and shaped title labels across frames.

use super::block_chars::block_char_rects;
use super::cursor::emit_cursor_geometry;
use super::powerline::powerline_triangle;
use super::text_cache::BufferStamp;
use super::{append_powerline_triangle, ColorScheme, Rgba, Vertex};
use crate::grid::{Buffer, CellFlags, CursorShape, Row, RowView, Selection, Terminal};
use crate::tabs::TabBarState;

/// Grow-only vertex and index GPU buffers reused across frames via
/// `queue.write_buffer`.
#[derive(Default)]
pub(super) struct DynamicGpuBuffers {
    vertex: Option<wgpu::Buffer>,
    vertex_capacity: u64,
    index: Option<wgpu::Buffer>,
    index_capacity: u64,
    index_count: u32,
}

impl DynamicGpuBuffers {
    /// Upload `vertices` and `indices`, growing the underlying GPU buffers only
    /// when capacity is exceeded.
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &str,
        vertices: &[Vertex],
        indices: &[u32],
    ) {
        if vertices.is_empty() || indices.is_empty() {
            self.index_count = 0;
            return;
        }
        let v_bytes = bytemuck::cast_slice::<Vertex, u8>(vertices);
        let i_bytes = bytemuck::cast_slice::<u32, u8>(indices);
        let v_len = v_bytes.len() as u64;
        let i_len = i_bytes.len() as u64;

        if self.vertex.is_none() || self.vertex_capacity < v_len {
            let cap = next_capacity(v_len);
            self.vertex = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: cap,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.vertex_capacity = cap;
        }
        if self.index.is_none() || self.index_capacity < i_len {
            let cap = next_capacity(i_len);
            self.index = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: cap,
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.index_capacity = cap;
        }

        if let Some(vb) = &self.vertex {
            queue.write_buffer(vb, 0, v_bytes);
        }
        if let Some(ib) = &self.index {
            queue.write_buffer(ib, 0, i_bytes);
        }
        self.index_count = indices.len() as u32;
    }

    /// Mark the buffers empty without freeing GPU allocations.
    pub fn clear(&mut self) {
        self.index_count = 0;
    }

    /// Whether there are any indexed primitives to draw.
    pub fn is_empty(&self) -> bool {
        self.index_count == 0
    }

    /// Issue an indexed draw call using the currently bound pipeline and bind
    /// groups.
    pub fn draw<'a>(&'a self, render_pass: &mut wgpu::RenderPass<'a>) {
        if self.index_count == 0 {
            return;
        }
        let (Some(vb), Some(ib)) = (&self.vertex, &self.index) else {
            return;
        };
        let index_bytes = (self.index_count as u64) * (std::mem::size_of::<u32>() as u64);
        render_pass.set_vertex_buffer(0, vb.slice(..));
        render_pass.set_index_buffer(ib.slice(..index_bytes), wgpu::IndexFormat::Uint32);
        render_pass.draw_indexed(0..self.index_count, 0, 0..1);
    }
}

fn next_capacity(required: u64) -> u64 {
    let aligned = required.next_multiple_of(4).max(256);
    aligned.next_power_of_two()
}

/// Inputs outside row content that background geometry depends on.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct GridBgKey {
    pub scheme: ColorScheme,
    pub base_background: Rgba,
    pub cleared_bg: Rgba,
    pub surface_size: (u32, u32),
    pub cell_size: (f32, f32),
    pub origin: (f32, f32),
    pub include_window_border: bool,
    pub round_coords: bool,
}

#[derive(Default)]
struct CachedBgRow {
    content: Option<Row>,
    selected: Option<(u16, u16)>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
}

impl CachedBgRow {
    fn is_built_from(&self, row: &RowView<'_>, selected: Option<(u16, u16)>) -> bool {
        self.selected == selected
            && self
                .content
                .as_ref()
                .is_some_and(|content| row.eq_row(content))
    }

    fn invalidate(&mut self) {
        self.content = None;
        self.selected = None;
        self.vertices.clear();
        self.indices.clear();
    }
}

type CursorKey = Option<(u16, u16, CursorShape, Rgba)>;

/// Per-row cached background, block-character, and powerline geometry paired
/// with reusable GPU buffers.
#[derive(Default)]
pub(super) struct GridBgCache {
    key: Option<GridBgKey>,
    rows: Vec<CachedBgRow>,
    last_stamp: Option<BufferStamp>,
    last_selection: Option<Selection>,
    last_cursor: CursorKey,
    version: u64,
    uploaded_version: u64,
    buffers: DynamicGpuBuffers,
    flat_vertices: Vec<Vertex>,
    flat_indices: Vec<u32>,
    row_fg_vertices: Vec<Vertex>,
    row_fg_indices: Vec<u32>,
}

impl GridBgCache {
    /// Update cached per-row background geometry and upload to GPU only when
    /// visible geometry actually changed.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &str,
        scheme: &ColorScheme,
        base_background: Rgba,
        cleared_bg: Rgba,
        surface_size: (u32, u32),
        cell_size: (f32, f32),
        origin: (f32, f32),
        include_window_border: bool,
        round_coords: bool,
        terminal: &Terminal,
        show_cursor: bool,
    ) {
        let dims = terminal.dimensions();
        let target_rows = dims.rows as usize;
        let mut invalidated = false;
        let key_matches = self.key.as_ref().is_some_and(|k| {
            k.base_background == base_background
                && k.cleared_bg == cleared_bg
                && k.surface_size == surface_size
                && k.cell_size == cell_size
                && k.origin == origin
                && k.include_window_border == include_window_border
                && k.round_coords == round_coords
                && k.scheme == *scheme
        });
        if !key_matches {
            self.rows.iter_mut().for_each(CachedBgRow::invalidate);
            self.key = Some(GridBgKey {
                scheme: scheme.clone(),
                base_background,
                cleared_bg,
                surface_size,
                cell_size,
                origin,
                include_window_border,
                round_coords,
            });
            invalidated = true;
        }
        if self.rows.len() != target_rows {
            self.rows.resize_with(target_rows, CachedBgRow::default);
            invalidated = true;
        }
        if invalidated {
            self.last_stamp = None;
            self.last_selection = None;
        }

        let (cell_width, cell_height) = cell_size;
        let buffer = terminal.buffer();
        let stamp = BufferStamp::of(terminal);
        let selection = terminal.selection();
        let cursor = buffer.grid().cursor();
        let cursor_key: CursorKey = if show_cursor {
            Some((
                cursor.position.col,
                cursor.position.row,
                cursor.shape,
                scheme.cursor,
            ))
        } else {
            None
        };

        if !invalidated
            && self.last_stamp == Some(stamp)
            && self.last_selection.as_ref() == selection
            && cursor_key == self.last_cursor
            && self.uploaded_version == self.version
            && self.version != 0
        {
            return;
        }

        let prev_version_filter = if !invalidated {
            self.last_stamp
                .filter(|&prev| stamp.can_use_row_versions(prev))
                .map(|prev| prev.content_version)
        } else {
            None
        };

        let mut geometry_changed = invalidated;
        if !invalidated
            && prev_version_filter.is_none()
            && self.try_shift_scroll(buffer, dims.rows, cell_height)
        {
            geometry_changed = true;
        }

        let selection_bg = scheme.selection_background();

        for row_idx in 0..dims.rows {
            let r_idx = row_idx as usize;
            let selected = selection.and_then(|sel| selected_span(sel, row_idx, dims.cols));
            if let Some(prev_cv) = prev_version_filter {
                if !buffer.grid().rows_changed_since(prev_cv, row_idx..=row_idx)
                    && self.rows[r_idx].content.is_some()
                    && self.rows[r_idx].selected == selected
                {
                    continue;
                }
            }
            let Some(row) = buffer.visible_row(row_idx) else {
                if !self.rows[r_idx].vertices.is_empty() || self.rows[r_idx].content.is_some() {
                    if !self.rows[r_idx].vertices.is_empty() {
                        geometry_changed = true;
                    }
                    self.rows[r_idx].invalidate();
                }
                continue;
            };
            if self.rows[r_idx].is_built_from(&row, selected) {
                continue;
            }

            let had_geometry = !self.rows[r_idx].vertices.is_empty();
            let mut row_vertices = std::mem::take(&mut self.rows[r_idx].vertices);
            let mut row_indices = std::mem::take(&mut self.rows[r_idx].indices);
            row_vertices.clear();
            row_indices.clear();
            self.row_fg_vertices.clear();
            self.row_fg_indices.clear();

            build_single_row_bg(
                &row,
                row_idx,
                dims.cols,
                selected,
                scheme,
                cleared_bg,
                selection_bg,
                (cell_width, cell_height),
                origin,
                round_coords,
                &mut row_vertices,
                &mut row_indices,
                &mut self.row_fg_vertices,
                &mut self.row_fg_indices,
            );

            if !self.row_fg_vertices.is_empty() {
                let base = row_vertices.len() as u32;
                row_vertices.extend_from_slice(&self.row_fg_vertices);
                row_indices.extend(self.row_fg_indices.iter().map(|&idx| idx + base));
            }

            if had_geometry || !row_vertices.is_empty() {
                geometry_changed = true;
            }

            let cached = &mut self.rows[r_idx];
            match &mut cached.content {
                Some(existing) => row.copy_into(existing),
                None => cached.content = Some(row.to_row()),
            }
            cached.selected = selected;
            cached.vertices = row_vertices;
            cached.indices = row_indices;
        }

        if cursor_key != self.last_cursor {
            geometry_changed = true;
        }

        self.last_stamp = Some(stamp);
        if self.last_selection.as_ref() != selection {
            self.last_selection = selection.cloned();
        }

        if geometry_changed || self.uploaded_version != self.version || self.version == 0 {
            self.flat_vertices.clear();
            self.flat_indices.clear();

            if include_window_border {
                emit_window_border_and_bg(
                    &mut self.flat_vertices,
                    &mut self.flat_indices,
                    surface_size.0 as f32,
                    surface_size.1 as f32,
                    base_background,
                    scheme.background,
                );
            }

            for cached in &self.rows {
                if cached.vertices.is_empty() {
                    continue;
                }
                let base = self.flat_vertices.len() as u32;
                self.flat_vertices.extend_from_slice(&cached.vertices);
                self.flat_indices
                    .extend(cached.indices.iter().map(|&idx| idx + base));
            }

            if let Some((col, row, shape, color)) = cursor_key {
                emit_cursor_geometry(
                    &mut self.flat_vertices,
                    &mut self.flat_indices,
                    shape,
                    col,
                    row,
                    (cell_width, cell_height),
                    origin,
                    color,
                );
            }

            self.buffers.upload(
                device,
                queue,
                label,
                &self.flat_vertices,
                &self.flat_indices,
            );
            self.last_cursor = cursor_key;
            self.version = self.version.wrapping_add(1).max(1);
            self.uploaded_version = self.version;
        }
    }

    /// Access the uploaded GPU buffers for drawing.
    pub fn buffers(&self) -> &DynamicGpuBuffers {
        &self.buffers
    }

    fn row_matches_cached(&self, cached_idx: usize, row: &RowView<'_>) -> bool {
        self.rows
            .get(cached_idx)
            .and_then(|entry| entry.content.as_ref())
            .is_some_and(|content| row.eq_row(content))
    }

    fn try_shift_scroll(&mut self, buffer: &Buffer, rows: u16, cell_height: f32) -> bool {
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
                let mut shifted_any = false;
                self.rows[..count].rotate_left(shift);
                for row in &mut self.rows[..count - shift] {
                    if row.selected.is_some() {
                        if !row.vertices.is_empty() {
                            shifted_any = true;
                        }
                        row.invalidate();
                    } else if !row.vertices.is_empty() {
                        shifted_any = true;
                        for vertex in &mut row.vertices {
                            vertex.position[1] += dy;
                        }
                    }
                }
                for row in &mut self.rows[count - shift..count] {
                    if !row.vertices.is_empty() {
                        shifted_any = true;
                    }
                    row.invalidate();
                }
                return shifted_any;
            }
            if self.matches_scroll_down(buffer, count, shift) {
                let dy = (shift as f32) * cell_height;
                let mut shifted_any = false;
                self.rows[..count].rotate_right(shift);
                for row in &mut self.rows[shift..count] {
                    if row.selected.is_some() {
                        if !row.vertices.is_empty() {
                            shifted_any = true;
                        }
                        row.invalidate();
                    } else if !row.vertices.is_empty() {
                        shifted_any = true;
                        for vertex in &mut row.vertices {
                            vertex.position[1] += dy;
                        }
                    }
                }
                for row in &mut self.rows[..shift] {
                    if !row.vertices.is_empty() {
                        shifted_any = true;
                    }
                    row.invalidate();
                }
                return shifted_any;
            }
        }
        false
    }

    fn matches_scroll_up(&self, buffer: &Buffer, count: usize, shift: usize) -> bool {
        let last_probe = (count - shift).saturating_sub(2);
        let probes = [0usize, 1, (count - shift) / 2, last_probe];
        for probe in probes {
            let Some(row) = buffer.visible_row(probe as u16) else {
                return false;
            };
            if !self.row_matches_cached(probe + shift, &row) {
                return false;
            }
        }
        true
    }

    fn matches_scroll_down(&self, buffer: &Buffer, count: usize, shift: usize) -> bool {
        let probes = [shift, shift + 1, shift + (count - shift) / 2, count - 2];
        for probe in probes {
            let Some(row) = buffer.visible_row(probe as u16) else {
                return false;
            };
            if !self.row_matches_cached(probe - shift, &row) {
                return false;
            }
        }
        true
    }
}

fn selected_span(selection: &Selection, row: u16, cols: u16) -> Option<(u16, u16)> {
    let mut hits = (0..cols).filter(|&col| selection.contains(col, row));
    let first = hits.next()?;
    let last = hits.next_back().unwrap_or(first);
    Some((first, last))
}

fn emit_rect(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u32>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    color: Rgba,
) {
    let base_idx = vertices.len() as u32;
    let color_arr = color.to_array();
    vertices.push(Vertex {
        position: [x, y],
        tex_coord: [0.0, 0.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x + width, y],
        tex_coord: [1.0, 0.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x + width, y + height],
        tex_coord: [1.0, 1.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x, y + height],
        tex_coord: [0.0, 1.0],
        color: color_arr,
        is_color: 0,
    });
    indices.push(base_idx);
    indices.push(base_idx + 1);
    indices.push(base_idx + 2);
    indices.push(base_idx);
    indices.push(base_idx + 2);
    indices.push(base_idx + 3);
}

fn emit_window_border_and_bg(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u32>,
    w: f32,
    h: f32,
    base_bg: Rgba,
    inner_bg: Rgba,
) {
    let border_color = Rgba::new(
        (base_bg.r + 0.12).min(1.0),
        (base_bg.g + 0.12).min(1.0),
        (base_bg.b + 0.12).min(1.0),
        1.0,
    );
    emit_rect(vertices, indices, 0.0, 0.0, w, 1.0, border_color);
    emit_rect(vertices, indices, 0.0, 0.0, 1.0, h, border_color);
    emit_rect(vertices, indices, w - 1.0, 0.0, 1.0, h, border_color);
    emit_rect(vertices, indices, 0.0, h - 1.0, w, 1.0, border_color);
    emit_rect(vertices, indices, 1.0, 1.0, w - 2.0, h - 2.0, inner_bg);
}

#[allow(clippy::too_many_arguments)]
fn emit_cell_run_quad(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u32>,
    start_col: u16,
    end_col: u16,
    row: u16,
    (cell_width, cell_height): (f32, f32),
    (origin_x, origin_y): (f32, f32),
    round_coords: bool,
    color: Rgba,
) {
    let (x0, x1, y0, y1) = if round_coords {
        let x0 = (start_col as f32 * cell_width + origin_x).round();
        let x1 = (end_col as f32 * cell_width + origin_x).round();
        let y0 = (row as f32 * cell_height + origin_y).round();
        let y1 = (y0 + cell_height).round();
        (x0, x1, y0, y1)
    } else {
        let x0 = start_col as f32 * cell_width + origin_x;
        let x1 = end_col as f32 * cell_width + origin_x;
        let y0 = row as f32 * cell_height + origin_y;
        let y1 = y0 + cell_height;
        (x0, x1, y0, y1)
    };
    let base_idx = vertices.len() as u32;
    let color_arr = color.to_array();
    vertices.push(Vertex {
        position: [x0, y0],
        tex_coord: [0.0, 0.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x1, y0],
        tex_coord: [1.0, 0.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x1, y1],
        tex_coord: [1.0, 1.0],
        color: color_arr,
        is_color: 0,
    });
    vertices.push(Vertex {
        position: [x0, y1],
        tex_coord: [0.0, 1.0],
        color: color_arr,
        is_color: 0,
    });
    indices.push(base_idx);
    indices.push(base_idx + 1);
    indices.push(base_idx + 2);
    indices.push(base_idx);
    indices.push(base_idx + 2);
    indices.push(base_idx + 3);
}

#[allow(clippy::too_many_arguments)]
fn build_single_row_bg(
    row: &RowView<'_>,
    row_idx: u16,
    cols: u16,
    selected: Option<(u16, u16)>,
    scheme: &ColorScheme,
    cleared_bg: Rgba,
    selection_bg: Rgba,
    cell_size: (f32, f32),
    origin: (f32, f32),
    round_coords: bool,
    bg_vertices: &mut Vec<Vertex>,
    bg_indices: &mut Vec<u32>,
    fg_vertices: &mut Vec<Vertex>,
    fg_indices: &mut Vec<u32>,
) {
    let (cell_width, cell_height) = cell_size;
    let mut run_start = 0u16;
    let mut run_color: Option<Rgba> = None;

    for col_idx in 0..cols {
        let Some(cell) = row.cell(col_idx) else {
            continue;
        };

        let is_selected = selected.is_some_and(|(first, last)| col_idx >= first && col_idx <= last);
        let bg_color = if is_selected {
            selection_bg
        } else if cell.has_flag(CellFlags::REVERSE) {
            scheme.resolve(cell.fg(), true)
        } else {
            scheme.resolve(cell.bg(), false)
        };

        if let Some(rc) = run_color {
            if rc != bg_color {
                if rc != cleared_bg {
                    emit_cell_run_quad(
                        bg_vertices,
                        bg_indices,
                        run_start,
                        col_idx,
                        row_idx,
                        cell_size,
                        origin,
                        round_coords,
                        rc,
                    );
                }
                run_start = col_idx;
            }
        }
        run_color = Some(bg_color);

        let ch = cell.char();
        if ch >= '\u{2580}' {
            if let Some((rects, count)) = block_char_rects(ch) {
                let fg = resolve_procedural_fg(&cell, scheme);
                let c = fg.to_array();
                let (cx, cy) = if round_coords {
                    (
                        (col_idx as f32 * cell_width + origin.0).round(),
                        (row_idx as f32 * cell_height + origin.1).round(),
                    )
                } else {
                    (
                        col_idx as f32 * cell_width + origin.0,
                        row_idx as f32 * cell_height + origin.1,
                    )
                };
                for &(rx, ry, rw, rh) in &rects[..count] {
                    let (x0, y0, w, h) = if round_coords {
                        (
                            (cx + rx * cell_width).round(),
                            (cy + ry * cell_height).round(),
                            (rw * cell_width).round(),
                            (rh * cell_height).round(),
                        )
                    } else {
                        (
                            cx + rx * cell_width,
                            cy + ry * cell_height,
                            rw * cell_width,
                            rh * cell_height,
                        )
                    };
                    let base = fg_vertices.len() as u32;
                    fg_vertices.push(Vertex {
                        position: [x0, y0],
                        tex_coord: [0.0, 0.0],
                        color: c,
                        is_color: 0,
                    });
                    fg_vertices.push(Vertex {
                        position: [x0 + w, y0],
                        tex_coord: [0.0, 0.0],
                        color: c,
                        is_color: 0,
                    });
                    fg_vertices.push(Vertex {
                        position: [x0 + w, y0 + h],
                        tex_coord: [0.0, 0.0],
                        color: c,
                        is_color: 0,
                    });
                    fg_vertices.push(Vertex {
                        position: [x0, y0 + h],
                        tex_coord: [0.0, 0.0],
                        color: c,
                        is_color: 0,
                    });
                    fg_indices.push(base);
                    fg_indices.push(base + 1);
                    fg_indices.push(base + 2);
                    fg_indices.push(base);
                    fg_indices.push(base + 2);
                    fg_indices.push(base + 3);
                }
            } else if let Some(direction) = powerline_triangle(ch) {
                let fg = resolve_procedural_fg(&cell, scheme);
                let (x, y, w, h) = if round_coords {
                    (
                        (col_idx as f32 * cell_width + origin.0).round(),
                        (row_idx as f32 * cell_height + origin.1).round(),
                        cell_width.round(),
                        cell_height.round(),
                    )
                } else {
                    (
                        col_idx as f32 * cell_width + origin.0,
                        row_idx as f32 * cell_height + origin.1,
                        cell_width,
                        cell_height,
                    )
                };
                append_powerline_triangle(fg_vertices, fg_indices, x, y, w, h, direction, fg);
            }
        }
    }

    if let Some(color) = run_color {
        if color != cleared_bg {
            emit_cell_run_quad(
                bg_vertices,
                bg_indices,
                run_start,
                cols,
                row_idx,
                cell_size,
                origin,
                round_coords,
                color,
            );
        }
    }
}

fn resolve_procedural_fg(cell: &crate::grid::Cell, scheme: &ColorScheme) -> Rgba {
    let fg = if cell.has_flag(CellFlags::REVERSE) {
        scheme.resolve(cell.bg(), false)
    } else {
        scheme.resolve(cell.fg(), true)
    };
    if cell.has_flag(CellFlags::DIM) {
        Rgba::new(fg.r * 0.65, fg.g * 0.65, fg.b * 0.65, fg.a)
    } else {
        fg
    }
}

#[derive(Debug, Clone, PartialEq)]
struct TabBarCacheKey {
    state: TabBarState,
    scheme: ColorScheme,
    cell_size: (f32, f32),
    atlas_epoch: u64,
    font_generation: u64,
}

impl TabBarCacheKey {
    fn matches(
        &self,
        state: &TabBarState,
        scheme: &ColorScheme,
        cell_size: (f32, f32),
        atlas_epoch: u64,
        font_generation: u64,
    ) -> bool {
        self.atlas_epoch == atlas_epoch
            && self.font_generation == font_generation
            && self.cell_size == cell_size
            && self.scheme == *scheme
            && self.state == *state
    }
}

/// Cached GPU buffers for tab-bar chrome backgrounds and shaped title labels.
#[derive(Default)]
pub(super) struct TabBarCache {
    key: Option<TabBarCacheKey>,
    bg_buffers: DynamicGpuBuffers,
    title_buffers: DynamicGpuBuffers,
}

impl TabBarCache {
    /// Whether the cached GPU buffers already match the current tab-bar state.
    pub fn is_valid(
        &self,
        state: &TabBarState,
        scheme: &ColorScheme,
        cell_size: (f32, f32),
        atlas_epoch: u64,
        font_generation: u64,
    ) -> bool {
        self.key
            .as_ref()
            .is_some_and(|key| key.matches(state, scheme, cell_size, atlas_epoch, font_generation))
    }

    /// Store newly built tab-bar geometry and label buffers with their cache key.
    #[allow(clippy::too_many_arguments)]
    pub fn store(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &TabBarState,
        scheme: &ColorScheme,
        cell_size: (f32, f32),
        atlas_epoch: u64,
        font_generation: u64,
        bg_vertices: &[Vertex],
        bg_indices: &[u32],
        title_vertices: &[Vertex],
        title_indices: &[u32],
    ) {
        self.bg_buffers
            .upload(device, queue, "tab_bar_buffers", bg_vertices, bg_indices);
        self.title_buffers.upload(
            device,
            queue,
            "tab_title_buffers",
            title_vertices,
            title_indices,
        );
        self.key = Some(TabBarCacheKey {
            state: state.clone(),
            scheme: scheme.clone(),
            cell_size,
            atlas_epoch,
            font_generation,
        });
    }

    /// Clear cached draw counts when no tab bar is drawn.
    pub fn clear_active(&mut self) {
        self.key = None;
        self.bg_buffers.clear();
        self.title_buffers.clear();
    }

    /// Tab-bar background geometry buffers.
    pub fn bg_buffers(&self) -> &DynamicGpuBuffers {
        &self.bg_buffers
    }

    /// Tab-bar title text geometry buffers.
    pub fn title_buffers(&self) -> &DynamicGpuBuffers {
        &self.title_buffers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{Dimensions, TerminalHandler};
    use crate::protocol::ansi::AnsiParser;

    #[test]
    fn test_single_row_bg_matches_runs_block_and_powerline() {
        let mut term = Terminal::new(Dimensions::new(10, 2));
        let mut parser = AnsiParser::new();
        let mut handler = TerminalHandler::new(&mut term);
        parser.feed(b"\x1b[41mAB\x1b[0m\xe2\x96\x88\xee\x82\xb0", |action| {
            handler.handle(action);
        });
        let scheme = ColorScheme::default();
        let row = term.buffer().visible_row(0).expect("row 0");
        let mut bg_v = Vec::new();
        let mut bg_i = Vec::new();
        let mut fg_v = Vec::new();
        let mut fg_i = Vec::new();
        build_single_row_bg(
            &row,
            0,
            10,
            None,
            &scheme,
            scheme.background,
            scheme.selection_background(),
            (10.0, 20.0),
            (0.0, 0.0),
            false,
            &mut bg_v,
            &mut bg_i,
            &mut fg_v,
            &mut fg_i,
        );
        assert_eq!(bg_v.len(), 4, "one colored bg run of 2 cells = 1 quad");
        assert_eq!(bg_i.len(), 6);
        assert_eq!(
            fg_v.len(),
            4 + 3,
            "full block quad (4 verts) + powerline triangle (3 verts)"
        );
        assert_eq!(fg_i.len(), 6 + 3);
    }

    #[test]
    fn test_bg_cache_shift_scroll_ignores_steady_identical_rows() {
        let mut term = Terminal::new(Dimensions::new(20, 8));
        let grid = term.buffer_mut().grid_mut();
        for row in 0..8 {
            grid.set_cursor_position(row + 1, 1);
            for _ in 0..20 {
                grid.write_char('X');
            }
        }
        let mut cache = GridBgCache::default();
        cache.rows.resize_with(8, CachedBgRow::default);
        for row_idx in 0..8 {
            let row = term.buffer().visible_row(row_idx).expect("row");
            cache.rows[row_idx as usize].content = Some(row.to_row());
            cache.rows[row_idx as usize].vertices.push(Vertex {
                position: [0.0, row_idx as f32 * 20.0],
                tex_coord: [0.0, 0.0],
                color: [1.0; 4],
                is_color: 0,
            });
        }
        assert!(
            !cache.try_shift_scroll(term.buffer(), 8, 20.0),
            "identical steady rows must not trigger a scroll shift"
        );
    }
}
