//! Keyboard-driven vi-style copy mode over the terminal scrollback buffer.
//!
//! Operates directly against [`TerminalEngine`] using buffer coordinates so
//! navigation and visual selection (`v` char, `V` line, `Ctrl+V` block) work
//! identically across visible rows and scrollback history without a mouse.

use astraterm_core::PaneId;
use astraterm_terminal::search::{self, SearchDirection, SearchState};
use astraterm_terminal::{SelectionKind, TerminalEngine};

/// Active visual selection mode inside copy mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopySelectionMode {
    None,
    Char,
    Line,
    Block,
}

impl CopySelectionMode {
    pub const fn badge(self) -> &'static str {
        match self {
            CopySelectionMode::None => "COPY",
            CopySelectionMode::Char => "VISUAL",
            CopySelectionMode::Line => "VISUAL LINE",
            CopySelectionMode::Block => "VISUAL BLOCK",
        }
    }
}

/// Logical key inputs understood by copy mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyKey {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
    HalfPageUp,
    HalfPageDown,
    ToggleBlock,
    Enter,
    Backspace,
    Escape,
    Char(char),
}

/// Result of handling one key event inside copy mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyModeOutcome {
    Stay,
    CopyAndExit(String),
    Exit,
}

/// Interactive state of copy mode for one pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyModeState {
    pub pane: PaneId,
    pub line: i32,
    pub col: usize,
    pub anchor: Option<(i32, usize)>,
    pub mode: CopySelectionMode,
    pub pending_g: bool,
    pub inline_search: Option<String>,
    pub search_forward: bool,
    pub last_search: String,
}

/// Enters copy mode anchored at the pane cursor's current buffer coordinate.
pub fn enter(pane: PaneId, engine: &TerminalEngine) -> CopyModeState {
    let point = engine.cursor_point();
    let (top, bottom) = engine.line_range();
    let max_col = engine.size().0.saturating_sub(1) as usize;
    CopyModeState {
        pane,
        line: point.line.0.clamp(top, bottom),
        col: point.column.0.min(max_col),
        anchor: None,
        mode: CopySelectionMode::None,
        pending_g: false,
        inline_search: None,
        search_forward: true,
        last_search: String::new(),
    }
}

