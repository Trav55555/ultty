//! Atomic viewer model replacement. The model owns no process or live native
//! session; closing or replacing it cannot terminate the owner's applications.

use ultty_protocol::control::{OwnerRef, PaneStatus};

use super::model::{SessionSnapshot, TabSnapshot};
use super::native::NativeReplica;
use crate::grid::snapshot::PreparedView;
use crate::grid::Terminal;

/// A pane of a replacement after its first phase: built whole, or checked
/// against the old pane whose history it continues.
enum Hydration<'a> {
    Built(Box<Terminal>),
    Continues(PreparedView<'a>),
}

/// A hydrated pane suitable for the existing GPU renderer and text selection.
pub struct PaneView {
    /// Stable pane identity.
    pub id: u64,
    /// Owning tab.
    pub tab: u64,
    /// Child identity retained across viewer reconnection.
    pub pid: u32,
    /// Current title.
    pub title: String,
    /// Projected program status.
    pub status: Option<PaneStatus>,
    /// Canonical cell rectangle, absent for zoom-hidden panes.
    pub rect: Option<[f32; 4]>,
    /// Viewer-local grid and selection model.
    pub terminal: Terminal,
    /// Committed, read-only native replicas.
    pub native: Vec<NativeReplica>,
}

/// The last complete snapshot accepted from one pinned owner.
#[derive(Default)]
pub struct SessionView {
    /// Lifetime identity, pinned on first valid replacement.
    pub owner: Option<OwnerRef>,
    /// Last accepted publication sequence.
    pub sequence: u64,
    /// Canonical viewport in cells. Observers never resize this.
    pub viewport: [u16; 2],
    /// Pixel size used by the owner for PTY queries and image reservation.
    pub cell_pixels: [u16; 2],
    /// Active tab in the owner.
    pub active_tab: Option<u64>,
    /// Tabs in display order.
    pub tabs: Vec<TabSnapshot>,
    /// All hydrated panes; hidden panes retain their state.
    pub panes: Vec<PaneView>,
}

impl SessionView {
    /// Validate and hydrate the entire replacement before changing this model.
    /// A malformed later pane, stale sequence or restarted owner leaves the last
    /// good view intact. Reconnection must explicitly retain this same owner.
    /// A replacement continuing an earlier publication (`base_sequence`) must
    /// continue the one this view holds. Its panes that extend their old
    /// history are checked against it with the rest, and built onto it last.
    pub fn replace(&mut self, snapshot: SessionSnapshot) -> Result<(), String> {
        snapshot.validate()?;
        if self
            .owner
            .as_ref()
            .is_some_and(|owner| *owner != snapshot.owner)
        {
            return Err(
                "session owner changed; explicit attachment to the new owner is required".into(),
            );
        }
        if self.owner.is_some() && snapshot.sequence <= self.sequence {
            return Err("stale attachment publication sequence".into());
        }
        let continues = snapshot.base_sequence.is_some();
        if continues && (self.owner.is_none() || snapshot.base_sequence != Some(self.sequence)) {
            return Err("snapshot continues a publication this viewer does not hold".into());
        }
        let old = |id: u64| self.panes.iter().position(|old| old.id == id);
        let mut prepared = Vec::with_capacity(snapshot.panes.len());
        for pane in &snapshot.panes {
            let previous = old(pane.id)
                .filter(|_| continues && pane.terminal.retains_history())
                .map(|index| &self.panes[index].terminal);
            let view = pane.terminal.prepare(previous)?;
            let view = match previous {
                Some(_) => Hydration::Continues(view),
                None => Hydration::Built(Box::new(view.hydrate(None)?)),
            };
            let native = pane
                .native
                .iter()
                .map(|native| native.to_view())
                .collect::<Result<Vec<_>, _>>()?;
            prepared.push((view, native));
        }
        let mut old_panes: Vec<Option<PaneView>> = std::mem::take(&mut self.panes)
            .into_iter()
            .map(Some)
            .collect();
        let mut panes = Vec::with_capacity(snapshot.panes.len());
        for (pane, (view, native)) in snapshot.panes.iter().zip(prepared) {
            let old = old_panes
                .iter_mut()
                .find(|old| old.as_ref().is_some_and(|old| old.id == pane.id))
                .and_then(Option::take);
            // Local scroll position and selection belong to the viewer. Keep
            // the same retained-history position while the owner appends.
            let kept = old.as_ref().map(|old| {
                let buffer = old.terminal.main_buffer();
                (
                    buffer.scroll_offset(),
                    buffer.history_len(),
                    old.terminal
                        .selection()
                        .cloned()
                        .zip(old.terminal.selected_text()),
                )
            });
            let mut terminal = match view {
                Hydration::Built(terminal) => *terminal,
                Hydration::Continues(view) => view.hydrate(old.map(|old| old.terminal))?,
            };
            if let Some((offset, history_len, selection)) = kept {
                if offset > 0 {
                    let added = terminal
                        .main_buffer()
                        .history_len()
                        .saturating_sub(history_len);
                    terminal.main_buffer_mut().scroll_to_bottom();
                    terminal
                        .main_buffer_mut()
                        .scroll_up(offset.saturating_add(added));
                }
                if let Some((selection, text)) = selection {
                    terminal.start_selection(selection.start, selection.mode);
                    terminal.update_selection(selection.end);
                    if terminal.selected_text().as_deref() != Some(text.as_str()) {
                        terminal.clear_selection();
                    }
                }
            }
            panes.push(PaneView {
                id: pane.id,
                tab: pane.tab,
                pid: pane.pid,
                title: pane.title.clone(),
                status: pane.status.clone(),
                rect: pane.rect,
                terminal,
                native,
            });
        }
        self.owner = Some(snapshot.owner);
        self.sequence = snapshot.sequence;
        self.viewport = snapshot.viewport;
        self.cell_pixels = snapshot.cell_pixels;
        self.active_tab = snapshot.active_tab;
        self.tabs = snapshot.tabs;
        self.panes = panes;
        Ok(())
    }

