//! Floating top-right overlay search bar rendering.
//!
//! Styled from the active color scheme (like the command palette) so it reads
//! cleanly on light and dark themes without dimming the terminal underneath.

use unicode_width::UnicodeWidthStr;

use super::tabbar::mix;
use super::{Renderer, Rgba, Vertex};
use crate::search_bar::SearchBar;

/// Maximum bar width in terminal cells.
const MAX_WIDTH_CELLS: f32 = 46.0;
const PLACEHOLDER: &str = "Find...";
const REGEX_BADGE: &str = "[.*]";
const CASE_BADGE: &str = "[Aa]";

/// Pixel geometry of the floating top-right search bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SearchBarLayout {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub row_height: f32,
    pub query_y: f32,
    pub error_y: Option<f32>,
}

impl SearchBarLayout {
    pub(super) fn new(
        (window_width, _window_height): (f32, f32),
        top: f32,
        (cell_width, cell_height): (f32, f32),
        has_error: bool,
    ) -> Self {
        let margin = (cell_width * 1.5).min(window_width * 0.05).round();
        let width = (window_width - 2.0 * margin)
            .min(MAX_WIDTH_CELLS * cell_width)
            .max(0.0);
        let x = (window_width - margin - width).max(margin).round();
        let y = (top + (cell_height * 0.5).round()).round();
        let padding_x = cell_width.round();
        let padding_y = (cell_height * 0.35).round().max(2.0);
        let row_height = (cell_height * 1.35).round();
        let query_y = y + padding_y;
        let error_y = has_error.then_some(query_y + row_height);
        let rows = if has_error { 2.0 } else { 1.0 };
        let height = 2.0 * padding_y + rows * row_height;
        Self {
            x,
            y,
            width,
            height,
            padding_x,
            padding_y,
            row_height,
            query_y,
            error_y,
        }
    }
}

struct SearchBarColors {
    panel: Rgba,
    border: Rgba,
    text: Rgba,
    muted: Rgba,
    accent: Rgba,
    badge_bg: Rgba,
    error: Rgba,
}

impl SearchBarColors {
    fn new(scheme: &super::ColorScheme) -> Self {
        let bg = Rgba {
            a: 0.96,
            ..scheme.background
        };
        let fg = scheme.foreground;
        let accent = mix(scheme.named[4], fg, 0.25);
        Self {
            panel: mix(bg, fg, 0.07),
            border: mix(bg, fg, 0.28),
            text: fg,
            muted: mix(bg, fg, 0.55),
            accent,
            badge_bg: mix(mix(bg, fg, 0.07), accent, 0.26),
            error: mix(scheme.named[1], fg, 0.2),
        }
    }
}

fn right_controls_cells(count: &str) -> usize {
    let count_w = if count.is_empty() {
        0
    } else {
        UnicodeWidthStr::width(count) + 1
    };
    count_w + REGEX_BADGE.len() + 1 + CASE_BADGE.len() + 1
}

impl Renderer {
    /// Caret cell `[x, y, width, height]` inside the open search bar for IME placement.
    pub fn search_bar_caret_cell(&self, bar: &SearchBar) -> Option<[f32; 4]> {
        if !bar.is_open() {
            return None;
        }
        let (cell_width, cell_height) = (self.cell_width, self.cell_height);
        let window = (self.config.width as f32, self.config.height as f32);
        let layout = SearchBarLayout::new(
            window,
            self.tab_bar_height,
            (cell_width, cell_height),
            bar.error_message().is_some(),
        );
        let inner_cells = ((layout.width - 2.0 * layout.padding_x) / cell_width)
            .floor()
            .max(0.0) as usize;
        let count = bar.count_label();
        let query_room = inner_cells
            .saturating_sub(right_controls_cells(&count))
            .saturating_sub(1);
        let query_cells = UnicodeWidthStr::width(bar.query()).min(query_room);
        let text_offset = ((layout.row_height - cell_height) / 2.0).round();
        Some([
            layout.x + layout.padding_x + query_cells as f32 * cell_width,
            layout.query_y + text_offset,
            cell_width,
            cell_height,
        ])
    }

