//! Named workspaces / sessions persistence and overlay model.
//!
//! Stores multi-window [`WorkspaceSnapshot`] files as `<name>.toml` under
//! `$XDG_STATE_HOME/astraterm/workspaces/` so users can keep separate terminal
//! layouts per project and switch between them at runtime.

use std::path::Path;

use astraterm_config::writer::write_atomic;
use astraterm_workspace::snapshot::WorkspaceSnapshot;

/// Default visible rows when window height is not yet set.
pub const VISIBLE_ROWS: usize = 10;

/// Metadata summary of one saved workspace on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedWorkspace {
    pub name: String,
    pub windows: usize,
    pub tabs: usize,
    pub panes: usize,
    pub active: bool,
}

/// Interaction mode of the workspaces overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspacesMode {
    Browse,
    SavePrompt { buffer: String },
}

/// Interactive state for the floating named-workspaces switcher and manager.
#[derive(Clone, Debug)]
pub struct WorkspacesOverlay {
    pub active: Option<String>,
    pub query: String,
    pub items: Vec<SavedWorkspace>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    pub visible_rows: usize,
    pub mode: WorkspacesMode,
    pub notice: Option<(String, bool)>,
}

impl WorkspacesOverlay {
    pub fn new(active: Option<String>, items: Vec<SavedWorkspace>) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            active,
            query: String::new(),
            items,
            filtered,
            selected: 0,
            scroll: 0,
            visible_rows: VISIBLE_ROWS,
            mode: WorkspacesMode::Browse,
            notice: None,
        }
    }

    pub fn set_visible_rows(&mut self, rows: usize) {
        self.visible_rows = rows.max(4);
        self.ensure_selected_visible();
    }

    pub fn refresh(&mut self, active: Option<String>, items: Vec<SavedWorkspace>) {
        let previous = self.selected_workspace().map(|ws| ws.name.clone());
        self.active = active;
        self.items = items;
        self.refilter();
        if let Some(name) = previous
            && let Some(pos) = self
                .filtered
                .iter()
                .position(|&idx| self.items[idx].name == name)
        {
            self.selected = pos;
            self.ensure_selected_visible();
        }
    }

    pub fn push_filter(&mut self, ch: char) {
        if self.query.chars().count() < 64 {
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
        let needle = self.query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            self.filtered = (0..self.items.len()).collect();
        } else {
            self.filtered = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.name.to_ascii_lowercase().contains(&needle))
                .map(|(idx, _)| idx)
                .collect();
        }
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn move_selection(&mut self, delta: i32) {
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
        self.ensure_selected_visible();
    }

    fn ensure_selected_visible(&mut self) {
        let window = self.visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + window {
            self.scroll = self.selected + 1 - window;
        }
    }

    pub fn selected_workspace(&self) -> Option<&SavedWorkspace> {
        let idx = *self.filtered.get(self.selected)?;
        self.items.get(idx)
    }

    pub fn start_save_prompt(&mut self) {
        let seed = self.active.clone().unwrap_or_default();
        self.mode = WorkspacesMode::SavePrompt { buffer: seed };
        self.notice = None;
    }

    pub fn cancel_save_prompt(&mut self) {
        self.mode = WorkspacesMode::Browse;
        self.notice = None;
    }
}

