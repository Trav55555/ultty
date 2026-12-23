//! Table widget with column headers and row data.

use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{
    Block, Borders, Cell, Row as RatatuiRow, Table as RatatuiTable, TableState,
};
use ratatui::Frame;

use super::View;
use crate::theme::{to_ratatui_color, Theme};
use ultty_protocol::{
    AppMessage, Constraints, Dimension, Display, FlexDirection, RegionId, Role, Semantics,
    SetPosition, Style as ProtoStyle, TextContent,
};

/// A table with headers and selectable rows.
///
/// With more rows than fit, the rows scroll under the header to keep the
/// selected one on screen; as with [`List`](super::List), in native mode
/// that takes a parent that bounds the table's height.
#[derive(Default)]
pub struct Table {
    id: Option<String>,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    selected: usize,
    column_widths: Vec<f32>,
    max_columns: usize,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Table")
            .field("headers", &self.headers)
            .field("rows_count", &self.rows.len())
            .field("selected", &self.selected)
            .finish()
    }
}

impl Table {
    /// Give this widget an id so focus, `ulttyctl regions` and user overrides
    /// (ADR 0023) can reach it.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn headers(mut self, headers: Vec<impl Into<String>>) -> Self {
        self.headers = headers.into_iter().map(Into::into).collect();
        self.max_columns = self
            .headers
            .len()
            .max(self.rows.iter().map(Vec::len).max().unwrap_or(0));
        self
    }

    pub fn rows(mut self, rows: Vec<Vec<impl Into<String>>>) -> Self {
        self.rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(Into::into).collect())
            .collect();
        self.max_columns = self
            .headers
            .len()
            .max(self.rows.iter().map(Vec::len).max().unwrap_or(0));
        self
    }

    pub fn column_widths(mut self, widths: Vec<f32>) -> Self {
        self.column_widths = widths;
        self
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected_row(&self) -> Option<&Vec<String>> {
        self.rows.get(self.selected)
    }

    pub fn move_selection(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        if delta > 0 {
            self.selected = (self.selected + delta as usize).min(self.rows.len() - 1);
        } else {
            let abs = (-delta) as usize;
            self.selected = self.selected.saturating_sub(abs);
        }
    }

    pub fn select_first(&mut self) {
        self.selected = 0;
    }

    pub fn select_last(&mut self) {
        if !self.rows.is_empty() {
            self.selected = self.rows.len() - 1;
        }
    }

    /// Fixed width for `column`, if one was given via `column_widths`.
    /// Columns without a width share the remaining space equally.
    fn column_width(&self, column: usize) -> Option<f32> {
        self.column_widths.get(column).copied()
    }

    fn column_count(&self) -> usize {
        self.max_columns
    }

    /// Native row `index` (0 is the header row) with `cells`.
    fn row_view<'a>(
        &self,
        index: usize,
        cells: &'a [String],
        style: ProtoStyle,
        selected: bool,
    ) -> TableRow<'a> {
        let columns = self.column_count();
        let cell_role = if index == 0 {
            Role::ColumnHeader
        } else {
            Role::Cell
        };
        TableRow {
            cells: cells
                .iter()
                .enumerate()
                .map(|(col, text)| TableCell {
                    text,
                    style: ProtoStyle {
                        fg: style.fg,
                        bold: style.bold,
                        ..ProtoStyle::default()
                    },
                    width: self.column_width(col),
                    role: cell_role,
                    position: set_position(col, columns),
                })
                .collect(),
            style,
            selected,
            position: set_position(index, 1 + self.rows.len()),
        }
    }
}

/// The 1-based place of item `index` in a set of `size`.
fn set_position(index: usize, size: usize) -> SetPosition {
    let wire = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    SetPosition {
        index: wire(index + 1),
        size: wire(size),
    }
}

/// Header row style, shared by both render modes.
fn header_style(theme: &Theme) -> ProtoStyle {
    ProtoStyle::new().fg(theme.primary).bold()
}

/// Selected data row style, shared by both render modes.
fn selected_row_style(theme: &Theme) -> ProtoStyle {
    ProtoStyle::new()
        .fg(theme.selection.fg)
        .bg(theme.selection.bg)
        .bold()
}

