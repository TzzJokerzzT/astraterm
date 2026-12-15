//! Keyboard-driven quick hints for opening URLs, copying/pasting paths and hashes.
//!
//! Scans the visible [`Snapshot`] for `OSC 8` hyperlinks, web URLs, filesystem
//! paths (with optional `:line[:col]`), and git commit hashes, deduplicates
//! overlapping spans by priority, and assigns prefix-free home-row labels.

use astraterm_core::PaneId;
use astraterm_platform::linux::{is_safe_file_uri, is_safe_url};
use astraterm_terminal::Snapshot;

const LABEL_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

/// Classification of a detected screen hint, ordered by priority when spans overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintKind {
    Osc8,
    Url,
    Path,
    Hash,
}

impl HintKind {
    const fn priority(self) -> u8 {
        match self {
            HintKind::Osc8 => 4,
            HintKind::Url => 3,
            HintKind::Path => 2,
            HintKind::Hash => 1,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            HintKind::Osc8 | HintKind::Url => "url",
            HintKind::Path => "path",
            HintKind::Hash => "hash",
        }
    }
}

/// A single actionable hint on the visible terminal screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintMatch {
    pub label: String,
    pub row: usize,
    pub col: usize,
    pub len: usize,
    pub text: String,
    pub kind: HintKind,
}

/// Interactive overlay state while Quick Hints is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintsOverlay {
    pub pane: PaneId,
    pub hints: Vec<HintMatch>,
    pub typed: String,
    /// When `true`, matching inserts the hint text into the focused PTY instead
    /// of opening a URL or copying a path/hash to the clipboard.
    pub paste_mode: bool,
}

/// Result of pressing one character or control key inside Quick Hints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HintStep {
    Pending,
    Cancelled,
    Matched { hint: HintMatch, force_paste: bool },
    ToggledMode,
}

impl HintsOverlay {
    pub fn new(pane: PaneId, hints: Vec<HintMatch>) -> Self {
        Self {
            pane,
            hints,
            typed: String::new(),
            paste_mode: false,
        }
    }

    pub fn toggle_mode(&mut self) -> HintStep {
        self.paste_mode = !self.paste_mode;
        HintStep::ToggledMode
    }

    pub fn pop_char(&mut self) {
        self.typed.pop();
    }

    /// Consumes a typed label character (`shift` forces pasting into the PTY).
    pub fn step_char(&mut self, ch: char, shift: bool) -> HintStep {
        let lower = ch.to_ascii_lowercase();
        if !LABEL_ALPHABET.contains(&(lower as u8)) {
            return HintStep::Pending;
        }
        self.typed.push(lower);
        if let Some(matched) = self
            .hints
            .iter()
            .find(|hint| hint.label == self.typed)
            .cloned()
        {
            return HintStep::Matched {
                hint: matched,
                force_paste: shift,
            };
        }
        let still_possible = self
            .hints
            .iter()
            .any(|hint| hint.label.starts_with(&self.typed));
        if still_possible {
            HintStep::Pending
        } else {
            self.typed.clear();
            HintStep::Cancelled
        }
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    row: usize,
    col: usize,
    len: usize,
    text: String,
    kind: HintKind,
}

/// Scans the visible rows of `snapshot` for actionable targets and assigns labels.
pub fn scan_snapshot(snapshot: &Snapshot) -> Vec<HintMatch> {
    let mut all: Vec<Candidate> = Vec::new();
    for (row, line) in snapshot.lines.iter().enumerate() {
        let mut row_candidates = Vec::new();
        scan_osc8_runs(row, &line.cells, &mut row_candidates);
        scan_text_tokens(row, &line.text(), &mut row_candidates);
        dedup_row_candidates(&mut row_candidates);
        all.extend(row_candidates);
    }

    let max_hints = LABEL_ALPHABET.len() * LABEL_ALPHABET.len();
    if all.len() > max_hints {
        all.truncate(max_hints);
    }
    let labels = generate_labels(all.len());
    all.into_iter()
        .zip(labels)
        .map(|(candidate, label)| HintMatch {
            label,
            row: candidate.row,
            col: candidate.col,
            len: candidate.len,
            text: candidate.text,
            kind: candidate.kind,
        })
        .collect()
}

fn scan_osc8_runs(
    row: usize,
    cells: &[astraterm_terminal::CellSnapshot],
    out: &mut Vec<Candidate>,
) {
    let mut idx = 0usize;
    while idx < cells.len() {
        let Some(uri) = cells[idx].hyperlink() else {
            idx += 1;
            continue;
        };
        let start = idx;
        while idx < cells.len() && cells[idx].hyperlink() == Some(uri) {
            idx += 1;
        }
        if is_safe_url(uri) || is_safe_file_uri(uri) {
            out.push(Candidate {
                row,
                col: start,
                len: idx - start,
                text: uri.to_owned(),
                kind: HintKind::Osc8,
            });
        }
    }
}

fn scan_text_tokens(row: usize, line: &str, out: &mut Vec<Candidate>) {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        let start = index;
        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }
        let Some((trimmed_start, trimmed_end)) = trim_wrappers(&chars, start, index) else {
            continue;
        };
        let token: String = chars[trimmed_start..trimmed_end].iter().collect();
        let kind = if is_web_url(&token) {
            Some(HintKind::Url)
        } else if is_likely_path(&token) {
            Some(HintKind::Path)
        } else if is_git_hash(&token) {
            Some(HintKind::Hash)
        } else {
            None
        };
        if let Some(kind) = kind {
            out.push(Candidate {
                row,
                col: trimmed_start,
                len: trimmed_end - trimmed_start,
                text: token,
                kind,
            });
        }
    }
}

