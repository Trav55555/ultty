//! Built-in widgets.

use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

mod badge;
mod binary_toggle;
mod button;
mod checkbox;
mod collapsible;
mod container;
mod diff;
mod divider;
mod dock;
mod image;
mod input_history;
mod list;
mod markdown;
mod modal;
mod primitives;
mod progress;
mod scroll;
mod scroll_search;
mod select;
mod semantic;
mod spinner;
mod state;
mod table;
mod tabs;
mod text;
mod toggle;
mod tree;
mod typography;

pub use badge::{Badge, BadgeVariant};
pub use button::Button;
pub use checkbox::Checkbox;
pub use collapsible::Collapsible;
pub use container::{Column, Row, Stack};
pub use diff::{parse_unified_diff, DiffKind, DiffLine, DiffMode, DiffView};
pub use divider::Divider;
pub use dock::DockLayout;
pub use image::Image;
pub use list::List;
pub use markdown::{wrapped_line_count, MarkdownView, PreparedMarkdownRow};
pub use modal::Modal;
pub use primitives::{Card, Inset, Section, Spacer};
pub use progress::ProgressBar;
pub use scroll::ScrollView;
pub use select::Select;
pub use semantic::Semantic;
pub(crate) use semantic::{send_semantics, Accessible};
pub use spinner::Spinner;
pub use state::{EmptyState, ErrorState, LoadingState};
pub use table::Table;
pub use tabs::Tabs;
pub use text::{RichText, Text, TextInput};
pub use toggle::Toggle;
pub use tree::{Tree, TreeNode};
pub use typography::{Accent, Body, Muted, Title};

use crate::event::{Event, KeyEvent};
use crate::focus::FocusManager;
use ratatui::layout::Rect;
use ratatui::Frame;
use ultty_protocol::{AppMessage, Constraints, Content, RegionId};

/// Expand tabs to eight-column stops, starting each line at column zero.
fn expand_tabs(text: &str) -> Cow<'_, str> {
    if !text.contains('\t') {
        return Cow::Borrowed(text);
    }
    expand_tabs_from_column(text, &mut 0)
}

/// The width of one line of `text`, in cells: two for a CJK character or an
/// emoji, none for a combining mark.
pub(crate) fn text_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn expand_tabs_from_column<'a>(text: &'a str, column: &mut usize) -> Cow<'a, str> {
    let mut expanded = text
        .contains('\t')
        .then(|| String::with_capacity(text.len()));
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = 8 - *column % 8;
            if let Some(output) = &mut expanded {
                output.extend(std::iter::repeat_n(' ', spaces));
            }
            *column += spaces;
        } else {
            if let Some(output) = &mut expanded {
                output.push(ch);
            }
            if ch == '\n' {
                *column = 0;
            } else {
                *column += ch.width().unwrap_or(0);
            }
        }
    }
    expanded.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Read-only focus query for widgets that render differently when focused.
///
/// Registration is not done here: the runner registers every focusable
/// widget once per frame via [`FocusManager::register_view_tree`], so
/// rendering code stays free of side effects.
pub(crate) fn is_widget_focused(widget_id: Option<&str>) -> bool {
    match widget_id {
        Some(id) => FocusManager::with_current(|fm| fm.is_focused(id)),
        None => false,
    }
}

/// Render a view tree into native protocol messages, rooted at `RegionId::ROOT`.
///
/// This is the same walk the native backend performs for child views. It is
/// exposed so tests and the mock backend can inspect the exact message tree a
/// view produces without a terminal connection.
pub fn render_view_messages(view: &dyn View) -> crate::Result<Vec<AppMessage>> {
    let mut messages = Vec::new();
    let mut next_id = 1u32;
    let mut sink = |msg: &AppMessage| -> crate::Result<()> {
        messages.push(msg.clone());
        Ok(())
    };
    render_view_to_native(view, &mut sink, RegionId::ROOT, &mut next_id, None)?;
    Ok(messages)
}

