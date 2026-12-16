//! Differential tests over storage parameters (ADR 0022).
//!
//! History page size and style-table collection are storage details: no
//! stream may show different content because of them. These tests run the
//! same random stream twice, once as shipped and once with a parameter
//! pushed to its extreme (pages of two to four rows; collection after every
//! few new styles), and require the two runs to agree after every step on
//! the cursor and its state, every visible row, every scrollback row
//! (cells, grapheme extras, wrapped, marks, anchors), `history_len` and the
//! anchors. `Terminal::check_integrity` runs after every step of both.
//!
//! They replace the slice-2 oracle, which compared against a frozen copy
//! of the storage from before the migration; that copy went with slice 6.
//! What they no longer catch is a change in behaviour that every parameter
//! setting shares; conformance and the other tests cover that.
//!
//! The streams are `tests/support/streams.rs` (the ones `tests/integrity.rs`
//! uses) plus fragments aimed at storage: scroll regions with IL, DL, SU,
//! SD and reverse index, wide characters and clusters at the margins, SGR
//! churn, shell marks, bursts of lines that fill and evict a small
//! scrollback, and resizes.
//!
//! 1024 cases each by default; set `ULTTY_ORACLE_CASES` for a longer run.

use proptest::prelude::*;

use crate::ansi::{AnsiOutput, AnsiParser};
use crate::grid::{Buffer, Cell, Dimensions, Row, RowView, Terminal, TerminalHandler};

#[path = "../../tests/support/streams.rs"]
mod streams;

use streams::Step;

#[derive(Debug, Clone)]
enum Op {
    /// Bytes or a resize, as `tests/integrity.rs` makes them.
    Stream(Step),
    /// Resize to this many rows, keeping the width: rows move between the
    /// screen and scrollback without reflow.
    Height(u16),
    /// Resize to this many columns, keeping the height: reflow.
    Width(u16),
    /// `Terminal::set_scrollback_limit`.
    ScrollbackLimit(usize),
    /// Scroll the viewport back this many rows; 0 returns to the bottom.
    ScrollView(usize),
    /// Rewrite the row this many rows above the bottom of the active
    /// buffer, as an inline surface does (`Buffer::replace_row`).
    ReplaceRow(usize, String),
}

/// SGR changes between bits of text, so rows hold many style runs.
fn sgr_churn() -> impl Strategy<Value = Vec<u8>> {
    let sgr = prop::sample::select(vec![
        "\x1b[0m",
        "\x1b[1m",
        "\x1b[1;3;4m",
        "\x1b[4:3m",
        "\x1b[7m",
        "\x1b[9;2m",
        "\x1b[31m",
        "\x1b[38;5;196m",
        "\x1b[48;5;21m",
        "\x1b[38;2;1;2;3m",
        "\x1b[48;2;250;0;7m",
        "\x1b[58;5;3m",
        "\x1b[39;49m",
        "\x1b[22;23;24;27m",
    ]);
    prop::collection::vec((sgr, streams::text()), 1..6).prop_map(|parts| {
        let mut out = Vec::new();
        for (sgr, text) in parts {
            out.extend(sgr.as_bytes());
            out.extend(text);
        }
        out
    })
}

/// OSC 133 shell marks around a line of text.
fn shell_marks() -> impl Strategy<Value = Vec<u8>> {
    let mark = prop::sample::select(vec![
        "\x1b]133;A\x07",
        "\x1b]133;B\x07",
        "\x1b]133;C\x07",
        "\x1b]133;D;0\x07",
        "\x1b]133;D;1\x1b\\",
    ]);
    prop::collection::vec((mark, streams::text()), 1..5).prop_map(|parts| {
        let mut out = Vec::new();
        for (mark, text) in parts {
            out.extend(mark.as_bytes());
            out.extend(text);
            out.extend(b"\r\n");
        }
        out
    })
}