fn trim_wrappers(chars: &[char], mut start: usize, mut end: usize) -> Option<(usize, usize)> {
    while start < end && matches!(chars[start], '(' | '[' | '<' | '{' | '\'' | '"' | '`') {
        start += 1;
    }
    while start < end
        && matches!(
            chars[end - 1],
            ')' | ']' | '>' | '}' | '\'' | '"' | '`' | '.' | ',' | ';'
        )
    {
        end -= 1;
    }
    // Strip a trailing `:` only when not followed by a line number (the token before
    // this loop already stripped `:`, wait - check if it ends with ':' directly).
    if start < end && chars[end - 1] == ':' {
        end -= 1;
    }
    (start < end).then_some((start, end))
}

fn is_web_url(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")) && is_safe_url(token)
}

fn is_likely_path(token: &str) -> bool {
    if token.len() < 3 || token.contains("://") || !token.contains('/') {
        return false;
    }
    if token.starts_with("mailto:") {
        return false;
    }
    let valid_chars = token.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '/' | '.' | '-' | '_' | ':' | '~' | '+' | '@' | '=' | ','
            )
    });
    if !valid_chars {
        return false;
    }
    let trimmed = token.trim_matches('/');
    !trimmed.is_empty()
}

fn is_git_hash(token: &str) -> bool {
    if !(7..=40).contains(&token.len()) {
        return false;
    }
    let mut has_digit = false;
    let mut has_hex_letter = false;
    for ch in token.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ('a'..='f').contains(&ch) {
            has_hex_letter = true;
        } else {
            return false;
        }
    }
    has_digit && has_hex_letter
}

fn dedup_row_candidates(candidates: &mut Vec<Candidate>) {
    candidates.sort_by(|a, b| {
        a.col
            .cmp(&b.col)
            .then_with(|| b.kind.priority().cmp(&a.kind.priority()))
            .then_with(|| b.len.cmp(&a.len))
    });

    let mut kept: Vec<Candidate> = Vec::with_capacity(candidates.len());
    for cand in candidates.drain(..) {
        let cand_end = cand.col + cand.len;
        if let Some(prev) = kept.last_mut() {
            let prev_end = prev.col + prev.len;
            if cand.col < prev_end && cand_end > prev.col {
                if cand.kind.priority() > prev.kind.priority() {
                    *prev = cand;
                }
                continue;
            }
        }
        kept.push(cand);
    }
    *candidates = kept;
}