pub(crate) fn render_view_to_native(
    child: &dyn View,
    send_message: &mut dyn FnMut(&AppMessage) -> crate::Result<()>,
    parent: RegionId,
    next_id: &mut u32,
    constraint_overrides: Option<Constraints>,
) -> crate::Result<RegionId> {
    let region_id = RegionId::new(*next_id);
    *next_id += 1;

    // The user's override for this widget (ADR 0023): `None` outside an
    // override scope. Constraints, style, content and semantics are read with
    // the widget's replacement text in scope; its children (rendered below,
    // outside the scope) see their own.
    let user = crate::overrides::for_view(child).flatten();
    let hidden = user.as_ref().is_some_and(|u| u.hidden);
    let text = user.as_ref().and_then(|u| u.text.clone());
    let (constraints, style, shown) = crate::overrides::with_text(text, || {
        let mut constraints = constraint_overrides.unwrap_or_else(|| child.constraints());
        let mut style = child.style();
        if hidden {
            constraints.display = ultty_protocol::Display::None;
            return (constraints, style, None);
        }
        let mut content = child.content();
        if let Some(user) = &user {
            style = user.apply_style(style);
            content = user.apply_content(content);
        }
        (constraints, style, Some((content, child.semantics())))
    });

    send_message(&AppMessage::CreateRegion {
        id: region_id,
        parent,
        insert_index: -1,
        constraints,
        style,
    })?;
    if let Some(key) = child.native_key() {
        crate::backend::native_diff::record_native_key(region_id, key);
    }
    crate::backend::native_diff::record_native_metadata(region_id, child.native_metadata());
    if let Some(widget_id) = child.widget_id() {
        crate::backend::native_diff::record_widget(region_id, widget_id, child.is_focusable());
    }
    // A hidden widget is an empty `display: none` region, left out of the
    // accessibility tree too.
    let Some((content, semantics)) = shown else {
        let hidden = ultty_protocol::Semantics {
            hidden: true,
            ..Default::default()
        };
        send_semantics(send_message, region_id, hidden, &Content::None)?;
        return Ok(region_id);
    };

    send_semantics(send_message, region_id, semantics, &content)?;
    if content != Content::None {
        send_message(&AppMessage::SetContent {
            id: region_id,
            content,
        })?;
    }

    if let Some((sx, sy)) = child.scroll_offset() {
        send_message(&AppMessage::Scroll {
            id: region_id,
            x: sx,
            y: sy,
            animate: false,
        })?;
    }

    for i in 0..child.children_count() {
        child.render_child_native(i, send_message, region_id, next_id)?;
    }

    Ok(region_id)
}

/// Render `view` in ANSI mode with the user's overrides for it (ADR 0023).
///
/// The ANSI counterpart of the native walk: the backend draws the root
/// through it and every container draws each child through it, so an
/// override reaches any widget with an id. A hidden widget draws nothing;
/// an overridden colour or bold is painted over the widget's area after it
/// draws; replacement text is in scope while it draws.
pub fn render_view_ansi(view: &dyn View, frame: &mut Frame, area: Rect) {
    let Some(user) = crate::overrides::for_view(view) else {
        view.render_ansi(frame, area);
        return;
    };
    let user = user.unwrap_or_default();
    if user.hidden {
        return;
    }
    crate::overrides::with_text(user.text.clone(), || view.render_ansi(frame, area));
    paint_override(&user, frame, area);
}

/// Paint `user`'s colours and bold, if it sets any, over `area`.
pub(crate) fn paint_override(
    user: &crate::overrides::WidgetOverride,
    frame: &mut Frame,
    area: Rect,
) {
    if let Some(style) = user.ratatui_style() {
        let buffer = frame.buffer_mut();
        let area = area.intersection(buffer.area);
        buffer.set_style(area, style);
    }
}

/// Padding that keeps a bordered widget's children off its border. A native
/// border takes no room in the layout (spec section 10.6), so without it
/// children sit on the border line; one cell on each side matches the inner
/// area of the ANSI renderer's bordered `Block`.
pub(crate) const BORDER_PADDING: ultty_protocol::Edges<ultty_protocol::Dimension> =
    ultty_protocol::Edges {
        top: ultty_protocol::Dimension::Cells(1.0),
        right: ultty_protocol::Dimension::Cells(1.0),
        bottom: ultty_protocol::Dimension::Cells(1.0),
        left: ultty_protocol::Dimension::Cells(1.0),
    };

/// The `flex_shrink` of a widget that scrolls or fills the space left.
/// Shrinking is shared out by size, and one-line text shrinks at 1.0, so at
/// 1.0 a long list would squeeze the text beside it to nothing; this much
/// more, the list gives way first.
pub(crate) const GIVES_WAY_SHRINK: f32 = 1000.0;