/// A scroll region, then line operations inside and around it.
fn region_ops() -> impl Strategy<Value = Vec<u8>> {
    let op = prop_oneof![
        Just(b"\n".to_vec()),
        Just(b"\x1bM".to_vec()),
        Just(b"\x1bD".to_vec()),
        (0u16..=4).prop_map(|n| format!("\x1b[{n}L").into_bytes()),
        (0u16..=4).prop_map(|n| format!("\x1b[{n}M").into_bytes()),
        (0u16..=4).prop_map(|n| format!("\x1b[{n}S").into_bytes()),
        (0u16..=4).prop_map(|n| format!("\x1b[{n}T").into_bytes()),
        (1u16..=13).prop_map(|r| format!("\x1b[{r}H").into_bytes()),
        streams::text(),
    ];
    (1u16..=13, 1u16..=13, prop::collection::vec(op, 1..12)).prop_map(|(top, bottom, ops)| {
        let mut out = format!("\x1b[{top};{bottom}r\x1b[{bottom}H").into_bytes();
        for op in ops {
            out.extend(op);
        }
        out
    })
}

/// Wide characters and clusters printed at or next to the right margin.
fn at_margin() -> impl Strategy<Value = Vec<u8>> {
    let place = prop_oneof![
        Just("\x1b[999C".to_string()),
        Just("\x1b[999C\x08".to_string()),
        (1u16..=41).prop_map(|c| format!("\x1b[{c}G")),
    ];
    let glyph = prop::sample::select(vec![
        "\u{4e2d}",
        "\u{4e2d}\u{6587}",
        "\u{1f600}",
        "e\u{301}",
        "\u{1f44d}\u{1f3fd}",
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        "\u{2764}\u{fe0f}",
        "\u{1f1fa}\u{1f1f8}",
        "a\u{4e2d}",
    ]);
    prop::collection::vec((place, glyph), 1..5).prop_map(|parts| {
        let mut out = Vec::new();
        for (place, glyph) in parts {
            out.extend(place.as_bytes());
            out.extend(glyph.as_bytes());
        }
        out
    })
}

/// Many lines at once, to fill scrollback and evict from it.
fn burst() -> impl Strategy<Value = Vec<u8>> {
    (streams::text(), 1usize..40).prop_map(|(line, count)| {
        let mut out = Vec::new();
        for _ in 0..count {
            out.extend(&line);
            out.extend(b"\r\n");
        }
        out
    })
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => streams::step().prop_map(Op::Stream),
        3 => sgr_churn().prop_map(|b| Op::Stream(Step::Bytes(b))),
        2 => shell_marks().prop_map(|b| Op::Stream(Step::Bytes(b))),
        3 => region_ops().prop_map(|b| Op::Stream(Step::Bytes(b))),
        2 => at_margin().prop_map(|b| Op::Stream(Step::Bytes(b))),
        2 => burst().prop_map(|b| Op::Stream(Step::Bytes(b))),
        2 => (1u16..=12).prop_map(Op::Height),
        1 => (1u16..=40).prop_map(Op::Width),
        1 => (0usize..=30).prop_map(Op::ScrollbackLimit),
        1 => (0usize..=20).prop_map(Op::ScrollView),
        1 => (0usize..=30, "[a-z \u{4e2d}]{0,12}").prop_map(|(at, text)| Op::ReplaceRow(at, text)),
    ]
}

/// What a row shows: everything storage must keep, nothing it may not.
#[derive(Debug, PartialEq)]
struct RowSnapshot {
    cells: Vec<Cell>,
    extras: Vec<(u16, Vec<char>)>,
    wrapped: bool,
    marks: String,
    anchor: String,
}

#[derive(Debug, PartialEq)]
struct BufferSnapshot {
    history_len: usize,
    max_history: usize,
    scroll_offset: usize,
    /// Rows from the top of the viewport, as `visible_row` gives them.
    visible: Vec<RowSnapshot>,
    /// Every row, oldest scrollback row first, as `row_at` gives them.
    rows: Vec<RowSnapshot>,
    /// `marks_at` and `anchor_at` for every row, which skip the decode.
    heads: Vec<(String, String)>,
    /// Live anchors with their first rows.
    anchors: Vec<(u16, String, Option<usize>)>,
}

