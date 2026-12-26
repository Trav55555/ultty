# Changelog

All notable changes to Ultty are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Before 1.0, minor
versions may break the native protocol, the `ulttui` API, and config keys.

## [Unreleased]

### Added

- `behavior.abnormal_exit_ms` (default 250): a program that fails within that
  many milliseconds of starting keeps its pane open with its last output and
  exit status, even with `close_on_exit`, so a failed launch can be read. A
  quick exit with status 0 still closes the pane; `0` turns this off.
- `behavior.remote_url_forwarding = "on"` (off by default): Ctrl+clicking a
  `localhost`, `127.x` or `[::1]` link with a port in a pane running `ssh`
  opens it on this machine through an `ssh -N -L` forward to the pane's ssh
  destination, bound to `127.0.0.1`, reused per host and port and ended with
  the pane. If the forward fails nothing opens. See `docs/configuration.md`.
- A persistent log file, `~/.local/state/ultty/ultty.log` (`$XDG_STATE_HOME`
  honoured; mode 0600), rotated at 10 MiB with three old files kept, shared
  safely by several Ultty processes (each line starts with `pid=`), and
  written off the UI thread. `[log] file`, `path` and `level` configure it;
  `RUST_LOG` and `ULTTY_LOG_FILE` (`0` off, or a path) override.
- A control-plane audit trail (`ultty::audit` in the log): each control
  connection's peer pid, uid, gid and executable, authentication results,
  and every request with its target and, for text, only its length. Tokens
  and request text are never logged. See `docs/CONTROL_PROTOCOL.md`.
- `ulttyctl -v`/`--verbose`: explains on stderr which instance it chose and
  why, the socket and token file, each request and the reply time.
- Kitty graphics protocol, direct transmission (ADR 0026, slice 1): RGB,
  RGBA and PNG images, optionally zlib-compressed and chunked; transmit,
  place, delete (every `d=` value) and query, with kitty's replies and quiet
  modes; z-index under backgrounds, under text and over text. Images scroll,
  sit in scrollback, follow reflow and clear with the screen, in split panes
  and screenshots too. The file, temporary-file and shared-memory media are
  refused: Ultty never reads a file named in terminal output.
  `images.storage_limit` (MiB per screen, default 256; 0 turns images off)
  bounds sixel and Kitty images together. `ulttyctl images` lists
  placements.

- 88 more bundled colour themes (Catppuccin, Dracula, Gruvbox, Nord,
  Solarized, Tokyo Night, Rose Pine, Kanagawa, GitHub and others), your own
  in `~/.config/ultty/themes/`, and `ultty --list-themes`. `colors.theme` in
  `config.toml` now takes effect at start, by any spelling of the name; see
  `docs/configuration.md`.
- Shell integration loads by itself in the bash, zsh and fish shells Ultty
  starts, with no rc edits (`terminal.shell_integration = "auto" | "off"`,
  or `ULTTY_SHELL_INTEGRATION=off`). The scripts now also report the working
  directory (OSC 7), and there is a fish script. Login bash, other shells and
  ssh are not injected.

- macOS: `Ultty.app`, with an icon for Finder, Spotlight and the Dock, in the
  macOS tarballs (`scripts/macos-app-bundle.sh` makes it from a build). It
  opens login shells in the home directory. `ultty` started from a shell shows
  the icon in the Dock too.

### Changed

- Frames follow the monitor's refresh rate instead of stopping at about 60 a
  second, so scrolling and output are smoother on 120, 144 and 240 Hz
  monitors. The rate is followed when a window moves to another monitor; 60 Hz
  monitors and those whose rate is unknown are paced as before. Smooth
  scrolling and animated progress bars move at the same speed at every rate.
