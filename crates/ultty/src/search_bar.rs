//! Floating overlay search bar state: query editing, regex and case toggles,
//! incremental match list, wrap-around navigation, and scrollback rebasing.

use crate::vim::search::{SearchMatch, SearchOptions};
use crate::vim::SearchStatus;

/// Maximum characters accepted into the search bar query.
const MAX_QUERY_CHARS: usize = 512;

/// Keys the overlay search bar understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchBarKey<'a> {
    /// Committed characters (typed or pasted).
    Text(&'a str),
    /// Delete the last character.
    Backspace,
    /// Clear the entire query (`Ctrl+U`).
    Clear,
    /// Jump to the next match (`Enter`, `Down`, `F3`, `Ctrl+N`).
    Next,
    /// Jump to the previous match (`Shift+Enter`, `Up`, `Shift+F3`, `Ctrl+P`).
    Prev,
    /// Toggle regular expression mode (`Ctrl+R`, `Alt+R`).
    ToggleRegex,
    /// Toggle strict case sensitivity vs smart case (`Alt+C`).
    ToggleCase,
    /// Dismiss the search bar (`Esc`).
    Escape,
    /// Any other key, absorbed while the bar has focus.
    Other,
}

/// What the app should do after feeding a key to [`SearchBar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchBarOutcome {
    /// Query text or search options changed; start a new incremental search.
    QueryChanged,
    /// Active match moved; scroll the viewport to show it.
    Navigate,
    /// The user dismissed the search bar.
    Closed,
    /// Key was handled without needing a new search or scroll.
    Consumed,
}

/// State of the non-modal floating scrollback search bar (`Ctrl+Shift+F`).
#[derive(Debug, Clone, Default)]
pub struct SearchBar {
    open: bool,
    query: String,
    regex: bool,
    case_sensitive: bool,
    matches: Vec<SearchMatch>,
    current: usize,
    evicted_at: usize,
    status: SearchStatus,
}

impl SearchBar {
    /// Open the search bar initialized with `defaults` from `[search]` config.
    pub fn open(&mut self, defaults: SearchOptions) {
        self.open = true;
        self.query.clear();
        self.regex = defaults.regex;
        self.case_sensitive = !defaults.smart_case;
        self.matches.clear();
        self.current = 0;
        self.evicted_at = 0;
        self.status = SearchStatus::Idle;
    }

