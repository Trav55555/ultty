//! Complete replacement snapshots for attachment. Capture locks every PTY in
//! stable pane order before copying any screen; native state belongs to the
//! calling owner thread. No parser bytes, pending frames or credentials cross
//! this boundary. A publication sequence identifies a snapshot, not a PTY event.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use ultty_protocol::control::{OwnerRef, PaneStatus};
use ultty_vt::grid::snapshot::{TerminalBase, TerminalSnapshot};

use super::native::NativeSnapshot;
use crate::runtime::SessionRuntime;

/// Snapshot schema version, independent of the native app protocol.
pub const SNAPSHOT_VERSION: u16 = 1;
/// Most panes a complete attachment can retain.
pub const MAX_ATTACH_PANES: usize = 128;
/// Most bytes in an encoded complete replacement, enforced by the writer too.
pub const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

/// A consistent view of one live owner. Publishing never migrates processes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Snapshot schema version.
    pub version: u16,
    /// Process lifetime identity; clients must never silently replace it.
    pub owner: OwnerRef,
    /// Strictly increasing publication sequence for this owner.
    pub sequence: u64,
    /// Earlier publication this one continues: its panes keep the history
    /// rows a viewer holding that publication already has. None for a
    /// complete replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sequence: Option<u64>,
    /// Canonical viewport columns and rows, controlled by one attachment.
    pub viewport: [u16; 2],
    /// Controller's canonical pixel width and height per cell.
    pub cell_pixels: [u16; 2],
    /// Selected tab, or none when the host has no processes.
    pub active_tab: Option<u64>,
    /// Tabs in display order.
    pub tabs: Vec<TabSnapshot>,
    /// Every pane, including hidden tabs, with its committed native sessions.
    pub panes: Vec<PaneSnapshot>,
}

/// Tab layout metadata. Rectangles are canonical cell coordinates, not pixels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSnapshot {
    /// Stable owner-scoped tab identity.
    pub id: u64,
    /// Display title.
    pub title: String,
    /// Focused pane identity.
    pub focused: u64,
    /// Panes in layout order; zoomed-out siblings remain in this list.
    pub panes: Vec<u64>,
}

/// One process and its rendering state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneSnapshot {
    /// Stable owner-scoped pane identity.
    pub id: u64,
    /// Owning tab.
    pub tab: u64,
    /// Actual child process identity, unchanged by viewer detach/reattach.
    pub pid: u32,
    /// Authoritative terminal observation generation at the snapshot cut.
    pub revision: u64,
    /// Display title.
    pub title: String,
    /// Chrome status projection, separately from process and connection state.
    pub status: Option<PaneStatus>,
    /// Rectangle [x,y,width,height] within its tab, or none while zoom-hidden.
    pub rect: Option<[f32; 4]>,
    /// Both VT screens, history and display/input modes.
    pub terminal: TerminalSnapshot,
    /// Committed native trees; application links and pending frames stay local.
    pub native: Vec<NativeSnapshot>,
}

/// Each pane's [`TerminalBase`] at one publication, by pane id.
pub type PaneBases = HashMap<u64, TerminalBase>;