#[derive(Debug, PartialEq)]
struct TerminalSnapshot {
    dims: Dimensions,
    alternate: bool,
    /// Position, visibility, shape, blinking and pending wrap.
    cursor: String,
    attrs: Cell,
    auto_wrap: bool,
    insert_mode: bool,
    scroll_region: Option<(u16, u16)>,
    anchor_events: String,
    main: BufferSnapshot,
    /// The alternate screen's buffer while it is shown.
    active: Option<BufferSnapshot>,
}

fn row_snapshot(row: RowView<'_>) -> RowSnapshot {
    RowSnapshot {
        cells: row.cells().collect(),
        extras: (0..row.width())
            .filter_map(|col| row.grapheme_extra(col).map(|extra| (col, extra.to_vec())))
            .collect(),
        wrapped: row.is_wrapped(),
        marks: format!("{:?}", row.marks()),
        anchor: format!("{:?}", row.anchor()),
    }
}

fn buffer_snapshot(buffer: &Buffer) -> BufferSnapshot {
    let screen_rows = buffer.dimensions().rows;
    let total = buffer.history_len() + usize::from(screen_rows);
    BufferSnapshot {
        history_len: buffer.history_len(),
        max_history: buffer.max_history(),
        scroll_offset: buffer.scroll_offset(),
        visible: (0..screen_rows)
            .map(|r| row_snapshot(buffer.visible_row(r).expect("visible row")))
            .collect(),
        rows: (0..total)
            .map(|i| row_snapshot(buffer.row_at(i).expect("row")))
            .collect(),
        heads: (0..total)
            .map(|i| {
                (
                    format!("{:?}", buffer.marks_at(i)),
                    format!("{:?}", buffer.anchor_at(i)),
                )
            })
            .collect(),
        anchors: buffer
            .anchors()
            .map(|(tag, anchor)| (tag, format!("{anchor:?}"), buffer.anchor_line(tag)))
            .collect(),
    }
}

fn terminal_snapshot(terminal: &mut Terminal) -> TerminalSnapshot {
    let anchor_events = format!("{:?}", terminal.take_anchor_events());
    let grid = terminal.grid();
    let cursor = grid.cursor();
    TerminalSnapshot {
        dims: terminal.dimensions(),
        alternate: terminal.is_alternate_screen(),
        cursor: format!(
            "{:?} visible {} {:?} blinking {} wrap_pending {}",
            cursor.position, cursor.visible, cursor.shape, cursor.blinking, cursor.wrap_pending
        ),
        attrs: *grid.attrs(),
        auto_wrap: grid.auto_wrap(),
        insert_mode: grid.insert_mode(),
        scroll_region: grid.scroll_region().map(|r| (r.top, r.bottom)),
        anchor_events,
        main: buffer_snapshot(terminal.main_buffer()),
        active: terminal
            .is_alternate_screen()
            .then(|| buffer_snapshot(terminal.buffer())),
    }
}

fn apply(terminal: &mut Terminal, parser: &mut AnsiParser, op: &Op, spans: bool) {
    match op {
        Op::Stream(Step::Bytes(bytes)) => {
            let mut handler = TerminalHandler::new(terminal);
            if spans {
                parser.feed_with_ascii_spans(bytes, |output| match output {
                    AnsiOutput::Action(action) => handler.handle(action),
                    AnsiOutput::PrintAscii(bytes) => handler.handle_ascii_span(bytes),
                });
            } else {
                parser.feed(bytes, |action| handler.handle(action));
            }
        }
        Op::Stream(Step::Resize(cols, rows)) => terminal.resize(Dimensions::new(*cols, *rows)),
        Op::Height(rows) => {
            let cols = terminal.dimensions().cols;
            terminal.resize(Dimensions::new(cols, *rows));
        }
        Op::Width(cols) => {
            let rows = terminal.dimensions().rows;
            terminal.resize(Dimensions::new(*cols, rows));
        }
        Op::ScrollbackLimit(lines) => terminal.set_scrollback_limit(*lines),
        Op::ScrollView(0) => terminal.buffer_mut().scroll_to_bottom(),
        Op::ScrollView(n) => terminal.buffer_mut().scroll_up(*n),
        Op::ReplaceRow(from_end, text) => {
            let buffer = terminal.buffer_mut();
            let total = buffer.history_len() + usize::from(buffer.dimensions().rows);
            if let Some(index) = total.checked_sub(from_end + 1) {
                let mut row = Row::new(buffer.dimensions().cols);
                for (col, c) in (0..).zip(text.chars()) {
                    if let Some(cell) = row.get_mut(col) {
                        *cell = Cell::new(c);
                    }
                }
                buffer.replace_row(index, &row);
            }
        }
    }
}