    /// Close the search bar and discard its match highlights.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.current = 0;
        self.evicted_at = 0;
        self.status = SearchStatus::Idle;
    }

    /// Whether the search bar is currently visible and capturing input.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current query text.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Whether regular expression matching is enabled.
    pub fn regex(&self) -> bool {
        self.regex
    }

    /// Whether strict case-sensitive matching is enabled (false = smart case).
    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    /// Effective [`SearchOptions`] for [`crate::vim::search::Matcher`].
    pub fn search_options(&self) -> SearchOptions {
        SearchOptions {
            regex: self.regex,
            smart_case: !self.case_sensitive,
        }
    }

    /// Current match list and active match index.
    pub fn matches(&self) -> (&[SearchMatch], usize) {
        (&self.matches, self.current)
    }

    /// Active match, if any matches exist.
    pub fn current_match(&self) -> Option<SearchMatch> {
        self.matches.get(self.current).copied()
    }

    /// Current scan status.
    pub fn status(&self) -> &SearchStatus {
        &self.status
    }

    /// Inline regex error message when the current query fails to compile.
    pub fn error_message(&self) -> Option<&str> {
        match &self.status {
            SearchStatus::Invalid(msg) => Some(msg.as_str()),
            _ => None,
        }
    }

    /// Compact counter shown at the right of the search bar (`3/12`, `0/0`, `42%`).
    pub fn count_label(&self) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        match &self.status {
            SearchStatus::Idle => String::new(),
            SearchStatus::Searching(pct) => format!("{pct}%"),
            SearchStatus::Invalid(_) => "err".to_string(),
            SearchStatus::Done => {
                if self.matches.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", self.current + 1, self.matches.len())
                }
            }
        }
    }

    /// Clear previous matches and mark a new scan in progress.
    pub fn begin_search(&mut self) {
        self.matches.clear();
        self.current = 0;
        self.status = if self.query.is_empty() {
            SearchStatus::Idle
        } else {
            SearchStatus::Searching(0)
        };
    }

    /// Update scan progress or error state.
    pub fn set_status(&mut self, status: SearchStatus) {
        self.status = status;
    }

    /// Store completed scan results and select the match nearest to `viewport_bottom`
    /// (preferring the last match at or above `viewport_bottom`, else the last match).
    pub fn finish_search(
        &mut self,
        matches: Vec<SearchMatch>,
        evicted_at: usize,
        viewport_bottom: usize,
    ) -> Option<SearchMatch> {
        self.matches = matches;
        self.evicted_at = evicted_at;
        self.status = SearchStatus::Done;
        if self.matches.is_empty() {
            self.current = 0;
            return None;
        }
        self.current = self
            .matches
            .iter()
            .rposition(|m| m.start_row <= viewport_bottom)
            .unwrap_or(self.matches.len() - 1);
        self.current_match()
    }

    /// Drop matches scrolled off the top of scrollback and shift surviving rows.
    pub fn rebase_search(&mut self, evicted_now: usize) -> bool {
        let dropped = evicted_now.saturating_sub(self.evicted_at);
        if dropped == 0 {
            return false;
        }
        self.evicted_at = evicted_now;
        let before_len = self.matches.len();
        let mut removed_before_current = 0usize;
        let mut kept = Vec::with_capacity(self.matches.len());
        for (idx, mut m) in self.matches.drain(..).enumerate() {
            if m.end_row < dropped {
                if idx < self.current {
                    removed_before_current += 1;
                }
                continue;
            }
            if m.start_row < dropped {
                m.start_row = 0;
                m.start_col = 0;
            } else {
                m.start_row -= dropped;
            }
            m.end_row -= dropped;
            kept.push(m);
        }
        self.matches = kept;
        if self.matches.is_empty() {
            self.current = 0;
        } else {
            self.current = self
                .current
                .saturating_sub(removed_before_current)
                .min(self.matches.len() - 1);
        }
        self.matches.len() != before_len
    }

    /// Advance to the next match (wrapping from last to first).
    pub fn next_match(&mut self) -> Option<SearchMatch> {
        if self.matches.is_empty() {
            return None;
        }
        self.current = (self.current + 1) % self.matches.len();
        self.current_match()
    }

    /// Move to the previous match (wrapping from first to last).
    pub fn prev_match(&mut self) -> Option<SearchMatch> {
        if self.matches.is_empty() {
            return None;
        }
        self.current = if self.current == 0 {
            self.matches.len() - 1
        } else {
            self.current - 1
        };
        self.current_match()
    }

    /// Handle one keyboard input while the search bar is open.
    pub fn handle(&mut self, key: SearchBarKey<'_>) -> SearchBarOutcome {
        if !self.open {
            return SearchBarOutcome::Consumed;
        }
        match key {
            SearchBarKey::Escape => {
                self.close();
                SearchBarOutcome::Closed
            }
            SearchBarKey::Backspace => {
                if self.query.pop().is_some() {
                    if self.query.is_empty() {
                        self.begin_search();
                    }
                    SearchBarOutcome::QueryChanged
                } else {
                    SearchBarOutcome::Consumed
                }
            }
            SearchBarKey::Clear => {
                if self.query.is_empty() {
                    SearchBarOutcome::Consumed
                } else {
                    self.query.clear();
                    self.begin_search();
                    SearchBarOutcome::QueryChanged
                }
            }
            SearchBarKey::Text(text) => {
                let mut changed = false;
                let mut count = self.query.chars().count();
                for ch in text.chars() {
                    if ch.is_control() || count >= MAX_QUERY_CHARS {
                        continue;
                    }
                    self.query.push(ch);
                    count += 1;
                    changed = true;
                }
                if changed {
                    SearchBarOutcome::QueryChanged
                } else {
                    SearchBarOutcome::Consumed
                }
            }
            SearchBarKey::Next => {
                if self.next_match().is_some() {
                    SearchBarOutcome::Navigate
                } else {
                    SearchBarOutcome::Consumed
                }
            }
            SearchBarKey::Prev => {
                if self.prev_match().is_some() {
                    SearchBarOutcome::Navigate
                } else {
                    SearchBarOutcome::Consumed
                }
            }
            SearchBarKey::ToggleRegex => {
                self.regex = !self.regex;
                if self.query.is_empty() {
                    SearchBarOutcome::Consumed
                } else {
                    SearchBarOutcome::QueryChanged
                }
            }
            SearchBarKey::ToggleCase => {
                self.case_sensitive = !self.case_sensitive;
                if self.query.is_empty() {
                    SearchBarOutcome::Consumed
                } else {
                    SearchBarOutcome::QueryChanged
                }
            }
            SearchBarKey::Other => SearchBarOutcome::Consumed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_bar_editing_toggles_and_escape() {
        let mut bar = SearchBar::default();
        assert!(!bar.is_open());

        bar.open(SearchOptions {
            regex: false,
            smart_case: true,
        });
        assert!(bar.is_open());
        assert!(!bar.regex());
        assert!(!bar.case_sensitive());
        assert_eq!(bar.count_label(), "");

        assert_eq!(
            bar.handle(SearchBarKey::Text("err\n")),
            SearchBarOutcome::QueryChanged
        );
        assert_eq!(bar.query(), "err");

        assert_eq!(
            bar.handle(SearchBarKey::ToggleRegex),
            SearchBarOutcome::QueryChanged
        );
        assert!(bar.regex());
        assert!(bar.search_options().regex);

        assert_eq!(
            bar.handle(SearchBarKey::ToggleCase),
            SearchBarOutcome::QueryChanged
        );
        assert!(bar.case_sensitive());
        assert!(!bar.search_options().smart_case);

        assert_eq!(
            bar.handle(SearchBarKey::Backspace),
            SearchBarOutcome::QueryChanged
        );
        assert_eq!(bar.query(), "er");

        assert_eq!(
            bar.handle(SearchBarKey::Clear),
            SearchBarOutcome::QueryChanged
        );
        assert_eq!(bar.query(), "");
        assert_eq!(bar.handle(SearchBarKey::Clear), SearchBarOutcome::Consumed);

        assert_eq!(bar.handle(SearchBarKey::Escape), SearchBarOutcome::Closed);
        assert!(!bar.is_open());
    }

    #[test]
    fn test_search_bar_finish_navigation_and_count_label() {
        let mut bar = SearchBar::default();
        bar.open(SearchOptions::default());
        bar.handle(SearchBarKey::Text("hit"));
        bar.begin_search();
        assert_eq!(bar.count_label(), "0%");

        let hits = vec![
            SearchMatch::at(5, 1),
            SearchMatch::at(12, 4),
            SearchMatch::at(40, 0),
        ];
        let selected = bar.finish_search(hits, 0, 20);
        assert_eq!(selected, Some(SearchMatch::at(12, 4)));
        assert_eq!(bar.count_label(), "2/3");

        assert_eq!(bar.handle(SearchBarKey::Next), SearchBarOutcome::Navigate);
        assert_eq!(bar.current_match(), Some(SearchMatch::at(40, 0)));
        assert_eq!(bar.count_label(), "3/3");

        assert_eq!(bar.handle(SearchBarKey::Next), SearchBarOutcome::Navigate);
        assert_eq!(bar.current_match(), Some(SearchMatch::at(5, 1)));
        assert_eq!(bar.count_label(), "1/3");

        assert_eq!(bar.handle(SearchBarKey::Prev), SearchBarOutcome::Navigate);
        assert_eq!(bar.current_match(), Some(SearchMatch::at(40, 0)));
        assert_eq!(bar.count_label(), "3/3");
    }

    #[test]
    fn test_search_bar_rebase_drops_evicted_rows() {
        let mut bar = SearchBar::default();
        bar.open(SearchOptions::default());
        bar.handle(SearchBarKey::Text("x"));
        bar.finish_search(vec![SearchMatch::at(2, 0), SearchMatch::at(10, 3)], 100, 20);
        assert_eq!(bar.current_match(), Some(SearchMatch::at(10, 3)));

        assert!(bar.rebase_search(105));
        assert_eq!(bar.matches().0, &[SearchMatch::at(5, 3)]);
        assert_eq!(bar.current_match(), Some(SearchMatch::at(5, 3)));

        assert!(bar.rebase_search(200));
        assert!(bar.matches().0.is_empty());
        assert_eq!(bar.count_label(), "0/0");
    }

    #[test]
    fn test_search_bar_empty_results_and_invalid_regex_labels() {
        let mut bar = SearchBar::default();
        bar.open(SearchOptions::default());
        bar.handle(SearchBarKey::Text("["));
        bar.set_status(SearchStatus::Invalid("unclosed character class".into()));
        assert_eq!(bar.count_label(), "err");
        assert_eq!(bar.error_message(), Some("unclosed character class"));

        bar.finish_search(Vec::new(), 0, 10);
        assert_eq!(bar.count_label(), "0/0");
        assert_eq!(bar.error_message(), None);
        assert_eq!(bar.handle(SearchBarKey::Next), SearchBarOutcome::Consumed);
    }
}
