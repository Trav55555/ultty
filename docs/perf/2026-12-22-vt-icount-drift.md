# VT core instruction-count drift, 2026-11-11 to 2026-12-17

Six changes, each under the 3% per-PR gate, added up to 9% on `vt/scroll`.
Parser-only counts stayed within 0.3%, so the toolchain was not the cause.
Method: `ultty-bench vt` under callgrind, collection limited to
`run_vt_pass`, 1 MiB per corpus at 120x40 (as
`scripts/bench/icount-gate.sh`), built at every first-parent commit that
touched the VT core or its dependencies since f6256f7.

## Where it came from (`vt/scroll`, millions of instructions)

| Commit | Change | Added | Cause, and what was done |
|---|---|---:|---|
| eb35494 | sixel images pinned to lines | +2.1 | Scrolling calls out to image bookkeeping even with no image. The empty check is now inline. |
| 153cacc | persistent sessions | -0.8 | None needed. |
| b9e03be | text splits or removes images | +3.1 | `prune_evicted_images` stopped being inlined, and erases called into image code. Both now check inline and do the work out of line. |
| 08e0b74 | Kitty graphics decode | +0.4 | Codegen; not pursued. |
| 0c76f49 | OSC 66 width hints | +1.3 | The new arm inlined the printing loop into the control dispatcher, widening its frame for every control. It is now its own function. |
| ef459ec | scrolled view stays on its line | +0.9 | Real behaviour: history appends note where a scrolled view was. Kept. |
| 445e5eb (dd4201e) | EL and ECH clear a pending wrap | +3.7 | An early `return` in the dispatcher's match gave it a second exit, so dropping the action became an out-of-line call for every control. The arm is now a function. |
| 4ff33e8 (d42b6bb) | verbatim history reflow | +1.6 | `History::push` looked the newest page up twice. It does once again. |

Also new since 2026-11-11 and unchanged here: the viewport keeps an anchored
history line while output arrives, erases check for images under them, and a
scroll checks for images that must move with their rows.

## Combining marks

Appending a mark re-measured the whole cluster with `unicode-width` to see
whether it now took two columns. A Combining Diacritical Mark (U+0300 to
U+036F) adds no column and passes no state to the codepoints before it, so it
is no longer measured.
`keeps_width_marks_never_change_a_measured_width` checks the claim against
`unicode-width`.

## Result

Release build, rustc 1.98.1, valgrind 3.27.1.

| Corpus | 2026-11-11 baseline | before | after | change | vs baseline |
|---|---:|---:|---:|---:|---:|
| `vt/ascii` | 20,889,436 | 22,152,198 | 21,081,310 | -4.8% | +0.9% |
| `vt/sgr-dense` | 90,924,217 | 91,701,290 | 90,756,711 | -1.0% | -0.2% |
| `vt/unicode-mixed` | 155,464,660 | 155,651,708 | 152,269,020 | -2.2% | -2.1% |
| `vt/cjk` | 126,610,406 | 127,008,178 | 125,746,896 | -1.0% | -0.7% |
| `vt/emoji-zwj` | 128,335,847 | 129,515,302 | 129,259,261 | -0.2% | +0.7% |
| `vt/combining` | 356,385,701 | 354,655,969 | 275,067,020 | -22.4% | -22.8% |
| `vt/cursor-redraw` | 30,060,672 | 31,129,261 | 30,190,802 | -3.0% | +0.4% |
| `vt/scroll` | 132,576,524 | 144,922,591 | 133,228,573 | -8.1% | +0.5% |
| `vt/scroll-region` | 22,588,978 | 24,016,570 | 22,901,404 | -4.6% | +1.4% |
| `vt/alt-screen` | 69,041,133 | 71,595,954 | 70,733,234 | -1.2% | +2.5% |
| `vt/wide-wrap` | 17,981,222 | 18,472,026 | 18,022,498 | -2.4% | +0.2% |

What remains of `vt/alt-screen` is in the printable-ASCII span path, which
now checks each row's span for images under it.

The CI gate now also compares against a pinned reference so that steps like
these fail once they add up; see "Deterministic gate" in
[README.md](README.md).
