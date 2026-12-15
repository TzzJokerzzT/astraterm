//! Floating keyboard-shortcuts reference and live chord editor model.
//!
//! Pure data and state transitions live here so filtering, conflict detection,
//! recording confirmation and unbinding can be tested without a GUI window.

use std::collections::BTreeMap;

use astraterm_config::keys::{ActionId, Chord, default_keybindings, parse_chord_list};

/// Default visible rows when the window height has not been applied yet.
pub const VISIBLE_ROWS: usize = 12;

const CATEGORY_ORDER: [&str; 4] = ["Tabs", "Panes & Splits", "Search & Copy", "Window & Tools"];

/// One configurable keyboard shortcut displayed in the shortcuts overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutRow {
    pub action: ActionId,
    pub category: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// Active binding text, or empty string when unbound.
    pub current_chord: String,
    pub default_chord: String,
    pub is_custom: bool,
}

/// Interaction mode of the shortcuts overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutsMode {
    Browse,
    Recording {
        action: ActionId,
        pending_conflict: Option<(Chord, ActionId)>,
    },
}

/// Persisted change requested by the shortcuts overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutsMutation {
    SetBinding {
        action: ActionId,
        chord: String,
        unbind_conflict: Option<ActionId>,
    },
    Unbind {
        action: ActionId,
    },
    ResetAction {
        action: ActionId,
    },
    ResetAll,
}

/// Interactive state for the floating keyboard shortcuts overlay.
#[derive(Clone, Debug)]
pub struct ShortcutsOverlay {
    pub query: String,
    pub rows: Vec<ShortcutRow>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    pub visible_rows: usize,
    pub mode: ShortcutsMode,
    /// `(message, is_warning)` shown below the filter bar.
    pub notice: Option<(String, bool)>,
}

impl ShortcutsOverlay {
    /// Creates an overlay seeded from the active `current_keys` table.
    pub fn new(current_keys: &BTreeMap<String, String>) -> Self {
        let defaults = default_keybindings();
        let mut rows = Vec::with_capacity(ActionId::ALL.len());
        for category in CATEGORY_ORDER {
            for action in ActionId::ALL {
                if action.category() != category {
                    continue;
                }
                let default_chord = defaults.get(action.as_str()).cloned().unwrap_or_default();
                let current_chord = read_chord(current_keys, action);
                let is_custom = current_chord != default_chord;
                rows.push(ShortcutRow {
                    action,
                    category,
                    label: action.label(),
                    description: action.description(),
                    current_chord,
                    default_chord,
                    is_custom,
                });
            }
        }
        let filtered = (0..rows.len()).collect();
        Self {
            query: String::new(),
            rows,
            filtered,
            selected: 0,
            scroll: 0,
            visible_rows: VISIBLE_ROWS,
            mode: ShortcutsMode::Browse,
            notice: None,
        }
    }

    pub fn set_visible_rows(&mut self, rows: usize) {
        self.visible_rows = rows.max(4);
        self.ensure_selected_visible();
    }

    /// Refreshes active bindings from `current_keys` without losing filter or cursor.
    pub fn sync_keys(&mut self, current_keys: &BTreeMap<String, String>) {
        for row in &mut self.rows {
            row.current_chord = read_chord(current_keys, row.action);
            row.is_custom = row.current_chord != row.default_chord;
        }
        if !self.query.trim().is_empty() {
            let previous_action = self.selected_row().map(|row| row.action);
            self.refilter();
            if let Some(action) = previous_action
                && let Some(pos) = self
                    .filtered
                    .iter()
                    .position(|&idx| self.rows[idx].action == action)
            {
                self.selected = pos;
                self.ensure_selected_visible();
            }
        }
    }

    pub fn push_filter(&mut self, ch: char) {
        if self.query.chars().count() < 120 {
            self.query.push(ch);
            self.refilter();
        }
    }

    pub fn pop_filter(&mut self) {
        if self.query.pop().is_some() {
            self.refilter();
        }
    }