/// The constraints of a region whose rows scroll inside it: it shrinks to
/// the height its parent has left instead of growing past it.
pub(crate) fn scrolling_rows() -> ultty_protocol::Constraints {
    ultty_protocol::Constraints {
        flex_shrink: GIVES_WAY_SHRINK,
        min_height: ultty_protocol::Dimension::Cells(0.0),
        overflow: ultty_protocol::Overflow {
            x: ultty_protocol::OverflowAxis::Hidden,
            y: ultty_protocol::OverflowAxis::Scroll,
        },
        ..Default::default()
    }
}

/// Trait for renderable views.
pub trait View {
    fn constraints(&self) -> ultty_protocol::Constraints {
        ultty_protocol::Constraints::default()
    }

    fn style(&self) -> ultty_protocol::Style {
        ultty_protocol::Style::default()
    }

    fn content(&self) -> ultty_protocol::Content {
        ultty_protocol::Content::None
    }

    /// What this view is, for assistive technology (ADR 0021 §4).
    ///
    /// The native backend sends it to the terminal when it adds to what
    /// the terminal derives from [`View::content`], and again when it
    /// changes. The default, role `Auto` and nothing else, leaves it all to
    /// the terminal. ANSI mode ignores it.
    fn semantics(&self) -> ultty_protocol::Semantics {
        ultty_protocol::Semantics::default()
    }

    fn children_count(&self) -> usize {
        0
    }

    fn render_child_native(
        &self,
        _index: usize,
        _send_message: &mut dyn FnMut(&ultty_protocol::AppMessage) -> crate::Result<()>,
        _parent: ultty_protocol::RegionId,
        _next_id: &mut u32,
    ) -> crate::Result<Option<ultty_protocol::RegionId>> {
        Ok(None)
    }

    fn render_ansi(&self, _frame: &mut Frame, _area: Rect) {}

    /// Visit every child view this view will render this frame.
    ///
    /// This is the structural walk used by mode-independent passes such as
    /// focus registration, so it must be implemented by every container that
    /// owns child views and must visit them in render order. Children that a
    /// widget synthesizes on the fly (table cells, tab labels) are not views
    /// and need not be visited.
    fn for_each_child(&self, _visit: &mut dyn FnMut(&dyn View)) {}

    /// Widget ID for focus management. Override in focusable widgets.
    ///
    /// IDs should be stable across renders. Immediate-mode view values are
    /// rebuilt every frame, so app code must not rely on Rust object identity
    /// for focus or interaction continuity.
    fn widget_id(&self) -> Option<&str> {
        None
    }

    /// Stable semantic key for native rendering identity.
    ///
    /// This currently defaults to `widget_id()` and is reserved for native
    /// backends that need to map immediate-mode output onto retained protocol
    /// regions. If overridden, keep the key stable for the same logical widget
    /// across frames; traversal-order identity is not stable across sibling
    /// insertions or reorders.
    fn native_key(&self) -> Option<&str> {
        self.widget_id()
    }

    /// Optional, bounded metadata attached to this native region.
    fn native_metadata(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn is_focusable(&self) -> bool {
        false
    }

    /// Whether typed characters are text for this widget (an input) rather
    /// than commands. Plain-character key remaps from a user's overrides
    /// (ADR 0023) are not applied while such a widget has focus. Wrappers
    /// that forward `is_focusable` forward this too.
    fn accepts_text(&self) -> bool {
        false
    }

    /// Apply a key to app-owned widget state.
    ///
    /// The Ulttui runner does not dispatch this through the rendered view tree:
    /// views are output generated from `Application::view()`. Use this helper
    /// from application state or specialized screens that own a widget value.
    /// App-level event handling receives the focused widget ID on `KeyEvent`.
    fn on_key(&mut self, _key: &KeyEvent) -> Option<FocusAction> {
        None
    }

    /// Apply an event to app-owned widget state.
    ///
    /// Like `on_key`, this is a helper for owners of persistent widget values,
    /// not an automatic runner dispatch hook.
    fn on_event(&mut self, _event: &Event) -> bool {
        false
    }

    /// Return scroll offset (x, y) if this view is a scroll container with non-zero offset.
    fn scroll_offset(&self) -> Option<(f32, f32)> {
        None
    }
}

pub enum FocusAction {
    Consumed,
    Next,
    Previous,
}

impl<T: View> View for &T {
    fn constraints(&self) -> ultty_protocol::Constraints {
        (*self).constraints()
    }