/// Run `ops` on a fresh terminal: its snapshot after every step, or the
/// first step after which its invariants fail.
fn record(
    dims: Dimensions,
    scrollback: usize,
    ops: &[Op],
    spans: bool,
) -> Result<Vec<TerminalSnapshot>, String> {
    let mut terminal = Terminal::new(dims);
    let mut parser = AnsiParser::new();
    terminal.set_inline_anchors(true);
    terminal.set_scrollback_limit(scrollback);
    let mut snapshots = Vec::with_capacity(ops.len());
    for (index, op) in ops.iter().enumerate() {
        apply(&mut terminal, &mut parser, op, spans);
        terminal
            .check_integrity()
            .map_err(|e| format!("after step {index} ({op:?}): {e}"))?;
        snapshots.push(terminal_snapshot(&mut terminal));
    }
    Ok(snapshots)
}

/// Run `ops` as shipped, then again while `changed` (a test-support
/// guard) is in force; the first step after which the two runs differ.
fn compare<G>(
    dims: Dimensions,
    scrollback: usize,
    ops: &[Op],
    spans: bool,
    changed: impl FnOnce() -> G,
) -> Result<(), String> {
    let want = record(dims, scrollback, ops, spans).map_err(|e| format!("as shipped: {e}"))?;
    let got = {
        let _guard = changed();
        record(dims, scrollback, ops, spans).map_err(|e| format!("changed: {e}"))?
    };
    match want.iter().zip(&got).position(|(want, got)| want != got) {
        None => Ok(()),
        Some(index) => Err(format!(
            "after step {index} ({:?}): {}",
            ops[index],
            first_difference(&got[index], &want[index])
        )),
    }
}

/// The first part of two snapshots that differs: the changed run's, then
/// the shipped one's.
fn first_difference(got: &TerminalSnapshot, want: &TerminalSnapshot) -> String {
    fn buffers(name: &str, got: &BufferSnapshot, want: &BufferSnapshot) -> Option<String> {
        if got == want {
            return None;
        }
        let rows = |what: &str, a: &[RowSnapshot], b: &[RowSnapshot]| {
            a.iter().zip(b).position(|(a, b)| a != b).map(|i| {
                format!(
                    "{name} {what} row {i}:
  got {:?}
 want {:?}",
                    a[i], b[i]
                )
            })
        };
        rows("visible", &got.visible, &want.visible)
            .or_else(|| rows("absolute", &got.rows, &want.rows))
            .or_else(|| {
                Some(format!(
                    "{name}:
  got {got:?}
 want {want:?}"
                ))
            })
    }
    buffers("main", &got.main, &want.main)
        .or_else(|| match (&got.active, &want.active) {
            (Some(a), Some(b)) => buffers("alternate", a, b),
            _ => None,
        })
        .unwrap_or_else(|| {
            format!(
                "terminal:
  got {got:?}
 want {want:?}"
            )
        })
}