    pub fn clear_filter(&mut self) {
        if !self.query.is_empty() {
            self.query.clear();
            self.refilter();
        }
    }

    pub fn refilter(&mut self) {
        let tokens: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            self.filtered = (0..self.rows.len()).collect();
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        self.filtered = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row_matches_tokens(row, &tokens))
            .map(|(index, _)| index)
            .collect();
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn move_selection(&mut self, delta: i32, visible_rows: usize) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = self.filtered.len() - 1;
        self.selected = if delta < 0 {
            self.selected.saturating_sub((-delta) as usize)
        } else {
            self.selected.saturating_add(delta as usize).min(max_index)
        };
        self.visible_rows = visible_rows.max(1);
        self.ensure_selected_visible();
    }

    pub fn jump_top(&mut self) {
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn jump_bottom(&mut self) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
        } else {
            self.selected = self.filtered.len() - 1;
            self.ensure_selected_visible();
        }
    }

    fn ensure_selected_visible(&mut self) {
        let window = self.visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + window {
            self.scroll = self.selected + 1 - window;
        }
    }

    pub fn selected_row(&self) -> Option<&ShortcutRow> {
        let index = *self.filtered.get(self.selected)?;
        self.rows.get(index)
    }

    pub fn start_recording(&mut self) -> bool {
        let Some(row) = self.selected_row() else {
            return false;
        };
        self.mode = ShortcutsMode::Recording {
            action: row.action,
            pending_conflict: None,
        };
        self.notice = None;
        true
    }

    pub fn cancel_recording(&mut self) {
        self.mode = ShortcutsMode::Browse;
        self.notice = None;
    }

    /// Finds another action already bound to `chord`.
    pub fn find_conflict(&self, target: ActionId, chord: &Chord) -> Option<ActionId> {
        for row in &self.rows {
            if row.action == target || row.current_chord.is_empty() {
                continue;
            }
            if let Ok(chords) = parse_chord_list(&row.current_chord)
                && chords.contains(chord)
            {
                return Some(row.action);
            }
        }
        None
    }

    /// Handles one captured `chord` while in `Recording` mode.
    ///
    /// Returns `Some(ShortcutsMutation::SetBinding { .. })` when ready to commit,
    /// or `None` when a first conflict needs a second confirmation press.
    pub fn record_chord(&mut self, chord: Chord) -> Option<ShortcutsMutation> {
        let ShortcutsMode::Recording {
            action,
            pending_conflict,
        } = self.mode.clone()
        else {
            return None;
        };

        if let Some(conflict) = self.find_conflict(action, &chord) {
            if pending_conflict == Some((chord, conflict)) {
                self.mode = ShortcutsMode::Browse;
                self.notice = None;
                return Some(ShortcutsMutation::SetBinding {
                    action,
                    chord: chord.to_string(),
                    unbind_conflict: Some(conflict),
                });
            }
            self.mode = ShortcutsMode::Recording {
                action,
                pending_conflict: Some((chord, conflict)),
            };
            self.notice = Some((
                format!(
                    "Conflict: `{chord}` is used by `{}`. Press `{chord}` again to reassign, or Esc to cancel.",
                    conflict.label()
                ),
                true,
            ));
            return None;
        }

        self.mode = ShortcutsMode::Browse;
        self.notice = None;
        Some(ShortcutsMutation::SetBinding {
            action,
            chord: chord.to_string(),
            unbind_conflict: None,
        })
    }
}

fn read_chord(current_keys: &BTreeMap<String, String>, action: ActionId) -> String {
    match current_keys.get(action.as_str()) {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                String::new()
            } else {
                raw.clone()
            }
        }
        None => String::new(),
    }
}

