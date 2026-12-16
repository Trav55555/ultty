//! Three-way visible-screen oracle on 20x6, 10x4 and 1x1 grids.
//! Pending-wrap flags are ignored: every cursor column is clamped to
//! cols - 1, and rows are trimmed of ASCII spaces only. No scrollback is read.
//! Alacritty stores HT markers in otherwise blank cells; these become spaces.

use std::cell::Cell;
use std::num::NonZeroU16;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as AlacrittyDimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use proptest::prelude::*;
use proptest::test_runner::{Config as TestConfig, TestRunner};

use ultty_vt::ansi::AnsiParser;
use ultty_vt::grid::{Dimensions, Terminal, TerminalHandler};

const GRIDS: &[(u16, u16)] = &[(20, 6), (10, 4), (1, 1)];

struct KnownDivergence {
    bytes: &'static [u8],
    reason: &'static str,
}

const KNOWN_DIVERGENCES: &[KnownDivergence] = &[KnownDivergence {
    bytes: b"!\x1b[2;3r\x1bD",
    reason: "REFERENCES: on 1x1 an out-of-bounds DECSTBM is ignored and IND at the bottom scrolls ! away; tmux agrees with Ultty, vt100 ignores IND",
}, KnownDivergence {
    bytes: b"!\x1b[0K",
    reason: "REFERENCES: with a wrap pending, EL 0 erases the last column and clears the wrap in Ultty and Ghostty (xterm's model); vt100, Alacritty, tmux and VTE keep both",
}, KnownDivergence {
    bytes: b"          \n ",
    reason: "REFERENCES: on 10x4, LF clears a pending wrap in Ultty, Ghostty and VTE; vt100, Alacritty and tmux keep it, wrapping the next space onto row 2",
}, KnownDivergence {
    bytes: b" !\r\x1bD\x1b[1J\x1b[A",
    reason: "REFERENCES: ED 1 after IND clears row 0; tmux agrees with Ultty, vt100 ignores IND and Alacritty stops ED 1 a row short",
}, KnownDivergence {
    bytes: b"\x1bD\n\x1bD         !\t\x1b[H                              ",
    reason: "REFERENCES: on 10x4, IND then HT with wrap pending leaves ! on the last row; tmux agrees with Ultty, vt100 ignores IND and Alacritty wraps on HT",
}];

const CORPUS: &[&[u8]] = &[
    b"Hello, world! 0123",
    b"abc\rX",
    b"a\nb",
    b"ab\x08X",
    b"a\tX",
    b"\x1b[3B\x1b[2A\x1b[4C\x1b[2DX",
    b"\x1b[H!\x1b[0H?\x1b[2;3HX",
    b"abc\x1b[0J",
    b"abc\x1b[1J",
    b"abc\x1b[2J",
    b"abc\r\x1b[0K",
    b"abc\x1b[1K",
    b"abc\x1b[2K",
    b"\x1b[2;4r\x1b[4;1HX\nY",
    b"\x1b[4;2rX\x1b[rY",
    b"a\x1bDb\x1bEc\x1bMd",
    b"0123456789012345678901234567890123456789X",
];

struct Size(u16, u16);
impl AlacrittyDimensions for Size {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        usize::from(self.1)
    }
    fn columns(&self) -> usize {
        usize::from(self.0)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    rows: Vec<String>,
    cursor: (usize, usize),
}

fn snapshot(rows: Vec<String>, row: usize, col: usize, cols: u16) -> Snapshot {
    Snapshot {
        rows: rows
            .into_iter()
            .map(|s| s.trim_end_matches(' ').to_owned())
            .collect(),
        cursor: (row, col.min(usize::from(cols - 1))),
    }
}

fn screens(cols: u16, rows: u16, bytes: &[u8]) -> [Snapshot; 3] {
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let mut parser = AnsiParser::new();
    let mut handler = TerminalHandler::new(&mut term);
    parser.feed(bytes, |action| handler.handle(action));
    let grid = term.grid();
    let cursor = grid.cursor().position;
    let ultty = snapshot(
        (0..rows)
            .map(|r| grid.row(r).unwrap().text_trimmed())
            .collect(),
        usize::from(cursor.row),
        usize::from(cursor.col),
        cols,
    );

    let mut vt = vt100::Parser::new(
        NonZeroU16::new(rows).unwrap(),
        NonZeroU16::new(cols).unwrap(),
        0,
    );
    vt.process(bytes);
    let cursor = vt.screen().cursor_position();
    let vt = snapshot(
        vt.screen().rows(0, cols).collect(),
        usize::from(cursor.0),
        usize::from(cursor.1),
        cols,
    );

    let mut alacritty = Term::new(Config::default(), &Size(cols, rows), VoidListener);
    let mut processor: Processor = Processor::new();
    processor.advance(&mut alacritty, bytes);
    let grid = alacritty.grid();
    let cursor = grid.cursor.point;
    let alacritty = snapshot(
        (0..rows)
            .map(|r| {
                (0..cols)
                    .map(
                        |c| match grid[Line(i32::from(r))][Column(usize::from(c))].c {
                            '\t' => ' ',
                            c => c,
                        },
                    )
                    .collect()
            })
            .collect(),
        cursor.line.0 as usize,
        cursor.column.0,
        cols,
    );
    [ultty, vt, alacritty]
}