    fn style(&self) -> ultty_protocol::Style {
        (*self).style()
    }

    fn content(&self) -> ultty_protocol::Content {
        (*self).content()
    }

    fn semantics(&self) -> ultty_protocol::Semantics {
        (*self).semantics()
    }

    fn children_count(&self) -> usize {
        (*self).children_count()
    }

    fn render_child_native(
        &self,
        index: usize,
        send_message: &mut dyn FnMut(&ultty_protocol::AppMessage) -> crate::Result<()>,
        parent: ultty_protocol::RegionId,
        next_id: &mut u32,
    ) -> crate::Result<Option<ultty_protocol::RegionId>> {
        (*self).render_child_native(index, send_message, parent, next_id)
    }

    fn render_ansi(&self, frame: &mut Frame, area: Rect) {
        (*self).render_ansi(frame, area)
    }

    fn for_each_child(&self, visit: &mut dyn FnMut(&dyn View)) {
        (*self).for_each_child(visit)
    }

    fn widget_id(&self) -> Option<&str> {
        (*self).widget_id()
    }

    fn native_key(&self) -> Option<&str> {
        (*self).native_key()
    }

    fn native_metadata(&self) -> Vec<(String, String)> {
        (*self).native_metadata()
    }

    fn is_focusable(&self) -> bool {
        (*self).is_focusable()
    }

    fn accepts_text(&self) -> bool {
        (*self).accepts_text()
    }

    fn scroll_offset(&self) -> Option<(f32, f32)> {
        (*self).scroll_offset()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_as_wide_as_the_cells_they_fill() {
        let width = |view: &dyn View| view.constraints().width;
        let cells = ultty_protocol::Dimension::Cells;
        for (text, columns) in [("abc", 3.0), ("日本", 4.0), ("🦀", 2.0), ("e\u{301}", 1.0)] {
            assert_eq!(width(&RichText::new().text(text)), cells(columns), "{text}");
            assert_eq!(width(&Button::new(text)), cells(columns + 4.0), "{text}");
            assert_eq!(width(&Badge::new(text)), cells(columns + 2.0), "{text}");
            assert_eq!(width(&Title::new(text)), cells(columns), "{text}");
        }
    }

    #[test]
    fn the_selected_row_is_on_screen_however_far_down() {
        let shown = |view: &dyn View| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 6)).unwrap();
            terminal
                .draw(|frame| view.render_ansi(frame, frame.area()))
                .unwrap();
            format!("{:?}", terminal.backend().buffer())
        };
        let names: Vec<String> = (0..30).map(|n| format!("item-{n}")).collect();
        let list = shown(&List::new().items(names.clone()).selected(25));
        assert!(
            list.contains("item-25") && !list.contains("item-0 "),
            "{list}"
        );

