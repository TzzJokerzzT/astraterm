//! Command palette and quick-switcher model.
//!
//! Keeps filtering, fuzzy scoring and selection scrolling purely in Rust data
//! structures so all behaviour can be unit-tested without a GUI window.

use astraterm_config::keys::ActionId;
use astraterm_core::{ProfileId, WindowId};

/// Default number of rows shown inside the command palette list.
pub const VISIBLE_ROWS: usize = 12;

/// What happens when the user activates an entry in the command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteKind {
    Action(ActionId),
    SwitchTab {
        window: WindowId,
        tab_index: usize,
        floating: bool,
    },
    LaunchProfileTab(ProfileId),
    LaunchProfileWindow(ProfileId),
    SelectTheme(String),
    SwitchWorkspace(String),
}

/// One searchable entry displayed in the command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub kind: PaletteKind,
    pub category: &'static str,
    pub title: String,
    pub subtitle: String,
    pub shortcut: String,
}

/// Interactive state for the command palette modal overlay.
#[derive(Clone, Debug)]
pub struct PaletteOverlay {
    pub query: String,
    pub items: Vec<PaletteItem>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
}

impl PaletteOverlay {
    /// Creates an open palette seeded with `items`, all initially visible.
    pub fn new(items: Vec<PaletteItem>) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            query: String::new(),
            items,
            filtered,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn push(&mut self, ch: char) {
        if self.query.chars().count() < 120 {
            self.query.push(ch);
            self.refilter();
        }
    }

    pub fn pop(&mut self) {
        if self.query.pop().is_some() {
            self.refilter();
        }
    }

    pub fn clear_query(&mut self) {
        if !self.query.is_empty() {
            self.query.clear();
            self.refilter();
        }
    }

    /// Moves the selection by `delta`, clamping to list bounds and keeping the
    /// selected row inside the `visible_rows` window.
    pub fn move_selection(&mut self, delta: i32, visible_rows: usize) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = self.filtered.len() - 1;
        let next = if delta < 0 {
            self.selected.saturating_sub((-delta) as usize)
        } else {
            self.selected.saturating_add(delta as usize).min(max_index)
        };
        self.selected = next;
        let window = visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + window {
            self.scroll = self.selected + 1 - window;
        }
    }

    pub fn selected_item(&self) -> Option<&PaletteItem> {
        let index = *self.filtered.get(self.selected)?;
        self.items.get(index)
    }

    pub fn refilter(&mut self) {
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            self.filtered = (0..self.items.len()).collect();
            self.selected = 0;
            self.scroll = 0;
            return;
        }

        let mut scored: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                fuzzy_score(trimmed, &item.title, &item.subtitle, item.category)
                    .map(|score| (score, index))
            })
            .collect();
        // Sort highest score first; break ties by original insertion order.
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered = scored.into_iter().map(|(_, index)| index).collect();
        self.selected = 0;
        self.scroll = 0;
    }
}

/// Scores a whitespace-separated query against `title`, `subtitle` and `category`.
///
/// Every query token must match at least one of the target fields as an ordered
/// case-insensitive subsequence. Returns `None` when any token misses.
pub fn fuzzy_score(query: &str, title: &str, subtitle: &str, category: &str) -> Option<i32> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return Some(0);
    }

    let title_chars: Vec<char> = title.to_lowercase().chars().collect();
    let subtitle_chars: Vec<char> = subtitle.to_lowercase().chars().collect();
    let category_chars: Vec<char> = category.to_lowercase().chars().collect();

    let mut total = 0i32;
    for token in &tokens {
        let needle: Vec<char> = token.chars().collect();
        let best = [
            score_field(&needle, &title_chars, 40),
            score_field(&needle, &subtitle_chars, 16),
            score_field(&needle, &category_chars, 8),
        ]
        .into_iter()
        .flatten()
        .max()?;
        total += best;
    }
    Some(total)
}

fn score_field(needle: &[char], haystack: &[char], field_weight: i32) -> Option<i32> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let mut score = field_weight;
    let mut cursor = 0usize;
    let mut prev_match: Option<usize> = None;

    for (needle_idx, expected) in needle.iter().enumerate() {
        let mut found = None;
        for (hay_idx, actual) in haystack.iter().enumerate().skip(cursor) {
            if actual == expected {
                found = Some(hay_idx);
                break;
            }
        }
        let pos = found?;
        if needle_idx == 0 && pos == 0 {
            score += 24;
        }
        if prev_match == Some(pos.saturating_sub(1)) && prev_match.is_some() {
            score += 14;
        }
        if pos == 0 || is_word_boundary(haystack[pos - 1]) {
            score += 10;
        }
        score += 4;
        // Slightly prefer earlier matches inside the string.
        score -= (pos as i32).min(20) / 4;
        prev_match = Some(pos);
        cursor = pos + 1;
    }

    if haystack.starts_with(needle) {
        score += 30;
    }
    Some(score)
}

