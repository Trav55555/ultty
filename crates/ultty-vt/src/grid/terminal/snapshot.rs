//! Versioned rendering snapshots. These contain semantic rows, not parser or
//! process state, and can only reconstruct a viewer model. The owner keeps both
//! screens and all application connections. Selection is local to each viewer.

use serde::{Deserialize, Serialize};

use super::{ShellIntegration, Terminal, TerminalModes};
use crate::grid::graphics::{KittyImage, RelativeVirtualPlacement, VirtualPlacement};
use crate::grid::image::MAX_SIXEL_DIM;
use crate::grid::{
    Anchor, AnchorTag, Buffer, Cell, CellFlags, Color, CursorShape, Dimensions, Row, RowMarks,
    TerminalImage, ThemeColors, MAX_ANCHORS, MAX_COMBINING_PER_CELL,
};

/// The wire version of the explicit terminal-view schema.
pub const VIEW_VERSION: u16 = 4;
/// Maximum rows retained by a single viewer snapshot, including both screens.
pub const MAX_VIEW_ROWS: usize = 20_000;
/// Maximum cells expanded when accepting a snapshot.
pub const MAX_VIEW_CELLS: usize = 2_000_000;
/// Maximum semantic payload copied before the transport's encoded byte limit.
pub const MAX_VIEW_BYTES: usize = 16 * 1024 * 1024;
/// Budget charged per row, beside its text, runs and clusters.
const ROW_COST: usize = 64;
/// Budget charged per style run and per distinct style.
const RUN_COST: usize = 16;
const STYLE_COST: usize = 32;
/// Budget charged per grapheme cluster, beside its codepoints.
const CLUSTER_COST: usize = 16;

/// Multiply-rotate hashing for the capture-local style table, whose keys
/// come from the owner's own grid.
#[derive(Default)]
struct StyleHasher(u64);

impl std::hash::Hasher for StyleHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word))
                .wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type StyleIndex =
    std::collections::HashMap<CellStyle, u32, std::hash::BuildHasherDefault<StyleHasher>>;

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn charge(budget: &mut usize, cost: usize) -> Result<(), String> {
    *budget = budget
        .checked_sub(cost)
        .ok_or("terminal snapshot exceeds byte budget")?;
    Ok(())
}

/// A terminal's complete rendering and copying state at one observation point.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSnapshot {
    /// Schema version, checked before constructing any grid.
    pub version: u16,
    /// Main screen and retained scrollback.
    pub main: BufferSnapshot,
    /// Alternate screen, even when inactive.
    pub alternate: BufferSnapshot,
    /// Which screen is currently displayed.
    pub using_alternate: bool,
    /// Input-encoding and display modes; never replayed as escape sequences.
    pub modes: TerminalModes,
    /// Window/pane title reported by the application.
    pub title: String,
    /// Theme defaults.
    pub theme: ThemeColors,
    /// Application palette overrides, keyed by palette index.
    pub palette: Vec<(u8, [u8; 3])>,
    /// Application dynamic colour overrides (OSC 10 foreground, 11 background, 12 cursor).
    #[serde(default)]
    pub dynamic_colors: [Option<[u8; 3]>; 3],
    /// OSC 8 links, keyed by the IDs referenced by cells.
    pub hyperlinks: Vec<(u32, String)>,
    /// Shell-reported command boundaries and working directory.
    pub shell: ShellIntegration,
    /// Full program status hierarchy; consumed separately from the viewer grid.
    pub program_status: crate::program_status::ProgramStatusSnapshot,
}

/// One screen, with oldest history rows followed by the live grid.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferSnapshot {
    /// Absolute line number of the first retained row, shared with images.
    pub evicted_lines: usize,
    /// This screen's decoded images, including partially evicted top edges.
    pub images: Vec<TerminalImage>,
    /// Kitty virtual placements (`U=1`) and their backing pixels for `U+10EEEE` rendering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_placements: Vec<VirtualPlacementSnapshot>,
    /// Kitty relative placements anchored to virtual placements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relative_virtual_placements: Vec<RelativeVirtualPlacementSnapshot>,
    /// Canonical viewport columns.
    pub cols: u16,
    /// Canonical viewport rows.
    pub screen_rows: u16,
    /// Leading history rows carried over from the base snapshot's screen;
    /// `rows` holds only the rows after them. Zero for a complete screen.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retained_history: usize,
    /// Distinct cell styles, referenced by index from each row's runs.
    pub styles: Vec<CellStyle>,
    /// Rows, oldest first. Default trailing cells are implicit.
    pub rows: Vec<RowSnapshot>,
    /// Cursor in the live grid.
    pub cursor: CursorSnapshot,
    /// Owner's viewport offset, clamped to retained history on hydration.
    pub scroll_offset: usize,
    /// Live inline anchors, independent of the native surface trees.
    pub anchors: Vec<AnchorSnapshot>,
}

/// A Kitty virtual placement (`U=1`) and its backing image pixels, preserved so
/// `ultty-session` attach viewers render Unicode placeholders (`U+10EEEE`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualPlacementSnapshot {
    /// Virtual placement metadata (`i=`, `p=`, prototype cell span, source/dest, z).
    pub placement: VirtualPlacement,
    /// Backing image pixel width.
    pub width: u32,
    /// Backing image pixel height.
    pub height: u32,
    /// RGBA8 pixel data.
    pub data: std::sync::Arc<[u8]>,
}

/// A Kitty relative placement anchored to a virtual placement, with backing pixels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelativeVirtualPlacementSnapshot {
    /// Relative placement metadata and parent linkage.
    pub placement: RelativeVirtualPlacement,
    /// Backing image pixel width.
    pub width: u32,
    /// Backing image pixel height.
    pub height: u32,
    /// RGBA8 pixel data.
    pub data: std::sync::Arc<[u8]>,
}

/// Cursor appearance and position; saved parser cursor stacks remain owner-only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorSnapshot {
    /// Column and row, respectively.
    pub position: [u16; 2],
    /// Whether applications request a visible cursor.
    pub visible: bool,
    /// Block=0, underline=1, bar=2.
    pub shape: u8,
    /// Whether the cursor should blink.
    pub blinking: bool,
    /// Cursor at a right-margin wrap boundary.
    pub wrap_pending: bool,
}

/// What one screen's history was when a snapshot was taken: enough to tell
/// whether its rows are still the leading rows of the history now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryBase {
    dims: Dimensions,
    epoch: u64,
    /// Absolute line after the last history row.
    end: usize,
    /// No images, Kitty placements or anchors, which are sent whole.
    plain: bool,
    /// No anchors; image overlays do not affect history rows.
    plain_without_images: bool,
}

impl HistoryBase {
    fn of(buffer: &Buffer) -> Self {
        Self {
            dims: buffer.dimensions(),
            epoch: buffer.history_epoch(),
            end: buffer.evicted_lines() + buffer.history_len(),
            plain: is_plain(buffer),
            plain_without_images: buffer.anchors().next().is_none(),
        }
    }

    fn with_end(self, end: usize) -> Self {
        Self { end, ..self }
    }
}

/// Both screens' [`HistoryBase`] at one snapshot, for
/// [`TerminalSnapshot::capture_since`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalBase {
    main: HistoryBase,
    alternate: HistoryBase,
}

impl TerminalBase {
    /// The base a snapshot of `terminal` captured now would leave a viewer.
    pub fn of(terminal: &Terminal) -> Self {
        Self {
            main: HistoryBase::of(&terminal.main),
            alternate: HistoryBase::of(&terminal.alternate),
        }
    }
}

/// A semantic row, independent of packed cell/history representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowSnapshot {
    /// One base character per cell through the last non-default cell;
    /// trailing blanks are implicit.
    pub text: String,
    /// `[cells, style]` runs covering every cell of `text`, in order.
    pub runs: Vec<[u32; 2]>,
    /// Combining or cluster codepoints following a cell's base character,
    /// by strictly increasing column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extras: Vec<(u16, String)>,
    /// Soft-wrap continuation, used by copy and reflow.
    pub wrapped: bool,
    /// OSC 133 input-start, output-start and command-end tags.
    pub marks: [u8; 3],
    /// Inline anchor tag, or zero.
    pub anchor: u16,
    /// Whether this row starts its anchor reservation.
    pub anchor_first: bool,
}