/// Validates a workspace identifier for safe filename mapping.
///
/// Accepts 1..=64 ASCII `[a-zA-Z0-9._-]` characters and refuses `.`, `..`, or path
/// separators so a workspace name can never escape the workspaces directory.
pub fn sanitize_workspace_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("workspace name cannot be empty".to_owned());
    }
    if trimmed.len() > 64 {
        return Err("workspace name must be at most 64 characters".to_owned());
    }
    if trimmed == "." || trimmed == ".." {
        return Err(format!("invalid workspace name `{trimmed}`"));
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err("workspace names may use only letters, digits, `.`, `_` and `-`".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Lists all valid named workspace files inside `dir`, sorted alphabetically.
pub fn list_workspaces(dir: &Path, active: Option<&str>) -> Vec<SavedWorkspace> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(name) = sanitize_workspace_name(stem) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(snapshot) = toml::from_str::<WorkspaceSnapshot>(&text) else {
            continue;
        };
        let windows = snapshot.windows.len();
        let tabs: usize = snapshot.windows.iter().map(|win| win.tabs.len()).sum();
        let panes: usize = snapshot
            .windows
            .iter()
            .flat_map(|win| &win.tabs)
            .map(|tab| count_panes(&tab.layout))
            .sum();
        list.push(SavedWorkspace {
            active: active == Some(name.as_str()),
            name,
            windows,
            tabs,
            panes,
        });
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// Atomically persists `snapshot` under `dir/<name>.toml`.
pub fn save_named_workspace(
    dir: &Path,
    name: &str,
    snapshot: &WorkspaceSnapshot,
) -> Result<String, String> {
    let clean = sanitize_workspace_name(name)?;
    let path = dir.join(format!("{clean}.toml"));
    let text = toml::to_string_pretty(snapshot)
        .map_err(|error| format!("could not serialize workspace: {error}"))?;
    write_atomic(&path, &text).map_err(|error| error.to_string())?;
    Ok(clean)
}

/// Reads and parses `dir/<name>.toml`, failing when empty or invalid.
pub fn load_named_workspace(dir: &Path, name: &str) -> Result<WorkspaceSnapshot, String> {
    let clean = sanitize_workspace_name(name)?;
    let path = dir.join(format!("{clean}.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("workspace `{clean}` could not be read: {error}"))?;
    let snapshot = toml::from_str::<WorkspaceSnapshot>(&text)
        .map_err(|error| format!("workspace `{clean}` is invalid: {error}"))?;
    if snapshot.windows.is_empty() {
        return Err(format!("workspace `{clean}` contains no windows"));
    }
    Ok(snapshot)
}

/// Removes `dir/<name>.toml`.
pub fn delete_named_workspace(dir: &Path, name: &str) -> Result<(), String> {
    let clean = sanitize_workspace_name(name)?;
    let path = dir.join(format!("{clean}.toml"));
    std::fs::remove_file(&path)
        .map_err(|error| format!("could not delete workspace `{clean}`: {error}"))
}

fn count_panes(node: &astraterm_workspace::snapshot::NodeSnapshot) -> usize {
    match node {
        astraterm_workspace::snapshot::NodeSnapshot::Pane(_) => 1,
        astraterm_workspace::snapshot::NodeSnapshot::Split { first, second, .. } => {
            count_panes(first) + count_panes(second)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astraterm_workspace::snapshot::{
        NodeSnapshot, PaneMeta, SNAPSHOT_VERSION, TabSnapshot, WindowSnapshot,
    };

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "astraterm-ws-test-{label}-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_snapshot() -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            version: SNAPSHOT_VERSION,
            active_workspace: None,
            windows: vec![WindowSnapshot {
                width: 1280,
                height: 800,
                maximized: false,
                tabs: vec![TabSnapshot {
                    title: "backend".to_owned(),
                    layout: NodeSnapshot::Split {
                        axis: "vertical".to_owned(),
                        ratio: 0.5,
                        first: Box::new(NodeSnapshot::Pane(PaneMeta::default())),
                        second: Box::new(NodeSnapshot::Pane(PaneMeta::default())),
                    },
                    active_pane: 0,
                }],
                active_tab: 0,
            }],
        }
    }

    #[test]
    fn sanitize_rejects_traversal_empty_and_invalid_chars() {
        assert!(sanitize_workspace_name("").is_err());
        assert!(sanitize_workspace_name("   ").is_err());
        assert!(sanitize_workspace_name(".").is_err());
        assert!(sanitize_workspace_name("..").is_err());
        assert!(sanitize_workspace_name("../evil").is_err());
        assert!(sanitize_workspace_name("a/b").is_err());
        assert!(sanitize_workspace_name("bad name").is_err());
        assert_eq!(
            sanitize_workspace_name("  work-1.dev ").unwrap(),
            "work-1.dev"
        );
    }

    #[test]
    fn save_list_load_and_delete_round_trip() {
        let dir = TestDir::new("roundtrip");
        let snap = sample_snapshot();
        assert_eq!(
            save_named_workspace(dir.path(), "backend", &snap).unwrap(),
            "backend"
        );
        assert_eq!(
            save_named_workspace(dir.path(), "alpha", &snap).unwrap(),
            "alpha"
        );

        let listed = list_workspaces(dir.path(), Some("backend"));
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "alpha");
        assert!(!listed[0].active);
        assert_eq!(listed[1].name, "backend");
        assert!(listed[1].active);
        assert_eq!(listed[1].windows, 1);
        assert_eq!(listed[1].tabs, 1);

        let loaded = load_named_workspace(dir.path(), "backend").unwrap();
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.windows[0].tabs[0].title, "backend");

        delete_named_workspace(dir.path(), "alpha").unwrap();
        assert_eq!(list_workspaces(dir.path(), None).len(), 1);
    }

    #[test]
    fn overlay_filters_and_toggles_save_prompt() {
        let items = vec![
            SavedWorkspace {
                name: "alpha".to_owned(),
                windows: 1,
                tabs: 2,
                panes: 3,
                active: true,
            },
            SavedWorkspace {
                name: "infra".to_owned(),
                windows: 2,
                tabs: 4,
                panes: 6,
                active: false,
            },
        ];
        let mut overlay = WorkspacesOverlay::new(Some("alpha".to_owned()), items);
        assert_eq!(overlay.filtered.len(), 2);
        overlay.push_filter('i');
        assert_eq!(overlay.filtered, vec![1]);
        assert_eq!(
            overlay.selected_workspace().map(|ws| ws.name.as_str()),
            Some("infra")
        );
        overlay.start_save_prompt();
        assert_eq!(
            overlay.mode,
            WorkspacesMode::SavePrompt {
                buffer: "alpha".to_owned()
            }
        );
        overlay.cancel_save_prompt();
        assert_eq!(overlay.mode, WorkspacesMode::Browse);
    }
}