impl SessionSnapshot {
    /// Copy a consistent cut of all pane screens and committed native scenes,
    /// leaving out history rows a viewer holding publication `base` has.
    /// Returns the bases this publication leaves its viewers. Call on the
    /// runtime owner thread, between mutation passes. All terminal locks are
    /// dropped before encoding or writing to any viewer.
    pub fn capture(
        runtime: &SessionRuntime,
        owner: OwnerRef,
        sequence: u64,
        viewport: [u16; 2],
        cell_pixels: [u16; 2],
        base: Option<(u64, &PaneBases)>,
        no_images: bool,
    ) -> Result<(Self, PaneBases), String> {
        let manager = runtime.manager();
        let managed: Vec<_> = manager
            .tabs()
            .iter()
            .flat_map(|tab| &tab.terminals)
            .map(|id| {
                manager
                    .terminal(*id)
                    .ok_or("layout references missing pane")
            })
            .collect::<Result<_, _>>()?;
        if managed.len() > MAX_ATTACH_PANES {
            return Err("owner exceeds attachment pane limit".into());
        }
        // Fixed tab/layout order, no duplicate pane locks. Manager invariants
        // prevent duplicates; validate explicitly before taking any locks.
        let mut ids = HashSet::new();
        if managed.iter().any(|pane| !ids.insert(pane.id)) {
            return Err("duplicate owner pane identity".into());
        }
        let guards: Vec<_> = managed
            .iter()
            .map(|pane| pane.event_loop.terminal())
            .collect();
        let tabs: Vec<TabSnapshot> = manager
            .tabs()
            .iter()
            .map(|tab| TabSnapshot {
                id: tab.id.raw() as u64,
                title: tab.title.clone(),
                focused: tab.focused_terminal.raw() as u64,
                panes: tab.terminals.iter().map(|id| id.raw() as u64).collect(),
            })
            .collect();
        let mut budget = SnapshotBudget(MAX_SNAPSHOT_BYTES);
        budget.charge_tabs(&tabs)?;
        let mut panes = Vec::with_capacity(managed.len());
        let mut bases = PaneBases::with_capacity(managed.len());
        for (managed, terminal) in managed.iter().zip(&guards) {
            let tab = manager
                .tabs()
                .iter()
                .find(|tab| tab.id == managed.tab_id)
                .ok_or("pane has no tab")?;
            let rect = tab
                .visible_rects((0.0, 0.0, f32::from(viewport[0]), f32::from(viewport[1])))
                .into_iter()
                .find(|(id, _)| *id == managed.id)
                .map(|(_, (x, y, w, h))| [x, y, w, h]);
            let mut native = Vec::new();
            if let Some(server) = runtime.protocol() {
                for session in server.all_pane_sessions(managed.id) {
                    if native.len() == MAX_ATTACH_PANES {
                        return Err("too many native sessions to attach".into());
                    }
                    let captured = NativeSnapshot::capture(session)?;
                    budget.charge_native(&captured)?;
                    native.push(captured);
                }
            }
            let id = managed.id.raw() as u64;
            let revision = terminal.snapshot_generation();
            let pane_base = base.and_then(|(_, bases)| bases.get(&id));
            bases.insert(id, TerminalBase::of(terminal));
            let terminal = if no_images {
                TerminalSnapshot::capture_without_images_since(terminal, pane_base)?
            } else {
                TerminalSnapshot::capture_since(terminal, pane_base)?
            };
            budget.charge_terminal(&terminal)?;
            panes.push(PaneSnapshot {
                id,
                tab: managed.tab_id.raw() as u64,
                pid: managed.event_loop.child_pid(),
                revision,
                title: managed.title.clone(),
                status: managed.shown_status().cloned(),
                rect,
                terminal,
                native,
            });
        }
        drop(guards);
        let retains = panes.iter().any(|pane| {
            pane.terminal.main.retained_history > 0 || pane.terminal.alternate.retained_history > 0
        });
        let snapshot = Self {
            version: SNAPSHOT_VERSION,
            owner,
            sequence,
            base_sequence: base.map(|(sequence, _)| sequence).filter(|_| retains),
            viewport,
            cell_pixels,
            active_tab: manager.active_tab().map(|tab| tab.id.raw() as u64),
            tabs,
            panes,
        };
        snapshot.validate()?;
        Ok((snapshot, bases))
    }