/// One cell style. Colors use `[kind,r,g,b]`: default=0, named=1,
/// indexed=2, RGB=3; named/indexed place their index in r.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CellStyle {
    /// Foreground color.
    pub fg: [u8; 4],
    /// Background color.
    pub bg: [u8; 4],
    /// Underline color.
    pub underline: [u8; 4],
    /// Semantic flags as defined by snapshot version 1.
    pub flags: u16,
    /// Hyperlink identity, zero for none.
    pub hyperlink: u32,
}

/// A live inline surface reservation and its first absolute row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorSnapshot {
    /// Buffer-local tag.
    pub tag: u16,
    /// Placement generation; prevents reused tags matching old surfaces.
    pub serial: u64,
    /// Native session identity.
    pub session: u64,
    /// Surface identity within that session.
    pub surface: u32,
    /// Reserved rows.
    pub rows: u16,
    /// First row, counted from the oldest retained row.
    pub line: usize,
}

fn color(value: Color) -> [u8; 4] {
    match value {
        Color::Default => [0, 0, 0, 0],
        Color::Named(n) => [1, n, 0, 0],
        Color::Indexed(n) => [2, n, 0, 0],
        Color::Rgb(r, g, b) => [3, r, g, b],
    }
}
fn decode_color(value: [u8; 4]) -> Result<Color, String> {
    match value {
        [0, 0, 0, 0] => Ok(Color::Default),
        [1, n @ 0..=15, 0, 0] => Ok(Color::Named(n)),
        [2, n, 0, 0] => Ok(Color::Indexed(n)),
        [3, r, g, b] => Ok(Color::Rgb(r, g, b)),
        _ => Err("invalid snapshot cell color".into()),
    }
}

fn validate_images<'a>(
    images: impl Iterator<Item = &'a TerminalImage>,
    origin: usize,
    rows: usize,
    cols: u16,
    identities: &mut std::collections::HashSet<crate::grid::ImageId>,
    budget: &mut usize,
) -> Result<(), String> {
    let end = origin
        .checked_add(rows)
        .filter(|end| *end <= isize::MAX as usize)
        .ok_or("snapshot line origin overflow")?;
    for image in images {
        let bytes = u64::from(image.width)
            .checked_mul(u64::from(image.height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or("snapshot image size overflow")?;
        let bottom = image
            .line
            .checked_add(usize::from(image.cell_height))
            .ok_or("snapshot image line overflow")?;
        if image.width == 0
            || image.height == 0
            || image.width > MAX_SIXEL_DIM
            || image.height > MAX_SIXEL_DIM
            || image.cell_width == 0
            || image.cell_height == 0
            || image.start_col >= cols
            || image.line >= end
            || bottom <= origin
            || image.id.0 == u32::MAX
            || !identities.insert(image.id)
            || bytes != image.data.len() as u64
            || bytes > *budget as u64
            || image
                .kitty
                .as_ref()
                .is_some_and(|kitty| !kitty_placement_ok(image, kitty))
        {
            return Err("invalid snapshot image".into());
        }
        *budget -= bytes as usize;
    }
    Ok(())
}

/// Whether a Kitty placement's source lies in its pixels and its
/// destination in its cells.
fn kitty_placement_ok(image: &TerminalImage, kitty: &crate::grid::KittyPlacement) -> bool {
    kitty.image != image.id
        && kitty_rect_ok(
            kitty.image,
            image.width,
            image.height,
            image.cell_width,
            image.cell_height,
            kitty.source,
            kitty.dest,
        )
}

fn kitty_rect_ok(
    image: crate::grid::ImageId,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    source: [u32; 4],
    dest: [f32; 4],
) -> bool {
    let [x, y, w, h] = source;
    let [dx, dy, dw, dh] = dest;
    let within = |start: f32, size: f32, cells: u16| {
        start.is_finite()
            && size.is_finite()
            && start >= 0.0
            && size > 0.0
            && start + size <= f32::from(cells) + 1.0
    };
    image.0 != u32::MAX
        && w > 0
        && h > 0
        && x.checked_add(w).is_some_and(|right| right <= width)
        && y.checked_add(h).is_some_and(|bottom| bottom <= height)
        && within(dx, dw, cols)
        && within(dy, dh, rows)
}

fn validate_virtual_placements(
    virtuals: &[VirtualPlacementSnapshot],
    relatives: &[RelativeVirtualPlacementSnapshot],
    image_ids: &mut std::collections::HashSet<crate::grid::ImageId>,
    counted_textures: &mut std::collections::HashSet<crate::grid::ImageId>,
    budget: &mut usize,
) -> Result<(), String> {
    if virtuals.len().saturating_add(relatives.len()) > crate::grid::MAX_PLACEMENTS {
        return Err("snapshot virtual placements exceed limit".into());
    }
    let mut validate_entry = |image_id: crate::grid::ImageId,
                              width: u32,
                              height: u32,
                              cols: u16,
                              rows: u16,
                              source: [u32; 4],
                              dest: [f32; 4],
                              data: &[u8]|
     -> Result<(), String> {
        let bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or("snapshot virtual image size overflow")?;
        if width == 0
            || height == 0
            || width > MAX_SIXEL_DIM
            || height > MAX_SIXEL_DIM
            || cols == 0
            || rows == 0
            || bytes != data.len() as u64
            || !kitty_rect_ok(image_id, width, height, cols, rows, source, dest)
        {
            return Err("invalid snapshot virtual placement".into());
        }
        image_ids.insert(image_id);
        if counted_textures.insert(image_id) {
            if bytes > *budget as u64 {
                return Err("snapshot virtual image exceeds byte budget".into());
            }
            *budget -= bytes as usize;
        }
        Ok(())
    };
    for vp in virtuals {
        if vp.placement.client_id == 0 {
            return Err("invalid snapshot virtual placement client id".into());
        }
        validate_entry(
            vp.placement.image,
            vp.width,
            vp.height,
            vp.placement.cols,
            vp.placement.rows,
            vp.placement.source,
            vp.placement.dest,
            &vp.data,
        )?;
    }
    for rvp in relatives {
        validate_entry(
            rvp.placement.image,
            rvp.width,
            rvp.height,
            rvp.placement.cols,
            rvp.placement.rows,
            rvp.placement.source,
            rvp.placement.dest,
            &rvp.data,
        )?;
    }
    Ok(())
}

impl TerminalSnapshot {
    /// Capture both screens under the caller's terminal lock, with fixed bounds.
    pub fn capture(terminal: &Terminal) -> Result<Self, String> {
        Self::capture_since(terminal, None)
    }

    /// Capture `terminal`, leaving out the history rows a viewer holding the
    /// snapshot taken at `base` already has. A screen whose history was
    /// rewritten, resized or carries images or anchors since is sent whole.
    pub fn capture_since(terminal: &Terminal, base: Option<&TerminalBase>) -> Result<Self, String> {
        Self::capture_with_images_since(terminal, base, true)
    }

    /// Capture cells and anchors without image overlays or Kitty placements.
    /// Screens without anchors can retain history despite owner-side images;
    /// hydrate continuations onto a previous image-less view.
    /// Existing snapshot versions already represent empty image lists, so their
    /// readers need no version change for this projection.
    pub fn capture_without_images_since(
        terminal: &Terminal,
        base: Option<&TerminalBase>,
    ) -> Result<Self, String> {
        Self::capture_with_images_since(terminal, base, false)
    }

    fn capture_with_images_since(
        terminal: &Terminal,
        base: Option<&TerminalBase>,
        images: bool,
    ) -> Result<Self, String> {
        let rows = terminal
            .main
            .total_lines()
            .saturating_add(terminal.alternate.total_lines());
        let cells = terminal
            .main
            .total_lines()
            .saturating_mul(usize::from(terminal.main.dimensions().cols))
            .saturating_add(
                terminal
                    .alternate
                    .total_lines()
                    .saturating_mul(usize::from(terminal.alternate.dimensions().cols)),
            );
        if rows > MAX_VIEW_ROWS
            || cells > MAX_VIEW_CELLS
            || images
                && terminal
                    .main
                    .images()
                    .len()
                    .saturating_add(terminal.alternate.images().len())
                    > 1024
        {
            return Err("terminal exceeds viewer snapshot bounds".into());
        }
        let mut budget = MAX_VIEW_BYTES;
        let mut image_ids = std::collections::HashSet::new();
        if images {
            validate_images(
                terminal.main.images().images(),
                terminal.main.evicted_lines(),
                terminal.main.total_lines(),
                terminal.main.dimensions().cols,
                &mut image_ids,
                &mut budget,
            )?;
            validate_images(
                terminal.alternate.images().images(),
                terminal.alternate.evicted_lines(),
                terminal.alternate.total_lines(),
                terminal.alternate.dimensions().cols,
                &mut image_ids,
                &mut budget,
            )?;
        }
        let main =
            BufferSnapshot::capture(&terminal.main, base.map(|b| &b.main), &mut budget, images)?;
        let alternate = BufferSnapshot::capture(
            &terminal.alternate,
            base.map(|b| &b.alternate),
            &mut budget,
            images,
        )?;
        if images {
            let mut counted_textures = std::collections::HashSet::new();
            validate_virtual_placements(
                &main.virtual_placements,
                &main.relative_virtual_placements,
                &mut image_ids,
                &mut counted_textures,
                &mut budget,
            )?;
            validate_virtual_placements(
                &alternate.virtual_placements,
                &alternate.relative_virtual_placements,
                &mut image_ids,
                &mut counted_textures,
                &mut budget,
            )?;
        }
        Ok(Self {
            version: VIEW_VERSION,
            main,
            alternate,
            using_alternate: terminal.using_alternate,
            modes: terminal.modes,
            title: terminal.title.clone(),
            theme: terminal.palette.theme().clone(),
            palette: (0..=255)
                .filter_map(|i| terminal.palette.override_for(i).map(|rgb| (i, rgb)))
                .collect(),
            dynamic_colors: [
                terminal
                    .palette
                    .dynamic_override(crate::ansi::DynamicColor::Foreground),
                terminal
                    .palette
                    .dynamic_override(crate::ansi::DynamicColor::Background),
                terminal
                    .palette
                    .dynamic_override(crate::ansi::DynamicColor::Cursor),
            ],
            hyperlinks: terminal
                .hyperlinks
                .iter()
                .map(|(&id, uri)| (id, uri.clone()))
                .collect(),
            shell: terminal.shell_integration.clone(),
            program_status: terminal.program_status.snapshot(),
        })
    }

    /// Validate and construct a render/copy model. It has no parser, processes,
    /// transport, pending responses or authority to execute the captured state.
    pub fn to_view(&self) -> Result<Terminal, String> {
        self.to_view_onto(None)
    }

    /// Like [`Self::to_view`], continuing `previous`'s screens where this
    /// snapshot retains their history (see [`BufferSnapshot::retained_history`]).
    /// `previous` must be the view hydrated from the base snapshot.
    pub fn to_view_onto(&self, previous: Option<Terminal>) -> Result<Terminal, String> {
        self.prepare(previous.as_ref())?.hydrate(previous)
    }

    /// Whether this snapshot continues the history of the terminal it was
    /// captured against (see [`BufferSnapshot::retained_history`]), so
    /// hydrating it needs that terminal.
    pub fn retains_history(&self) -> bool {
        self.main.retained_history > 0 || self.alternate.retained_history > 0
    }

    /// Check and decode everything [`Self::to_view_onto`] needs without
    /// touching `previous`, so a caller replacing several views can refuse
    /// the whole set before changing any of them.
    pub fn prepare(&self, previous: Option<&Terminal>) -> Result<PreparedView<'_>, String> {
        if self.version != VIEW_VERSION {
            return Err("unsupported terminal snapshot version".into());
        }
        let lines =
            |buffer: &BufferSnapshot| buffer.rows.len().saturating_add(buffer.retained_history);
        let rows = lines(&self.main).saturating_add(lines(&self.alternate));
        let cells = lines(&self.main)
            .saturating_mul(usize::from(self.main.cols))
            .saturating_add(
                lines(&self.alternate).saturating_mul(usize::from(self.alternate.cols)),
            );
        if rows > MAX_VIEW_ROWS
            || cells > MAX_VIEW_CELLS
            || self.title.len() > 65536
            || self.hyperlinks.len() > super::MAX_HYPERLINKS
            || self.palette.len() > 256
            || self
                .main
                .images
                .len()
                .saturating_add(self.alternate.images.len())
                > 1024
        {
            return Err("terminal snapshot exceeds bounds".into());
        }
        let mut palette_indices = std::collections::HashSet::new();
        if self
            .palette
            .iter()
            .any(|(index, _)| !palette_indices.insert(*index))
        {
            return Err("duplicate snapshot palette index".into());
        }
        let mut image_ids = std::collections::HashSet::new();
        let mut budget = MAX_VIEW_BYTES;
        validate_images(
            self.main.images.iter(),
            self.main.evicted_lines,
            self.main.rows.len(),
            self.main.cols,
            &mut image_ids,
            &mut budget,
        )?;
        validate_images(
            self.alternate.images.iter(),
            self.alternate.evicted_lines,
            self.alternate.rows.len(),
            self.alternate.cols,
            &mut image_ids,
            &mut budget,
        )?;
        let mut counted_textures = std::collections::HashSet::new();
        validate_virtual_placements(
            &self.main.virtual_placements,
            &self.main.relative_virtual_placements,
            &mut image_ids,
            &mut counted_textures,
            &mut budget,
        )?;
        validate_virtual_placements(
            &self.alternate.virtual_placements,
            &self.alternate.relative_virtual_placements,
            &mut image_ids,
            &mut counted_textures,
            &mut budget,
        )?;
        let mut links = std::collections::HashSet::new();
        if self
            .hyperlinks
            .iter()
            .any(|(id, uri)| *id == 0 || uri.len() > 65536 || !links.insert(*id))
        {
            return Err("invalid snapshot hyperlink identity".into());
        }
        Ok(PreparedView {
            main: self
                .main
                .decode(previous.map(|previous| &previous.main), &mut budget)?,
            alternate: self
                .alternate
                .decode(previous.map(|previous| &previous.alternate), &mut budget)?,
            next_image_id: image_ids
                .iter()
                .map(|id| id.0)
                .max()
                .map_or(0, |id| id.saturating_add(1)),
            snapshot: self,
        })
    }
}

/// A [`TerminalSnapshot`] checked and decoded by [`TerminalSnapshot::prepare`].
///
/// [`PreparedView::hydrate`] fails only if hydration breaks an invariant of
/// the buffer, which no snapshot `prepare` accepts should cause.
pub struct PreparedView<'a> {
    snapshot: &'a TerminalSnapshot,
    main: DecodedBuffer,
    alternate: DecodedBuffer,
    next_image_id: u32,
}