/// Applies one key to `state` and `engine`.
pub fn handle_key(
    state: &mut CopyModeState,
    engine: &mut TerminalEngine,
    key: CopyKey,
) -> CopyModeOutcome {
    if state.inline_search.is_some() {
        return handle_inline_search_key(state, engine, key);
    }

    let was_pending_g = state.pending_g;
    state.pending_g = false;

    let (top, bottom) = engine.line_range();
    let (cols, rows) = engine.size();
    let max_col = cols.saturating_sub(1) as usize;
    let half_page = (rows as i32 / 2).max(1);

    match key {
        CopyKey::Left | CopyKey::Char('h') => {
            state.col = state.col.saturating_sub(1);
        }
        CopyKey::Right | CopyKey::Char('l') => {
            state.col = (state.col + 1).min(max_col);
        }
        CopyKey::Down | CopyKey::Char('j') => {
            state.line = (state.line + 1).min(bottom);
        }
        CopyKey::Up | CopyKey::Char('k') => {
            state.line = (state.line - 1).max(top);
        }
        CopyKey::LineStart | CopyKey::Char('0') => {
            state.col = 0;
        }
        CopyKey::Char('^') => {
            let text = engine.buffer_line_text(state.line);
            state.col = text
                .chars()
                .position(|ch| !ch.is_whitespace())
                .unwrap_or(0)
                .min(max_col);
        }
        CopyKey::LineEnd | CopyKey::Char('$') => {
            let text = engine.buffer_line_text(state.line);
            let len = text.chars().count();
            state.col = len.saturating_sub(1).min(max_col);
        }
        CopyKey::Char('w') => move_word_next(state, engine, bottom, max_col),
        CopyKey::Char('b') => move_word_prev(state, engine, top),
        CopyKey::Char('e') => move_word_end(state, engine, bottom, max_col),
        CopyKey::Char('g') => {
            if was_pending_g {
                state.line = top;
                state.col = 0;
            } else {
                state.pending_g = true;
                return CopyModeOutcome::Stay;
            }
        }
        CopyKey::Char('G') => {
            state.line = bottom;
            state.col = 0;
        }
        CopyKey::Char('H') => {
            let offset = engine.display_offset() as i32;
            state.line = (-offset).clamp(top, bottom);
        }
        CopyKey::Char('M') => {
            let offset = engine.display_offset() as i32;
            state.line = (rows as i32 / 2 - offset).clamp(top, bottom);
        }
        CopyKey::Char('L') => {
            let offset = engine.display_offset() as i32;
            state.line = (rows as i32 - 1 - offset).clamp(top, bottom);
        }
        CopyKey::HalfPageUp => {
            state.line = (state.line - half_page).max(top);
        }
        CopyKey::HalfPageDown => {
            state.line = (state.line + half_page).min(bottom);
        }
        CopyKey::Char('v') | CopyKey::Char(' ') => {
            toggle_visual_mode(state, engine, CopySelectionMode::Char);
            return CopyModeOutcome::Stay;
        }
        CopyKey::Char('V') => {
            toggle_visual_mode(state, engine, CopySelectionMode::Line);
            return CopyModeOutcome::Stay;
        }
        CopyKey::ToggleBlock => {
            toggle_visual_mode(state, engine, CopySelectionMode::Block);
            return CopyModeOutcome::Stay;
        }
        CopyKey::Char('/') => {
            state.inline_search = Some(String::new());
            state.search_forward = true;
            return CopyModeOutcome::Stay;
        }
        CopyKey::Char('?') => {
            state.inline_search = Some(String::new());
            state.search_forward = false;
            return CopyModeOutcome::Stay;
        }
        CopyKey::Char('n') => {
            repeat_search(state, engine, state.search_forward);
        }
        CopyKey::Char('N') => {
            repeat_search(state, engine, !state.search_forward);
        }
        CopyKey::Char('y') | CopyKey::Enter => {
            let text = if state.mode != CopySelectionMode::None {
                engine.selection_text().unwrap_or_default()
            } else {
                engine.buffer_line_text(state.line)
            };
            engine.clear_selection();
            return CopyModeOutcome::CopyAndExit(text);
        }
        CopyKey::Char('q') => {
            engine.clear_selection();
            return CopyModeOutcome::Exit;
        }
        CopyKey::Escape => {
            if state.mode != CopySelectionMode::None {
                state.mode = CopySelectionMode::None;
                state.anchor = None;
                engine.clear_selection();
                return CopyModeOutcome::Stay;
            }
            return CopyModeOutcome::Exit;
        }
        CopyKey::Backspace | CopyKey::Char(_) => return CopyModeOutcome::Stay,
    }

    sync_viewport_and_selection(state, engine);
    CopyModeOutcome::Stay
}

fn handle_inline_search_key(
    state: &mut CopyModeState,
    engine: &mut TerminalEngine,
    key: CopyKey,
) -> CopyModeOutcome {
    match key {
        CopyKey::Escape => {
            state.inline_search = None;
        }
        CopyKey::Backspace => {
            if let Some(buf) = &mut state.inline_search {
                buf.pop();
            }
        }
        CopyKey::Enter => {
            if let Some(query) = state.inline_search.take()
                && !query.is_empty()
            {
                state.last_search = query;
                repeat_search(state, engine, state.search_forward);
                sync_viewport_and_selection(state, engine);
            }
        }
        CopyKey::Char(ch) => {
            if let Some(buf) = &mut state.inline_search
                && buf.chars().count() < 120
            {
                buf.push(ch);
            }
        }
        _ => {}
    }
    CopyModeOutcome::Stay
}

fn toggle_visual_mode(
    state: &mut CopyModeState,
    engine: &mut TerminalEngine,
    target: CopySelectionMode,
) {
    if state.mode == target {
        state.mode = CopySelectionMode::None;
        state.anchor = None;
        engine.clear_selection();
    } else {
        state.mode = target;
        if state.anchor.is_none() {
            state.anchor = Some((state.line, state.col));
        }
        sync_selection(state, engine);
    }
}

fn sync_viewport_and_selection(state: &mut CopyModeState, engine: &mut TerminalEngine) {
    let (top, bottom) = engine.line_range();
    let max_col = engine.size().0.saturating_sub(1) as usize;
    state.line = state.line.clamp(top, bottom);
    state.col = state.col.min(max_col);

    let rows = engine.size().1 as i32;
    let offset = engine.display_offset() as i32;
    let screen_top = -offset;
    let screen_bottom = rows - 1 - offset;
    if state.line < screen_top {
        engine.scroll_display(screen_top - state.line);
    } else if state.line > screen_bottom {
        engine.scroll_display(screen_bottom - state.line);
    }
    sync_selection(state, engine);
}