    /// Validate identity, layout and size metadata before hydrating any models.
    /// Each terminal and native snapshot separately validates its semantic data.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != SNAPSHOT_VERSION
            || self.viewport.contains(&0)
            || self.viewport[0] > 4096
            || self.viewport[1] > 4096
            || self
                .cell_pixels
                .iter()
                .any(|value| !(1..=512).contains(value))
            || u32::from(self.viewport[0]) * u32::from(self.cell_pixels[0]) > u32::from(u16::MAX)
            || u32::from(self.viewport[1]) * u32::from(self.cell_pixels[1]) > u32::from(u16::MAX)
            || self.panes.len() > MAX_ATTACH_PANES
            || self.tabs.len() > MAX_ATTACH_PANES
            || self.owner.epoch.len() != 64
            || !self.owner.epoch.bytes().all(|b| b.is_ascii_hexdigit())
            || self.base_sequence.is_some_and(|base| base >= self.sequence)
        {
            return Err("invalid attachment snapshot header".into());
        }
        let mut tabs = HashSet::new();
        let mut panes = HashSet::new();
        let mut listed = HashSet::new();
        for tab in &self.tabs {
            if !tabs.insert(tab.id)
                || tab.title.len() > 65536
                || tab.panes.is_empty()
                || !tab.panes.contains(&tab.focused)
            {
                return Err("invalid snapshot tab identity/focus".into());
            }
            for pane in &tab.panes {
                if !listed.insert(*pane)
                    || !self.panes.iter().any(|p| p.id == *pane && p.tab == tab.id)
                {
                    return Err("invalid snapshot pane membership".into());
                }
            }
        }
        let mut sessions = HashSet::new();
        let mut remaining_cells = crate::grid::snapshot::MAX_VIEW_CELLS;
        for pane in &self.panes {
            // Blank trailing cells are compact on the wire. Bound expansion
            // across the entire replacement, not independently per pane.
            for buffer in [&pane.terminal.main, &pane.terminal.alternate] {
                let cells = buffer
                    .rows
                    .len()
                    .checked_add(buffer.retained_history)
                    .and_then(|rows| rows.checked_mul(usize::from(buffer.cols)))
                    .ok_or("snapshot cell count overflow")?;
                remaining_cells = remaining_cells
                    .checked_sub(cells)
                    .ok_or("snapshot exceeds aggregate cell limit")?;
            }
            if !panes.insert(pane.id)
                || !tabs.contains(&pane.tab)
                || !listed.contains(&pane.id)
                || pane.title.len() > 65536
            {
                return Err("invalid snapshot pane identity".into());
            }
            if let Some([x, y, w, h]) = pane.rect {
                if ![x, y, w, h].iter().all(|n| n.is_finite())
                    || x < 0.0
                    || y < 0.0
                    || w <= 0.0
                    || h <= 0.0
                    || x + w > f32::from(self.viewport[0]) + 0.01
                    || y + h > f32::from(self.viewport[1]) + 0.01
                {
                    return Err("invalid snapshot pane rectangle".into());
                }
            }
            for native in &pane.native {
                if !sessions.insert(native.session_id) {
                    return Err("duplicate snapshot native session".into());
                }
            }
        }
        if self.active_tab.is_some_and(|id| !tabs.contains(&id))
            || self.active_tab.is_none() != self.tabs.is_empty()
        {
            return Err("invalid snapshot active tab".into());
        }
        Ok(())
    }
}

/// Estimate encoded state incrementally while capturing so multiple large panes
/// cannot accumulate an unbounded DTO before the transport encodes the frame.
struct SnapshotBudget(usize);

impl SnapshotBudget {
    fn charge(&mut self, bytes: usize) -> Result<(), String> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or_else(|| "snapshot exceeds attachment byte limit".to_string())?;
        Ok(())
    }

    fn charge_tabs(&mut self, tabs: &[TabSnapshot]) -> Result<(), String> {
        for tab in tabs {
            self.charge(64 + tab.title.len() + tab.panes.len() * 8)?;
        }
        Ok(())
    }

    fn charge_native(&mut self, native: &NativeSnapshot) -> Result<(), String> {
        let mut bytes = 128usize;
        for region in &native.regions {
            bytes = bytes
                .saturating_add(64)
                .saturating_add(region.declaration.len().saturating_mul(3));
        }
        self.charge(bytes)
    }

    fn charge_terminal(&mut self, terminal: &TerminalSnapshot) -> Result<(), String> {
        let mut bytes = 512usize;
        for buffer in [&terminal.main, &terminal.alternate] {
            bytes = bytes.saturating_add(buffer.styles.len().saturating_mul(64));
            for row in &buffer.rows {
                bytes = bytes
                    .saturating_add(32)
                    .saturating_add(row.text.len())
                    .saturating_add(row.runs.len().saturating_mul(8))
                    .saturating_add(row.extras.len().saturating_mul(16));
            }
            for image in &buffer.images {
                bytes = bytes.saturating_add(image.data.len().saturating_mul(3));
            }
            for vp in &buffer.virtual_placements {
                bytes = bytes.saturating_add(vp.data.len().saturating_mul(3));
            }
            for rvp in &buffer.relative_virtual_placements {
                bytes = bytes.saturating_add(rvp.data.len().saturating_mul(3));
            }
        }
        self.charge(bytes)
    }
}