fn to_ratatui_style(style: &ProtoStyle) -> Style {
    let mut out = Style::default();
    if let Some(fg) = style.fg {
        out = out.fg(to_ratatui_color(fg));
    }
    if let Some(bg) = style.bg {
        out = out.bg(to_ratatui_color(bg));
    }
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    out
}

/// The native region a table's data rows scroll in, under its header row.
/// Without content or semantics, it is a `Group` to assistive technology.
struct TableBody<'a> {
    table: &'a Table,
}

impl View for TableBody<'_> {
    fn constraints(&self) -> Constraints {
        Constraints {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            width: Dimension::Percent(100.0),
            ..super::scrolling_rows()
        }
    }

    fn children_count(&self) -> usize {
        self.table.rows.len()
    }

    fn render_child_native(
        &self,
        index: usize,
        send_message: &mut dyn FnMut(&AppMessage) -> crate::Result<()>,
        parent: RegionId,
        next_id: &mut u32,
    ) -> crate::Result<Option<RegionId>> {
        let Some(cells) = self.table.rows.get(index) else {
            return Ok(None);
        };
        let selected = index == self.table.selected;
        let style = if selected {
            selected_row_style(&Theme::current())
        } else {
            ProtoStyle::default()
        };
        let row = self.table.row_view(index + 1, cells, style, selected);
        let id = super::render_view_to_native(&row, send_message, parent, next_id, None)?;
        if selected {
            crate::backend::native_diff::record_keep_in_view(id);
        }
        Ok(Some(id))
    }
}

/// One native table row, a line high (the terminal does not size a region
/// to its text): a flex row of `TableCell`s, a `Row` with its
/// place among the table's rows (the header row first) and whether it is
/// the selected row.
struct TableRow<'a> {
    cells: Vec<TableCell<'a>>,
    style: ProtoStyle,
    selected: bool,
    position: SetPosition,
}

impl View for TableRow<'_> {
    fn constraints(&self) -> Constraints {
        Constraints {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            width: Dimension::Percent(100.0),
            height: Dimension::Cells(1.0),
            ..Default::default()
        }
    }

    fn style(&self) -> ProtoStyle {
        self.style.clone()
    }

    fn semantics(&self) -> Semantics {
        Semantics {
            role: Role::Row,
            position: Some(self.position),
            selected: self.selected,
            ..Semantics::default()
        }
    }

    fn children_count(&self) -> usize {
        self.cells.len()
    }

    fn render_child_native(
        &self,
        index: usize,
        send_message: &mut dyn FnMut(&AppMessage) -> crate::Result<()>,
        parent: RegionId,
        next_id: &mut u32,
    ) -> crate::Result<Option<RegionId>> {
        match self.cells.get(index) {
            Some(cell) => Ok(Some(super::render_view_to_native(
                cell,
                send_message,
                parent,
                next_id,
                None,
            )?)),
            None => Ok(None),
        }
    }
}

/// One native table cell: fixed width when the column has one, else flex.
/// A `Cell`, or a `ColumnHeader` in the header row, with its column. It has
/// its row's text style, which regions do not inherit.
struct TableCell<'a> {
    text: &'a str,
    style: ProtoStyle,
    width: Option<f32>,
    role: Role,
    position: SetPosition,
}

impl View for TableCell<'_> {
    fn constraints(&self) -> Constraints {
        match self.width {
            Some(width) => Constraints {
                display: Display::Flex,
                width: Dimension::Cells(width),
                height: Dimension::Cells(1.0),
                flex_shrink: 0.0,
                ..Default::default()
            },
            None => Constraints {
                display: Display::Flex,
                height: Dimension::Cells(1.0),
                flex_grow: 1.0,
                ..Default::default()
            },
        }
    }

    fn style(&self) -> ProtoStyle {
        self.style.clone()
    }

    fn content(&self) -> ultty_protocol::Content {
        ultty_protocol::Content::Text(TextContent::new(self.text))
    }

    fn semantics(&self) -> Semantics {
        Semantics {
            role: self.role,
            position: Some(self.position),
            ..Semantics::default()
        }
    }
}