        let rows = names.into_iter().map(|name| vec![name]).collect();
        let mut table = Table::new().headers(vec!["Name"]).rows(rows);
        table.move_selection(25);
        let table = shown(&table);
        assert!(
            table.contains("item-25") && table.contains("Name"),
            "{table}"
        );
    }

    #[test]
    fn rich_text_gives_every_line_a_row() {
        let red = ultty_protocol::Style::new().fg(ultty_protocol::Color::RED);
        let text = RichText::new().span("ab\nlonger", red).text(" end\nc");
        let constraints = text.constraints();
        assert_eq!(constraints.height, ultty_protocol::Dimension::Cells(3.0));
        assert_eq!(constraints.width, ultty_protocol::Dimension::Cells(10.0));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 3)).unwrap();
        terminal
            .draw(|frame| text.render_ansi(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| -> String { (0..10).map(|x| buffer[(x, y)].symbol()).collect() };
        assert_eq!(row(0).trim_end(), "ab");
        assert_eq!(row(1).trim_end(), "longer end");
        assert_eq!(row(2).trim_end(), "c");
    }

    #[test]
    fn padding_a_view_keeps_what_it_is_and_where_it_is_scrolled() {
        let title = Inset::new(Title::new("Log").id("log"), 1.0);
        assert_eq!(title.semantics(), Title::new("Log").semantics());
        assert_eq!(title.native_key(), Some("log"));

        let mut scroll = ScrollView::new();
        scroll.set_content_height(20.0);
        scroll.scroll_to(3.0);
        let offset = scroll.scroll_offset();
        assert!(offset.is_some());
        assert_eq!(Inset::new(scroll, 1.0).scroll_offset(), offset);
    }

    #[test]
    fn test_expand_tabs_no_tabs_borrowed() {
        assert!(matches!(expand_tabs("hello\n世界"), Cow::Borrowed(_)));
    }

    #[test]
    fn test_expand_tabs_stops() {
        for (input, expected) in [
            ("\t", "        "),
            ("ab\tc", "ab      c"),
            ("\t\t", "                "),
            ("12345678\t", "12345678        "),
            ("abcdefg\t", "abcdefg "),
            ("ab\n\tc", "ab\n        c"),
            ("界\tx", "界      x"),
        ] {
            assert_eq!(expand_tabs(input), expected, "{input:?}");
        }
    }

    #[test]
    fn test_rich_text_tabs_across_spans() {
        let text = RichText::new()
            .text("界")
            .span("\tc", ultty_protocol::Style::new().bold())
            .text("\nxy")
            .text("\tz");
        assert_eq!(text.spans()[1].0, "      c");
        assert!(text.spans()[1].1.bold);
        assert_eq!(text.spans()[3].0, "      z");
        let Content::RichText(native) = View::content(&text) else {
            panic!("Expected rich text");
        };
        assert_eq!(native.spans[1].text, "      c");
        assert_eq!(native.spans[3].text, "      z");
    }

    struct EmptyView;
    impl View for EmptyView {}

    struct CustomView;
    impl View for CustomView {
        fn constraints(&self) -> ultty_protocol::Constraints {
            ultty_protocol::Constraints {
                width: ultty_protocol::Dimension::Percent(50.0),
                ..Default::default()
            }
        }

        fn is_focusable(&self) -> bool {
            true
        }

        fn children_count(&self) -> usize {
            3
        }
    }

    #[test]
    fn default_constraints() {
        let v = EmptyView;
        let c = v.constraints();
        assert_eq!(c, ultty_protocol::Constraints::default());
    }

    #[test]
    fn default_style() {
        let v = EmptyView;
        let s = v.style();
        assert_eq!(s, ultty_protocol::Style::default());
    }

    #[test]
    fn default_content_is_none() {
        let v = EmptyView;
        assert_eq!(v.content(), ultty_protocol::Content::None);
    }

    #[test]
    fn default_children_count_is_zero() {
        let v = EmptyView;
        assert_eq!(v.children_count(), 0);
    }

    #[test]
    fn default_is_not_focusable() {
        let v = EmptyView;
        assert!(!v.is_focusable());
    }

    #[test]
    fn default_on_key_returns_none() {
        let mut v = EmptyView;
        let key = KeyEvent {
            key: crate::event::Key::Enter,
            modifiers: crate::event::Modifiers::default(),
            focused_id: None,
        };
        assert!(v.on_key(&key).is_none());
    }

    #[test]
    fn default_on_event_returns_false() {
        let mut v = EmptyView;
        let event = Event::FocusGained;
        assert!(!v.on_event(&event));
    }

    #[test]
    fn default_render_child_native_returns_none() {
        let v = EmptyView;
        let mut next_id = 1u32;
        let parent = ultty_protocol::RegionId::new(0);
        let mut send = |_msg: &ultty_protocol::AppMessage| -> crate::Result<()> { Ok(()) };
        let result = v.render_child_native(0, &mut send, parent, &mut next_id);
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn ref_view_delegates_constraints() {
        let v = CustomView;
        let r: &CustomView = &v;
        let c = <&CustomView as View>::constraints(&r);
        assert_eq!(c.width, ultty_protocol::Dimension::Percent(50.0));
    }

    #[test]
    fn ref_view_delegates_style() {
        let v = EmptyView;
        let r: &EmptyView = &v;
        let s = <&EmptyView as View>::style(&r);
        assert_eq!(s, ultty_protocol::Style::default());
    }

    #[test]
    fn ref_view_delegates_content() {
        let v = EmptyView;
        let r: &EmptyView = &v;
        assert_eq!(
            <&EmptyView as View>::content(&r),
            ultty_protocol::Content::None
        );
    }

    #[test]
    fn ref_view_delegates_children_count() {
        let v = CustomView;
        let r: &CustomView = &v;
        assert_eq!(<&CustomView as View>::children_count(&r), 3);
    }

    #[test]
    fn ref_view_delegates_is_focusable() {
        let v = CustomView;
        let r: &CustomView = &v;
        assert!(<&CustomView as View>::is_focusable(&r));
    }

    #[test]
    fn ref_view_empty_not_focusable() {
        let v = EmptyView;
        let r: &EmptyView = &v;
        assert!(!<&EmptyView as View>::is_focusable(&r));
    }

    #[test]
    fn focus_action_consumed() {
        let a = FocusAction::Consumed;
        assert!(matches!(a, FocusAction::Consumed));
    }

    #[test]
    fn focus_action_next() {
        let a = FocusAction::Next;
        assert!(matches!(a, FocusAction::Next));
    }

    #[test]
    fn focus_action_previous() {
        let a = FocusAction::Previous;
        assert!(matches!(a, FocusAction::Previous));
    }

    #[test]
    fn text_content_via_view() {
        let t = Text::new("hello");
        let content = <Text as View>::content(&t);
        match content {
            ultty_protocol::Content::Text(tc) => assert_eq!(tc.text, "hello"),
            _ => panic!("Expected Text content"),
        }
    }

    #[test]
    fn text_not_focusable() {
        let t = Text::new("test");
        assert!(!t.is_focusable());
    }

    #[test]
    fn text_has_intrinsic_height_constraints() {
        let t = Text::new("test");
        let c = <Text as View>::constraints(&t);
        assert_eq!(c.display, ultty_protocol::Display::Flex);
        assert_eq!(c.width, ultty_protocol::Dimension::Percent(100.0));
        assert_eq!(c.height, ultty_protocol::Dimension::Cells(1.0));
        assert_eq!(c.flex_shrink, 1.0);
    }

    #[test]
    fn text_default_style() {
        let t = Text::new("test");
        let s = <Text as View>::style(&t);
        assert_eq!(s, ultty_protocol::Style::default());
    }

    #[test]
    fn text_no_children() {
        let t = Text::new("test");
        assert_eq!(<Text as View>::children_count(&t), 0);
    }

    #[test]
    fn text_content_accessor() {
        let t = Text::new("hello world");
        assert_eq!(t.content(), "hello world");
    }

    #[test]
    fn text_from_string() {
        let t = Text::new(String::from("owned"));
        assert_eq!(t.content(), "owned");
    }

    #[test]
    fn rich_text_empty() {
        let rt = RichText::new();
        assert!(rt.spans().is_empty());
    }

    #[test]
    fn rich_text_builder() {
        let rt = RichText::new()
            .text("hello ")
            .span("world", ultty_protocol::Style::new().bold());
        assert_eq!(rt.spans().len(), 2);
        assert_eq!(rt.spans()[0].0, "hello ");
        assert_eq!(rt.spans()[1].0, "world");
        assert!(rt.spans()[1].1.bold);
    }

    #[test]
    fn rich_text_content_via_view() {
        let rt = RichText::new().text("test");
        let content = <RichText as View>::content(&rt);
        assert!(matches!(content, ultty_protocol::Content::RichText(_)));
    }

    #[test]
    fn rich_text_not_focusable() {
        let rt = RichText::new();
        assert!(!rt.is_focusable());
    }

    #[test]
    fn text_input_default() {
        let input = TextInput::new();
        assert_eq!(input.current_value(), "");
        assert_eq!(input.cursor_position(), 0);
        assert!(input.selection().is_none());
    }

    #[test]
    fn text_input_with_value() {
        let input = TextInput::new().value("hello");
        assert_eq!(input.current_value(), "hello");
        assert_eq!(input.cursor_position(), 5);
    }

    #[test]
    fn text_input_with_placeholder() {
        let input = TextInput::new().placeholder("Enter text...");
        assert_eq!(input.current_value(), "");
    }

    #[test]
    fn text_input_multiline() {
        let input = TextInput::new().multiline();
        assert!(input.is_focusable());
    }

    #[test]
    fn text_input_is_focusable() {
        let input = TextInput::new();
        assert!(input.is_focusable());
    }

    #[test]
    fn text_input_content_is_widget() {
        let input = TextInput::new().value("test");
        let content = <TextInput as View>::content(&input);
        assert!(matches!(content, ultty_protocol::Content::Widget(_)));
    }
}