    /// Pane receiving input in the selected tab.
    pub fn focused(&self) -> Option<&PaneView> {
        let tab = self
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == self.active_tab)?;
        self.panes.iter().find(|pane| pane.id == tab.focused)
    }

    /// Mutable viewer-local model for scrolling and selection only.
    pub fn focused_mut(&mut self) -> Option<&mut PaneView> {
        let tab = self
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == self.active_tab)?;
        self.panes.iter_mut().find(|pane| pane.id == tab.focused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attach::model::{PaneSnapshot, SNAPSHOT_VERSION};
    use crate::grid::{snapshot::TerminalSnapshot, Dimensions};

    fn snapshot(sequence: u64) -> SessionSnapshot {
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            owner: OwnerRef {
                pid: 1,
                epoch: "a".repeat(64),
            },
            sequence,
            base_sequence: None,
            viewport: [10, 2],
            cell_pixels: [8, 16],
            active_tab: Some(1),
            tabs: vec![TabSnapshot {
                id: 1,
                title: "test".into(),
                focused: 2,
                panes: vec![2],
            }],
            panes: vec![PaneSnapshot {
                id: 2,
                tab: 1,
                pid: 1234,
                revision: 0,
                title: "test".into(),
                status: None,
                rect: Some([0.0, 0.0, 10.0, 2.0]),
                terminal: TerminalSnapshot::capture(&Terminal::new(Dimensions::new(10, 2)))
                    .unwrap(),
                native: vec![],
            }],
        }
    }

    #[test]
    fn test_view_replacement_is_atomic_and_pins_owner() {
        let mut view = SessionView::default();
        view.replace(snapshot(1)).unwrap();
        assert_eq!(view.focused().unwrap().pid, 1234);
        let mut invalid = snapshot(2);
        invalid.panes[0].terminal.main.cols = 0;
        assert!(view.replace(invalid).is_err());
        assert_eq!(view.sequence, 1);
        let mut orphan_anchor = snapshot(2);
        let row = &mut orphan_anchor.panes[0].terminal.main.rows[0];
        (row.anchor, row.anchor_first) = (1, true);
        assert!(view.replace(orphan_anchor).is_err());
        assert_eq!((view.sequence, view.panes.len()), (1, 1));
        let mut restarted = snapshot(2);
        restarted.owner.epoch = "b".repeat(64);
        assert!(view.replace(restarted).is_err());
        assert!(view.replace(snapshot(1)).is_err());
        view.replace(snapshot(2)).unwrap();
        assert_eq!(view.focused().unwrap().pid, 1234);
    }

    #[test]
    fn test_view_preserves_selection_only_while_selected_text_matches() {
        use crate::grid::{SelectionMode, SelectionPoint};
        let mut view = SessionView::default();
        let mut first = snapshot(1);
        let mut terminal = Terminal::new(Dimensions::new(10, 2));
        terminal.grid_mut().write_char('a');
        terminal.grid_mut().write_char('b');
        first.panes[0].terminal = TerminalSnapshot::capture(&terminal).unwrap();
        view.replace(first.clone()).unwrap();
        let pane = view.focused_mut().unwrap();
        pane.terminal
            .start_selection(SelectionPoint::new(0, 0), SelectionMode::Normal);
        pane.terminal.update_selection(SelectionPoint::new(1, 0));
        let selected = pane.terminal.selected_text().unwrap();
        first.sequence = 2;
        view.replace(first).unwrap();
        assert_eq!(
            view.focused().unwrap().terminal.selected_text(),
            Some(selected)
        );
        view.replace(snapshot(3)).unwrap();
        assert!(view.focused().unwrap().terminal.selection().is_none());
    }

    #[test]
    fn test_continuing_replacement_is_refused_whole_before_any_pane_changes() {
        use crate::grid::snapshot::TerminalBase;
        use crate::grid::TerminalHandler;
        use crate::protocol::ansi::AnsiParser;

        let feed = |terminal: &mut Terminal, lines: std::ops::Range<u32>| {
            let mut parser = AnsiParser::new();
            let mut handler = TerminalHandler::new(terminal);
            for line in lines {
                parser.feed(format!("{line}\r\n").as_bytes(), |action| {
                    handler.handle(action)
                });
            }
        };
        let (mut a, mut b) = (
            Terminal::new(Dimensions::new(10, 2)),
            Terminal::new(Dimensions::new(10, 2)),
        );
        feed(&mut a, 0..10);
        feed(&mut b, 100..110);
        let mut first = snapshot(1);
        first.panes[0].terminal = TerminalSnapshot::capture(&a).unwrap();
        let mut second_pane = first.panes[0].clone();
        second_pane.id = 3;
        second_pane.rect = None;
        second_pane.terminal = TerminalSnapshot::capture(&b).unwrap();
        first.panes.push(second_pane);
        first.tabs[0].panes.push(3);
        let mut view = SessionView::default();
        view.replace(first.clone()).unwrap();
        let bases = (TerminalBase::of(&a), TerminalBase::of(&b));

        feed(&mut a, 10..12);
        feed(&mut b, 110..112);
        let mut next = first;
        next.sequence = 2;
        next.base_sequence = Some(1);
        next.panes[0].terminal = TerminalSnapshot::capture_since(&a, Some(&bases.0)).unwrap();
        next.panes[1].terminal = TerminalSnapshot::capture_since(&b, Some(&bases.1)).unwrap();
        assert!(next.panes[1].terminal.main.retained_history > 0);

        let mut corrupt = next.clone();
        corrupt.panes[1].terminal.main.retained_history += 1;
        assert!(view.replace(corrupt).is_err());
        assert_eq!(view.sequence, 1);
        let history =
            |view: &SessionView, pane: usize| view.panes[pane].terminal.main_buffer().history_len();
        assert_eq!((history(&view, 0), history(&view, 1)), (9, 9));

        view.replace(next.clone()).unwrap();
        assert_eq!((history(&view, 0), history(&view, 1)), (11, 11));
        let row = view.panes[1].terminal.main_buffer().row_at(9).unwrap();
        assert_eq!(row.to_row().text_trimmed(), "109");

        next.sequence = 3;
        assert!(
            view.replace(next).is_err(),
            "continues publication 1, the view holds 2"
        );
        assert_eq!(view.sequence, 2);
    }

    #[test]
    fn test_full_default_scrollback_of_styled_output_fits_one_frame() {
        use crate::attach::wire;
        use crate::grid::TerminalHandler;
        use crate::protocol::ansi::AnsiParser;

        let mut terminal = Terminal::new(Dimensions::new(120, 40));
        let mut parser = AnsiParser::new();
        let mut handler = TerminalHandler::new(&mut terminal);
        for line in 0..crate::grid::DEFAULT_SCROLLBACK + 40 {
            let mut text = String::new();
            for word in 0..14 {
                let color = 31 + (line + word) % 7;
                text.push_str(&format!("\x1b[{color};1mword{word:02}\x1b[0m "));
            }
            text.push_str("\r\n");
            parser.feed(text.as_bytes(), |action| handler.handle(action));
        }
        assert_eq!(
            terminal.main_buffer().history_len(),
            crate::grid::DEFAULT_SCROLLBACK
        );

        let mut state = snapshot(1);
        state.panes[0].terminal = TerminalSnapshot::capture(&terminal).unwrap();
        let frame = wire::encode(&state, wire::MAX_RESPONSE_BYTES).unwrap();
        let decoded: SessionSnapshot =
            wire::read(&mut frame.as_slice(), wire::MAX_RESPONSE_BYTES).unwrap();
        let mut view = SessionView::default();
        view.replace(decoded).unwrap();
        let hydrated = &view.focused().unwrap().terminal;
        assert_eq!(
            hydrated.main_buffer().history_len(),
            crate::grid::DEFAULT_SCROLLBACK
        );
    }

    #[test]
    fn test_snapshot_rejects_aggregate_blank_cell_expansion_before_hydration() {
        let mut state = snapshot(1);
        let row = state.panes[0].terminal.main.rows[0].clone();
        state.panes[0].terminal.main.cols = 1000;
        state.panes[0].terminal.main.rows = vec![row; 1500];
        let mut second = state.panes[0].clone();
        second.id = 3;
        state.panes.push(second);
        state.tabs[0].panes.push(3);
        let mut view = SessionView::default();
        assert!(view
            .replace(state)
            .unwrap_err()
            .contains("aggregate cell limit"));
        assert!(view.owner.is_none());
    }
}