fn is_word_boundary(ch: char) -> bool {
    matches!(ch, ' ' | '-' | '_' | '/' | ':' | '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<PaletteItem> {
        vec![
            PaletteItem {
                kind: PaletteKind::Action(ActionId::NewSplitVertical),
                category: "Action",
                title: "Split vertically".to_owned(),
                subtitle: "Split the focused pane".to_owned(),
                shortcut: "ctrl+shift+e".to_owned(),
            },
            PaletteItem {
                kind: PaletteKind::Action(ActionId::ToggleBroadcast),
                category: "Action",
                title: "Toggle input broadcast".to_owned(),
                subtitle: "Mirror typing to every pane".to_owned(),
                shortcut: "ctrl+shift+b".to_owned(),
            },
            PaletteItem {
                kind: PaletteKind::SelectTheme("midnight".to_owned()),
                category: "Theme",
                title: "midnight".to_owned(),
                subtitle: "Active theme".to_owned(),
                shortcut: String::new(),
            },
            PaletteItem {
                kind: PaletteKind::SwitchTab {
                    window: WindowId::from_raw(1),
                    tab_index: 0,
                    floating: false,
                },
                category: "Tab",
                title: "astraterm".to_owned(),
                subtitle: "/home/user/Projects/astraterm".to_owned(),
                shortcut: "alt+1".to_owned(),
            },
        ]
    }

    #[test]
    fn empty_query_preserves_insertion_order() {
        let overlay = PaletteOverlay::new(sample_items());
        assert_eq!(overlay.filtered, vec![0, 1, 2, 3]);
        assert_eq!(
            overlay.selected_item().map(|item| item.title.as_str()),
            Some("Split vertically")
        );
    }

    #[test]
    fn multi_token_fuzzy_query_filters_and_ranks_prefix_matches_first() {
        let mut overlay = PaletteOverlay::new(sample_items());
        for ch in "them mid".chars() {
            overlay.push(ch);
        }
        assert_eq!(overlay.filtered, vec![2]);
        assert_eq!(
            overlay.selected_item().map(|item| item.title.as_str()),
            Some("midnight")
        );

        overlay.clear_query();
        assert_eq!(overlay.filtered.len(), 4);

        for ch in "sv".chars() {
            overlay.push(ch);
        }
        // "Split vertically" matches 's' at start + 'v' at word boundary.
        assert_eq!(
            overlay.selected_item().map(|item| item.title.as_str()),
            Some("Split vertically")
        );
    }

    #[test]
    fn selection_navigation_clamps_and_updates_scroll_window() {
        let items: Vec<PaletteItem> = (0..20)
            .map(|i| PaletteItem {
                kind: PaletteKind::SelectTheme(format!("theme-{i}")),
                category: "Theme",
                title: format!("theme-{i}"),
                subtitle: String::new(),
                shortcut: String::new(),
            })
            .collect();
        let mut overlay = PaletteOverlay::new(items);
        overlay.move_selection(15, 12);
        assert_eq!(overlay.selected, 15);
        assert_eq!(overlay.scroll, 4);

        overlay.move_selection(100, 12);
        assert_eq!(overlay.selected, 19);
        assert_eq!(overlay.scroll, 8);

        overlay.move_selection(-15, 12);
        assert_eq!(overlay.selected, 4);
        assert_eq!(overlay.scroll, 4);

        overlay.move_selection(-50, 12);
        assert_eq!(overlay.selected, 0);
        assert_eq!(overlay.scroll, 0);
    }

    #[test]
    fn non_matching_query_produces_empty_results_cleanly() {
        let mut overlay = PaletteOverlay::new(sample_items());
        for ch in "zzzzzz".chars() {
            overlay.push(ch);
        }
        assert!(overlay.filtered.is_empty());
        assert!(overlay.selected_item().is_none());
        overlay.move_selection(1, 12);
        assert_eq!(overlay.selected, 0);
        overlay.pop();
        assert!(overlay.filtered.is_empty());
    }
}