/// Generates `count` prefix-free labels from [`LABEL_ALPHABET`].
///
/// Up to `K` items get 1-character labels; above `K`, suffix prefix characters are
/// reserved for 2-character codes so no 1-character label is ever a prefix of a
/// 2-character label.
pub fn generate_labels(count: usize) -> Vec<String> {
    let k = LABEL_ALPHABET.len();
    if count <= k {
        return LABEL_ALPHABET[..count]
            .iter()
            .map(|b| (*b as char).to_string())
            .collect();
    }
    let prefix_chars = (count - k).div_ceil(k - 1).min(k);
    let single_count = k - prefix_chars;
    let mut labels = Vec::with_capacity(count);
    for &b in &LABEL_ALPHABET[..single_count] {
        labels.push((b as char).to_string());
    }
    'outer: for &first in &LABEL_ALPHABET[single_count..k] {
        for &second in LABEL_ALPHABET {
            labels.push(format!("{}{}", first as char, second as char));
            if labels.len() == count {
                break 'outer;
            }
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use astraterm_terminal::TerminalEngine;
    use astraterm_terminal::engine::EngineOptions;

    fn snapshot_of(text: &str, cols: u16, rows: u16) -> Snapshot {
        let mut engine = TerminalEngine::new(EngineOptions {
            cols,
            rows,
            ..Default::default()
        });
        engine.process(text.as_bytes());
        engine.snapshot()
    }

    #[test]
    fn detects_osc8_urls_paths_and_git_hashes_with_priority_dedup() {
        let snap = snapshot_of(
            "\x1b]8;;https://example.org/osc8\x07https://visible.invalid\x1b]8;;\x07\r\n\
             see (https://astraterm.dev/docs), crates/app/src/ui.rs:42 and a1b2c3d\r\n\
             skip 1234567 deadbeef",
            100,
            4,
        );
        let hints = scan_snapshot(&snap);
        assert_eq!(hints.len(), 4, "got hints: {hints:?}");

        assert_eq!(hints[0].kind, HintKind::Osc8);
        assert_eq!(hints[0].text, "https://example.org/osc8");

        assert_eq!(hints[1].kind, HintKind::Url);
        assert_eq!(hints[1].text, "https://astraterm.dev/docs");

        assert_eq!(hints[2].kind, HintKind::Path);
        assert_eq!(hints[2].text, "crates/app/src/ui.rs:42");

        assert_eq!(hints[3].kind, HintKind::Hash);
        assert_eq!(hints[3].text, "a1b2c3d");
    }

    #[test]
    fn scans_local_file_osc8_hyperlinks() {
        let snap = snapshot_of(
            "\x1b]8;;file:///tmp/example.txt\x1b\\example.txt\x1b]8;;\x1b\\",
            80,
            2,
        );
        let hints = scan_snapshot(&snap);
        assert!(
            hints
                .iter()
                .any(|h| h.kind == HintKind::Osc8 && h.text == "file:///tmp/example.txt"),
            "expected local file OSC 8 hint, got {hints:?}"
        );
    }

    #[test]
    fn prefix_free_labels_work_beyond_alphabet_size() {
        let labels = generate_labels(40);
        assert_eq!(labels.len(), 40);
        for (i, a) in labels.iter().enumerate() {
            for (j, b) in labels.iter().enumerate() {
                if i != j {
                    assert!(!b.starts_with(a), "label `{a}` is a prefix of `{b}`");
                }
            }
        }
    }

    #[test]
    fn overlay_typing_resolves_two_char_labels_and_paste_modifier() {
        let hints = vec![
            HintMatch {
                label: "a".to_owned(),
                row: 0,
                col: 0,
                len: 10,
                text: "https://one.dev".to_owned(),
                kind: HintKind::Url,
            },
            HintMatch {
                label: "ba".to_owned(),
                row: 1,
                col: 0,
                len: 8,
                text: "src/a.rs".to_owned(),
                kind: HintKind::Path,
            },
        ];
        let mut overlay = HintsOverlay::new(PaneId::from_raw(1), hints);
        assert_eq!(overlay.step_char('b', false), HintStep::Pending);
        assert_eq!(
            overlay.step_char('a', true),
            HintStep::Matched {
                hint: HintMatch {
                    label: "ba".to_owned(),
                    row: 1,
                    col: 0,
                    len: 8,
                    text: "src/a.rs".to_owned(),
                    kind: HintKind::Path,
                },
                force_paste: true,
            }
        );

        let mut overlay2 = HintsOverlay::new(PaneId::from_raw(1), Vec::new());
        assert_eq!(overlay2.toggle_mode(), HintStep::ToggledMode);
        assert!(overlay2.paste_mode);
        assert_eq!(overlay2.step_char('z', false), HintStep::Cancelled);
    }
}
