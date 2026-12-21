//! Benchmarks for grid operations.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use ultty::grid::{Dimensions, Grid, Terminal, TerminalHandler};
use ultty::protocol::ansi::{AnsiOutput, AnsiParser};
use ultty_bench::corpus::{self, Corpus};

fn create_grid(cols: u16, rows: u16) -> Grid {
    Grid::new(Dimensions::new(cols, rows))
}

fn bench_grid_write(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_write");

    for (cols, rows) in [(80, 24), (120, 40), (200, 60)] {
        group.bench_function(format!("write_cell_{}x{}", cols, rows), |b| {
            let mut grid = create_grid(cols, rows);
            b.iter(|| {
                for row in 0..rows {
                    for col in 0..cols {
                        grid.update_cell(black_box(col), black_box(row), |cell| cell.set_char('A'));
                    }
                }
            })
        });
    }

    group.finish();
}

fn bench_grid_read(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_read");

    for (cols, rows) in [(80, 24), (120, 40), (200, 60)] {
        let mut grid = create_grid(cols, rows);
        // Fill with data
        for row in 0..rows {
            for col in 0..cols {
                grid.update_cell(col, row, |cell| cell.set_char('X'));
            }
        }

        group.bench_function(format!("read_cell_{}x{}", cols, rows), |b| {
            b.iter(|| {
                let mut count = 0u32;
                for row in 0..rows {
                    for col in 0..cols {
                        if let Some(cell) = grid.cell(black_box(col), black_box(row)) {
                            if cell.char() == 'X' {
                                count += 1;
                            }
                        }
                    }
                }
                count
            })
        });
    }

    group.finish();
}

fn bench_grid_row_access(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_row_access");

    for (cols, rows) in [(80, 24), (120, 40)] {
        let mut grid = create_grid(cols, rows);
        for row in 0..rows {
            for col in 0..cols {
                grid.update_cell(col, row, |cell| cell.set_char('R'));
            }
        }

        group.bench_function(format!("row_iter_{}x{}", cols, rows), |b| {
            b.iter(|| {
                let mut count = 0u32;
                for row_idx in 0..rows {
                    if let Some(row) = grid.row(black_box(row_idx)) {
                        for col in 0..cols {
                            if let Some(cell) = row.cell(col) {
                                if cell.char() != '\0' {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
                count
            })
        });
    }

    group.finish();
}

fn bench_grid_scroll(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_scroll");

    let (cols, rows) = (80, 24);

    group.bench_function("scroll_up_1", |b| {
        let mut grid = create_grid(cols, rows);
        for row in 0..rows {
            for col in 0..cols {
                grid.update_cell(col, row, |cell| {
                    cell.set_char((b'A' + (row % 26) as u8) as char)
                });
            }
        }

        b.iter(|| {
            grid.scroll_up(black_box(1));
        })
    });

    group.bench_function("scroll_down_1", |b| {
        let mut grid = create_grid(cols, rows);
        for row in 0..rows {
            for col in 0..cols {
                grid.update_cell(col, row, |cell| {
                    cell.set_char((b'A' + (row % 26) as u8) as char)
                });
            }
        }

        b.iter(|| {
            grid.scroll_down(black_box(1));
        })
    });

    group.bench_function("scroll_up_10", |b| {
        let mut grid = create_grid(cols, rows);
        for row in 0..rows {
            for col in 0..cols {
                grid.update_cell(col, row, |cell| cell.set_char('S'));
            }
        }

        b.iter(|| {
            grid.scroll_up(black_box(10));
        })
    });

    group.finish();
}

fn bench_grid_clear(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_clear");

    for (cols, rows) in [(80, 24), (120, 40), (200, 60)] {
        group.bench_function(format!("clear_{}x{}", cols, rows), |b| {
            let mut grid = create_grid(cols, rows);
            // Fill first
            for row in 0..rows {
                for col in 0..cols {
                    grid.update_cell(col, row, |cell| cell.set_char('C'));
                }
            }

            b.iter(|| {
                grid.clear();
            })
        });
    }

    group.finish();
}

fn bench_grid_resize(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_resize");

    group.bench_function("resize_grow", |b| {
        b.iter(|| {
            let mut grid = create_grid(80, 24);
            grid.resize(Dimensions::new(black_box(120), black_box(40)));
        })
    });

    group.bench_function("resize_shrink", |b| {
        b.iter(|| {
            let mut grid = create_grid(120, 40);
            grid.resize(Dimensions::new(black_box(80), black_box(24)));
        })
    });

    group.bench_function("resize_same", |b| {
        b.iter(|| {
            let mut grid = create_grid(80, 24);
            grid.resize(Dimensions::new(black_box(80), black_box(24)));
        })
    });

    group.finish();
}

fn terminal_with_ascii_history(cols: u16, rows: u16, lines: usize) -> Terminal {
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let mut data = Vec::with_capacity(lines * 64);
    for i in 0..lines {
        let line = format!("line {i:06}: building target ultty-vt/src/grid/buffer.rs ok\r\n");
        data.extend_from_slice(line.as_bytes());
    }
    let mut parser = AnsiParser::new();
    let mut handler = TerminalHandler::new(&mut term);
    parser.feed_with_ascii_spans(&data, |out| match out {
        AnsiOutput::Action(action) => handler.handle(action),
        AnsiOutput::PrintAscii(bytes) => handler.handle_ascii_span(bytes),
    });
    term
}

fn terminal_with_sgr_history(cols: u16, rows: u16, lines: usize) -> Terminal {
    let mut term = Terminal::new(Dimensions::new(cols, rows));
    let target = (lines + usize::from(rows)) * 100;
    let data = corpus::generate(Corpus::SgrDense, target.max(16 * 1024)).bytes;
    let mut crlf = Vec::with_capacity(target);
    for line in data
        .split_inclusive(|&b| b == b'\n')
        .take(lines + usize::from(rows))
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

fn bench_buffer_reflow(c: &mut Criterion) {
    let mut group = c.benchmark_group("buffer_reflow");
    group.sample_size(20);

    group.bench_function("ascii_10k_80_to_120", |b| {
        b.iter_batched(
            || terminal_with_ascii_history(80, 40, 10_000),
            |mut term| {
                term.resize(Dimensions::new(black_box(120), black_box(40)));
                black_box(term.buffer().history_len())
            },
            BatchSize::LargeInput,
        )
    });

    group.bench_function("ascii_10k_120_to_80", |b| {
        b.iter_batched(
            || terminal_with_ascii_history(120, 40, 10_000),
            |mut term| {
                term.resize(Dimensions::new(black_box(80), black_box(40)));
                black_box(term.buffer().history_len())
            },
            BatchSize::LargeInput,
        )
    });

    group.bench_function("sgr_10k_80_to_120", |b| {
        b.iter_batched(
            || terminal_with_sgr_history(80, 40, 10_000),
            |mut term| {
                term.resize(Dimensions::new(black_box(120), black_box(40)));
                black_box(term.buffer().history_len())
            },
            BatchSize::LargeInput,
        )
    });

    group.bench_function("sgr_10k_120_to_80", |b| {
        b.iter_batched(
            || terminal_with_sgr_history(120, 40, 10_000),
            |mut term| {
                term.resize(Dimensions::new(black_box(80), black_box(40)));
                black_box(term.buffer().history_len())
            },
            BatchSize::LargeInput,
        )
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_grid_write,
    bench_grid_read,
    bench_grid_row_access,
    bench_grid_scroll,
    bench_grid_clear,
    bench_grid_resize,
    bench_buffer_reflow
);
criterion_main!(benches);