/// Cases the slice 2 to 5 oracle shrank from real bugs (its regression
/// file), kept as fixed streams: each must keep its invariants, and give
/// the same rows under constant collection and on small pages.
#[test]
fn streams_that_once_broke_storage() {
    fn bytes(bytes: &[u8]) -> Op {
        Op::Stream(Step::Bytes(bytes.to_vec()))
    }
    let cases: [(u16, u16, usize, Vec<Op>); 4] = [
        (
            1,
            1,
            0,
            vec![
                bytes(b"\x1b]8;;http://x\x1b\x5ce\xcc\x81\xf0\x9f\x91\xa8\xe2\x80\x8d\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7"),
                Op::Height(8),
                bytes(b"\x1b[0m\xe2\x9d\xa4\xef\xb8\x8f"),
            ],
        ),
        (
            1,
            3,
            0,
            vec![
                bytes(b"\x1b[4:3ma\x1b[48;2;250;0;7me\xcc\x81\x1b[1m\xe2\x9d\xa4\xef\xb8\x8f"),
                bytes(b"\x1b[1;3;4m\xf0\x9f\x91\xa8\xe2\x80\x8d\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7\x1b[1me\xcc\x81\xe2\x9d\xa4\xef\xb8\x8f"),
            ],
        ),
        (
            1,
            1,
            0,
            vec![
                Op::ScrollbackLimit(16),
                bytes(b"\x1b[0m\xf0\x9f\x91\xa8\xe2\x80\x8d\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7hello world "),
                bytes(b"\x1b[1;1r\x1b[1H\x0a\x1bD"),
                Op::ReplaceRow(11, " ".into()),
                Op::Height(4),
            ],
        ),
        (
            1,
            1,
            0,
            vec![
                Op::ScrollbackLimit(29),
                bytes(b"\x1b[0m\xe0\xa4\x95\xe0\xa5\x8d\xe0\xa4\xb7\xe0\xa4\xbf\x1b[0m\xf0\x9f\x91\xa8\xe2\x80\x8d\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7"),
                bytes(b"\x1b]133;A\x07hello world \x0d\x0a"),
                bytes(b"\xe2\x9d\xa4\xef\xb8\x8f"),
                bytes(b"hello world a"),
                Op::ReplaceRow(15, "".into()),
                Op::Height(3),
            ],
        ),
    ];
    for (cols, rows, scrollback, ops) in &cases {
        let dims = Dimensions::new(*cols, *rows);
        for spans in [false, true] {
            for every in 1..=4 {
                compare(dims, *scrollback, ops, spans, || {
                    crate::grid::packed::test_support::collect_every(every)
                })
                .unwrap();
            }
            for page_rows in 2..=4 {
                compare(dims, *scrollback, ops, spans, || {
                    crate::grid::history::test_support::page_rows(page_rows)
                })
                .unwrap();
            }
        }
    }
}