fn sync_selection(state: &CopyModeState, engine: &mut TerminalEngine) {
    let Some(anchor) = state.anchor else { return };
    let kind = match state.mode {
        CopySelectionMode::None => return,
        CopySelectionMode::Char => SelectionKind::Simple,
        CopySelectionMode::Line => SelectionKind::Lines,
        CopySelectionMode::Block => SelectionKind::Block,
    };
    engine.set_buffer_selection(anchor, (state.line, state.col), kind);
}

fn repeat_search(state: &mut CopyModeState, engine: &TerminalEngine, forward: bool) {
    if state.last_search.is_empty() {
        return;
    }
    let search_state = SearchState {
        query: state.last_search.clone(),
        case_sensitive: false,
        regex: false,
        current: None,
        match_count: 0,
    };
    let from = if forward {
        (state.line, state.col + 1)
    } else {
        (state.line, state.col)
    };
    let direction = if forward {
        SearchDirection::Forward
    } else {
        SearchDirection::Backward
    };
    if let Some(hit) = search::find(engine, &search_state, from, direction) {
        state.line = hit.line;
        state.col = hit.column;
    }
}

fn is_word_char(ch: char) -> bool {
    !ch.is_whitespace()
}

fn move_word_next(state: &mut CopyModeState, engine: &TerminalEngine, bottom: i32, max_col: usize) {
    let mut line = state.line;
    let mut col = state.col;
    let mut chars: Vec<char> = engine.buffer_line_text(line).chars().collect();
    if col < chars.len() && is_word_char(chars[col]) {
        while col < chars.len() && is_word_char(chars[col]) {
            col += 1;
        }
    }
    loop {
        while col < chars.len() && !is_word_char(chars[col]) {
            col += 1;
        }
        if col < chars.len() {
            state.line = line;
            state.col = col.min(max_col);
            return;
        }
        if line >= bottom {
            state.line = bottom;
            state.col = chars.len().saturating_sub(1).min(max_col);
            return;
        }
        line += 1;
        col = 0;
        chars = engine.buffer_line_text(line).chars().collect();
    }
}

fn move_word_prev(state: &mut CopyModeState, engine: &TerminalEngine, top: i32) {
    let mut line = state.line;
    let mut chars: Vec<char> = engine.buffer_line_text(line).chars().collect();
    let mut col = state.col.min(chars.len());
    while col == 0 || !is_word_char(chars[col - 1]) {
        if col > 0 {
            col -= 1;
        } else if line > top {
            line -= 1;
            chars = engine.buffer_line_text(line).chars().collect();
            col = chars.len();
        } else {
            state.line = top;
            state.col = 0;
            return;
        }
    }
    while col > 0 && is_word_char(chars[col - 1]) {
        col -= 1;
    }
    state.line = line;
    state.col = col;
}

