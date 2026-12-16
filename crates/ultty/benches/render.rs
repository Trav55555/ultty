//! Headless frame render time.
//!
//! Each frame renders into one offscreen target that is created once, as a
//! swapchain image would be, and waits for the GPU, so a sample is CPU
//! encode plus GPU execution of one frame. Present and compositor time are
//! not included.
//!
//! The adapter is printed at startup and is part of every group name
//! (`@gpu-vulkan`, `@swrast-gl`, ...): numbers from a software rasterizer such as
//! lavapipe must never be compared with real-GPU numbers, and criterion
//! baselines must not mix them.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use ultty::grid::{Dimensions, Terminal, TerminalHandler};
use ultty::protocol::ansi::{AnsiOutput, AnsiParser};
use ultty::renderer::{OverlayState, Renderer};
use ultty_bench::corpus::{self, Corpus};

const SIZES: [(u16, u16); 3] = [(80, 24), (120, 40), (200, 60)];

fn create_filled_terminal(cols: u16, rows: u16) -> Terminal {
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let grid = term.buffer_mut().grid_mut();
    for row in 0..rows {
        grid.cursor_mut().position.row = row;
        grid.cursor_mut().position.col = 0;
        for _ in 0..cols {
            grid.write_char('X');
        }
    }
    term
}

fn create_mixed_terminal(cols: u16, rows: u16) -> Terminal {
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let grid = term.buffer_mut().grid_mut();
    for row in 0..rows {
        grid.cursor_mut().position.row = row;
        grid.cursor_mut().position.col = 0;
        let line = match row % 3 {
            0 => "Hello, World! This is a test line with some content.",
            1 => "$ cargo build --release",
            _ => "",
        };
        for c in line.chars() {
            grid.write_char(c);
        }
    }
    term
}

/// A screen left by real output: the tail of a corpus fed through the
/// production parser, so colors, attributes and wide glyphs appear in the
/// proportions the corpus has.
fn create_corpus_terminal(cols: u16, rows: u16, corpus: Corpus) -> Terminal {
    let data = corpus::generate(corpus, 256 * 1024).bytes;
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let mut parser = AnsiParser::new();
    let mut handler = TerminalHandler::new(&mut term);
    parser.feed_with_ascii_spans(&data, |out| match out {
        AnsiOutput::Action(action) => handler.handle(action),
        AnsiOutput::PrintAscii(bytes) => handler.handle_ascii_span(bytes),
    });
    term
}

/// Successive screens of `corpus` output scrolling past, one line apart:
/// every row of every screen differs from the row it replaces, as when a
/// program streams text, so no frame can reuse cached row vertices.
fn create_scrolling_screens(cols: u16, rows: u16, corpus: Corpus) -> Vec<Terminal> {
    let data = corpus::generate(corpus, 64 * 1024).bytes;
    let line_ends: Vec<usize> = data
        .iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'\n')
        .map(|(i, _)| i + 1)
        .collect();
    // Start well past the first screenful so every screen is full.
    let first = rows as usize * 2;
    (first..first + SCROLL_FRAMES)
        .map(|line| {
            let mut term = Terminal::new(Dimensions::new(cols, rows));
            let mut parser = AnsiParser::new();
            let mut handler = TerminalHandler::new(&mut term);
            parser.feed_with_ascii_spans(&data[..line_ends[line]], |out| match out {
                AnsiOutput::Action(action) => handler.handle(action),
                AnsiOutput::PrintAscii(bytes) => handler.handle_ascii_span(bytes),
            });
            term
        })
        .collect()
}

/// Screens in one scrolling cycle; enough that a frame never repeats the
/// previous one.
const SCROLL_FRAMES: usize = 16;

