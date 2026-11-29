//! Floating overlay search bar controller (`Ctrl+Shift+F`).
//!
//! Drives the incremental scrollback [`SearchJob`] without entering Vim copy
//! mode, highlights matches in the active pane, and scrolls the viewport to
//! the active match as the user types or presses Enter / Shift+Enter.

use ultty::action::Action;
use ultty::search_bar::{SearchBar, SearchBarKey, SearchBarOutcome};
use ultty::terminal_manager::TerminalId;
use ultty::vim::search::{Matcher, SearchJob, SearchMatch};
use ultty::vim::SearchStatus;
use winit::keyboard::{Key, ModifiersState, NamedKey};

use super::input::InputKeyEvent;
use super::{WindowCtx, SEARCH_SLICE};

impl WindowCtx<'_> {
    /// Open or toggle the floating overlay search bar on the focused pane.
    pub(super) fn toggle_search_bar(&mut self) {
        if self.win.search_bar.is_open() {
            self.close_search_bar();
            return;
        }
        if self.win.copy_mode.is_active() {
            self.win.copy_mode.exit();
            self.win.copy_mode_pane = None;
            self.win.search_job = None;
        }
        self.win.shortcuts_visible = false;
        self.win.protocol_status_visible = false;
        if self.win.tab_bar.menu_open || self.win.tab_bar.tab_menu.is_some() {
            self.close_menu();
        }
        self.win.search_bar.open(self.app.config.search);
        self.win.search_bar_job = None;
        self.win.search_bar_pane = self
            .app
            .runtime
            .manager
            .window_focused_terminal_id(self.win.key);
        if self.has_native_sessions() {
            self.win.native_search_active = true;
            self.win.native_search_query.clear();
            self.win.native_search_matches.clear();
            self.win.native_search_index = 0;
        }
        self.win.needs_redraw = true;
    }

    /// Close the floating overlay search bar and clear its highlights.
    pub(super) fn close_search_bar(&mut self) {
        self.win.search_bar.close();
        self.win.search_bar_job = None;
        self.win.search_bar_pane = None;
        if self.win.native_search_active {
            self.dismiss_native_search();
        }
        self.win.needs_redraw = true;
    }

    /// Handle a key event while the overlay search bar is open.
    pub(super) fn handle_search_bar_key(&mut self, event: &InputKeyEvent) {
        if self
            .bound_actions(&event.logical_key)
            .contains(&Action::Paste)
        {
            let clip = self
                .app
                .clipboard
                .as_mut()
                .and_then(|clipboard| clipboard.get_text().ok());
            if let Some(clip) = clip {
                self.search_bar_input(SearchBarKey::Text(&clip));
            }
            return;
        }
        let key = search_bar_key(
            &event.logical_key,
            event.text.as_deref(),
            self.win.modifiers,
        );
        self.search_bar_input(key);
    }

    /// Feed a parsed [`SearchBarKey`] into the bar and react to the outcome.
    pub(super) fn search_bar_input(&mut self, key: SearchBarKey<'_>) {
        let outcome = self.win.search_bar.handle(key);
        self.win.needs_redraw = true;
        match outcome {
            SearchBarOutcome::Closed => {
                self.win.search_bar_job = None;
                self.win.search_bar_pane = None;
                if self.win.native_search_active {
                    self.dismiss_native_search();
                }
            }
            SearchBarOutcome::QueryChanged => {
                self.start_search_bar_query();
            }
            SearchBarOutcome::Navigate => {
                if let Some(matched) = self.win.search_bar.current_match() {
                    self.scroll_to_search_match(matched);
                }
                if self.win.native_search_active && !self.win.native_search_matches.is_empty() {
                    match key {
                        SearchBarKey::Prev => self.native_search_prev(),
                        SearchBarKey::Next => self.native_search_next(),
                        _ => {}
                    }
                }
            }
            SearchBarOutcome::Consumed => {
                if self.win.native_search_active && !self.win.native_search_matches.is_empty() {
                    match key {
                        SearchBarKey::Prev => self.native_search_prev(),
                        SearchBarKey::Next => self.native_search_next(),
                        _ => {}
                    }
                }
            }
        }
    }

    /// Launch an incremental [`SearchJob`] for the search bar's current query.
    pub(super) fn start_search_bar_query(&mut self) {
        self.win.search_bar_job = None;
        self.win.search_bar_pane = self
            .app
            .runtime
            .manager
            .window_focused_terminal_id(self.win.key);
        let query = self.win.search_bar.query().to_owned();
        if query.is_empty() {
            self.win.search_bar.begin_search();
            if self.win.native_search_active {
                self.win.native_search_query.clear();
                self.win.native_search_matches.clear();
                self.win.native_search_index = 0;
            }
            return;
        }
        let options = self.win.search_bar.search_options();
        match Matcher::new(&query, options) {
            Err(error) => {
                self.win.search_bar.begin_search();
                self.win
                    .search_bar
                    .set_status(SearchStatus::Invalid(error.to_string()));
            }
            Ok(matcher) => {
                let job = self
                    .terminal()
                    .map(|terminal| SearchJob::new(matcher, terminal.buffer()));
                if job.is_some() {
                    self.win.search_bar_job = job;
                    self.win.search_bar.begin_search();
                }
            }
        }
        if self.win.native_search_active {
            self.perform_native_search(&query);
        }
    }

    /// Advance the overlay search bar's incremental scan by one frame slice.
    pub(super) fn advance_search_bar(&mut self) {
        let focused = self
            .app
            .runtime
            .manager
            .window_focused_terminal_id(self.win.key);
        if reconcile_search_bar_pane(
            &mut self.win.search_bar_pane,
            &mut self.win.search_bar_job,
            &mut self.win.search_bar,
            focused,
        ) {
            self.win.needs_redraw = true;
            if self.win.search_bar.is_open() && !self.win.search_bar.query().is_empty() {
                self.start_search_bar_query();
            }
            return;
        }
        if !self.win.search_bar.is_open() {
            self.win.search_bar_job = None;
            self.win.search_bar_pane = None;
            return;
        }
        let Some(mut job) = self.win.search_bar_job.take() else {
            if !self.win.search_bar.matches().0.is_empty() {
                let evicted = self.terminal().map(|t| t.buffer().evicted_lines());
                if let Some(evicted) = evicted {
                    self.win.needs_redraw |= self.win.search_bar.rebase_search(evicted);
                }
            }
            return;
        };
        let Some(terminal) = self.terminal() else {
            return;
        };
        let buffer = terminal.buffer();
        let done = job.step(buffer, SEARCH_SLICE);
        let percent = job.percent_done(buffer);
        let viewport_bottom = buffer
            .top_row()
            .saturating_add(usize::from(terminal.dimensions().rows).saturating_sub(1));
        drop(terminal);
        if done {
            let (matches, evicted) = job.into_matches();
            if let Some(selected) =
                self.win
                    .search_bar
                    .finish_search(matches, evicted, viewport_bottom)
            {
                self.scroll_to_search_match(selected);
            }
        } else {
            self.win
                .search_bar
                .set_status(SearchStatus::Searching(percent));
            self.win.search_bar_job = Some(job);
        }
        self.win.needs_redraw = true;
    }

    fn scroll_to_search_match(&mut self, matched: SearchMatch) {
        let Some(mut terminal) = self.terminal_mut() else {
            return;
        };
        let rows = usize::from(terminal.dimensions().rows);
        let buffer = terminal.buffer_mut();
        let top = buffer.top_row();
        if matched.start_row < top || matched.end_row >= top.saturating_add(rows) {
            let target_top = matched.start_row.saturating_sub(rows / 3);
            buffer.scroll_to_row(target_top);
        }
    }
}