impl PreparedView<'_> {
    /// Build the view, continuing `previous`, the terminal it was prepared
    /// against.
    pub fn hydrate(self, previous: Option<Terminal>) -> Result<Terminal, String> {
        let snapshot = self.snapshot;
        let (previous_main, previous_alternate) = match previous {
            Some(previous) => (Some(previous.main), Some(previous.alternate)),
            None => (None, None),
        };
        let mut terminal = Terminal::new(Dimensions::new(1, 1));
        terminal.main = snapshot.main.build(self.main, previous_main)?;
        terminal.alternate = snapshot
            .alternate
            .build(self.alternate, previous_alternate)?;
        let next_image_id = self.next_image_id;
        terminal.using_alternate = snapshot.using_alternate;
        terminal.modes = snapshot.modes;
        terminal.title = snapshot.title.clone();
        terminal.palette.set_theme(snapshot.theme.clone());
        for &(index, rgb) in &snapshot.palette {
            terminal.palette.set(index, rgb);
        }
        for (color, rgb) in [
            (
                crate::ansi::DynamicColor::Foreground,
                snapshot.dynamic_colors[0],
            ),
            (
                crate::ansi::DynamicColor::Background,
                snapshot.dynamic_colors[1],
            ),
            (
                crate::ansi::DynamicColor::Cursor,
                snapshot.dynamic_colors[2],
            ),
        ] {
            if let Some(rgb) = rgb {
                terminal.palette.set_dynamic(color, rgb);
            }
        }
        terminal.share_image_ids();
        terminal.image_ids.set_next(next_image_id);
        for (id, uri) in &snapshot.hyperlinks {
            terminal.hyperlinks.insert(*id, uri.clone());
        }
        terminal.shell_integration = snapshot.shell.clone();
        Ok(terminal)
    }
}