fn escaped(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|b| std::ascii::escape_default(*b))
        .map(char::from)
        .collect()
}

fn check(bytes: &[u8], ambiguous: &Cell<usize>) -> Result<(), TestCaseError> {
    if KNOWN_DIVERGENCES.iter().any(|known| known.bytes == bytes) {
        return Ok(());
    }
    let mut is_ambiguous = false;
    for &(cols, rows) in GRIDS {
        let [ultty, vt100, alacritty] = screens(cols, rows, bytes);
        if vt100 != alacritty {
            is_ambiguous = true;
        } else {
            prop_assert_eq!(
                &ultty,
                &vt100,
                "{}x{} stream={}\nUltty={:?}\nvt100={:?}\nAlacritty={:?}",
                cols,
                rows,
                escaped(bytes),
                ultty,
                vt100,
                alacritty
            );
        }
    }
    ambiguous.set(ambiguous.get() + usize::from(is_ambiguous));
    Ok(())
}

/// DECSTBM, IND, ED 1 and HT stay in the fixed corpus after known
/// differences: both references wrap on HT with a wrap pending, where Ultty
/// and tmux do not. CR before LF/NEL/RI and erases avoids repeated
/// pending-wrap differences. Other tokens cover ASCII, BS, CUU/CUD/CUF/CUB
/// and CUP (0-2 params).
fn token() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        5 => prop::collection::vec(0x20u8..=0x7e, 1..=12),
        2 => prop::sample::select(vec![b"\r".to_vec(), b"\r\n".to_vec(), b"\x08".to_vec(), b"\r\x1bE".to_vec(), b"\r\x1bM".to_vec()]),
        2 => (0u8..=30, prop::sample::select(b"ABCD".to_vec())).prop_map(|(n, f)| format!("\x1b[{n}{}", char::from(f)).into_bytes()),
        2 => (prop::collection::vec(0u8..=30, 0..=2), prop::sample::select(b"H".to_vec())).prop_map(|(p, f)| format!("\x1b[{}{}", p.iter().map(u8::to_string).collect::<Vec<_>>().join(";"), char::from(f)).into_bytes()),
        2 => prop_oneof![(prop::sample::select(vec![0u8, 2]), Just(b'J')), (0u8..=2, Just(b'K'))].prop_map(|(n, f)| format!("\r\x1b[{n}{}", char::from(f)).into_bytes()),
    ]
}

#[test]
fn test_parity() {
    for known in KNOWN_DIVERGENCES {
        assert!(!known.reason.is_empty());
        let mut reproduced = false;
        for &(cols, rows) in GRIDS {
            let [ultty, vt100, alacritty] = screens(cols, rows, known.bytes);
            if vt100 == alacritty && ultty != vt100 {
                reproduced = true;
                eprintln!("known {cols}x{rows} stream={} ({})\nUltty={ultty:?}\nvt100={vt100:?}\nAlacritty={alacritty:?}", escaped(known.bytes), known.reason);
            }
        }
        assert!(
            reproduced,
            "stale divergence: {} ({})",
            escaped(known.bytes),
            known.reason
        );
    }
    let ambiguous = Cell::new(0);
    for bytes in CORPUS {
        check(bytes, &ambiguous).unwrap();
    }
    let cases = std::env::var("ULTTY_PARITY_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);
    let mut runner = TestRunner::new(TestConfig {
        cases,
        failure_persistence: None,
        ..TestConfig::default()
    });
    runner
        .run(
            &prop::collection::vec(token(), 0..=64).prop_map(|v| v.concat()),
            |bytes| check(&bytes, &ambiguous),
        )
        .unwrap();
    eprintln!(
        "parity: {} streams ambiguous on at least one grid; {cases} generated streams",
        ambiguous.get()
    );
}