/// Discard stale search bar matches when the window's focused pane changes.
pub(super) fn reconcile_search_bar_pane(
    pane: &mut Option<TerminalId>,
    job: &mut Option<SearchJob>,
    bar: &mut SearchBar,
    focused: Option<TerminalId>,
) -> bool {
    if !bar.is_open() {
        *pane = None;
        *job = None;
        return false;
    }
    if *pane == focused {
        return false;
    }
    *pane = focused;
    *job = None;
    bar.begin_search();
    true
}

/// Translate a winit key press and modifiers into a [`SearchBarKey`].
pub(super) fn search_bar_key<'a>(
    key: &Key,
    text: Option<&'a str>,
    mods: ModifiersState,
) -> SearchBarKey<'a> {
    let ctrl = mods.control_key() && !mods.alt_key() && !mods.super_key();
    let alt = mods.alt_key() && !mods.control_key() && !mods.super_key();
    let chord = mods.control_key() || mods.alt_key() || mods.super_key();
    match key {
        Key::Named(NamedKey::Escape) => SearchBarKey::Escape,
        Key::Named(NamedKey::Backspace) => SearchBarKey::Backspace,
        Key::Named(NamedKey::Enter) => {
            if mods.shift_key() {
                SearchBarKey::Prev
            } else {
                SearchBarKey::Next
            }
        }
        Key::Named(NamedKey::ArrowUp) => SearchBarKey::Prev,
        Key::Named(NamedKey::ArrowDown) => SearchBarKey::Next,
        Key::Named(NamedKey::F3) => {
            if mods.shift_key() {
                SearchBarKey::Prev
            } else {
                SearchBarKey::Next
            }
        }
        Key::Character(c) if ctrl => match c.to_lowercase().as_str() {
            "r" => SearchBarKey::ToggleRegex,
            "u" => SearchBarKey::Clear,
            "n" => SearchBarKey::Next,
            "p" => SearchBarKey::Prev,
            _ => SearchBarKey::Other,
        },
        Key::Character(c) if alt => match c.to_lowercase().as_str() {
            "r" => SearchBarKey::ToggleRegex,
            "c" => SearchBarKey::ToggleCase,
            _ => SearchBarKey::Other,
        },
        _ if chord => SearchBarKey::Other,
        _ => match text {
            Some(text) if !text.is_empty() => SearchBarKey::Text(text),
            _ => SearchBarKey::Other,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ultty::vim::search::SearchOptions;
    use winit::keyboard::SmolStr;

    #[test]
    fn test_search_bar_key_bindings() {
        assert_eq!(
            search_bar_key(&Key::Named(NamedKey::Enter), None, ModifiersState::empty()),
            SearchBarKey::Next
        );
        assert_eq!(
            search_bar_key(&Key::Named(NamedKey::Enter), None, ModifiersState::SHIFT),
            SearchBarKey::Prev
        );
        assert_eq!(
            search_bar_key(
                &Key::Character(SmolStr::new("r")),
                None,
                ModifiersState::CONTROL
            ),
            SearchBarKey::ToggleRegex
        );
        assert_eq!(
            search_bar_key(
                &Key::Character(SmolStr::new("r")),
                None,
                ModifiersState::ALT
            ),
            SearchBarKey::ToggleRegex
        );
        assert_eq!(
            search_bar_key(
                &Key::Character(SmolStr::new("c")),
                None,
                ModifiersState::ALT
            ),
            SearchBarKey::ToggleCase
        );
        assert_eq!(
            search_bar_key(
                &Key::Character(SmolStr::new("u")),
                None,
                ModifiersState::CONTROL
            ),
            SearchBarKey::Clear
        );
        assert_eq!(
            search_bar_key(
                &Key::Character(SmolStr::new("a")),
                Some("a"),
                ModifiersState::empty()
            ),
            SearchBarKey::Text("a")
        );
    }

    #[test]
    fn test_reconcile_search_bar_pane_clears_matches_on_pane_switch() {
        let mut bar = SearchBar::default();
        bar.open(SearchOptions::default());
        bar.handle(SearchBarKey::Text("needle"));
        bar.finish_search(vec![SearchMatch::at(3, 0)], 0, 10);
        let mut pane = Some(TerminalId::new(1));
        let mut job = None;

        assert!(!reconcile_search_bar_pane(
            &mut pane,
            &mut job,
            &mut bar,
            Some(TerminalId::new(1)),
        ));
        assert_eq!(bar.matches().0.len(), 1);

        assert!(reconcile_search_bar_pane(
            &mut pane,
            &mut job,
            &mut bar,
            Some(TerminalId::new(2)),
        ));
        assert_eq!(pane, Some(TerminalId::new(2)));
        assert!(bar.matches().0.is_empty());
        assert_eq!(bar.query(), "needle");
    }
}