    pub(super) fn build_search_bar_vertices(
        &mut self,
        bar: &SearchBar,
    ) -> (Vec<Vertex>, Vec<u32>, Vec<Vertex>, Vec<u32>) {
        let (mut bg_v, mut bg_i, mut text_v, mut text_i) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        if !bar.is_open() {
            return (bg_v, bg_i, text_v, text_i);
        }
        let (cell_width, cell_height) = (self.cell_width, self.cell_height);
        let window = (self.config.width as f32, self.config.height as f32);
        let error = bar.error_message();
        let layout = SearchBarLayout::new(
            window,
            self.tab_bar_height,
            (cell_width, cell_height),
            error.is_some(),
        );
        if layout.width <= 0.0 {
            return (bg_v, bg_i, text_v, text_i);
        }
        let colors = SearchBarColors::new(&self.color_scheme);
        let radius = (cell_height * 0.35).round();
        let line = (cell_height / 16.0).round().max(1.0);
        let border_color = if error.is_some() {
            colors.error
        } else {
            colors.border
        };

        self.emit_rounded_rect(
            &mut bg_v,
            &mut bg_i,
            layout.x,
            layout.y,
            layout.width,
            layout.height,
            radius + line,
            border_color,
        );
        self.emit_rounded_rect(
            &mut bg_v,
            &mut bg_i,
            layout.x + line,
            layout.y + line,
            (layout.width - 2.0 * line).max(0.0),
            (layout.height - 2.0 * line).max(0.0),
            radius,
            colors.panel,
        );

        let inner_x = layout.x + layout.padding_x;
        let inner_width = (layout.width - 2.0 * layout.padding_x).max(0.0);
        let inner_cells = (inner_width / cell_width).floor().max(0.0) as usize;
        let text_offset = ((layout.row_height - cell_height) / 2.0).round();
        let query_text_y = layout.query_y + text_offset;

        let count = bar.count_label();
        let right_cells = right_controls_cells(&count);
        let query_room = inner_cells.saturating_sub(right_cells).saturating_sub(1);

        let caret_cells = if bar.query().is_empty() {
            self.text_renderer.append_cell_text(
                PLACEHOLDER,
                inner_x,
                query_text_y,
                query_room,
                |_| colors.muted,
                &mut text_v,
                &mut text_i,
            );
            0
        } else {
            let shown = tail_fitting_cells(bar.query(), query_room);
            self.text_renderer.append_cell_text(
                shown,
                inner_x,
                query_text_y,
                query_room,
                |_| colors.text,
                &mut text_v,
                &mut text_i,
            )
        };

        let caret_w = (cell_width * 0.12).round().max(1.5);
        let caret_x = inner_x + caret_cells as f32 * cell_width;
        self.emit_rect(
            &mut bg_v,
            &mut bg_i,
            caret_x,
            query_text_y + 1.0,
            caret_w,
            (cell_height - 2.0).max(1.0),
            colors.accent,
        );

        let mut right_edge_cells = inner_cells;
        if right_edge_cells >= CASE_BADGE.len() {
            right_edge_cells -= CASE_BADGE.len();
            let badge_x = inner_x + right_edge_cells as f32 * cell_width;
            if bar.case_sensitive() {
                self.emit_rounded_rect(
                    &mut bg_v,
                    &mut bg_i,
                    badge_x - 2.0,
                    query_text_y,
                    CASE_BADGE.len() as f32 * cell_width + 4.0,
                    cell_height,
                    3.0,
                    colors.badge_bg,
                );
            }
            let badge_color = if bar.case_sensitive() {
                colors.accent
            } else {
                colors.muted
            };
            self.text_renderer.append_cell_text(
                CASE_BADGE,
                badge_x,
                query_text_y,
                CASE_BADGE.len(),
                |_| badge_color,
                &mut text_v,
                &mut text_i,
            );
        }

        if right_edge_cells > REGEX_BADGE.len() {
            right_edge_cells -= REGEX_BADGE.len() + 1;
            let badge_x = inner_x + right_edge_cells as f32 * cell_width;
            if bar.regex() {
                self.emit_rounded_rect(
                    &mut bg_v,
                    &mut bg_i,
                    badge_x - 2.0,
                    query_text_y,
                    REGEX_BADGE.len() as f32 * cell_width + 4.0,
                    cell_height,
                    3.0,
                    colors.badge_bg,
                );
            }
            let badge_color = if bar.regex() {
                colors.accent
            } else {
                colors.muted
            };
            self.text_renderer.append_cell_text(
                REGEX_BADGE,
                badge_x,
                query_text_y,
                REGEX_BADGE.len(),
                |_| badge_color,
                &mut text_v,
                &mut text_i,
            );
        }

        if !count.is_empty() {
            let count_w = UnicodeWidthStr::width(count.as_str());
            if right_edge_cells > count_w {
                right_edge_cells -= count_w + 1;
                let count_x = inner_x + right_edge_cells as f32 * cell_width;
                let count_color = if error.is_some() || count == "0/0" {
                    colors.error
                } else {
                    colors.muted
                };
                self.text_renderer.append_cell_text(
                    &count,
                    count_x,
                    query_text_y,
                    count_w,
                    |_| count_color,
                    &mut text_v,
                    &mut text_i,
                );
            }
        }

        if let (Some(err_text), Some(err_y)) = (error, layout.error_y) {
            self.text_renderer.append_cell_text(
                err_text,
                inner_x,
                err_y + text_offset,
                inner_cells,
                |_| colors.error,
                &mut text_v,
                &mut text_i,
            );
        }

        (bg_v, bg_i, text_v, text_i)
    }

    pub(super) fn render_search_bar(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        bar: &SearchBar,
    ) {
        let (bg_v, bg_i, text_v, text_i) = self.build_search_bar_vertices(bar);
        self.draw_overlay_layers(encoder, view, (&bg_v, &bg_i), (&text_v, &text_i));
    }
}

fn tail_fitting_cells(text: &str, max_cells: usize) -> &str {
    if max_cells == 0 {
        return "";
    }
    if UnicodeWidthStr::width(text) <= max_cells {
        return text;
    }
    let mut width = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > max_cells {
            break;
        }
        width += w;
        start = idx;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_bar_layout_anchors_top_right_and_expands_for_error() {
        let normal = SearchBarLayout::new((1200.0, 800.0), 32.0, (10.0, 20.0), false);
        assert!(normal.x > 600.0);
        assert!(normal.x + normal.width < 1200.0);
        assert!(normal.y >= 32.0);
        assert!(normal.error_y.is_none());

        let with_err = SearchBarLayout::new((1200.0, 800.0), 32.0, (10.0, 20.0), true);
        assert!(with_err.height > normal.height);
        assert!(with_err.error_y.is_some());
    }

    #[test]
    fn test_tail_fitting_cells_preserves_utf8_boundaries() {
        assert_eq!(tail_fitting_cells("abcdef", 4), "cdef");
        assert_eq!(tail_fitting_cells("abc", 10), "abc");
        assert_eq!(tail_fitting_cells("ab", 0), "");
    }
}