fn move_word_end(state: &mut CopyModeState, engine: &TerminalEngine, bottom: i32, max_col: usize) {
    let mut line = state.line;
    let mut col = state.col + 1;
    let mut chars: Vec<char> = engine.buffer_line_text(line).chars().collect();
    loop {
        while col < chars.len() && !is_word_char(chars[col]) {
            col += 1;
        }
        if col < chars.len() {
            while col + 1 < chars.len() && is_word_char(chars[col + 1]) {
                col += 1;
            }
            state.line = line;
            state.col = col.min(max_col);
            return;
        }
        if line >= bottom {
            state.line = bottom;
            state.col = chars.len().saturating_sub(1).min(max_col);
            return;
        }
        line += 1;
        col = 0;
        chars = engine.buffer_line_text(line).chars().collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astraterm_terminal::engine::EngineOptions;

    fn engine_with(text: &str, cols: u16, rows: u16) -> TerminalEngine {
        let mut engine = TerminalEngine::new(EngineOptions {
            cols,
            rows,
            ..Default::default()
        });
        engine.process(text.as_bytes());
        engine
    }

    #[test]
    fn motions_and_visual_selection_copy_text_across_scrollback() {
        let mut content = String::new();
        for i in 0..8 {
            content.push_str(&format!("row-{i} alpha beta\r\n"));
        }
        let mut engine = engine_with(&content, 30, 4);
        let pane = PaneId::from_raw(1);
        let mut state = enter(pane, &engine);

        // `gg` jumps to top of scrollback and auto-scrolls viewport up.
        assert_eq!(
            handle_key(&mut state, &mut engine, CopyKey::Char('g')),
            CopyModeOutcome::Stay
        );
        assert_eq!(
            handle_key(&mut state, &mut engine, CopyKey::Char('g')),
            CopyModeOutcome::Stay
        );
        let (top, bottom) = engine.line_range();
        assert_eq!(state.line, top);
        assert!(
            engine.display_offset() > 0,
            "viewport followed cursor into scrollback"
        );

        // `w` advances to "alpha", `v` + `e` selects "alpha", `y` copies and exits.
        handle_key(&mut state, &mut engine, CopyKey::Char('w'));
        assert_eq!(state.col, 6);
        handle_key(&mut state, &mut engine, CopyKey::Char('v'));
        assert_eq!(state.mode, CopySelectionMode::Char);
        handle_key(&mut state, &mut engine, CopyKey::Char('e'));
        assert_eq!(state.col, 10);
        let out = handle_key(&mut state, &mut engine, CopyKey::Char('y'));
        assert_eq!(out, CopyModeOutcome::CopyAndExit("alpha".to_owned()));
        assert!(!engine.has_selection(), "selection clears after yank");

        // `G` jumps to bottom.
        let mut state2 = enter(pane, &engine);
        handle_key(&mut state2, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state2, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state2, &mut engine, CopyKey::Char('G'));
        assert_eq!(state2.line, bottom);
        assert_eq!(engine.display_offset(), 0);
    }

    #[test]
    fn line_and_block_visual_modes_and_escape_behavior_work() {
        let mut engine = engine_with("first line\r\nsecond line\r\n", 20, 4);
        let mut state = enter(PaneId::from_raw(1), &engine);
        handle_key(&mut state, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state, &mut engine, CopyKey::Char('g'));

        // `y` without visual selection copies the whole current line.
        let line_out = handle_key(&mut state, &mut engine, CopyKey::Char('y'));
        assert_eq!(
            line_out,
            CopyModeOutcome::CopyAndExit("first line".to_owned())
        );

        // Block visual mode selects column rectangle.
        let mut state2 = enter(PaneId::from_raw(1), &engine);
        handle_key(&mut state2, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state2, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state2, &mut engine, CopyKey::ToggleBlock);
        handle_key(&mut state2, &mut engine, CopyKey::Char('j'));
        handle_key(&mut state2, &mut engine, CopyKey::Char('l'));
        handle_key(&mut state2, &mut engine, CopyKey::Char('l'));
        assert_eq!(
            handle_key(&mut state2, &mut engine, CopyKey::Char('y')),
            CopyModeOutcome::CopyAndExit("fir\nsec".to_owned())
        );

        // First Escape drops visual selection, second Escape exits copy mode.
        let mut state3 = enter(PaneId::from_raw(1), &engine);
        handle_key(&mut state3, &mut engine, CopyKey::Char('V'));
        assert_eq!(state3.mode, CopySelectionMode::Line);
        assert_eq!(
            handle_key(&mut state3, &mut engine, CopyKey::Escape),
            CopyModeOutcome::Stay
        );
        assert_eq!(state3.mode, CopySelectionMode::None);
        assert!(!engine.has_selection());
        assert_eq!(
            handle_key(&mut state3, &mut engine, CopyKey::Escape),
            CopyModeOutcome::Exit
        );
    }

    #[test]
    fn inline_search_jumps_to_match_and_repeats_with_n() {
        let mut engine = engine_with("one needle\r\ntwo\r\nthree needle\r\n", 30, 5);
        let mut state = enter(PaneId::from_raw(1), &engine);
        handle_key(&mut state, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state, &mut engine, CopyKey::Char('g'));
        handle_key(&mut state, &mut engine, CopyKey::Char('/'));
        for ch in "needle".chars() {
            handle_key(&mut state, &mut engine, CopyKey::Char(ch));
        }
        handle_key(&mut state, &mut engine, CopyKey::Enter);
        assert_eq!(state.line, 0);
        assert_eq!(state.col, 4);

        handle_key(&mut state, &mut engine, CopyKey::Char('n'));
        assert_eq!(state.line, 2);
        assert_eq!(state.col, 6);
    }
}