/// A screen of punctuation-heavy source code, where ligature run shaping
/// does the most work.
fn create_code_terminal(cols: u16, rows: u16) -> Terminal {
    let lines = [
        "    if a != b && c >= d => { return x->y; } // ok",
        "    let total = items.iter().map(|x| x * 2).sum::<u32>();",
        "    match v { Some(x) => x <= 10, None => false } !== ===",
        "    #[derive(Debug)] fn f<'a>(s: &'a str) -> Result<(), Error>",
    ];
    let mut terminal = Terminal::new(Dimensions::new(cols, rows));
    let grid = terminal.grid_mut();
    for row in 0..rows {
        grid.set_cursor_position(0, row);
        for c in lines[row as usize % lines.len()]
            .chars()
            .take(cols as usize)
        {
            grid.write_char(c);
        }
    }
    terminal
}

/// "gpu-<backend>" or "swrast-<backend>" for the adapter the headless
/// renderer picked. The GL backend reports Mesa's llvmpipe as an ordinary
/// device on some drivers, so the name is checked too.
fn adapter_class(info: &wgpu::AdapterInfo) -> String {
    let name = info.name.to_lowercase();
    let software = info.device_type == wgpu::DeviceType::Cpu
        || ["llvmpipe", "lavapipe", "softpipe", "swiftshader"]
            .iter()
            .any(|s| name.contains(s));
    let backend = format!("{:?}", info.backend).to_lowercase();
    format!("{}-{backend}", if software { "swrast" } else { "gpu" })
}

struct Bench {
    rt: tokio::runtime::Runtime,
    class: String,
}

impl Bench {
    fn new() -> Self {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let probe = rt
            .block_on(Renderer::new_headless(64, 64))
            .expect("headless renderer");
        let info = probe.adapter_info();
        eprintln!(
            "render bench adapter: {} ({:?}, {:?}, driver {} {})",
            info.name, info.backend, info.device_type, info.driver, info.driver_info
        );
        let class = adapter_class(info);
        Bench { rt, class }
    }

    fn renderer(&self, cols: u16, rows: u16) -> Renderer {
        self.rt
            .block_on(Renderer::new_headless(cols as u32 * 10, rows as u32 * 20))
            .expect("headless renderer")
    }

    fn run(&self, c: &mut Criterion, group: &str, cases: &[(String, u16, u16, Terminal)]) {
        let mut group = c.benchmark_group(format!("{group}@{}", self.class));
        if cases.iter().any(|(_, cols, _, _)| *cols >= 300) {
            group.sample_size(20);
        }
        for (name, cols, rows, terminal) in cases {
            let mut renderer = self.renderer(*cols, *rows);
            let target = renderer.create_offscreen_target();
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let overlay = OverlayState::default();
            group.bench_function(name, |b| {
                b.iter(|| {
                    renderer
                        .render_to_view(&view, black_box(terminal), black_box(&overlay))
                        .expect("render failed");
                })
            });
        }
        group.finish();
    }
}

/// The visible text of a native scene: lines that differ from one another,
/// as in a log or chat view, some bold, a few beyond ASCII.
fn native_lines() -> Vec<(String, bool)> {
    (0..200)
        .map(|i| {
            let text = match i % 4 {
                0 => format!("{i:>4} INFO  request {} served in {} ms", i * 7, i % 13),
                1 => format!("{i:>4} WARN  retrying upload of part {} of {}", i % 9, 9),
                2 => format!("{i:>4} user{}: did the build on item #{} pass?", i % 5, i),
                _ => format!("{i:>4} résumé → naïve café {} ✓", i),
            };
            (text, i % 5 == 0)
        })
        .collect()
}

impl Bench {
    /// One native scene frame's text when the frame is rebuilt but its text
    /// is not new: every line laid out again, as each region's label or
    /// rich text is whenever any scene in the batch changed.
    fn run_native_text(&self, c: &mut Criterion) {
        let mut group = c.benchmark_group(format!("render_native_text@{}", self.class));
        let lines = native_lines();
        let mut renderer = self.renderer(120, 60);
        let white = ultty::renderer::Rgba::new(1.0, 1.0, 1.0, 1.0);
        for cells in [false, true] {
            let name = if cells {
                "200_lines_cells"
            } else {
                "200_lines"
            };
            let text = renderer.text_renderer_mut();
            group.bench_function(name, |b| {
                b.iter(|| {
                    let mut quads = 0;
                    for (row, (line, bold)) in lines.iter().enumerate() {
                        let y = row as f32 * 20.0;
                        let (vertices, _, _) = if cells {
                            text.build_cell_text_vertices(line, 0.0, y, white, *bold, false)
                        } else {
                            text.build_styled_text_vertices(line, 0.0, y, white, *bold, false)
                        };
                        quads += vertices.len();
                    }
                    black_box(quads)
                })
            });
        }
        group.finish();
    }