fn cases() -> u32 {
    std::env::var("ULTTY_ORACLE_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(1024)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    /// A view snapshot taken since an earlier one's base, hydrated onto the
    /// view of that earlier snapshot, shows exactly what a complete snapshot
    /// of the same moment hydrates to: every row, history length, eviction
    /// origin and cursor. Publications fall at random steps, so a base can
    /// be many evictions, rewrites, reflows or resets old.
    #[test]
    fn view_snapshots_since_a_base_hydrate_like_complete_ones(
        cols in 1u16..=40,
        rows in 1u16..=12,
        scrollback in 0usize..=40,
        ops in prop::collection::vec((op(), any::<bool>()), 1..64),
    ) {
        use crate::grid::snapshot::{TerminalBase, TerminalSnapshot as View};

        let mut terminal = Terminal::new(Dimensions::new(cols, rows));
        let mut parser = AnsiParser::new();
        terminal.set_inline_anchors(true);
        terminal.set_scrollback_limit(scrollback);
        let mut held: Option<(Terminal, TerminalBase)> = None;
        for (index, (op, publish)) in ops.iter().enumerate() {
            apply(&mut terminal, &mut parser, op, false);
            if !publish {
                continue;
            }
            let (previous, base) = held.take().unzip();
            let since = View::capture_since(&terminal, base.as_ref());
            let full = View::capture(&terminal).and_then(|full| full.to_view());
            let (since, mut full) = match (since, full) {
                (Ok(since), Ok(full)) => (since, full),
                (since, full) => {
                    prop_assert!(
                        false,
                        "step {index} ({op:?}): since {:?}, complete {:?}",
                        since.err(),
                        full.err()
                    );
                    unreachable!();
                }
            };
            let mut got = match since.to_view_onto(previous) {
                Ok(got) => got,
                Err(error) => {
                    prop_assert!(false, "step {index} ({op:?}): {error}");
                    unreachable!();
                }
            };
            let (got_state, want_state) =
                (terminal_snapshot(&mut got), terminal_snapshot(&mut full));
            prop_assert!(
                got_state == want_state,
                "step {index} ({op:?}): {}",
                first_difference(&got_state, &want_state)
            );
            prop_assert_eq!(got.main_buffer().evicted_lines(), full.main_buffer().evicted_lines());
            held = Some((got, TerminalBase::of(&terminal)));
        }
    }

    /// Every state the terminal reaches, inline anchors included, has a
    /// complete view snapshot that hydrates: a viewer never has to refuse
    /// an honest owner. Anchors that lost rows since the last sweep are
    /// left out as that sweep will drop them, so sweeping first changes
    /// nothing in the snapshot.
    #[test]
    fn complete_view_snapshots_always_hydrate(
        cols in 1u16..=40,
        rows in 1u16..=12,
        scrollback in 0usize..=40,
        ops in prop::collection::vec((op(), any::<bool>()), 1..64),
    ) {
        use crate::grid::snapshot::TerminalSnapshot as View;

        let mut terminal = Terminal::new(Dimensions::new(cols, rows));
        let mut parser = AnsiParser::new();
        terminal.set_inline_anchors(true);
        terminal.set_scrollback_limit(scrollback);
        for (index, (op, sweep)) in ops.iter().enumerate() {
            apply(&mut terminal, &mut parser, op, false);
            let view = match View::capture(&terminal) {
                Ok(view) => view,
                Err(error) => {
                    prop_assert!(false, "step {index} ({op:?}): capture: {error}");
                    unreachable!();
                }
            };
            if let Err(error) = view.to_view() {
                prop_assert!(false, "step {index} ({op:?}): {error}");
            }
            if *sweep {
                terminal.take_anchor_events();
                let swept = View::capture(&terminal).map(|swept| format!("{swept:?}"));
                prop_assert_eq!(
                    swept,
                    Ok(format!("{view:?}")),
                    "step {} ({:?}): sweeping changed the snapshot",
                    index,
                    op
                );
            }
        }
    }

    /// History pages of two to four rows, so that short streams evict,
    /// truncate, reflow and rewrite across page boundaries.
    #[test]
    fn small_history_pages_store_the_same_rows(
        page_rows in 2usize..=4,
        cols in 1u16..=40,
        rows in 1u16..=12,
        scrollback in 0usize..=40,
        ops in prop::collection::vec(op(), 1..64),
    ) {
        for spans in [false, true] {
            let dims = Dimensions::new(cols, rows);
            if let Err(difference) = compare(dims, scrollback, &ops, spans, || {
                crate::grid::history::test_support::page_rows(page_rows)
            }) {
                prop_assert!(false, "pages of {}, spans {}: {}", page_rows, spans, difference);
            }
        }
    }

    /// Style tables collected after every few new styles (ADR 0022, Risks:
    /// collection must keep the cached cursor key, the history remap and
    /// `LastPrint` consistent), which a stream otherwise reaches only
    /// after thousands.
    #[test]
    fn constant_style_collection_changes_nothing(
        every in 1usize..=8,
        cols in 1u16..=40,
        rows in 1u16..=12,
        scrollback in 0usize..=40,
        ops in prop::collection::vec(op(), 1..64),
    ) {
        for spans in [false, true] {
            let dims = Dimensions::new(cols, rows);
            if let Err(difference) = compare(dims, scrollback, &ops, spans, || {
                crate::grid::packed::test_support::collect_every(every)
            }) {
                prop_assert!(false, "every {}, spans {}: {}", every, spans, difference);
            }
        }
    }
}