- **Breaking for scripts:** control input must name its pane (#241).
  `send_text`, `send_key`, `send_raw`, `run_command` and
  `run_command_and_wait` without a `target` are refused with code 16
  (`TARGET_REQUIRED`) instead of going to the focused pane, alone or inside
  a batch; reads still default to the focused pane. `ulttyctl` input
  commands need `--pane <id>`, or the new `--focused`, which looks up the
  focused pane and names it; without either they fail before contacting
  Ultty. The MCP input tools (`ultty_type_text`, `ultty_send_key`,
  `ultty_run_command`, `ultty_run_and_wait`) now require `pane`.
- Control input stops at a terminal multiplexer (#241): input to a pane
  whose foreground program is a tmux, screen or zellij client is refused
  with code 17 (`MULTIPLEXER_TARGET`), since that client would forward it
  to its own active pane. `ulttyctl --through-multiplexer`, MCP
  `through_multiplexer`, or the request field `through_multiplexer: true`
  sends it anyway. Both refusals are recorded in the audit log.
- `ultty-session host` sleeps until a socket, terminal output or a deadline
  needs it instead of ticking every 10 ms: requests are answered as they
  arrive, and an idle host wakes about once a second rather than ninety
  times. An attached viewer asks for a snapshot right after sending input,
  so an echo no longer waits for the 50 ms poll.
- Selected text stays readable on every bundled theme. `colors.selection_foreground`
  (and the theme key of the same name) sets the text colour in a selection; the
  importer now carries each theme's own, and a selection too close to the
  background is moved until it shows. Without one, a cell keeps its colour
  while it reads on the selection and otherwise takes the foreground or
  background that does. The default theme's selection is clearer, and an opaque
  selection colour is no longer thinned to 72%.
- A font family that is not installed, the default one on a fresh machine
  included, is replaced by the system monospace font with one warning, so the
  grid is never drawn in a proportional face.
- The VT core does less work per character again: scrolling text takes 8%
  fewer instructions, plain ASCII 5% and combining marks 22%.
- **Breaking, `ulttui-lua`:** while an `input` with an `id` has focus, its
  editing keys (characters, arrows, Home, End, Backspace, Delete, Ctrl+A,
  E, K, U and W, Ctrl or Alt with the arrows) no longer arrive as `key`
  messages. The runtime applies them and sends
  `{type = "input", id, value, cursor}`; keep the text and cursor from it
  (see docs/lua.md, "Text input"). A script that appended `msg.key` itself
  gets no text until it handles `input`; give the input `edit = false` to
  keep the old behaviour, with every key as a `key` message.
- `ultty_protocol::InputWidget` has a new public field, `cursor`. Code that
  builds one with a struct literal needs `cursor: None` (or `..Default`).
  `InputWidget` no longer implements `Encode` and `Decode` by itself: an
  input with a caret is a different widget tag, so only `WidgetContent`
  encodes it.
- `ulttui` `TextInput` sends its text alone in `InputWidget::value` and
  `placeholder`; the `">> "` focus mark and the `[N]`/`[I]` vim mode tags
  that were put before them are gone from native mode. Focus and mode show
  as a bar down the input's left edge (thick in insert mode) and the mode
  is in the semantics description. ANSI mode is unchanged.

### Added

- `ulttyctl override push <file>` and `override clear` (ADR 0023 §9): try a
  user override on the native `ulttui` app in a pane without writing it
  under `~/.config`. The override applies on the app's next frame, in
  memory over its files; a bad one is refused with the app's parse error,
  as is any push to an app with `ULTTUI_NO_OVERRIDES` set. A pushed file
  is at most 128 KiB. New protocol messages `SetOverride` and
  `OverrideResult` (both `0x0080`) behind `CAP_OVERRIDE_PUSH` (`0x0800`),
  which `CLIENT_DEFAULT_CAPABILITIES` leaves out (a client asks for it
  only if it answers `SetOverride`; `ulttui`'s native backend does), so
  apps on older `ulttui` and raw `ultty-client` apps are refused cleanly.
  `ulttyctl mcp` serves them as `ultty_push_override` and
  `ultty_clear_override`.
- Native apps draw in split panes ([ADR 0025](docs/adr/0025-native-sessions-in-panes.md)):
  a native session is bound to the pane whose PTY runs its app (the pane
  whose foreground process group the connecting process is in; a one-pane
  tab's pane regardless), is drawn in that pane's rectangle under the pane
  borders, is laid out to that pane's grid (`Resize` and `LayoutComputed`
  follow the pane, not the window, through splits, closes, divider drags and
  window resizes), and is disconnected when the pane closes. `ulttyctl split
  right <ulttui app>` therefore draws natively; `ulttyctl regions --pane N`
  lists the sessions bound to pane N (plus its tab's unbound ones), and
  screenshots of split tabs include the scenes. Mouse and scroll events go
  to the sessions of the pane under the pointer, in that pane's cells (a
  drag stays with the pane it started in), and
  the accessibility tree puts each pane's scenes under the pane's node
  (the focused pane keeps the focus). `ulttyctl --pane N send-key` and
  `send-text` reach pane N's native app whether or not its tab is shown
  (they went through the shown tab only). No wire change. `ulttyctl lua
  open --split` therefore runs the tool natively in its pane, with no
  forced `--ansi` and no note. Inline surfaces and in-band sessions in
  split panes are the ADR's later slices.
- Text editing in `ulttui` and `ulttui-lua`: `ulttui::edit` (cursor moves,
  word motions, deletes at the cursor, by grapheme cluster), used by
  `TextInput`'s insert mode and by Lua `input` nodes, which take `cursor`
  and `edit` props. A focused input shows its caret in native mode through
  the new `CAP_INPUT_CURSOR` (`0x0400`) and widget tag 7, and exposes it
  to assistive technology as the input's text selection.
- `ulttui` accessibility (ADR 0021 slice 7): `View::semantics` says what a
  view is, and every built-in widget reports its role, name and state
  (checkbox and switch checked, progress value, tree items expanded and
  level, tabs and list rows position, modal dialogs, heading levels;
  dividers and spacers hidden). `Semantic` sets the role, label,
  description, liveness or hidden flag of any view without adding a region.
  New builders: `.label()` on `TextInput`, `Select`, `List`, `Tree`,
  `Image` (its alt text) and `MarkdownView`, `.description()` on
  `TextInput`, `Select` and `Button`, `.live()` on `MarkdownView`,
  `TextInput::password` and `Title::level`. In Ultty the native backend
  sends `SetSemantics` only where it adds to what the terminal derives from
  content, and only when it changes. `MarkdownView::streaming(true)` is a
  busy, polite live log whose streamed text a screen reader announces, once
  and without unresolved markdown markers; natively the block still arriving
  is the live region and no cursor is drawn. Semantics strings are cut to
  the codec's limits. ANSI mode is unchanged.
- `MarkdownView` natively is one region per block whether it streams or not,
  and a fenced code block no longer has its last row cut off.
- `ultty_protocol::derive_semantics`: the terminal's rule for a region's
  semantics from its content, for apps to compare with.
- The `chat` example streams its replies into a live transcript;
  `scripts/e2e/accessibility-chat.sh` checks what AT-SPI announces.
- `ulttui-lua` (prototype): write a ulttui app in Luau, run it with
  `ulttui-lua app.luau`, and every save reloads it, keeping its state. The
  script returns an Elm-style app table (`init`, `update`, `view`, named
  `every` timers) and builds views from `text`, `column`, `row`, `card`,
  `scroll`, `list`, `progress`, `spinner`, `button` and `input`; unknown
  props are errors with file and line. `run{}` starts only command lines
  beginning with a granted prefix, `--exec 'ulttyctl --json panes'` (a bare
  program name allows any arguments; `--allow-exec` allows anything; a grant
  on a shell, `env`, `sudo`, an interpreter or bare `ulttyctl` is refused at
  startup in favour of `--allow-exec`), and
  otherwise raises an error naming the flag to add; `json.decode` reads
  their output. Scripts run in Luau's sandbox. A broken save leaves the last
  good version running under an error banner. Native in Ultty, ANSI
  elsewhere (`--ansi` forces it). Examples in `examples/lua/`; see
  [Luau apps](docs/lua.md).
- `ulttyctl lua open FILE [--split right|down] [--exec CMD]...` runs a Luau
  script with `ulttui-lua` in a new tab, or in a split next to the caller's
  pane, in the caller's directory, with the command lines it may run, and
  prints the pane's id.
  `ulttyctl split [right|down] [cmd] [args]` opens a pane next to `--pane`,
  else the pane ulttyctl runs in, else the focused one (control request
  `SplitPane`, reply `PaneOpened`). Every pane's environment has
  `ULTTY_PANE`, its id in `ulttyctl panes`.
  [ADR 0024](docs/adr/0024-lua-in-ultty.md).
- `ulttui`: `Row::padding` and `List::selected` builders.

- `ulttui::inline::Console` (ADR 0020 slice 5): a command-line program
  prints a transcript with live cards. In Ultty each card is an inline
  surface drawn in the scrollback and left there as text when closed;
  elsewhere (tmux, other terminals, no tty) it is printed as the view's ANSI
  rendering and redrawn in place only while it is the last thing printed
  (never when stdout is not a terminal: a card is then written once, in its
  last state). A thread of its own keeps the session alive while the app
  blocks, and a lost session falls back to text instead of failing.
  In-band, keys typed while the console is native are kept for
  `take_input` instead of being swallowed. See [inline cards](docs/inline-cards.md).
- `ultty-client`: `open_surface` writes a surface's anchor and fallback
  text and sends `CreateSurface` with its contents in one frame;
  `close_surface`, `write_output`, `set_output` and `is_closed` go with it.
  The client now tracks `Resize`, so `viewport_width` stays current.
  In-band it keeps the keys it reads while looking for protocol data
  (`take_input`) instead of dropping them, can send its heartbeat without
  reading the tty (`heartbeat`), and connects on a given terminal
  (`connect_in_band_on`).
- `examples/agent-transcript`, a made-up agent session with a tool card and
  a diff card, and `scripts/e2e/agent-transcript.sh`, which checks it in a
  headless Ultty (screenshot and `text --scrollback`, with shell output
  under the live cards) and under tmux.

### Changed

- `ultty_protocol::Constraints::default()` has zero margins, as in CSS,
  instead of `Auto` ones, which took a container's free space: a column of
  fixed-height widgets taller than its content spread them apart. The wire
  is unchanged (margins are always sent); code that wants an `Auto` margin
  sets it. Full-scene apps lay out again: content that `Auto` margins used
  to spread out or centre now packs to the start of its container; centre
  it with `justify_center`/`align_center`, or spread it with the new
  `Column::justify_around` (porygon-tui's boot screen does). `ScrollView`, `List`, `Table`
  and `Modal` now pad their children one cell inside their border, where
  the ANSI renderer puts them; before, a native border took no room and
  children could sit on it.

### Fixed

- Split panes show the copy-mode cursor and selection, underlined links while
  Ctrl is held, and the visual bell. So does an unsplit tab with a native app
  connected that is not covering the grid.
- Closing the first window takes it off the screen while Ultty keeps running.
  Its frame used to stay, so on macOS the close button seemed to do nothing.
- macOS: Ultty starts as a local terminal again; since November only
  `ultty --attach` did.
- macOS: Ultty no longer keeps itself busy with its own window events, which
  slowed it down and could hold up clicks and drawing.
- macOS: with every window closed, a click on the Dock icon opens one.
- `ultty --attach` takes its window down at once when closed, also while the
  host does not answer.
- `behavior.opacity` applies to unsplit tabs too, not only to split ones.
- Images placed under cell backgrounds (kitty `z` below -1073741824) show in
  unsplit tabs.
- `ulttyctl wait-for` on a persistent session no longer searches the whole
  scrollback again on every wake, only what is new.
- `ulttui`: toasts lie over the app's last rows in native mode and no longer
  shift its layout; `RichText` with several lines shows all of them; in ANSI
  mode `List` and `Table` scroll to keep the selected row on screen; a
  sideways wheel turn is not a scroll down.
- `ulttui`: a native `List` or `Table` with more rows than fit takes the
  height its parent has left and scrolls to keep the selected row on screen;
  a table's header stays in place. A click on a scrolled item reports where
  the item is drawn.
- `ulttui`, native mode: a `Row` or `Column` with `flex_grow` takes the space
  its parent has left and no more, clipping the rest, so a long list in a side
  column scrolls and what is below stays on screen. A `Row`'s children are as
  tall as the row, as in ANSI mode; `Row::align_start` keeps their own height.
- `ulttui`: a long native `ScrollView` no longer squeezes the text beside it to
  nothing, and content that would shrink to fit keeps its height and scrolls.
- `ulttui`: a native `Table` shows its header and rows; only its border was
  drawn.
- Rows scrolled out of a bordered native region no longer cover its border.
- `ratatui-ultty`: the wheel no longer scrolls the wrong way, and sideways
  turns arrive as `ScrollLeft` and `ScrollRight`.
- A scrolled-back split pane no longer draws its cursor over history.
- An unsplit tab running a native app shows its tab titles again, and an idle
  native app takes the colours of a new theme at once.
- The Space key works in copy-mode search and reaches native apps in the
  session viewer.
- Turning the mouse wheel over a native app no longer scrolls the shell under
  it too.
- `ulttui`: a `ScrollView` scrolled back to the top moves there in native mode;
  `RichText`, `Button`, `Badge` and headings are wide enough for CJK text and
  emoji; `Inset`, and the root view under toasts, keep the wrapped view's
  semantics, key, metadata and scroll offset.
- Widgets in Lua scripts keep their built-in accessibility labels.
- `ratatui-ultty`: all of a typed or pasted text arrives, not only its first
  character. Text with a newline, tab or other control character arrives as
  `Event::Paste`.
- A malformed native message no longer holds back the valid ones behind it.
- `ulttyctl describe` lists the `images` operation.
- Saving a default `config.toml` that does not parse no longer resets a
  running Ultty to the defaults, which could also drop scrollback for good.
  The settings in use stay and a notification says what is wrong.
- Pasting in the attach viewer strips escape and C1 controls as the app does,
  so clipboard text cannot end a bracketed paste early and run a command.
- Running out of file descriptors no longer ends `ultty-session` and its
  programs, or leaves the control or native socket deaf. A tab takes at most
  64 native sessions and the control socket 256 clients, which have 30 s to
  send their request.
- Memory a program can make Ultty hold is bounded in three more places:
  replies to queries it never reads (keys still get through), native images
  (256 MiB per session), and native labels, metadata and semantics, which
  count toward the 64 MiB text limit.
- An OSC string over 64 KiB is dropped whole instead of printing its tail.
- A native message without its optional last field is no longer misread when
  another follows it, and a broken in-band string ending in `ESC ESC \` no
  longer swallows the messages after it.
- Luau apps: a child list that contains itself is an error instead of a
  crash, a long linked list in the state survives a reload, and an `app`
  table's metatable cannot run code outside the time limit.
- TypeScript client: an `Error` from the terminal no longer ends a process
  that does not listen for `"error"`.
- Native spinners and moving progress bars animate in the main window. They
  were drawn once and stood still until something else changed the scene. The
  indeterminate bar's highlight also moves now: its clock was too coarse to
  tell two minutes apart. An idle window with none of these in view still sets
  no animation timer.
- The last step of a smooth scroll or a style transition is always drawn.
- Erasing in the line (EL 0, 1, 2) or erasing characters (ECH) with a wrap
  pending now clears it, as Ghostty (following xterm) does. Before, EL 0
  erased the last column but kept the wrap, so the next character wrapped
  and left that column blank, which no other terminal does.
- `ulttyctl screenshot` draws the copy-mode status line (mode, search prompt,
  `[n/m]`) for a single-pane tab, as it already did for splits.
- A Luau override file with a `widget` hook panicked every `ulttui` app
  on its first frame ("RefCell already mutably borrowed"): the runner
  registered focusable widgets while holding the focus manager, and the
  hook read focus through it. Registration no longer holds it.
- `DiffView`'s line texts are one cell high in native mode; they were laid
  out with no height.
- `ulttui` answers the terminal's `Ping` over the socket. An app that had
  sent nothing for 30 s was dropped 10 s later ("pong timeout"), so every
  idle native app died about 40 s after its last frame.

## [0.2.0] - 2026-11-08

Highlights: a security review's findings fixed (paste injection, clipboard
queries, link schemes, per-process control sockets, key routing); much wider
terminal compatibility (kitty keyboard protocol, IME, undercurl and underline
colour, truthful DA/DECRQM/XTVERSION replies, a VT conformance suite); a
control plane for agents and TUI tests (`ulttyctl panes`, `subscribe`,
`last-command`, `wait-for --command-done`, MCP); and large speedups: non-ASCII
text is about 3x faster to process, ASCII about 1.3x, Wayland throughput no
longer collapses, and an idle window no longer wakes up.

### Security

- Bracketed pastes drop every ESC and C1 control character, so pasted text
  can no longer end the bracket early and run the rest as typed input. Plain
  pastes send newlines as carriage returns.
- OSC 52 clipboard reads (`OSC 52;c;?`) are refused. They used to erase the
  clipboard.
- `behavior.clipboard_write = "deny"` ignores every OSC 52 write. OSC 52 is
  never written to Ultty's own stdout, even when Ultty was started inside
  tmux.
- Ctrl+click opens only `http`, `https`, `mailto` and `ftp` links. Other
  schemes, `file:` included, are refused and logged.
- Keys typed in a pane reach a native socket session only while that
  session's process group is in the pane's foreground. A background job that
  inherited `ULTTY_SOCKET` no longer sees what is typed.
- A native session holds at most 64 MiB of text, and one region keeps at most
  4 MiB (the oldest text is dropped). Before, an in-band sender could grow
  terminal memory without bound.
- In-band sessions are not drawn, given input, or answered beyond the
  handshake until the app confirms them with a later read. A `cat`ed file
  that contains a `ClientHello` no longer blanks the tab.
- Each Ultty process has its own owner-only (0600) control socket and token,
  removed on exit. `ulttyctl` run inside a window controls that window.
- Shells no longer inherit file descriptors above stderr.

### Added

- Ultty exposes its window to screen readers through AccessKit (AT-SPI on
  Linux), on by default (`[behavior] accessibility = false` turns it off).
  It joins the accessibility bus only while assistive technology runs, and
  an idle window still does not wake up: `blocking` is pinned to 1.6.2,
  because 1.7.0 keeps a pool thread waking twice a second forever.

- Shift+click and Shift+drag select text even while a program tracks the
  mouse, as in xterm and other terminals; the program sees none of it.

- Shell integration for bash 4.4+ and zsh in `dist/shell-integration/`
  (OSC 133 prompt, command and exit status marks), installed by
  `install.sh`, `make install`, the packages and the Homebrew formula under
  `share/ultty/shell-integration/`. `last-command`, `wait-for
  --command-done` and command events need it. Guides: `docs/agents.md` and
  `docs/testing-tuis.md`, with `scripts/e2e/counter-app.sh` and
  `scripts/e2e/run-headless.sh`.
- `ulttyctl new-tab` prints the new tab's pane id (control reply
  `tab_opened`), so a script can write `pane=$(ulttyctl new-tab ...)`.
- `make install` installs `ulttyctl` too.
- `ulttyctl panes` (control request `list_panes`) lists every pane in every
  tab with a pane id, tab index, focus, title, foreground process, shell
  PID, working directory and size. Pane ids are unique within an Ultty
  process and never reused, so they stay valid across splits, focus changes
  and tab moves until the pane closes.
- Control requests that read or drive a pane (`text`, `selection`,
  `send-text`, `send-key`, `send-raw`, `run`, `search`, `wait-for`) take an
  optional pane `target`; `ulttyctl --pane <id> <command>` sets it. Without
  one they act on the focused pane, as before. An id naming no open pane is
  error 6.
- `ulttyctl subscribe [--pane <id>]` (control request `subscribe`) keeps
  the connection open and prints one JSON event per line: `pane_opened`,
  `pane_closed`, `command_started` and `command_finished` with the exit code
  (OSC 133, needs shell integration), `bell`, `notification`,
  `title_changed` and `process_exited`. An idle subscriber costs no
  wakeups. A subscriber more than 1 MiB behind is disconnected, and at most
  64 can be open.
- `ulttyctl [--pane <id>] regions` (control request `regions`, MCP tool
  `ultty_regions`) shows the native apps in a pane's tab: each app's
  region tree in drawing order with every region's position and size in
  cells, scroll, content kind and text, metadata, and the focused region.
  `--json` has the full text, so a test can assert on a native program
  ([testing TUIs](docs/testing-tuis.md)). Read-only.
- Native protocol: `SetSemantics` (`0x0026`, capability
  `CAP_SEMANTICS = 0x0200`) gives a region an accessibility role, label,
  liveness and state ([ADR 0021](docs/adr/0021-accessibility-semantics.md),
  spec §10.5). Regions without it get a role derived from their content;
  text a region received by `AppendContent` makes it a `Log`. `regions`
  reports each region's effective `role`, `label` and `live`. Nothing is
  exposed to screen readers yet.
- Native protocol: inline surfaces, part one (capability
  `CAP_INLINE_SURFACES = 0x0100`, [ADR 0020](docs/adr/0020-inline-surfaces.md),
  spec §10.6). `CreateSurface` (`0x0015`) opens a region tree laid out on its
  own at the pane's width by 1 to 128 rows, `CloseSurface` (`0x0016`) or
  `DeleteRegion` closes it, and the terminal answers `SurfaceEvent`
  (`0x0026`) `Closed`. A session holds at most 16, and surface regions
  cannot subscribe to keys. `regions` lists each surface with its rows,
  state and region tree.
- Native protocol: inline surfaces, part two (ADR 0020 slice 3). The
  terminal advertises `CAP_INLINE_SURFACES`, pairs each surface with the
  anchor its app printed (`ESC _ u <session>;<surface>;<rows> ESC \`) in
  either order, and draws it over those rows of a single-pane tab, moving
  with them through output and scrollback. `SurfaceEvent` reports `Placed`,
  `Hidden` and `Shown` as it leaves and returns to the screen, and
  `Evicted` when its rows leave scrollback or are erased. A surface or
  anchor without its other half for 2 s, or whose rows disagree, is
  dropped with `Error` 400 and the fallback text stays. `regions` shows
  `placed`, `unplaced` or `hidden` and the anchor line. A frozen surface
  keeps the app's fallback text; drawing its last frame into the rows comes
  with rasterisation. A session with no full-scene regions no longer hides
  the grid, and gets keys only once it has some. `scripts/e2e/inline-surface.sh` checks it headless.
- `ulttui` names each region it creates for a widget with an id
  (`SetRegionMetadata`, key `id`) and tells the terminal which region has
  focus, so `regions` can find widgets by id.
- `ulttyctl [--pane <id>] last-command [--tail <lines>]` (control request
  `last_command`, MCP tool `ultty_last_command`) prints the last command the
  pane's shell ran, its output and how it ended, or what it has printed so
  far while it runs, and exits with the command's status. It needs OSC 133
  shell integration. Output survives scrolling into the scrollback and
  window resizes; when its lines are gone (cleared, reset, or out of the
  scrollback) it says so instead of showing another command's output. OSC
  133 marks now live on rows (ADR 0019) at no memory cost.
- `ulttyctl [--pane <id>] status <state> [label] [--progress <0-1|N%>]
  [--attention]` (control request `set_pane_status`, MCP tool
  `ultty_set_status`) shows what a pane is doing: a colored marker before
  its tab title (blue working, yellow waiting, green done, red error), a
  progress line along the tab, and the focused pane's marker and label after
  the location in the title band. A tab shows its most urgent pane.
  `--attention` marks an unfocused window urgent. `status clear` removes
  it; `ulttyctl panes` lists it. It replaces `set_agent_status`, which was
  accepted but never shown.
- `ulttyctl mcp` serves Ultty's control plane to AI agents over MCP
  (stdio): list panes, read text, type text, send keys, run a command, wait
  (for text, a finished command with its exit code, the bell, or quiet),
  search, open a tab (returns its pane id), screenshot and info. Every pane
  tool takes a pane id. For Claude Code: `claude mcp add ultty -- ulttyctl
  mcp`. It replaces `mcp/ultty-mcp-server.py`, which framed messages with
  `Content-Length` headers that MCP's stdio transport does not use.
- `ulttyctl wait-for --command-done` (exits with the command's status),
  `--bell` and `--quiet <ms>` wait for the next command to finish, the next
  bell, or a period without output, instead of for text. Control request:
  `wait_for` with `until`.
- `behavior.accessibility` (default `false`) exposes the window to screen
  readers through AccessKit (AT-SPI on Linux): for now a single window node
  named after the title. It is off by default because its D-Bus client wakes
  an idle window twice a second.
- `behavior.cursor_blink` (default `true`); `false` keeps the cursor steady.
- `dist/terminfo/ultty.terminfo`, the `xterm-ultty` entry, installed by
  `install.sh`, `make install`, the packages and the Homebrew formula.
- `terminal.term` sets `TERM` for new tabs (default `xterm-256color`).
- The kitty keyboard protocol (flags 1, 2, 4, 8 and 16) and modifyOtherKeys
  levels 1 and 2 (`CSI > 4 ; n m`).
- Input methods (fcitx, ibus): IME is enabled and the composition text is
  drawn at the cursor.
- Curly, dotted and dashed underlines (`SGR 4:3`, `4:4`, `4:5`) and underline
  colour (`SGR 58`/`59`), parsed and drawn.
- Colon sub-parameters in SGR (`38:2::r:g:b`, `4:3`).
- OSC 4 and OSC 104 palette set, query and reset. OSC 10/11/12 report the
  live theme.
- XTVERSION, XTGETTCAP (`TN`, `Co`, `RGB`), DECRQSS (SGR, DECSTBM,
  DECSCUSR), DSR 5, DECXCPR, XTWINOPS 14/16/18 and the title stack (22/23).
- DECRQM answers for every implemented mode, and the ANSI form for IRM, LNM,
  KAM and SRM.
- LNM (mode 20), DECSCNM reverse video, and mode 1048.
- A behavioural VT conformance suite (`crates/ultty-vt/tests/conformance.rs`).
- `behavior.bell_urgent` marks an unfocused window as wanting attention.
- Mode 2031 and `CSI ? 996 n`: programs can ask whether the theme is dark
  or light, and hear when it switches, as in contour, kitty and Ghostty.
- `docs/compat-scorecard.md`: which modern terminal features Ultty supports,
  generated from tests by `scripts/compat-scorecard.sh`.

### Changed

- Throughput: the VT core takes 25-40% fewer instructions per byte on
  non-ASCII text and about a third fewer on ASCII (a combined width and
  cluster-class table, an in-place cell writer, scrollback that copies plain
  rows instead of re-encoding them, single-pass UTF-8 decoding), and the
  parser keeps escape sequences on a fast path. On a Tesla T4, live
  unicode-mixed output went from 16 to 24 MiB/s and ASCII from 71 to 93 MiB/s.
- Frames are drawn when the window system asks for them: under Wayland a
  hidden or throttled window no longer blocks the main thread in present, and
  frames are presented after the terminal locks are released, so output keeps
  being parsed while a frame waits.
- The minimum supported Rust version is 1.90, raised from 1.89: `wgpu-hal`
  30 depends on `ordered-float` 5.5, which needs it. The CI MSRV job did not
  actually build with the MSRV before, so this went unnoticed.

- The glyph atlas starts at 1024x1024 and grows to 2048x2048 only when it
  fills, halving GPU memory for a typical session (22.9 to 11.4 MB under
  lavapipe).
- Output in a background tab no longer redraws the window. A hidden tab
  streaming 100 lines a second cost 272 frames and 0.24 s of CPU per 5 s;
  now none beyond the cursor blink, and 0.05 s.
- A command given by name runs the first executable file of that name on
  `PATH`. A file without execute permission, such as the `~/.local/bin/env`
  that uv installs to be sourced, no longer hides `/usr/bin/env` (it made
  `ulttyctl new-tab env ...` fail).
- `ulttyctl new-tab` with a working directory (the control request's
  `working_dir`, the MCP tool's `cwd`) starts the command there; it was
  ignored.
- Naming the program in front of a pane (tab titles, `ulttyctl panes`, the
  native session foreground check) reads the process group's leader and
  walks only its relatives, not every process on the machine. With the
  shell in front, five commands' worth of title refreshes went from 7,805
  `/proc` opens to 150.
- A pending `wait-for` watches the pane that was focused when it was sent
  (or its `--pane` target), not whichever pane has focus at each check, and
  fails with error 6 if that pane closes first.
- An idle window no longer wakes up. The cursor blinks only while the
  window has focus and the cursor is in a blinking style; nothing else
  polls unless a native app is connected. A pending `ulttyctl wait-for`
  wakes the window only at its timeout.
  Config edits are reloaded 100 ms after the file stops changing.
- The GPU is opened with the primary API (Vulkan on Linux) alone, and GL
  only if that finds no adapter. Probing GL as well cost startup time and
  memory.
- DA1 reports what is implemented (`CSI ? 62 ; 4 ; 22 c`: VT220 class, sixel,
  ANSI colour). DA2 reports VT220 and the version.
- The VT parser executes C0 controls inside a control sequence, ignores
  sequences it does not know instead of printing their tail, and prints
  U+FFFD for invalid UTF-8.
- DECCOLM (`CSI ? 3 h/l`) is ignored unless mode 40 allows it, so `reset` and
  `tput init` no longer shrink the window to 80 columns.
- Lines scrolled out of a region whose top is row 0 on the main screen go to
  scrollback.
- `CSI 3 J` clears only the scrollback. DECSTR leaves the cursor where it is.
  DECSTBM with top >= bottom is ignored. Setting DECOM homes the cursor.
- Key encoding: Shift+Tab sends `CSI Z`; Ctrl with space, punctuation and
  digits sends the xterm control characters; Ctrl+Backspace sends 0x08 and
  Alt+Backspace ESC DEL; Enter sends CR LF while LNM is set.
- A keystroke's echo is drawn at once instead of waiting for the 16 ms frame
  interval.
- Text rendering rebuilds only rows whose content changed.
- `behavior.scrollback_lines` sets the scrollback length; it used to be
  ignored. `behavior.close_on_exit = false` keeps an exited pane open.
  `font.line_height` is clamped to 0.5 to 3.0.
- `ulttui` returns its own `ulttui::Error` instead of `anyhow::Error`.
- The vim types moved from `ultty-protocol` (where nothing on the wire used
  them) to `ulttui::vim`. Ultty's copy mode has its own mode type.
- The control socket reads whole requests (up to 1 MiB), answers malformed
  ones with an error, and finishes replies larger than the socket buffer.
- The selection survives repaints of other rows.
- New icon.
- `install.sh` refuses platforms without a release build.

### Fixed

- Under Wayland, output throughput fell to about 1 MiB/s because a frame held
  the terminal lock while waiting to present.
- A shell's last output could be cut off on a busy machine: the exit is now
  reported only after the PTY's unread output has been read (2 s at most).
- A program that tracks the mouse with motion (modes 1002/1003, as Claude
  Code's full mouse mode sets) now sees drags: they were reported as
  motion with no button (code 35) and the release as button 3, so Claude
  Code's text selection never extended. Drags report the held button and
  an SGR release names it. Mode 1002 alone no longer reports motion with
  no button held.

- Resizing the window no longer leaves the process up to 100 MB larger.
  Reflow decoded the whole scrollback and built every row at full size
  before compacting it again, peaking at 149 MB of heap for 10,000 lines,
  which the allocator kept; it now rewraps line by line and peaks at
  4.7 MB. It is also about three times faster.
- A progress report (`OSC 9;4`) is shown as progress on the tab, not as a
  desktop notification reading "4;1;50". Control-socket statuses take
  precedence; the report is cleared by `OSC 9;4;0` or, with shell
  integration, when the command finishes.
- An `ulttui` app run over ssh from a tmux pane no longer renames that pane.
  The in-band probe now asks the terminal's name first and sends its hello
  only to Ultty, at the cost of one more round trip at start.
- Widening the window gives the new columns tab stops.
- A window larger than the GPU's texture limit no longer aborts the process.
- Sixel images are sized with the real cell size.

### Removed

- `behavior.bell_sound` (Ultty has no audible bell) and the `[tmux]` config
  table. Configs that still have them load.

## [0.1.0] - 2026-11-07

First public release, built for Linux x86_64 only.

### Added

- GPU-rendered (wgpu) terminal emulator with tabs, splits, scrollback, vim-style
  copy mode, sixel images, OSC 8 hyperlinks, OSC 52 clipboard writes,
  bracketed paste, focus reporting, SGR mouse reporting, synchronized output
  (mode 2026) and grapheme clustering (mode 2027).
- The native protocol: apps send layout constraints and content to a
  retained scene graph and the terminal lays out and draws them, over the
  tab's Unix socket or in-band in the PTY stream (ssh, `sudo`, `script`).
- `ulttui`, an Elm-architecture TUI framework whose apps render natively
  inside Ultty and through ratatui in other terminals.
- `ulttyctl` and an MCP server for automation.
- `install.sh`, release tarball, `.deb`, `.rpm`, and a Homebrew formula.

[Unreleased]: https://github.com/Trav55555/ultty/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Trav55555/ultty/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Trav55555/ultty/releases/tag/v0.1.0
