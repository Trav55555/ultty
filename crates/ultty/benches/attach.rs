//! Remote attachment round trip (`ultty --attach`): every stage one changed
//! pane pays per published snapshot, from the host's capture to the viewer's
//! hydrated model.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use ultty::attach::model::{PaneSnapshot, SessionSnapshot, TabSnapshot, SNAPSHOT_VERSION};
use ultty::attach::view::SessionView;
use ultty::attach::wire;
use ultty::grid::snapshot::{TerminalBase, TerminalSnapshot};
use ultty::grid::{Dimensions, Terminal, TerminalHandler};
use ultty::protocol::ansi::{AnsiOutput, AnsiParser};
use ultty_bench::corpus::{self, Corpus};
use ultty_protocol::control::OwnerRef;

const COLS: u16 = 120;
const ROWS: u16 = 40;

/// A pane that has printed `lines` lines of SGR-dense output, so history and
/// screen carry the colors and attributes real program output does.
fn pane_with_history(lines: usize) -> Terminal {
    let mut term = Terminal::new(Dimensions::new(COLS, ROWS));
    let target = (lines + usize::from(ROWS)) * 100;
    let data = corpus::generate(Corpus::SgrDense, target.max(16 * 1024)).bytes;
    let mut crlf = Vec::with_capacity(target);
    for line in data
        .split_inclusive(|&b| b == b'\n')
        .take(lines + usize::from(ROWS))
    {
        crlf.extend_from_slice(line.strip_suffix(b"\n").unwrap_or(line));
        crlf.extend_from_slice(b"\r\n");
    }
    let mut parser = AnsiParser::new();
    let mut handler = TerminalHandler::new(&mut term);
    parser.feed_with_ascii_spans(&crlf, |out| match out {
        AnsiOutput::Action(action) => handler.handle(action),
        AnsiOutput::PrintAscii(bytes) => handler.handle_ascii_span(bytes),
    });
    term
}

/// Counts bytes as the host's capture budget does; unlike `io::sink`, the
/// optimizer cannot discard the formatting work behind it.
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0 = black_box(self.0 + bytes.len());
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn session(terminal: TerminalSnapshot, sequence: u64) -> SessionSnapshot {
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        owner: OwnerRef {
            pid: 1,
            epoch: "a".repeat(64),
        },
        sequence,
        base_sequence: None,
        viewport: [COLS, ROWS],
        cell_pixels: [8, 16],
        active_tab: Some(1),
        tabs: vec![TabSnapshot {
            id: 1,
            title: "bench".into(),
            focused: 2,
            panes: vec![2],
        }],
        panes: vec![PaneSnapshot {
            id: 2,
            tab: 1,
            pid: 1234,
            revision: sequence,
            title: "bench".into(),
            status: None,
            rect: Some([0.0, 0.0, f32::from(COLS), f32::from(ROWS)]),
            terminal,
            native: vec![],
        }],
    }
}

fn bench_attach_round_trip(c: &mut Criterion) {
    let mut group = c.benchmark_group("attach");
    group.sample_size(20);

    for history in [0usize, 1_000, 10_000] {
        let term = pane_with_history(history);
        let snapshot = session(TerminalSnapshot::capture(&term).unwrap(), 1);
        let frame = wire::encode(&snapshot, wire::MAX_RESPONSE_BYTES).unwrap();
        group.throughput(Throughput::Bytes(frame.len() as u64));

        group.bench_function(format!("capture/{history}_history"), |b| {
            b.iter(|| TerminalSnapshot::capture(black_box(&term)).unwrap())
        });

        group.bench_function(format!("budget_json/{history}_history"), |b| {
            b.iter(|| {
                let mut counter = ByteCounter(0);
                serde_json::to_writer(&mut counter, black_box(&snapshot.panes[0].terminal))
                    .unwrap();
                counter.0
            })
        });

        group.bench_function(format!("clone/{history}_history"), |b| {
            b.iter(|| black_box(&snapshot).clone())
        });

        group.bench_function(format!("encode/{history}_history"), |b| {
            b.iter(|| wire::encode(black_box(&snapshot), wire::MAX_RESPONSE_BYTES).unwrap())
        });

        group.bench_function(format!("decode/{history}_history"), |b| {
            b.iter(|| {
                wire::read::<SessionSnapshot>(
                    &mut black_box(frame.as_slice()),
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap()
            })
        });

        group.bench_function(format!("hydrate/{history}_history"), |b| {
            let mut view = SessionView::default();
            let mut sequence = 1;
            b.iter_batched(
                || {
                    sequence += 1;
                    let mut next = snapshot.clone();
                    next.sequence = sequence;
                    next
                },
                |next| view.replace(next).unwrap(),
                BatchSize::LargeInput,
            )
        });
    }

    group.finish();
}

/// One publication of a busy pane that printed two lines since the viewer's
/// last one: the snapshot since the viewer's base, and the full one the host
/// sent before deltas, for each stage.
fn bench_attach_tick(c: &mut Criterion) {
    let mut group = c.benchmark_group("attach_tick");
    group.sample_size(20);

    let history = 10_000;
    let mut term = pane_with_history(history);
    let base = TerminalBase::of(&term);
    let first = session(TerminalSnapshot::capture(&term).unwrap(), 1);
    let mut parser = AnsiParser::new();
    let mut handler = TerminalHandler::new(&mut term);
    parser.feed(b"\x1b[32mtwo\x1b[0m new\r\nlines\r\n", |action| {
        handler.handle(action)
    });
    let mut since = session(
        TerminalSnapshot::capture_since(&term, Some(&base)).unwrap(),
        2,
    );
    since.base_sequence = Some(1);
    assert!(since.panes[0].terminal.main.retained_history > 0);
    let full = session(TerminalSnapshot::capture(&term).unwrap(), 2);

    for (name, snapshot) in [("since_base", &since), ("complete", &full)] {
        let frame = wire::encode(snapshot, wire::MAX_RESPONSE_BYTES).unwrap();
        group.throughput(Throughput::Bytes(frame.len() as u64));
        group.bench_function(format!("capture/{name}"), |b| {
            b.iter(|| {
                if snapshot.base_sequence.is_some() {
                    TerminalSnapshot::capture_since(black_box(&term), Some(&base)).unwrap()
                } else {
                    TerminalSnapshot::capture(black_box(&term)).unwrap()
                }
            })
        });
        group.bench_function(format!("encode/{name}"), |b| {
            b.iter(|| wire::encode(black_box(snapshot), wire::MAX_RESPONSE_BYTES).unwrap())
        });
        group.bench_function(format!("decode/{name}"), |b| {
            b.iter(|| {
                wire::read::<SessionSnapshot>(
                    &mut black_box(frame.as_slice()),
                    wire::MAX_RESPONSE_BYTES,
                )
                .unwrap()
            })
        });
        group.bench_function(format!("hydrate/{name}"), |b| {
            b.iter_batched(
                || {
                    let mut view = SessionView::default();
                    view.replace(first.clone()).unwrap();
                    (view, snapshot.clone())
                },
                |(mut view, next)| {
                    view.replace(next).unwrap();
                    view
                },
                BatchSize::LargeInput,
            )
        });
    }

    group.finish();
}

criterion_group!(benches, bench_attach_round_trip, bench_attach_tick);
criterion_main!(benches);