impl View for Table {
    fn widget_id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn constraints(&self) -> Constraints {
        Constraints {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            width: Dimension::Percent(100.0),
            padding: super::BORDER_PADDING,
            flex_shrink: super::SCROLLING_ROWS_SHRINK,
            min_height: Dimension::Cells(0.0),
            ..Default::default()
        }
    }

    fn style(&self) -> ProtoStyle {
        ProtoStyle::new().border(ultty_protocol::BorderStyle::thin())
    }

    fn semantics(&self) -> Semantics {
        Semantics {
            role: Role::Table,
            ..Semantics::default()
        }
    }

    /// The header row, and the region the data rows scroll in.
    fn children_count(&self) -> usize {
        1 + usize::from(!self.rows.is_empty())
    }

    fn render_child_native(
        &self,
        index: usize,
        send_message: &mut dyn FnMut(&AppMessage) -> crate::Result<()>,
        parent: RegionId,
        next_id: &mut u32,
    ) -> crate::Result<Option<RegionId>> {
        match index {
            0 => {
                let style = header_style(&Theme::current());
                let header = self.row_view(0, &self.headers, style, false);
                super::render_view_to_native(&header, send_message, parent, next_id, None)
            }
            1 if !self.rows.is_empty() => {
                let body = TableBody { table: self };
                super::render_view_to_native(&body, send_message, parent, next_id, None)
            }
            _ => return Ok(None),
        }
        .map(Some)
    }