    /// Output streaming past: each frame draws the next screen of a
    /// scrolling corpus, so every row is rebuilt every frame. This is the
    /// renderer's share of live throughput (`ubench-feed` into a tab).
    fn run_scrolling(&self, c: &mut Criterion) {
        let mut group = c.benchmark_group(format!("render_scrolling@{}", self.class));
        let (cols, rows) = (120u16, 40u16);
        for corpus in [Corpus::Ascii, Corpus::UnicodeMixed, Corpus::Cjk] {
            let screens = create_scrolling_screens(cols, rows, corpus);
            let mut renderer = self.renderer(cols, rows);
            let target = renderer.create_offscreen_target();
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let overlay = OverlayState::default();
            let mut frame = 0usize;
            group.bench_function(format!("{}/120x40", corpus.name()), |b| {
                b.iter(|| {
                    frame = (frame + 1) % screens.len();
                    renderer
                        .render_to_view(&view, black_box(&screens[frame]), black_box(&overlay))
                        .expect("render failed");
                })
            });
        }
        group.finish();
    }

    /// A full screen of code where one row changes between frames, as when
    /// a shell echoes a keystroke or a status line ticks: with the row
    /// vertex cache the frame should cost about one row of text work.
    fn run_one_dirty_row(&self, c: &mut Criterion) {
        let mut group = c.benchmark_group(format!("render_one_dirty_row@{}", self.class));
        group.sample_size(20);
        let (cols, rows) = (300u16, 75u16);
        let mut renderer = self.renderer(cols, rows);
        let target = renderer.create_offscreen_target();
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut terminal = create_code_terminal(cols, rows);
        let overlay = OverlayState::default();
        let mut frame = 0u16;
        group.bench_function("300x75_code", |b| {
            b.iter(|| {
                frame = frame.wrapping_add(1);
                let grid = terminal.grid_mut();
                grid.set_cursor_position(frame % cols, frame % rows);
                grid.write_char(char::from(b'a' + (frame % 26) as u8));
                renderer
                    .render_to_view(&view, black_box(&terminal), black_box(&overlay))
                    .expect("render failed");
            })
        });
        group.finish();
    }
}

fn sized(make: fn(u16, u16) -> Terminal) -> Vec<(String, u16, u16, Terminal)> {
    SIZES
        .iter()
        .map(|&(cols, rows)| (format!("{cols}x{rows}"), cols, rows, make(cols, rows)))
        .collect()
}

fn bench_render(c: &mut Criterion) {
    let bench = Bench::new();
    bench.run(
        c,
        "render_empty",
        &sized(|c, r| Terminal::new(Dimensions::new(c, r))),
    );
    bench.run(c, "render_filled", &sized(create_filled_terminal));
    bench.run(c, "render_mixed", &sized(create_mixed_terminal));
    bench.run(
        c,
        "render_corpus",
        &[
            Corpus::SgrDense,
            Corpus::UnicodeMixed,
            Corpus::Cjk,
            Corpus::EmojiZwj,
        ]
        .map(|corpus| {
            (
                format!("{}/120x40", corpus.name()),
                120,
                40,
                create_corpus_terminal(120, 40, corpus),
            )
        }),
    );
    bench.run(
        c,
        "render_large",
        &[(
            "300x100_filled".to_string(),
            300,
            100,
            create_filled_terminal(300, 100),
        )],
    );
    bench.run(
        c,
        "render_code",
        &[(
            "300x100_code".to_string(),
            300,
            100,
            create_code_terminal(300, 100),
        )],
    );
    bench.run_one_dirty_row(c);
    bench.run_scrolling(c);
    bench.run_native_text(c);
}

criterion_group!(benches, bench_render);
criterion_main!(benches);