impl BufferSnapshot {
    fn capture(
        buffer: &Buffer,
        base: Option<&HistoryBase>,
        budget: &mut usize,
        images: bool,
    ) -> Result<Self, String> {
        let dims = buffer.dimensions();
        let retained = base
            .filter(|base| **base == HistoryBase::of(buffer).with_end(base.end))
            .filter(|base| {
                if images {
                    base.plain
                } else {
                    base.plain_without_images
                }
            })
            .and_then(|base| base.end.checked_sub(buffer.evicted_lines()))
            .filter(|&kept| kept <= buffer.history_len())
            .unwrap_or(0);
        let anchors: Vec<AnchorSnapshot> = buffer
            .anchors()
            .filter_map(|(tag, anchor)| {
                Some(AnchorSnapshot {
                    tag,
                    serial: buffer.anchor_serial(tag)?,
                    session: anchor.session_id,
                    surface: anchor.surface_id,
                    rows: anchor.rows,
                    line: buffer.intact_anchor_line(tag)?,
                })
            })
            .collect();
        let has_anchors = !anchors.is_empty();
        let live_tag = |tag: u16| {
            if has_anchors && tag != 0 && anchors.iter().any(|anchor| anchor.tag == tag) {
                tag
            } else {
                0
            }
        };
        let mut rows = Vec::with_capacity(buffer.total_lines() - retained);
        let mut styles = Vec::new();
        let mut style_index = StyleIndex::default();
        for index in retained..buffer.total_lines() {
            let row = buffer.row_at(index).ok_or("missing snapshot row")?;
            charge(budget, ROW_COST)?;
            let (text, runs, extras) = if let Some((ascii, template)) = row.uniform_ascii() {
                let used = if template.is_default() {
                    ascii
                        .iter()
                        .rposition(|&b| b != b' ')
                        .map_or(0, |pos| pos + 1)
                } else {
                    ascii.len()
                };
                let slice = &ascii[..used];
                charge(budget, used)?;
                let mut text = String::with_capacity(used);
                for &b in slice {
                    text.push(char::from(b));
                }
                let mut runs = Vec::new();
                if used > 0 {
                    let mut flags = template.flags();
                    flags.unset(CellFlags::HAS_COMBINING);
                    let style = CellStyle {
                        fg: color(template.fg()),
                        bg: color(template.bg()),
                        underline: color(template.underline_color()),
                        flags: flags.bits(),
                        hyperlink: template.hyperlink_id(),
                    };
                    let idx = match style_index.get(&style) {
                        Some(&index) => index,
                        None => {
                            charge(budget, STYLE_COST)?;
                            let index = u32::try_from(styles.len())
                                .map_err(|_| "too many snapshot styles")?;
                            styles.push(style);
                            style_index.insert(style, index);
                            index
                        }
                    };
                    charge(budget, RUN_COST)?;
                    runs.push([used as u32, idx]);
                }
                (text, runs, Vec::new())
            } else {
                let bound = row.used_cols().min(row.width());
                let used = (0..bound)
                    .rev()
                    .find(|&col| row.cell(col).is_some_and(|cell| !cell.is_default()))
                    .map_or(0, |col| col + 1);
                let has_graphemes = row.has_graphemes();
                let mut text = String::with_capacity(usize::from(used));
                let mut runs: Vec<[u32; 2]> = Vec::new();
                let mut extras = Vec::new();
                for col in 0..used {
                    let cell = row.cell(col).ok_or("missing snapshot cell")?;
                    text.push(cell.char());
                    charge(budget, cell.char().len_utf8())?;
                    if has_graphemes {
                        if let Some(extra) =
                            row.grapheme_extra(col).filter(|extra| !extra.is_empty())
                        {
                            let extra: String = extra.iter().collect();
                            charge(budget, CLUSTER_COST + extra.len())?;
                            extras.push((col, extra));
                        }
                    }
                    let mut flags = cell.flags();
                    flags.unset(CellFlags::HAS_COMBINING);
                    let style = CellStyle {
                        fg: color(cell.fg()),
                        bg: color(cell.bg()),
                        underline: color(cell.underline_color()),
                        flags: flags.bits(),
                        hyperlink: cell.hyperlink_id(),
                    };
                    let idx = match runs.last() {
                        Some(&[_, last]) if styles[last as usize] == style => last,
                        _ => match style_index.get(&style) {
                            Some(&index) => index,
                            None => {
                                charge(budget, STYLE_COST)?;
                                let index = u32::try_from(styles.len())
                                    .map_err(|_| "too many snapshot styles")?;
                                styles.push(style);
                                style_index.insert(style, index);
                                index
                            }
                        },
                    };
                    match runs.last_mut() {
                        Some([cells, last]) if *last == idx => *cells += 1,
                        _ => {
                            charge(budget, RUN_COST)?;
                            runs.push([1, idx]);
                        }
                    }
                }
                (text, runs, extras)
            };
            let marks = row.marks();
            let anchor_tag = live_tag(row.anchor().tag());
            rows.push(RowSnapshot {
                text,
                runs,
                extras,
                wrapped: row.is_wrapped(),
                marks: [marks.input_start, marks.output_start, marks.command_end],
                anchor: anchor_tag,
                anchor_first: anchor_tag != 0 && row.anchor().is_first(),
            });
        }
        let cursor = buffer.grid().cursor();
        let virtual_placements = if images {
            buffer
                .kitty_images()
                .virtual_placements()
                .filter_map(|vp| {
                    let image = buffer.kitty_images().get(vp.image)?;
                    Some(VirtualPlacementSnapshot {
                        placement: vp.clone(),
                        width: image.width,
                        height: image.height,
                        data: std::sync::Arc::clone(&image.rgba),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let relative_virtual_placements = if images {
            buffer
                .kitty_images()
                .relative_virtual_placements()
                .filter_map(|rvp| {
                    let image = buffer.kitty_images().get(rvp.image)?;
                    Some(RelativeVirtualPlacementSnapshot {
                        placement: rvp.clone(),
                        width: image.width,
                        height: image.height,
                        data: std::sync::Arc::clone(&image.rgba),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            evicted_lines: buffer.evicted_lines(),
            images: if images {
                buffer.images().images().cloned().collect()
            } else {
                Vec::new()
            },
            virtual_placements,
            relative_virtual_placements,
            cols: dims.cols,
            screen_rows: dims.rows,
            retained_history: retained,
            styles,
            rows,
            scroll_offset: buffer.scroll_offset(),
            anchors,
            cursor: CursorSnapshot {
                position: [cursor.position.col, cursor.position.row],
                visible: cursor.visible,
                shape: match cursor.shape {
                    CursorShape::Block => 0,
                    CursorShape::Underline => 1,
                    CursorShape::Bar => 2,
                },
                blinking: cursor.blinking,
                wrap_pending: cursor.wrap_pending,
            },
        })
    }

    /// Check and decode this screen. With `retained_history`, it must
    /// continue `previous`, the screen hydrated from its base snapshot.
    fn decode(
        &self,
        previous: Option<&Buffer>,
        budget: &mut usize,
    ) -> Result<DecodedBuffer, String> {
        if self.cols == 0
            || self.screen_rows == 0
            || self.rows.len() < usize::from(self.screen_rows)
            || self.cursor.position[0] >= self.cols
            || self.cursor.position[1] >= self.screen_rows
            || self.cursor.shape > 2
            || self.anchors.len() > MAX_ANCHORS
        {
            return Err("invalid snapshot grid dimensions or cursor".into());
        }
        let history = self.rows.len() - usize::from(self.screen_rows);
        if self.retained_history > 0 {
            self.check_continues(previous)?;
        }
        charge(
            budget,
            self.styles
                .len()
                .checked_mul(STYLE_COST)
                .ok_or("terminal snapshot exceeds byte budget")?,
        )?;
        let styles = self
            .styles
            .iter()
            .map(|style| {
                let mut flags = CellFlags::from_bits(style.flags);
                flags.unset(CellFlags::HAS_COMBINING);
                let mut cell =
                    Cell::with_attrs(' ', decode_color(style.fg)?, decode_color(style.bg)?, flags);
                cell.set_underline_color(decode_color(style.underline)?);
                cell.set_hyperlink_id(style.hyperlink);
                Ok(cell)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut restored = Vec::with_capacity(self.rows.len());
        let mut extra = Vec::with_capacity(MAX_COMBINING_PER_CELL + 1);
        for saved in &self.rows {
            if usize::from(saved.anchor) > MAX_ANCHORS {
                return Err("snapshot row exceeds grid bounds".into());
            }
            charge(budget, ROW_COST)?;
            let mut row = Row::new(self.cols);
            let mut chars = saved.text.chars();
            let mut col: u16 = 0;
            for &[cells, style] in &saved.runs {
                let template = styles
                    .get(style as usize)
                    .ok_or("snapshot style index out of range")?;
                if cells == 0 || u32::from(col) + cells > u32::from(self.cols) {
                    return Err("snapshot row exceeds grid bounds".into());
                }
                charge(budget, RUN_COST)?;
                for _ in 0..cells {
                    let base = chars.next().ok_or("snapshot row text shorter than runs")?;
                    charge(budget, base.len_utf8())?;
                    let mut cell = *template;
                    cell.set_char(base);
                    row[col] = cell;
                    col += 1;
                }
            }
            if chars.next().is_some() {
                return Err("snapshot row text longer than runs".into());
            }
            let mut previous = None;
            for (at, cluster) in &saved.extras {
                extra.clear();
                extra.extend(cluster.chars().take(MAX_COMBINING_PER_CELL + 1));
                if *at >= col
                    || previous.is_some_and(|previous| *at <= previous)
                    || extra.is_empty()
                    || extra.len() > MAX_COMBINING_PER_CELL
                {
                    return Err("invalid snapshot grapheme cluster".into());
                }
                charge(budget, CLUSTER_COST + cluster.len())?;
                row.set_grapheme_extra(*at, &extra);
                previous = Some(*at);
            }
            row.set_wrapped(saved.wrapped);
            row.set_marks(RowMarks {
                input_start: saved.marks[0],
                output_start: saved.marks[1],
                command_end: saved.marks[2],
            });
            row.set_anchor(AnchorTag::new(saved.anchor, saved.anchor_first));
            row.check_integrity(MAX_COMBINING_PER_CELL)?;
            restored.push(row);
        }
        let screen = restored.split_off(history);
        let mut seen = std::collections::HashSet::new();
        let mut anchors = Vec::new();
        for saved in &self.anchors {
            if saved.tag == 0
                || usize::from(saved.tag) > MAX_ANCHORS
                || !seen.insert(saved.tag)
                || saved.rows == 0
                || saved.line.saturating_add(usize::from(saved.rows)) > self.rows.len()
            {
                return Err("invalid snapshot anchor".into());
            }
            for offset in 0..usize::from(saved.rows) {
                let row = &self.rows[saved.line + offset];
                if row.anchor != saved.tag || row.anchor_first != (offset == 0) {
                    return Err("snapshot anchor rows disagree".into());
                }
            }
            anchors.push((
                saved.tag,
                saved.serial,
                Anchor {
                    session_id: saved.session,
                    surface_id: saved.surface,
                    rows: saved.rows,
                },
                self.evicted_lines
                    .checked_add(saved.line)
                    .ok_or("snapshot anchor line overflow")?,
            ));
        }
        let first_rows = self
            .rows
            .iter()
            .filter(|row| row.anchor != 0 && row.anchor_first)
            .count();
        if first_rows != anchors.len() {
            return Err("snapshot row starts an anchor no entry has".into());
        }
        Ok(DecodedBuffer {
            history: restored,
            screen,
            anchors,
        })
    }

    /// Build the screen [`Self::decode`] checked, continuing `previous`.
    fn build(&self, decoded: DecodedBuffer, previous: Option<Buffer>) -> Result<Buffer, String> {
        let DecodedBuffer {
            history: restored,
            screen,
            anchors,
        } = decoded;
        let history = restored.len();
        let mut buffer = if self.retained_history == 0 {
            Buffer::with_scrollback(Dimensions::new(self.cols, self.screen_rows), history)
        } else {
            let mut previous =
                previous.ok_or("snapshot retains history this viewer does not hold")?;
            self.check_continues(Some(&previous))?;
            previous.scroll_to_bottom();
            previous.set_max_history(self.retained_history);
            previous
        };
        if self.retained_history == 0 {
            buffer.push_to_history(restored);
            buffer.restore_view_line_origin(self.evicted_lines);
        } else if history > 0 {
            buffer.set_max_history(self.retained_history + history);
            buffer.push_to_history(restored);
        }
        for (index, row) in screen.iter().enumerate() {
            buffer
                .grid_mut()
                .row_mut(index as u16)
                .ok_or("missing viewer row")?
                .assign(row);
        }
        let cursor = buffer.grid_mut().cursor_mut();
        cursor.position.col = self.cursor.position[0];
        cursor.position.row = self.cursor.position[1];
        cursor.visible = self.cursor.visible;
        cursor.blinking = self.cursor.blinking;
        cursor.wrap_pending = self.cursor.wrap_pending;
        cursor.shape = match self.cursor.shape {
            1 => CursorShape::Underline,
            2 => CursorShape::Bar,
            _ => CursorShape::Block,
        };
        buffer.restore_view_anchors(&anchors);
        for vp in &self.virtual_placements {
            if buffer.kitty_images().get(vp.placement.image).is_none() {
                buffer.kitty_images_mut().insert(KittyImage {
                    id: vp.placement.image,
                    client_id: vp.placement.client_id,
                    number: 0,
                    width: vp.width,
                    height: vp.height,
                    rgba: vp.data.clone(),
                    transient: false,
                });
            }
            buffer
                .kitty_images_mut()
                .insert_virtual_placement(vp.placement.clone());
        }
        for rvp in &self.relative_virtual_placements {
            if buffer.kitty_images().get(rvp.placement.image).is_none() {
                buffer.kitty_images_mut().insert(KittyImage {
                    id: rvp.placement.image,
                    client_id: rvp.placement.client_id,
                    number: 0,
                    width: rvp.width,
                    height: rvp.height,
                    rgba: rvp.data.clone(),
                    transient: false,
                });
            }
            buffer
                .kitty_images_mut()
                .insert_relative_virtual_placement(rvp.placement.clone());
        }
        for image in &self.images {
            // A viewer keeps the Kitty images its placements show, so the
            // screen's invariants hold; they are anonymous, as a viewer
            // never takes graphics commands.
            if let Some(kitty) = &image.kitty {
                if buffer.kitty_images().get(kitty.image).is_none() {
                    buffer.kitty_images_mut().insert(KittyImage {
                        id: kitty.image,
                        client_id: 0,
                        number: 0,
                        width: image.width,
                        height: image.height,
                        rgba: image.data.clone(),
                        transient: false,
                    });
                }
            }
            buffer.images_mut().add(image.clone());
        }
        buffer.scroll_up(self.scroll_offset.min(buffer.history_len()));
        if !self.images.is_empty()
            || !self.virtual_placements.is_empty()
            || !self.relative_virtual_placements.is_empty()
        {
            buffer.check_image_integrity()?;
        }
        #[cfg(debug_assertions)]
        buffer.check_integrity_from(self.retained_history)?;
        Ok(buffer)
    }

    /// Refuse a snapshot retaining history unless it continues exactly
    /// where `previous` ended, on a screen without images, placements or
    /// anchors.
    fn check_continues(&self, previous: Option<&Buffer>) -> Result<(), String> {
        let previous = previous.ok_or("snapshot retains history this viewer does not hold")?;
        let kept = self.retained_history;
        let continues = previous
            .evicted_lines()
            .checked_add(previous.history_len())
            .is_some_and(|end| Some(end) == self.evicted_lines.checked_add(kept));
        if !continues
            || kept > previous.history_len()
            || previous.dimensions() != Dimensions::new(self.cols, self.screen_rows)
            || !self.images.is_empty()
            || !self.virtual_placements.is_empty()
            || !self.relative_virtual_placements.is_empty()
            || !self.anchors.is_empty()
            || !is_plain(previous)
        {
            return Err("snapshot history does not continue the viewer's".into());
        }
        Ok(())
    }
}

/// A screen's rows and anchors, checked and decoded.
struct DecodedBuffer {
    history: Vec<Row>,
    screen: Vec<Row>,
    anchors: Vec<(u16, u64, Anchor, usize)>,
}

/// Whether `buffer` has no images, Kitty placements or inline anchors, so its
/// history rows alone describe its scrollback.
fn is_plain(buffer: &Buffer) -> bool {
    buffer.images().is_empty()
        && buffer.anchors().next().is_none()
        && buffer.kitty_images().virtual_placements().next().is_none()
        && buffer
            .kitty_images()
            .relative_virtual_placements()
            .next()
            .is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::AnsiParser;
    use crate::grid::{ImageId, TerminalHandler};

    fn feed(terminal: &mut Terminal, parser: &mut AnsiParser, bytes: &[u8]) {
        let mut handler = TerminalHandler::new(terminal);
        parser.feed(bytes, |action| handler.handle(action));
    }

    fn image(id: ImageId, line: usize, color: [u8; 4], height: u16) -> TerminalImage {
        TerminalImage {
            id,
            width: 1,
            height: 1,
            data: color.to_vec().into(),
            start_col: 0,
            line,
            cell_width: 1,
            cell_height: height,
            z: crate::grid::SIXEL_Z,
            kitty: None,
        }
    }

    #[test]
    fn test_capture_without_images_preserves_cells_and_continues_history() {
        let mut terminal = Terminal::new(Dimensions::new(10, 3));
        let mut parser = AnsiParser::new();
        for line in 0..8 {
            feed(&mut terminal, &mut parser, format!("{line}\r\n").as_bytes());
        }
        let id = terminal.allocate_image_id();
        terminal.images_mut().add(image(id, 0, [255; 4], 1));
        let full = TerminalSnapshot::capture(&terminal).unwrap();
        let first = TerminalSnapshot::capture_without_images_since(&terminal, None).unwrap();
        assert!(!full.main.images.is_empty());
        assert!(first.main.images.is_empty());
        assert!(first.main.virtual_placements.is_empty());
        assert!(first.main.relative_virtual_placements.is_empty());
        assert_eq!(
            format!("{:?}", first.main.rows),
            format!("{:?}", full.main.rows)
        );
        assert_eq!(
            format!("{:?}", first.main.cursor),
            format!("{:?}", full.main.cursor)
        );
        assert_eq!(
            format!("{:?}", first.main.anchors),
            format!("{:?}", full.main.anchors)
        );
        first.prepare(None).unwrap();
        let view = first.to_view().unwrap();
        let base = TerminalBase::of(&terminal);
        feed(&mut terminal, &mut parser, b"next\r\n");
        assert!(!terminal.images().is_empty());
        let delta = TerminalSnapshot::capture_without_images_since(&terminal, Some(&base)).unwrap();
        assert!(delta.main.retained_history > 0);
        let continued = delta.to_view_onto(Some(view)).unwrap();
        let complete = TerminalSnapshot::capture_without_images_since(&terminal, None)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(continued.main.total_lines(), complete.main.total_lines());
        for index in 0..complete.main.total_lines() {
            assert!(continued
                .main
                .row_at(index)
                .unwrap()
                .eq_row(&complete.main.row_at(index).unwrap().to_row()));
        }
    }

    #[test]
    fn test_screen_images_hydrate_with_evicted_origin_and_history_anchor() {
        let mut terminal = Terminal::new(Dimensions::new(8, 3));
        terminal.main.set_max_history(1);
        let mut parser = AnsiParser::new();
        feed(
            &mut terminal,
            &mut parser,
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[1;1H",
        );
        let (tag, serial) = terminal
            .main
            .place_anchor(Anchor {
                session_id: 7,
                surface_id: 9,
                rows: 1,
            })
            .unwrap();
        feed(&mut terminal, &mut parser, b"\x1b[3;1H\n");
        assert_eq!(terminal.main.anchor_line(tag), Some(0));
        let origin = terminal.main.evicted_lines();
        assert!(origin > 0);
        let main_id = terminal.allocate_image_id();
        terminal
            .main
            .images_mut()
            .add(image(main_id, origin - 1, [255, 0, 0, 255], 3));
        terminal.main.scroll_up(1);
        terminal.enter_alternate_screen_clear();
        let alternate_id = terminal.allocate_image_id();
        assert_ne!(main_id, alternate_id);
        terminal
            .images_mut()
            .add(image(alternate_id, 0, [0, 0, 255, 255], 1));
        let snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        assert_eq!(snapshot.main.images.len(), 1);
        assert_eq!(snapshot.alternate.images.len(), 1);
        let without = TerminalSnapshot::capture_without_images_since(&terminal, None).unwrap();
        for (omitted, original) in [
            (&without.main, &snapshot.main),
            (&without.alternate, &snapshot.alternate),
        ] {
            assert!(omitted.images.is_empty());
            assert_eq!(
                format!("{:?}", omitted.rows),
                format!("{:?}", original.rows)
            );
            assert_eq!(
                format!("{:?}", omitted.cursor),
                format!("{:?}", original.cursor)
            );
            assert_eq!(
                format!("{:?}", omitted.anchors),
                format!("{:?}", original.anchors)
            );
            assert_eq!(omitted.scroll_offset, original.scroll_offset);
            assert_eq!(omitted.evicted_lines, original.evicted_lines);
        }
        let omitted_view = without.to_view().unwrap();
        assert_eq!(omitted_view.main.anchor_line(tag), Some(0));
        assert_eq!(omitted_view.main.anchor_serial(tag), Some(serial));
        let mut view = snapshot.to_view().unwrap();
        assert_ne!(view.uid(), terminal.uid());
        assert!(view.is_alternate_screen());
        assert_eq!(
            *view.images().get(alternate_id).unwrap().data,
            [0, 0, 255, 255]
        );
        assert_eq!(view.main.evicted_lines(), origin);
        assert_eq!(view.main.anchor_line(tag), Some(0));
        assert_eq!(view.main.anchor_serial(tag), Some(serial));
        assert_eq!(view.main.images().get(main_id).unwrap().line, origin - 1);
        assert_eq!(view.main.scroll_offset(), terminal.main.scroll_offset());
        view.leave_alternate_screen();
        assert!(view.alternate.images().is_empty());
        assert_eq!(*view.images().get(main_id).unwrap().data, [255, 0, 0, 255]);
    }

    #[test]
    fn test_image_reflow_and_partial_history_survive_hydration() {
        let mut terminal = Terminal::new(Dimensions::new(10, 8));
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, b"abcdefghij\r\n");
        let id = terminal.allocate_image_id();
        terminal.images_mut().add(image(id, 2, [255, 0, 0, 255], 1));
        terminal.resize(Dimensions::new(5, 8));
        assert_eq!(terminal.images().get(id).unwrap().line, 3);
        let mut view = TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(view.images().get(id).unwrap().line, 3);
        view.resize(Dimensions::new(10, 8));
        assert_eq!(view.images().get(id).unwrap().line, 2);

        let mut terminal = Terminal::new(Dimensions::new(8, 3));
        terminal.main.set_max_history(1);
        feed(
            &mut terminal,
            &mut parser,
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive",
        );
        let origin = terminal.main.evicted_lines();
        assert!(origin > 0);
        let id = terminal.allocate_image_id();
        terminal
            .images_mut()
            .add(image(id, origin - 1, [1, 2, 3, 255], 3));
        terminal.resize(Dimensions::new(4, 3));
        let current = terminal
            .images()
            .get(id)
            .expect("partial image must survive reflow");
        assert_eq!(current.line, origin - 1);
        let view = TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(view.images().get(id).unwrap().line, current.line);
        assert_eq!(view.main.evicted_lines(), terminal.main.evicted_lines());
    }

    #[test]
    fn test_shrinking_picture_only_rows_and_alternate_screen_preserves_placement() {
        for alternate in [false, true] {
            let mut terminal = Terminal::new(Dimensions::new(8, 6));
            if alternate {
                terminal.enter_alternate_screen_clear();
            }
            let id = terminal.allocate_image_id();
            terminal.images_mut().add(image(id, 4, [1, 2, 3, 255], 1));
            terminal.resize(Dimensions::new(8, 2));
            let saved = terminal.images().get(id).unwrap();
            assert_eq!(terminal.buffer().screen_row_of_line(saved.line), 1);
            let view = TerminalSnapshot::capture(&terminal)
                .unwrap()
                .to_view()
                .unwrap();
            assert_eq!(
                view.buffer()
                    .screen_row_of_line(view.images().get(id).unwrap().line),
                1
            );
        }
    }

    #[test]
    fn test_reflow_eviction_drops_the_last_pixels_of_a_partial_image() {
        let mut terminal = Terminal::new(Dimensions::new(8, 3));
        terminal.main.set_max_history(1);
        let mut parser = AnsiParser::new();
        feed(
            &mut terminal,
            &mut parser,
            b"aaaaaaaa\r\nbbbbbbbb\r\ncccccccc\r\ndddddddd\r\neeeeeeee",
        );
        let origin = terminal.main.evicted_lines();
        assert!(origin > 0);
        let id = terminal.allocate_image_id();
        terminal
            .images_mut()
            .add(image(id, origin - 1, [1, 2, 3, 255], 3));
        terminal.resize(Dimensions::new(2, 3));
        assert!(terminal.main.evicted_lines() >= origin + 2);
        assert!(
            terminal.images().get(id).is_none(),
            "fully clipped image must not resurrect"
        );
        assert!(TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .is_ok());
    }

    #[test]
    fn test_schema_two_rejects_old_version_duplicate_screens_and_overflow_origins() {
        let baseline = TerminalSnapshot::capture(&Terminal::new(Dimensions::new(8, 3))).unwrap();
        let mut old = baseline.clone();
        old.version = 1;
        assert_eq!(
            old.to_view().err().as_deref(),
            Some("unsupported terminal snapshot version")
        );
        let mut duplicate = baseline.clone();
        duplicate
            .main
            .images
            .push(image(ImageId(1), 0, [1, 2, 3, 255], 1));
        duplicate
            .alternate
            .images
            .push(image(ImageId(1), 0, [1, 2, 3, 255], 1));
        assert!(duplicate.to_view().is_err());
        let mut overflow = baseline.clone();
        overflow.main.evicted_lines = usize::MAX;
        assert!(overflow.to_view().is_err());
        let mut outside = baseline;
        outside
            .main
            .images
            .push(image(ImageId(1), 4, [1, 2, 3, 255], 1));
        assert!(outside.to_view().is_err());
    }

    #[test]
    fn test_main_and_alternate_images_share_snapshot_byte_budget() {
        let mut terminal = Terminal::new(Dimensions::new(8, 3));
        for alternate in [false, true] {
            if alternate {
                terminal.enter_alternate_screen_clear();
            }
            let id = terminal.allocate_image_id();
            terminal.images_mut().add(TerminalImage {
                id,
                width: 1024,
                height: 2304,
                data: vec![255; 1024 * 2304 * 4].into(),
                start_col: 0,
                line: 0,
                cell_width: 8,
                cell_height: 3,
                z: crate::grid::SIXEL_Z,
                kitty: None,
            });
        }
        assert!(TerminalSnapshot::capture(&terminal).is_err());
        assert!(
            TerminalSnapshot::capture_without_images_since(&terminal, None)
                .unwrap()
                .to_view()
                .is_ok()
        );
    }

    #[test]
    fn test_view_snapshot_preserves_both_screens_styles_history_and_links() {
        let mut terminal = Terminal::new(Dimensions::new(12, 3));
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, "first\r\nsecond\r\nthird\r\n\x1b[31m中e\u{301}\x1b[0m\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\".as_bytes());
        feed(
            &mut terminal,
            &mut parser,
            b"\x1b]4;1;rgb:12/34/56\x1b\\\x1b]10;#abcdef;#102030;#fedcba\x07\x1b[?1049hALT\x1b[?2004h",
        );
        terminal.images_mut().add(TerminalImage {
            id: ImageId(9),
            width: 1,
            height: 1,
            data: vec![1, 2, 3, 255].into(),
            start_col: 2,
            line: 1,
            cell_width: 1,
            cell_height: 1,
            z: crate::grid::SIXEL_Z,
            kitty: None,
        });
        let snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        let mut view = snapshot.to_view().unwrap();
        assert!(view.is_alternate_screen());
        assert!(view.modes().bracketed_paste);
        assert_eq!(
            view.grid().row(0).unwrap().text(),
            terminal.grid().row(0).unwrap().text()
        );
        assert_eq!(view.main.total_lines(), terminal.main.total_lines());
        for index in 0..terminal.main.total_lines() {
            let original = terminal.main.row_at(index).unwrap().to_row();
            assert!(view.main.row_at(index).unwrap().eq_row(&original));
        }
        assert_eq!(view.palette().color(1), [0x12, 0x34, 0x56]);
        assert_eq!(view.palette().foreground(), [0xab, 0xcd, 0xef]);
        assert_eq!(view.palette().background(), [0x10, 0x20, 0x30]);
        assert_eq!(view.palette().cursor(), [0xfe, 0xdc, 0xba]);
        assert_eq!(view.hyperlinks, terminal.hyperlinks);
        assert_eq!(*view.images().images().next().unwrap().data, [1, 2, 3, 255]);
        assert!(view.take_responses().is_empty());
    }

    #[test]
    fn test_view_snapshot_rejects_rows_whose_runs_styles_or_clusters_disagree() {
        let mut terminal = Terminal::new(Dimensions::new(6, 2));
        let mut parser = AnsiParser::new();
        feed(
            &mut terminal,
            &mut parser,
            "a\x1b[31mbe\u{301}\x1b[0m".as_bytes(),
        );
        let good = TerminalSnapshot::capture(&terminal).unwrap();
        let row = good.main.rows.len() - 2;
        assert_eq!(good.main.rows[row].text, "abe");
        assert_eq!(good.main.rows[row].runs, [[1, 0], [2, 1]]);
        assert_eq!(good.main.rows[row].extras, [(2, "\u{301}".to_string())]);
        assert!(good.to_view().is_ok());

        let corrupt: [fn(&mut RowSnapshot); 8] = [
            |row| row.text.push('x'),
            |row| {
                row.text.pop();
            },
            |row| row.runs[1][1] = 99,
            |row| row.runs.insert(0, [0, 0]),
            |row| row.runs[1][0] = 7,
            |row| row.extras[0].0 = 3,
            |row| row.extras[0].1.clear(),
            |row| row.extras.push((2, "\u{302}".into())),
        ];
        for (case, corrupt) in corrupt.iter().enumerate() {
            let mut bad = good.clone();
            corrupt(&mut bad.main.rows[row]);
            assert!(bad.to_view().is_err(), "corruption {case} was accepted");
        }
    }

    #[test]
    fn test_snapshot_leaves_out_an_anchor_that_lost_rows_since_the_last_sweep() {
        let mut terminal = Terminal::new(Dimensions::new(1, 12));
        terminal.set_inline_anchors(true);
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, b"\x1b_u1;3;3\x1b\\");
        terminal.take_anchor_events();
        terminal.resize(Dimensions::new(1, 1));
        feed(&mut terminal, &mut parser, b"\x1b[1;1r\x1b[1H\x1b[T");
        assert_eq!(terminal.main_buffer().anchors().count(), 1, "not swept yet");

        let snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        assert!(snapshot.main.anchors.is_empty());
        assert!(snapshot.main.rows.iter().all(|row| row.anchor == 0));
        snapshot.to_view().unwrap();
        assert!(matches!(
            terminal.take_anchor_events()[..],
            [crate::grid::AnchorEvent::Lost { .. }]
        ));
    }

    #[test]
    fn test_prepare_refuses_a_row_starting_an_anchor_no_entry_has() {
        let mut terminal = Terminal::new(Dimensions::new(6, 2));
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, b"a\r\nb");
        let mut snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        assert!(snapshot.prepare(None).is_ok());
        snapshot.main.rows[0].anchor = 1;
        snapshot.main.rows[0].anchor_first = true;
        assert!(snapshot.prepare(None).is_err());
    }

    #[test]
    fn test_snapshot_since_base_carries_only_rows_added_since() {
        let mut terminal = Terminal::new(Dimensions::new(10, 3));
        terminal.main.set_max_history(20);
        let mut parser = AnsiParser::new();
        for line in 0..30 {
            feed(&mut terminal, &mut parser, format!("{line}\r\n").as_bytes());
        }
        let first = TerminalSnapshot::capture(&terminal).unwrap();
        let base = TerminalBase::of(&terminal);
        let view = first.to_view().unwrap();

        feed(&mut terminal, &mut parser, b"30\r\n31\r\n");
        let since = TerminalSnapshot::capture_since(&terminal, Some(&base)).unwrap();
        assert_eq!(since.main.retained_history, 18, "two of twenty evicted");
        assert_eq!(
            since.main.rows.len(),
            2 + 3,
            "two new history rows, the screen"
        );

        let continued = since.to_view_onto(Some(view)).unwrap();
        let complete = TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(
            continued.main.evicted_lines(),
            complete.main.evicted_lines()
        );
        assert_eq!(continued.main.total_lines(), complete.main.total_lines());
        for index in 0..complete.main.total_lines() {
            let want = complete.main.row_at(index).unwrap().to_row();
            assert!(continued.main.row_at(index).unwrap().eq_row(&want));
        }
        assert!(since.to_view().is_err(), "a delta needs its base");
    }

    #[test]
    fn test_history_epoch_holds_across_appends_and_evictions_only() {
        let mut terminal = Terminal::new(Dimensions::new(10, 2));
        terminal.main.set_max_history(4);
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, b"1\r\n2\r\n3\r\n");
        let epoch = terminal.main.history_epoch();
        feed(&mut terminal, &mut parser, b"4\r\n5\r\n6\r\n7\r\n8\r\n");
        assert!(terminal.main.evicted_lines() > 0, "rows were evicted");
        assert_eq!(terminal.main.history_epoch(), epoch);

        let mut epochs = vec![epoch];
        terminal.resize(Dimensions::new(4, 2));
        epochs.push(terminal.main.history_epoch());
        feed(&mut terminal, &mut parser, b"\x1b[3J");
        epochs.push(terminal.main.history_epoch());
        feed(&mut terminal, &mut parser, b"9\r\na\r\n\x1bc");
        epochs.push(terminal.main.history_epoch());
        epochs.push(Terminal::new(Dimensions::new(10, 2)).main.history_epoch());
        epochs.push(terminal.main.clone().history_epoch());
        let distinct: std::collections::HashSet<_> = epochs.iter().collect();
        assert_eq!(
            distinct.len(),
            epochs.len(),
            "an epoch repeated: {epochs:?}"
        );
    }

    #[test]
    fn test_view_snapshot_does_not_transfer_partial_parser_input() {
        let mut terminal = Terminal::new(Dimensions::new(10, 2));
        let mut parser = AnsiParser::new();
        feed(&mut terminal, &mut parser, b"old\x1b[31");
        let first = TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(first.grid().row(0).unwrap().text_trimmed(), "old");
        feed(&mut terminal, &mut parser, b"mnew");
        let second = TerminalSnapshot::capture(&terminal)
            .unwrap()
            .to_view()
            .unwrap();
        assert_eq!(second.grid().row(0).unwrap().text_trimmed(), "oldnew");
        assert_eq!(
            second.grid().row(0).unwrap().cell(3).unwrap().fg(),
            Color::Named(1)
        );
    }

    #[test]
    fn test_view_snapshot_rejects_unbounded_or_inconsistent_input_before_hydration() {
        let terminal = Terminal::new(Dimensions::new(10, 2));
        let mut snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        snapshot.main.cols = u16::MAX;
        snapshot.main.screen_rows = u16::MAX;
        assert!(snapshot.to_view().is_err());
        let mut snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        snapshot.main.images.push(TerminalImage {
            id: ImageId(9),
            width: u32::MAX,
            height: u32::MAX,
            data: vec![].into(),
            start_col: 0,
            line: 0,
            cell_width: 0,
            cell_height: 0,
            z: crate::grid::SIXEL_Z,
            kitty: None,
        });
        assert!(snapshot.to_view().is_err());
        let mut snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        snapshot.main.anchors.push(AnchorSnapshot {
            tag: 1,
            serial: 1,
            session: 1,
            surface: 1,
            rows: 1,
            line: 0,
        });
        assert!(snapshot.to_view().is_err());
        snapshot.version += 1;
        assert!(snapshot.to_view().is_err());
    }

    #[test]
    fn test_view_snapshot_rejects_image_dimensions_and_duplicate_resource_identities() {
        let terminal = Terminal::new(Dimensions::new(10, 2));
        let baseline = TerminalSnapshot::capture(&terminal).unwrap();
        let image = TerminalImage {
            id: ImageId(9),
            width: MAX_SIXEL_DIM,
            height: 1,
            data: vec![255; MAX_SIXEL_DIM as usize * 4].into(),
            start_col: 0,
            line: 0,
            cell_width: 10,
            cell_height: 1,
            z: crate::grid::SIXEL_Z,
            kitty: None,
        };
        let mut valid = baseline.clone();
        valid.main.images.push(image.clone());
        assert!(
            valid.to_view().is_ok(),
            "the documented dimension cap is inclusive"
        );
        let mut oversized = baseline.clone();
        let mut wide = image.clone();
        wide.width += 1;
        wide.data = [&wide.data[..], &[255; 4]].concat().into();
        oversized.main.images.push(wide);
        assert!(
            oversized.to_view().is_err(),
            "valid RGBA lengths alone must not admit excessive dimensions"
        );
        let mut tall = image.clone();
        tall.width = 1;
        tall.height = MAX_SIXEL_DIM + 1;
        tall.data = [&tall.data[..], &[255; 4]].concat().into();
        let mut oversized = baseline.clone();
        oversized.main.images.push(tall);
        assert!(oversized.to_view().is_err());
        let mut duplicate_images = baseline.clone();
        duplicate_images.main.images = vec![image.clone(), image];
        assert!(
            duplicate_images.to_view().is_err(),
            "image replacement must not silently discard snapshot data"
        );
        let mut duplicate_palette = baseline;
        duplicate_palette.palette = vec![(1, [10, 20, 30]), (1, [40, 50, 60])];
        assert!(duplicate_palette.to_view().is_err());
    }

    #[test]
    fn test_view_snapshot_preserves_virtual_and_relative_virtual_placements() {
        use crate::grid::graphics::{
            index_to_diacritic, resolve_visible_placeholders, PLACEHOLDER_CHAR,
        };

        let mut terminal = Terminal::new(Dimensions::new(20, 8));
        terminal.set_cell_pixel_size(10, 20);
        let mut parser = AnsiParser::new();
        let pixel_b64 = "/////w==";
        let apc_parent = format!("\x1b_Ga=T,U=1,i=10,p=1,c=2,r=2,s=1,v=1;{pixel_b64}\x1b\\");
        let apc_child =
            format!("\x1b_Ga=T,i=11,p=1,P=10,Q=1,H=3,V=1,c=2,r=1,z=1,s=1,v=1;{pixel_b64}\x1b\\");
        feed(&mut terminal, &mut parser, apc_parent.as_bytes());
        feed(&mut terminal, &mut parser, apc_child.as_bytes());

        let d0 = index_to_diacritic(0).unwrap();
        let d1 = index_to_diacritic(1).unwrap();
        let cells = format!(
            "\x1b[2;3H\x1b[38;5;10;58;5;1m{PLACEHOLDER_CHAR}{d0}{d0}{PLACEHOLDER_CHAR}\x1b[39;59m\
             \x1b[3;3H\x1b[38;5;10;58;5;1m{PLACEHOLDER_CHAR}{d1}{d0}{PLACEHOLDER_CHAR}\x1b[39;59m"
        );
        feed(&mut terminal, &mut parser, cells.as_bytes());

        let live_quads = resolve_visible_placeholders(terminal.buffer(), |_| true);
        assert_eq!(live_quads.len(), 2);

        let snapshot = TerminalSnapshot::capture(&terminal).unwrap();
        assert_eq!(snapshot.main.virtual_placements.len(), 1);
        assert_eq!(snapshot.main.relative_virtual_placements.len(), 1);

        let without = TerminalSnapshot::capture_without_images_since(&terminal, None).unwrap();
        assert!(without.main.images.is_empty());
        assert!(without.main.virtual_placements.is_empty());
        assert!(without.main.relative_virtual_placements.is_empty());
        assert_eq!(
            format!("{:?}", without.main.rows),
            format!("{:?}", snapshot.main.rows)
        );
        let empty_view = without.to_view().unwrap();
        assert!(resolve_visible_placeholders(empty_view.buffer(), |_| true).is_empty());
        assert!(without
            .main
            .rows
            .iter()
            .any(|row| row.text.contains(PLACEHOLDER_CHAR)));

        let hydrated = snapshot.to_view().unwrap();
        let view_quads = resolve_visible_placeholders(hydrated.buffer(), |_| true);
        assert_eq!(view_quads, live_quads);

        let mut bad = snapshot;
        bad.main.virtual_placements[0].width = MAX_SIXEL_DIM + 1;
        assert!(bad.to_view().is_err());
    }
}