fn row_matches_tokens(row: &ShortcutRow, tokens: &[String]) -> bool {
    let haystack = format!(
        "{} {} {} {} {}",
        row.category.to_lowercase(),
        row.label.to_lowercase(),
        row.action.as_str().to_lowercase(),
        row.description.to_lowercase(),
        row.current_chord.to_lowercase(),
    );
    tokens.iter().all(|token| haystack.contains(token.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_action_grouped_by_category_and_tracks_custom_bindings() {
        let mut keys = default_keybindings();
        keys.insert("new-tab".to_owned(), "ctrl+t".to_owned());
        keys.remove("rename-tab");

        let overlay = ShortcutsOverlay::new(&keys);
        assert_eq!(overlay.rows.len(), ActionId::ALL.len());
        assert_eq!(overlay.filtered.len(), ActionId::ALL.len());

        let new_tab = overlay
            .rows
            .iter()
            .find(|row| row.action == ActionId::NewTab)
            .unwrap();
        assert_eq!(new_tab.current_chord, "ctrl+t");
        assert!(new_tab.is_custom);
        assert_eq!(new_tab.category, "Tabs");

        let rename_tab = overlay
            .rows
            .iter()
            .find(|row| row.action == ActionId::RenameTab)
            .unwrap();
        assert_eq!(rename_tab.current_chord, "");
        assert!(rename_tab.is_custom);
    }

    #[test]
    fn filters_across_label_description_category_and_chord() {
        let keys = default_keybindings();
        let mut overlay = ShortcutsOverlay::new(&keys);

        for ch in "regex".chars() {
            overlay.push_filter(ch);
        }
        assert!(
            overlay
                .filtered
                .iter()
                .any(|&idx| overlay.rows[idx].action == ActionId::Search),
            "description search should match Search action"
        );

        overlay.clear_filter();
        for ch in "ctrl+alt+k".chars() {
            overlay.push_filter(ch);
        }
        assert_eq!(overlay.filtered.len(), 1);
        assert_eq!(
            overlay.selected_row().map(|row| row.action),
            Some(ActionId::KeyboardShortcuts)
        );
    }

    #[test]
    fn recording_chord_detects_conflicts_and_confirms_on_second_press() {
        let keys = default_keybindings();
        let mut overlay = ShortcutsOverlay::new(&keys);
        assert!(overlay.start_recording());
        let recorded_action = overlay.selected_row().unwrap().action;

        // Free chord commits immediately.
        let free: Chord = "ctrl+alt+z".parse().unwrap();
        assert_eq!(
            overlay.record_chord(free),
            Some(ShortcutsMutation::SetBinding {
                action: recorded_action,
                chord: "ctrl+alt+z".to_owned(),
                unbind_conflict: None,
            })
        );
        assert_eq!(overlay.mode, ShortcutsMode::Browse);

        // Conflicting chord warns first, then reassigns on second press.
        assert!(overlay.start_recording());
        let taken: Chord = "ctrl+shift+c".parse().unwrap();
        assert_eq!(overlay.record_chord(taken), None);
        assert!(overlay.notice.as_ref().is_some_and(|(_, warn)| *warn));
        assert_eq!(
            overlay.record_chord(taken),
            Some(ShortcutsMutation::SetBinding {
                action: recorded_action,
                chord: "ctrl+shift+c".to_owned(),
                unbind_conflict: Some(ActionId::Copy),
            })
        );
        assert_eq!(overlay.mode, ShortcutsMode::Browse);
        assert!(overlay.notice.is_none());
    }

    #[test]
    fn sync_keys_keeps_active_selection_and_updates_custom_state() {
        let mut keys = default_keybindings();
        let mut overlay = ShortcutsOverlay::new(&keys);
        for ch in "copy".chars() {
            overlay.push_filter(ch);
        }
        let target_idx = overlay
            .filtered
            .iter()
            .position(|&idx| overlay.rows[idx].action == ActionId::Copy)
            .unwrap();
        overlay.selected = target_idx;

        keys.insert("copy".to_owned(), "ctrl+alt+c".to_owned());
        overlay.sync_keys(&keys);
        let row = overlay.selected_row().unwrap();
        assert_eq!(row.action, ActionId::Copy);
        assert_eq!(row.current_chord, "ctrl+alt+c");
        assert!(row.is_custom);
    }
}