    fn render_ansi(&self, frame: &mut Frame, area: Rect) {
        let theme = Theme::current();
        let widths: Vec<Constraint> = (0..self.column_count())
            .map(|col| match self.column_width(col) {
                Some(width) => Constraint::Length(width as u16),
                None => Constraint::Fill(1),
            })
            .collect();

        let header_cells: Vec<Cell> = self
            .headers
            .iter()
            .map(|h| Cell::from(h.as_str()).style(to_ratatui_style(&header_style(&theme))))
            .collect();
        let header = RatatuiRow::new(header_cells);

        let rows: Vec<RatatuiRow> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let cells: Vec<Cell> = row.iter().map(|c| Cell::from(c.as_str())).collect();
                let style = if i == self.selected {
                    to_ratatui_style(&selected_row_style(&theme))
                } else {
                    Style::default()
                };
                RatatuiRow::new(cells).style(style)
            })
            .collect();

        let table = RatatuiTable::new(rows, widths)
            .header(header)
            .block(Block::default().borders(Borders::ALL).title("Table"));

        let selected = (!self.rows.is_empty()).then_some(self.selected);
        let mut state = TableState::default().with_selected(selected);
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn on_event(&mut self, event: &crate::event::Event) -> bool {
        if let crate::event::Event::Mouse(mouse) = event {
            match mouse.kind {
                crate::event::MouseEventKind::ScrollUp => {
                    self.move_selection(-3);
                    return true;
                }
                crate::event::MouseEventKind::ScrollDown => {
                    self.move_selection(3);
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn on_key(&mut self, key: &crate::event::KeyEvent) -> Option<super::FocusAction> {
        use crate::event::Key;
        match key.key {
            Key::Char('j') | Key::Down => {
                self.move_selection(1);
                Some(super::FocusAction::Consumed)
            }
            Key::Char('k') | Key::Up => {
                self.move_selection(-1);
                Some(super::FocusAction::Consumed)
            }
            Key::Char('g') => {
                self.select_first();
                Some(super::FocusAction::Consumed)
            }
            Key::Char('G') => {
                self.select_last();
                Some(super::FocusAction::Consumed)
            }
            Key::Tab if key.modifiers.shift => Some(super::FocusAction::Previous),
            Key::Tab => Some(super::FocusAction::Next),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, Key, KeyEvent, Modifiers, MouseEvent, MouseEventKind};
    use crate::widgets::FocusAction;

    #[test]
    fn table_navigation() {
        let mut table = Table::new().headers(vec!["Name", "Age"]).rows(vec![
            vec!["Alice", "30"],
            vec!["Bob", "25"],
            vec!["Carol", "35"],
        ]);

        assert_eq!(table.selected_index(), 0);
        table.move_selection(1);
        assert_eq!(table.selected_index(), 1);
        table.select_last();
        assert_eq!(table.selected_index(), 2);
        table.select_first();
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_bounds() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);

        table.move_selection(100);
        assert_eq!(table.selected_index(), 1);
        table.move_selection(-100);
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_selected_row() {
        let table = Table::new()
            .headers(vec!["Name"])
            .rows(vec![vec!["Alice"], vec!["Bob"]]);

        assert_eq!(table.selected_row(), Some(&vec!["Alice".to_string()]));
    }

    #[test]
    fn table_empty() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(Vec::<Vec<String>>::new());
        table.move_selection(1);
        assert_eq!(table.selected_index(), 0);
        assert_eq!(table.selected_row(), None);
    }

    #[test]
    fn table_default_values() {
        let table = Table::default();
        assert_eq!(table.selected_index(), 0);
        assert_eq!(table.selected_row(), None);
    }

    #[test]
    fn table_new_is_default() {
        let table = Table::new();
        assert_eq!(table.selected_index(), 0);
        assert_eq!(table.selected_row(), None);
    }

    fn native_messages(table: &Table) -> Vec<AppMessage> {
        crate::widgets::render_view_messages(table).unwrap()
    }

    fn created_constraints(messages: &[AppMessage], parent: RegionId) -> Vec<Constraints> {
        messages
            .iter()
            .filter_map(|m| match m {
                AppMessage::CreateRegion {
                    parent: p,
                    constraints,
                    ..
                } if *p == parent => Some(constraints.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn native_cells_use_column_widths_and_flex_for_the_rest() {
        let table = Table::new()
            .headers(vec!["A", "B", "C"])
            .column_widths(vec![10.0, 5.0])
            .rows(vec![vec!["1", "2", "3"]]);
        let messages = native_messages(&table);

        // Region 1 is the table, region 2 the header row.
        let header_cells = created_constraints(&messages, RegionId::new(2));
        assert_eq!(header_cells.len(), 3);
        assert_eq!(header_cells[0].width, Dimension::Cells(10.0));
        assert_eq!(header_cells[0].flex_grow, 0.0);
        assert_eq!(header_cells[1].width, Dimension::Cells(5.0));
        assert_eq!(header_cells[2].width, Dimension::Auto);
        assert_eq!(header_cells[2].flex_grow, 1.0);

        let row_group = RegionId::new(6);
        let data_row_id = messages
            .iter()
            .find_map(|m| match m {
                AppMessage::CreateRegion { id, parent, .. } if *parent == row_group => Some(*id),
                _ => None,
            })
            .expect("data row region");
        let data_cells = created_constraints(&messages, data_row_id);
        assert_eq!(data_cells.len(), 3);
        assert_eq!(data_cells[0].width, Dimension::Cells(10.0));
        assert_eq!(data_cells[2].flex_grow, 1.0);
    }

    /// Region 5, the group of data rows, leaves its role to the terminal.
    #[test]
    fn native_table_is_rows_of_cells_under_column_headers() {
        let mut table = Table::new()
            .headers(vec!["Name", "Age"])
            .rows(vec![vec!["Ada", "36"], vec!["Bob", "25"]]);
        table.move_selection(1);
        /// Region, role, position and whether it is selected.
        type Sent = (u32, Role, Option<(u32, u32)>, bool);
        let semantics: Vec<Sent> = native_messages(&table)
            .into_iter()
            .filter_map(|message| match message {
                AppMessage::SetSemantics { id, semantics } => Some((
                    id.0,
                    semantics.role,
                    semantics
                        .position
                        .map(|position| (position.index, position.size)),
                    semantics.selected,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            semantics,
            [
                (1, Role::Table, None, false),
                (2, Role::Row, Some((1, 3)), false),
                (3, Role::ColumnHeader, Some((1, 2)), false),
                (4, Role::ColumnHeader, Some((2, 2)), false),
                (6, Role::Row, Some((2, 3)), false),
                (7, Role::Cell, Some((1, 2)), false),
                (8, Role::Cell, Some((2, 2)), false),
                (9, Role::Row, Some((3, 3)), true),
                (10, Role::Cell, Some((1, 2)), false),
                (11, Role::Cell, Some((2, 2)), false),
            ]
        );
    }

    #[test]
    fn native_header_row_uses_theme_primary() {
        let theme = Theme::dark();
        Theme::set_current(theme.clone());
        let table = Table::new().headers(vec!["A"]).rows(vec![vec!["1"]]);
        let messages = native_messages(&table);

        let header_style = messages
            .iter()
            .find_map(|m| match m {
                AppMessage::CreateRegion { id, style, .. } if *id == RegionId::new(2) => {
                    Some(style.clone())
                }
                _ => None,
            })
            .expect("header row region");
        assert_eq!(header_style.fg, Some(theme.primary));
        assert!(header_style.bold);
    }

    /// The terminal draws a region's text in the region's own style, so a
    /// row's colours have to be on its cells.
    #[test]
    fn native_cells_have_the_text_style_of_their_row() {
        let theme = Theme::dark();
        Theme::set_current(theme.clone());
        let table = Table::new()
            .headers(vec!["A"])
            .rows(vec![vec!["1"], vec!["2"]]);
        let messages = native_messages(&table);
        let cell_style = |text: &str| {
            let cell = messages.iter().find_map(|m| match m {
                AppMessage::SetContent {
                    id,
                    content: ultty_protocol::Content::Text(content),
                } if content.text == text => Some(*id),
                _ => None,
            });
            messages
                .iter()
                .find_map(|m| match m {
                    AppMessage::CreateRegion { id, style, .. } if Some(*id) == cell => {
                        Some((style.fg, style.bold))
                    }
                    _ => None,
                })
                .expect("cell region")
        };
        assert_eq!(cell_style("A"), (Some(theme.primary), true));
        assert_eq!(cell_style("1"), (Some(theme.selection.fg), true));
        assert_eq!(cell_style("2"), (None, false));
    }

    #[test]
    fn ansi_columns_use_fixed_widths_and_rows_follow_header_directly() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let theme = Theme::dark();
        Theme::set_current(theme.clone());
        let table = Table::new()
            .headers(vec!["AA", "BB", "CC"])
            .column_widths(vec![4.0, 3.0])
            .rows(vec![vec!["x", "y", "z"]]);
        let mut terminal = Terminal::new(TestBackend::new(24, 5)).unwrap();
        terminal
            .draw(|frame| table.render_ansi(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();

        // Border takes column 0; columns are 4 and 3 wide with 1 cell spacing.
        assert_eq!(buffer[(1, 1)].symbol(), "A");
        assert_eq!(buffer[(6, 1)].symbol(), "B");
        assert_eq!(buffer[(10, 1)].symbol(), "C");
        assert_eq!(
            buffer[(1, 1)].fg,
            to_ratatui_color(theme.primary),
            "header uses theme.primary"
        );
        assert_eq!(buffer[(1, 2)].symbol(), "x");
        assert_eq!(buffer[(6, 2)].symbol(), "y");
        assert_eq!(buffer[(10, 2)].symbol(), "z");
    }

    #[test]
    fn table_selected_row_after_move() {
        let mut table = Table::new().headers(vec!["Name"]).rows(vec![
            vec!["Alice"],
            vec!["Bob"],
            vec!["Carol"],
        ]);

        table.move_selection(2);
        assert_eq!(table.selected_row(), Some(&vec!["Carol".to_string()]));
    }

    #[test]
    fn table_select_first_after_move() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"], vec!["c"]]);
        table.move_selection(2);
        assert_eq!(table.selected_index(), 2);
        table.select_first();
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_select_last_on_empty() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(Vec::<Vec<String>>::new());
        table.select_last();
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_move_selection_negative_from_zero() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);
        table.move_selection(-1);
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_move_selection_clamps_to_last() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"], vec!["c"]]);
        table.move_selection(10);
        assert_eq!(table.selected_index(), 2);
    }

    #[test]
    fn table_constraints() {
        let table = Table::new();
        let c = <Table as View>::constraints(&table);
        assert_eq!(c.display, Display::Flex);
        assert_eq!(c.flex_direction, FlexDirection::Column);
        assert_eq!(c.width, Dimension::Percent(100.0));
    }

    #[test]
    fn table_children_are_the_header_and_the_group_of_rows() {
        let table = Table::new()
            .headers(vec!["A"])
            .rows(vec![vec!["1"], vec!["2"], vec!["3"]]);
        assert_eq!(<Table as View>::children_count(&table), 2);
    }

    #[test]
    fn table_children_count_no_rows() {
        let table = Table::new()
            .headers(vec!["A"])
            .rows(Vec::<Vec<String>>::new());
        assert_eq!(<Table as View>::children_count(&table), 1);
    }

    #[test]
    fn table_is_focusable() {
        let table = Table::new();
        assert!(table.is_focusable());
    }

    #[test]
    fn table_style_has_border() {
        let table = Table::new();
        let style = <Table as View>::style(&table);
        assert_ne!(style.border.style, ultty_protocol::BorderType::None);
    }

    fn key(k: Key) -> KeyEvent {
        KeyEvent {
            key: k,
            modifiers: Modifiers::default(),
            focused_id: None,
        }
    }

    fn key_with_shift(k: Key) -> KeyEvent {
        KeyEvent {
            key: k,
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
            focused_id: None,
        }
    }

    #[test]
    fn table_on_key_j_moves_down() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);
        let result = table.on_key(&key(Key::Char('j')));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 1);
    }

    #[test]
    fn table_on_key_down_moves_down() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);
        let result = table.on_key(&key(Key::Down));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 1);
    }

    #[test]
    fn table_on_key_k_moves_up() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);
        table.move_selection(1);
        let result = table.on_key(&key(Key::Char('k')));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_on_key_up_moves_up() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"]]);
        table.move_selection(1);
        let result = table.on_key(&key(Key::Up));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_on_key_g_selects_first() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"], vec!["c"]]);
        table.move_selection(2);
        let result = table.on_key(&key(Key::Char('g')));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 0);
    }

    #[test]
    fn table_on_key_shift_g_selects_last() {
        let mut table = Table::new()
            .headers(vec!["X"])
            .rows(vec![vec!["a"], vec!["b"], vec!["c"]]);
        let result = table.on_key(&key(Key::Char('G')));
        assert!(matches!(result, Some(FocusAction::Consumed)));
        assert_eq!(table.selected_index(), 2);
    }

    #[test]
    fn table_on_key_tab_focus_next() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![vec!["a"]]);
        let result = table.on_key(&key(Key::Tab));
        assert!(matches!(result, Some(FocusAction::Next)));
    }

    #[test]
    fn table_on_key_shift_tab_focus_previous() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![vec!["a"]]);
        let result = table.on_key(&key_with_shift(Key::Tab));
        assert!(matches!(result, Some(FocusAction::Previous)));
    }

    #[test]
    fn table_on_key_unhandled_returns_none() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![vec!["a"]]);
        let result = table.on_key(&key(Key::Char('z')));
        assert!(result.is_none());
    }

    #[test]
    fn table_on_event_scroll_up() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![
            vec!["a"],
            vec!["b"],
            vec!["c"],
            vec!["d"],
            vec!["e"],
        ]);
        table.move_selection(4);
        assert_eq!(table.selected_index(), 4);

        let event = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            x: 0,
            y: 0,
            modifiers: Modifiers::default(),
        });
        let handled = table.on_event(&event);
        assert!(handled);
        assert_eq!(table.selected_index(), 1);
    }

    #[test]
    fn table_on_event_scroll_down() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![
            vec!["a"],
            vec!["b"],
            vec!["c"],
            vec!["d"],
            vec!["e"],
        ]);

        let event = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            x: 0,
            y: 0,
            modifiers: Modifiers::default(),
        });
        let handled = table.on_event(&event);
        assert!(handled);
        assert_eq!(table.selected_index(), 3);
    }

    #[test]
    fn table_on_event_non_scroll_ignored() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![vec!["a"]]);

        let event = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            x: 0,
            y: 0,
            modifiers: Modifiers::default(),
        });
        let handled = table.on_event(&event);
        assert!(!handled);
    }

    #[test]
    fn table_on_event_non_mouse_ignored() {
        let mut table = Table::new().headers(vec!["X"]).rows(vec![vec!["a"]]);

        let handled = table.on_event(&Event::FocusGained);
        assert!(!handled);
    }
}
