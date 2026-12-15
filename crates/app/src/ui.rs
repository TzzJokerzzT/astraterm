//! Per-window UI state and scene composition.
//!
//! `WindowUi` owns one window: its renderer, workspace (tabs and split tree), pane
//! metadata, chrome state (tab strip, status bar, overlays) and pointer
//! interaction state. It never owns PTY sessions; those live in the application so
//! that several windows can share one manager.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use astraterm_config::palette::{Palette, Rgb};
use astraterm_config::schema::{Config, TabBarPosition};
use astraterm_config::themes::Theme;
use astraterm_core::{
    CellMetrics, FocusDirection, PaneId, Rect, SessionId, Size, SplitAxis, TabId, WindowId,
};
use astraterm_platform::linux;
use astraterm_platform::system::SystemSnapshot;
use astraterm_renderer::Renderer;
use astraterm_renderer::paint::{self, ImageItem, ImagePixels, PaintOptions, Scene, TextItem};
use astraterm_session::SessionManager;
use astraterm_settings_ui::panel::{ColorModel, PanelStyle, Section, SettingsPanel};
use astraterm_settings_ui::{PaletteEntry, PaletteGroup};
use astraterm_terminal::image::{
    ImagePlacement, ImageProtocol, ImageStore, SourceRect, VirtualPlacement,
};
use astraterm_terminal::image_decode::{
    DecodeLimits, Decoded, DeleteSelector, ImageDecoder, PlacementHints,
};
use astraterm_terminal::kitty_diacritics;
use astraterm_terminal::snapshot::{CellSnapshot, RowSnapshot, Snapshot, SnapshotColor};
use astraterm_terminal::{SearchHit, TerminalEngine};
use astraterm_workspace::tree::SplitId;
use astraterm_workspace::{LayoutConfig, Pane, Tab, WindowState};

use crate::chrome;
use crate::copy_mode::CopyModeState;
use crate::hints::HintsOverlay;
use crate::ime::{self, CursorCell};
use crate::palette::{PaletteOverlay, VISIBLE_ROWS as PALETTE_VISIBLE_ROWS};
use crate::prompt;
use crate::shortcuts::{ShortcutsMode, ShortcutsOverlay};
use crate::workspaces::{
    VISIBLE_ROWS as WORKSPACES_VISIBLE_ROWS, WorkspacesMode, WorkspacesOverlay,
};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::Window;

/// Height of the tab strip in cell rows.
const TAB_STRIP_ROWS: f32 = 1.0;
/// Base padding added to the tab strip and status bar, in device pixels.
const CHROME_PADDING: u32 = 6;
/// Width of the active-tab indicator, in device pixels.
const TAB_INDICATOR_WIDTH: u32 = 3;
/// How long a transient status message stays on screen.
const STATUS_LIFETIME: Duration = Duration::from_secs(4);

/// Blink period of the text cursor.
pub const CURSOR_BLINK_PERIOD: Duration = Duration::from_millis(530);

/// How long the bell's border flash stays on screen (S6).
///
/// Long enough to be noticed on a 60 Hz screen — about two dozen frames — and short
/// enough that it never competes with the message in the status bar.
pub const BELL_FLASH_DURATION: Duration = Duration::from_millis(400);

/// Thickness of the bell's border flash, in device pixels.
const BELL_FLASH_THICKNESS: u32 = 2;

/// Amber highlight painted across pane headers when input broadcast is active.
const BROADCAST_ACCENT: Rgb = Rgb::new(0xe5, 0xc0, 0x7b);

/// Scene item id of the input method's composition (S4).
///
/// Chrome starts at 1 000 000 and the floating terminal at 0x20_0000, so this keeps
/// the composition in a range of its own; the shaping cache therefore never confuses
/// it with a row, a label or the cursor.
const PREEDIT_ID: u64 = 0x0E_0000;

/// Scene item id base of the floating terminal.
///
/// Chrome uses the fixed ranges from 1_000_000 up and mosaic rows use
/// `(pane_index + 1) * 0x1000`, so this range is unique in the scene and its shaped
/// rows stay cached across frames.
const FLOATING_ID_BASE: u64 = 0x20_0000;

/// Distance between the scene item id bases of two floating panes.
///
/// `paint::paint_pane` numbers one item per terminal line and puts the cursor at
/// `base + 0x10_000`, so the stride has to stay wider than that offset plus the
/// tallest pane: 0x20_0000 lines is far more than any window shows. With it, the
/// shaping cache can never confuse two floating panes with each other or with a
/// mosaic pane.
const FLOATING_PANE_STRIDE: u64 = 0x20_0000;

/// Scene item id base of the floating pane at `index`.
///
/// The first pane keeps the historical base, so a single-pane floating terminal
/// paints exactly the identifiers it always did.
pub fn floating_id_base(index: usize) -> u64 {
    FLOATING_ID_BASE + index as u64 * FLOATING_PANE_STRIDE
}

/// Corner radius of the application's floating-card chrome, in device pixels.
///
/// A card is drawn as a rounded theme background with the accent border around it, and
/// the askpass window is a card of this application rather than a second terminal (S11),
/// so its radius is defined here beside the floating terminal's own visuals instead of
/// inside the helper. The floating terminal paints inside a window that already has a
/// frame and a background of its own, so it keeps square corners; the askpass card is
/// the whole window and has no frame to hide a square edge, which is why its corners are
/// cut — with this one radius — on a translucent surface.
pub const CARD_RADIUS: i32 = 10;

/// Thickness of the accent border drawn around a floating card, in device pixels.
pub const CARD_BORDER: u32 = 1;

/// Paints `rect` as a floating card: the accent border ring around a rounded, opaque
/// theme background.
///
/// The border is a filled rounded shape and the background is the same shape inset by
/// [`CARD_BORDER`], so the ring follows the card's corners. A square ring drawn around a
/// rounded fill would show its own corners outside the radius, and on a translucent
/// surface those pixels would be visible as a stray nub.
pub fn push_card(scene: &mut Scene, rect: Rect, palette: &Palette) {
    if rect.is_empty() {
        return;
    }
    push_rounded(scene, rect, CARD_RADIUS, palette.accent);
    push_rounded(
        scene,
        rect.shrunk(CARD_BORDER),
        CARD_RADIUS - CARD_BORDER as i32,
        palette.background,
    );
}

/// Fills `rect` with `color`, cutting its four corners to `radius` device pixels.
///
/// Quads are axis-aligned, so a corner is a stack of one-pixel stripes, each one inset
/// by where the corner's circle crosses it, and the middle of the rectangle is a single
/// quad. Nothing is painted outside the shape, which on a translucent window surface is
/// what makes the corner transparent instead of a rectangle of background.
fn push_rounded(scene: &mut Scene, rect: Rect, radius: i32, color: Rgb) {
    if rect.is_empty() {
        return;
    }
    let radius = radius
        .min((rect.width / 2) as i32)
        .min((rect.height / 2) as i32)
        .max(0);
    scene.push_quad(
        Rect::new(
            rect.x,
            rect.y + radius,
            rect.width,
            rect.height.saturating_sub(2 * radius as u32),
        ),
        color,
        1.0,
    );
    for row in 0..radius {
        let inset = corner_inset(radius, row);
        let width = rect.width.saturating_sub(2 * inset as u32);
        scene.push_quad(
            Rect::new(rect.x + inset, rect.y + row, width, 1),
            color,
            1.0,
        );
        scene.push_quad(
            Rect::new(rect.x + inset, rect.bottom() - 1 - row, width, 1),
            color,
            1.0,
        );
    }
}

/// Horizontal inset of the stripe `row` rows inside a corner of radius `radius`.
///
/// The corner is the quarter of a circle of that radius tangent to the rectangle's two
/// edges, so the stripe at `row` starts where the circle crosses that stripe's far edge.
/// `row` is counted from the outside, and the innermost stripe reaches the radius itself.
fn corner_inset(radius: i32, row: i32) -> i32 {
    let radius = radius.max(1) as f32;
    let far = radius - (row + 1) as f32;
    let half = (radius * radius - far * far).max(0.0).sqrt();
    (radius - half).round() as i32
}

/// Decides whether the cursor blink should toggle now, and when to check again.
///
/// The period is passed in rather than read from the configuration, because the idle
/// frame budget may stretch it (S10). A blink that re-armed itself on every frame would
/// spin the event loop at frame rate; this gate keeps it at exactly two toggles per
/// period, and `CURSOR_BLINK_PERIOD` is what the application passes when the budget
/// leaves the blink alone.
pub fn blink_due_with(
    now: Instant,
    deadline: Option<Instant>,
    period: Duration,
) -> (bool, Instant) {
    match deadline {
        Some(deadline) if now < deadline => (false, deadline),
        Some(deadline) => {
            // Catch up without ever firing more than once per call.
            let next = deadline + period;
            (true, if next <= now { now + period } else { next })
        }
        None => (true, now + period),
    }
}

/// What currently captures keyboard input.
pub enum Overlay {
    None,
    Search(SearchOverlay),
    Rename(RenameOverlay),
    Settings(Box<SettingsPanel>),
    Confirm(ConfirmDialog),
    Palette(PaletteOverlay),
    CopyMode(CopyModeState),
    Hints(HintsOverlay),
    Shortcuts(ShortcutsOverlay),
    Workspaces(WorkspacesOverlay),
}

/// Inline rename prompt for the active tab.
#[derive(Clone, Debug)]
pub struct RenameOverlay {
    pub tab: TabId,
    pub buffer: String,
}

impl RenameOverlay {
    pub fn new(tab: TabId, current: &str) -> Self {
        Self {
            tab,
            buffer: current.to_owned(),
        }
    }

    /// Title to apply: trimmed, and empty means "go back to the derived title".
    pub fn committed_title(&self) -> String {
        self.buffer.trim().to_owned()
    }

    pub fn push(&mut self, ch: char) {
        if self.buffer.chars().count() < 120 {
            self.buffer.push(ch);
        }
    }

    pub fn pop(&mut self) {
        self.buffer.pop();
    }
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Overlay::None => write!(f, "Overlay::None"),
            Overlay::Search(search) => write!(f, "Overlay::Search({:?})", search.query),
            Overlay::Rename(rename) => write!(f, "Overlay::Rename({:?})", rename.buffer),
            Overlay::Settings(_) => write!(f, "Overlay::Settings"),
            Overlay::Confirm(confirm) => write!(f, "Overlay::Confirm({:?})", confirm.message),
            Overlay::Palette(palette) => write!(f, "Overlay::Palette({:?})", palette.query),
            Overlay::CopyMode(cm) => write!(f, "Overlay::CopyMode({:?})", cm.mode),
            Overlay::Hints(hints) => write!(f, "Overlay::Hints({})", hints.hints.len()),
            Overlay::Shortcuts(shortcuts) => {
                write!(f, "Overlay::Shortcuts({:?})", shortcuts.query)
            }
            Overlay::Workspaces(ws) => write!(f, "Overlay::Workspaces({:?})", ws.query),
        }
    }
}

/// Interactive scrollback search state.
#[derive(Clone, Debug, Default)]
pub struct SearchOverlay {
    pub query: String,
    pub case_sensitive: bool,
    pub regex: bool,
    pub regex_error: Option<String>,
    /// Matches across the entire buffer (scrollback + visible screen).
    pub hits: Vec<SearchHit>,
    /// Index of the current hit.
    pub current: usize,
}

/// A pending confirmation shown modally.
#[derive(Clone, Debug)]
pub struct ConfirmDialog {
    pub message: String,
    pub action: PendingAction,
}

/// What happens when the user accepts a confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingAction {
    ClosePane(PaneId),
    CloseTab(TabId),
    CloseWindow(WindowId),
    Quit,
}

/// The window's floating terminal.
///
/// It lives on the window UI rather than in `WindowState`, so the mosaic's
/// splits, zooms and divider drags ignore it, and it is never persisted (S5). It
/// keeps its own [`WindowState`] of tabs and split trees, so each floating tab can
/// hold several panes with their own dividers and sizes.
///
/// A window owns at most one, and it keeps its own sessions, which survive being
/// hidden: hiding only flips `visible` and never touches a PTY.
#[derive(Clone, Debug, PartialEq)]
pub struct Floating {
    /// Its own workspace of tabs: focused pane, zoom and divider ratios of each
    /// floating tab, outside the mosaic.
    pub workspace: WindowState,
    /// Session of every floating pane, by pane, which is how the keyboard, paste
    /// and the mouse reach them. A hide/show cycle never replaces a session.
    pub sessions: BTreeMap<PaneId, SessionId>,
    /// Whether it is currently drawn and owns the keyboard.
    pub visible: bool,
}

impl Floating {
    /// A floating terminal showing `session` in a single pane, created by the first
    /// toggle press.
    pub fn new(pane: PaneId, session: SessionId) -> Self {
        let mut sessions = BTreeMap::new();
        sessions.insert(pane, session);
        Self {
            workspace: WindowState::new(WindowId::next(), Tab::new(String::new(), pane)),
            sessions,
            visible: true,
        }
    }

    /// Shows or hides it without touching any session.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// Whether it exists but is not on screen: the status bar reports this state.
    pub fn is_hidden(&self) -> bool {
        !self.visible
    }

    /// Active tab of the floating terminal.
    pub fn active_tab(&self) -> &Tab {
        self.workspace
            .active_tab()
            .unwrap_or(&self.workspace.tabs[0])
    }

    /// Mutable active tab of the floating terminal.
    pub fn active_tab_mut(&mut self) -> &mut Tab {
        let active = self.workspace.active_tab;
        if let Some(index) = self.workspace.tabs.iter().position(|tab| tab.id == active) {
            &mut self.workspace.tabs[index]
        } else {
            &mut self.workspace.tabs[0]
        }
    }

    pub fn active_tab_id(&self) -> TabId {
        self.workspace.active_tab
    }

    pub fn tab_count(&self) -> usize {
        self.workspace.tabs.len()
    }

    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.workspace.tab(id)
    }

    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.workspace.tab_mut(id)
    }

    /// Pane that has the focus inside the floating terminal.
    pub fn active_pane(&self) -> PaneId {
        let tab = self.active_tab();
        tab.zoomed.unwrap_or(tab.active_pane)
    }

    /// Makes `pane` the floating terminal's focused pane, switching to its tab if needed.
    ///
    /// Returns `false` for a pane the float does not hold, so no caller can hand the
    /// float's focus to a mosaic pane. Focus survives a hide/show cycle because it
    /// lives in the float's workspace, which hiding never touches.
    pub fn focus(&mut self, pane: PaneId) -> bool {
        let Some(tab_id) = self
            .workspace
            .tabs
            .iter()
            .find(|tab| tab.root.contains(pane))
            .map(|tab| tab.id)
        else {
            return false;
        };
        self.workspace.active_tab = tab_id;
        self.active_tab_mut().focus(pane)
    }

    /// Focuses the floating pane under a pointer position.
    ///
    /// Hit testing and focusing are one step so the pointer path can never report a
    /// floating pane without making it the float's active pane. `None` means the
    /// point hit no floating pane, in which case the focus is left alone.
    pub fn focus_at(&mut self, rects: &[(PaneId, Rect)], x: f64, y: f64) -> Option<PaneId> {
        let pane = pane_at_point(rects, x, y)?;
        self.focus(pane).then_some(pane)
    }

    /// Moves the float's focus one pane in `direction`.
    ///
    /// `rect` is the float's content box and `layout` the layout config, exactly as a
    /// mosaic tab does it, so the traversal is geometric. Returns `false` when nothing
    /// lies that way: the focus stays inside the float and never jumps to the mosaic
    /// behind it.
    pub fn focus_direction(
        &mut self,
        direction: FocusDirection,
        rect: Rect,
        layout: LayoutConfig,
    ) -> bool {
        self.active_tab_mut()
            .focus_direction(direction, rect, layout)
    }

    /// Panes across all tabs of the floating terminal.
    pub fn panes(&self) -> Vec<PaneId> {
        self.workspace.tabs.iter().flat_map(Tab::panes).collect()
    }

    /// Pane count of the active floating tab.
    pub fn pane_count(&self) -> usize {
        self.active_tab().pane_count()
    }

    /// Whether `pane` belongs to any tab of the floating terminal instead of the mosaic.
    pub fn contains(&self, pane: PaneId) -> bool {
        self.workspace
            .tabs
            .iter()
            .any(|tab| tab.root.contains(pane))
    }

    /// Session bound to one floating pane.
    pub fn session_of(&self, pane: PaneId) -> Option<SessionId> {
        self.sessions.get(&pane).copied()
    }

    /// Sessions of every floating pane.
    pub fn session_ids(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.sessions.values().copied()
    }

    /// Whether `session` is one of the floating terminal's sessions.
    pub fn owns_session(&self, session: SessionId) -> bool {
        self.sessions.values().any(|bound| *bound == session)
    }

    /// Appends a new single-pane tab inside the floating terminal and focuses it.
    pub fn add_tab(&mut self, pane: PaneId, session: SessionId) -> TabId {
        let tab = Tab::new(String::new(), pane);
        let id = tab.id;
        self.sessions.insert(pane, session);
        self.workspace.add_tab(tab);
        id
    }

    /// Splits the focused floating pane and binds `session` to the new one.
    ///
    /// Returns `false` when the layout refused the new pane, in which case the
    /// caller must close the session it created.
    pub fn split_active(&mut self, axis: SplitAxis, pane: PaneId, session: SessionId) -> bool {
        if self.active_tab_mut().split_focused(axis, pane).is_none() {
            return false;
        }
        self.sessions.insert(pane, session);
        true
    }

    /// Closes one floating pane, closing its tab when it was the tab's last pane and
    /// more than one floating tab remains.
    ///
    /// Returns `false` for the last pane of the last floating tab, which is the
    /// caller's cue to destroy the floating terminal and its sessions instead.
    pub fn close_pane(&mut self, pane: PaneId) -> bool {
        let Some(tab_id) = self
            .workspace
            .tabs
            .iter()
            .find(|tab| tab.root.contains(pane))
            .map(|tab| tab.id)
        else {
            return false;
        };
        let closed_in_tab = self
            .workspace
            .tab_mut(tab_id)
            .is_some_and(|tab| tab.close_pane(pane));
        if closed_in_tab {
            self.sessions.remove(&pane);
            return true;
        }
        if self.workspace.close_tab(tab_id) {
            self.sessions.remove(&pane);
            return true;
        }
        false
    }

    /// Closes a floating tab when more than one exists, returning its removed
    /// `(pane, session)` pairs.
    ///
    /// Returns `None` when it is the last floating tab, signalling the caller to
    /// destroy the floating terminal instead.
    pub fn close_tab(&mut self, id: TabId) -> Option<Vec<(PaneId, SessionId)>> {
        if self.workspace.tabs.len() <= 1 {
            return None;
        }
        let panes = self.workspace.tab(id)?.panes();
        if !self.workspace.close_tab(id) {
            return None;
        }
        let removed = panes
            .into_iter()
            .filter_map(|pane| self.sessions.remove(&pane).map(|session| (pane, session)))
            .collect();
        Some(removed)
    }

    pub fn next_tab(&mut self) -> bool {
        self.workspace.next_tab()
    }

    pub fn previous_tab(&mut self) -> bool {
        self.workspace.previous_tab()
    }

    pub fn select_index(&mut self, index: usize) -> bool {
        self.workspace.select_index(index)
    }

    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        self.workspace.move_tab(from, to)
    }

    pub fn active_index(&self) -> Option<usize> {
        self.workspace.active_index()
    }

    /// Detaches `pane` from the floating workspace without closing its session.
    ///
    /// Returns `(session, now_empty)` where `now_empty` is `true` when `pane` was
    /// the last remaining pane in the floating terminal.
    pub fn detach_pane(&mut self, pane: PaneId) -> Option<(SessionId, bool)> {
        let tab_id = self
            .workspace
            .tabs
            .iter()
            .find(|tab| tab.root.contains(pane))
            .map(|tab| tab.id)?;
        let closed_in_tab = self
            .workspace
            .tab_mut(tab_id)
            .is_some_and(|tab| tab.close_pane(pane));
        let mut now_empty = false;
        if !closed_in_tab {
            if self.workspace.tabs.len() <= 1 {
                now_empty = true;
            } else {
                let _ = self.workspace.close_tab(tab_id);
            }
        }
        let session = self.sessions.remove(&pane)?;
        Some((session, now_empty))
    }
}

/// What a `toggle-floating` press does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatingPress {
    /// Nothing open yet: create a session and show it.
    Create,
    /// Hidden: show it again with the shell state it kept.
    Show,
    /// Visible: hide it, leaving the session and its PTY alone.
    Hide,
}

/// Decides what `toggle-floating` does, given the current floating terminal.
pub fn plan_floating_press(floating: Option<&Floating>) -> FloatingPress {
    match floating {
        None => FloatingPress::Create,
        Some(floating) if floating.visible => FloatingPress::Hide,
        Some(_) => FloatingPress::Show,
    }
}

/// Pane that owns the keyboard: the floating terminal while it is visible,
/// otherwise the mosaic pane of the active tab.
///
/// Hiding the floating terminal hands the keyboard back to the mosaic pane that
/// kept the focus all along, so no focus has to be remembered across a hide.
pub fn keyboard_pane(floating: Option<&Floating>, mosaic: Option<PaneId>) -> Option<PaneId> {
    match floating {
        Some(floating) if floating.visible => Some(floating.active_pane()),
        _ => mosaic,
    }
}

/// Whether `ClosePane` aims at the floating terminal instead of a mosaic pane.
pub fn closes_floating(floating: Option<&Floating>, pane: PaneId) -> bool {
    floating.is_some_and(|floating| floating.contains(pane))
}

/// Whether a split asked for right now lands inside the floating terminal.
///
/// The floating terminal owns the keyboard while it is visible, so a split asked
/// for then joins its own layout and leaves the mosaic's pane count alone (S7). A
/// new tab never does: it always joins the mosaic.
pub fn split_lands_in_floating(floating: Option<&Floating>) -> bool {
    floating.is_some_and(|floating| floating.visible)
}

/// Pane a new tab inherits its directory from: the focused pane of the tab that is
/// active when it is opened (S6).
///
/// It is read from the workspace instead of from the pane that owns the keyboard,
/// because while the floating terminal is visible the keyboard belongs to a
/// floating pane and its directory must not leak into a mosaic tab.
pub fn tab_parent(workspace: &WindowState) -> Option<PaneId> {
    workspace
        .active_tab()
        .map(|tab| tab.zoomed.unwrap_or(tab.active_pane))
}

/// Whether one pane of a layout draws its border, which is also whether its images
/// are inset by that border's pixel.
///
/// `paint_pane` and `compose_images` must agree on this value or an image lands a
/// pixel off the cells it was anchored to. A mosaic pane shows a border only when
/// its tab holds more than one pane, so a lone mosaic pane fills its area. The
/// floating terminal always shows one — even when it holds a single pane — because
/// the float is a box drawn over the mosaic and the border is what separates it
/// from the text behind it. That is what the single-pane float painted before the
/// float could be split, and a split must not move its images or its glyphs.
///
/// `floating` is `true` for a floating pane and `panes` is the pane count of the
/// layout the pane belongs to.
pub fn pane_shows_border(floating: bool, panes: usize) -> bool {
    floating || panes > 1
}

/// Active drag target inside the Colours & themes visual colour picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorDragTarget {
    SvSquare,
    HueBar,
    Channel(usize),
}

/// Pointer drag in progress.
#[derive(Clone, Debug)]
pub enum DragState {
    None,
    /// Text selection inside a pane.
    Selection {
        pane: PaneId,
    },
    /// Divider being dragged.
    Divider {
        split: SplitIdRef,
        axis: SplitAxis,
        start: f64,
        extent: f64,
        applied: f32,
    },
    /// Interactive colour picker drag (2D SV square, Hue bar, or channel slider).
    ColorPicker(ColorDragTarget),
}

/// Reference to a split node (the workspace crate keeps the real identifier).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitIdRef(pub u64);

/// Pane of `rects` under the pointer, if any.
pub fn pane_at_point(rects: &[(PaneId, Rect)], x: f64, y: f64) -> Option<PaneId> {
    rects
        .iter()
        .find(|(_, rect)| rect.contains(x, y))
        .map(|(pane, _)| *pane)
}

/// Divider drag under the pointer, if any.
///
/// `owner` is the rectangle the dividers were computed in: the mosaic terminal for
/// the workspace tree, the floating box for the floating terminal. The drag is
/// normalised by that rectangle's extent, so a floating divider moves the floating
/// panes and nothing else (S7).
pub fn divider_drag_at(
    dividers: &[(SplitId, SplitAxis, Rect)],
    owner: Rect,
    tolerance: f64,
    x: f64,
    y: f64,
) -> Option<DragState> {
    for (split, axis, divider) in dividers {
        let (hit, start, extent) = match axis {
            SplitAxis::Vertical => (
                (x - divider.x as f64).abs() <= tolerance
                    && y >= divider.y as f64
                    && y <= divider.bottom() as f64,
                x,
                owner.width as f64,
            ),
            SplitAxis::Horizontal => (
                (y - divider.y as f64).abs() <= tolerance
                    && x >= divider.x as f64
                    && x <= divider.right() as f64,
                y,
                owner.height as f64,
            ),
        };
        if hit {
            return Some(DragState::Divider {
                split: SplitIdRef(split.raw()),
                axis: *axis,
                start,
                extent: extent.max(1.0),
                applied: 0.0,
            });
        }
    }
    None
}

/// Repeated-click tracking for double/triple click selection.
#[derive(Clone, Copy, Debug)]
pub struct ClickInfo {
    pub at: Instant,
    pub column: u16,
    pub row: u16,
    pub count: u8,
}

/// One composed frame, ready for the renderer.
///
/// The mosaic always owns the whole window and clears it. `overlay` is the layer
/// drawn afterwards on top of the mosaic's glyphs: the floating terminal, with the
/// modal overlays above it. It is `None` when neither is on screen, so a window
/// with nothing above the panes records a single render pass.
pub struct Frame {
    pub scene: Scene,
    pub overlay: Option<Scene>,
}

/// Rectangle the layer above the mosaic is confined to, or `None` when there is
/// nothing to draw above it.
///
/// A visible floating terminal covers only its own box, and the renderer scissors
/// the layer to it. A modal overlay dims and paints the whole window, so while one
/// is open the layer keeps the window and the dialog is not cut off at the float's
/// edge.
pub fn upper_layer_clip(float: Option<Rect>, modal: bool, size: Size) -> Option<Rect> {
    match (float, modal) {
        (None, false) => None,
        (Some(rect), false) => Some(rect),
        _ => Some(Rect::new(0, 0, size.width, size.height)),
    }
}

/// Padding in device pixels.
fn padding_of(config: &Config, scale: f32) -> astraterm_core::Padding {
    astraterm_core::Padding {
        x: (config.appearance.padding_x as f32 * scale) as u32,
        y: (config.appearance.padding_y as f32 * scale) as u32,
    }
}

/// Height of the tab strip in device pixels, zero when it is hidden.
fn tab_strip_height_of(config: &Config, metrics: CellMetrics) -> u32 {
    match config.appearance.tab_bar_position {
        TabBarPosition::Hidden => 0,
        _ => (metrics.height as f32 * TAB_STRIP_ROWS) as u32 + CHROME_PADDING,
    }
}

/// Height of the status bar in device pixels, zero when it is hidden.
fn status_bar_height_of(config: &Config, metrics: CellMetrics) -> u32 {
    if config.appearance.show_status_bar {
        metrics.height + CHROME_PADDING
    } else {
        0
    }
}

/// Width of the vertical tab strip in device pixels, zero for the other positions.
fn tab_strip_width_of(config: &Config, scale: f32, size: Size) -> u32 {
    match config.appearance.tab_bar_position {
        TabBarPosition::Right => {
            let requested = (config.appearance.tab_strip_width as f32 * scale) as u32;
            requested.min(size.width.saturating_sub(160))
        }
        _ => 0,
    }
}

/// Rectangle available to the terminal panes of a window of `size`.
fn terminal_rect_of(config: &Config, metrics: CellMetrics, scale: f32, size: Size) -> Rect {
    chrome::terminal_rect(
        config.appearance.tab_bar_position,
        size,
        tab_strip_height_of(config, metrics),
        tab_strip_width_of(config, scale, size),
        status_bar_height_of(config, metrics),
    )
}

/// Grid size for a pane rectangle of a window at `scale`.
fn grid_size_of(config: &Config, metrics: CellMetrics, scale: f32, rect: Rect) -> (u16, u16) {
    let padding = padding_of(config, scale);
    let inner = Rect {
        x: rect.x,
        y: rect.y,
        width: rect.width.saturating_sub(2 * padding.x),
        height: rect.height.saturating_sub(2 * padding.y),
    };
    metrics.grid_size(inner)
}

/// Grid a window of `size` paints, computed before its [`WindowUi`] exists.
///
/// Sessions are created before the window's UI state, and the winsize a session
/// starts with has to be the grid the first frame paints (S5). This repeats the
/// geometry `WindowUi::terminal_rect` and `WindowUi::grid_size` use, so the initial
/// winsize and the first `sync_sizes` cannot disagree.
///
/// `None` when the compositor has not reported a usable size yet: callers then fall
/// back to their historical default and the retry in `sync_sizes` corrects it once a
/// real size arrives.
pub fn initial_grid(
    config: &Config,
    metrics: CellMetrics,
    scale: f32,
    size: Size,
) -> Option<(u16, u16)> {
    if size.width == 0 || size.height == 0 {
        return None;
    }
    let rect = terminal_rect_of(config, metrics, scale, size);
    Some(grid_size_of(config, metrics, scale, rect))
}

/// One window and everything it draws.
pub struct WindowUi {
    pub id: WindowId,
    pub window: Arc<Window>,
    pub renderer: Renderer,
    pub workspace: WindowState,
    pub panes: BTreeMap<PaneId, Pane>,
    pub theme: Theme,
    pub config: Config,
    pub layout: LayoutConfig,
    pub metrics: CellMetrics,
    pub size: Size,
    pub scale: f32,
    pub overlay: Overlay,
    pub drag: DragState,
    pub last_click: Option<ClickInfo>,
    pub cursor_phase: bool,
    pub status: Option<(String, Instant)>,
    /// Text the last key press wrote, so an input-method commit that repeats it is
    /// dropped instead of inserting the character twice.
    pub last_key_text: Option<(String, Instant)>,
    /// Session ids bound to panes, so the window can be torn down cleanly.
    pub session_bindings: BTreeMap<PaneId, astraterm_core::SessionId>,
    /// Independent scrollback search state remembered per pane.
    pub searches: BTreeMap<PaneId, SearchOverlay>,
    /// Tabs currently mirroring keyboard and paste input across all their panes.
    pub broadcast_tabs: BTreeSet<TabId>,
    /// Name of the currently loaded named workspace, if any.
    pub active_workspace: Option<String>,
    /// Profile active for this window's theme and base font size overrides, if any.
    pub window_profile: Option<astraterm_core::ProfileId>,
    /// The floating terminal, if one was opened in this window.
    pub floating: Option<Floating>,
    /// Last rectangle handed to the platform for the input method's candidate window.
    ///
    /// `None` means nothing was sent yet. Kept so the same caret is not reported again
    /// on every keystroke and every frame of output: `set_ime_cursor_area` is a platform
    /// call the compositor cannot make anything new of.
    last_ime_area: Option<Rect>,
    /// The composition an input method is in the middle of (S4).
    ///
    /// It is painted at the cursor and nowhere else; the grid the pane is drawn from
    /// never sees it, so a composition can grow, shrink and vanish without writing a
    /// cell or marking one damaged.
    pub preedit: Option<ime::Preedit>,
    /// When the bell's border flash ends, while one is running (S6).
    pub bell_flash: Option<Instant>,
}

impl WindowUi {
    /// Creates the UI state for a window.
    pub fn new(
        window: Arc<Window>,
        renderer: Renderer,
        workspace: WindowState,
        panes: BTreeMap<PaneId, Pane>,
        theme: Theme,
        config: Config,
        metrics: CellMetrics,
    ) -> Self {
        let scale = renderer.scale();
        let size = renderer.size();
        let layout = layout_config(&config);
        Self {
            id: workspace.id,
            window,
            renderer,
            workspace,
            panes,
            theme,
            config,
            layout,
            metrics,
            size,
            scale,
            overlay: Overlay::None,
            drag: DragState::None,
            last_click: None,
            cursor_phase: true,
            status: None,
            last_key_text: None,
            session_bindings: BTreeMap::new(),
            searches: BTreeMap::new(),
            broadcast_tabs: BTreeSet::new(),
            active_workspace: None,
            window_profile: None,
            floating: None,
            last_ime_area: None,
            preedit: None,
            bell_flash: None,
        }
    }

    /// Applies configuration and theme changes without recreating the window.
    pub fn apply_config(&mut self, config: &Config, theme: Theme) {
        if config.font != self.config.font {
            self.renderer.set_font(&config.font);
            self.metrics = self.renderer.cell_metrics();
        }
        self.scale = self.renderer.scale();
        self.layout = layout_config(config);
        self.config = config.clone();
        self.theme = theme;
        self.renderer.invalidate_text_cache();
        self.window.request_redraw();
    }

    /// Updates the window size and PTY geometry inputs.
    pub fn resize(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        self.renderer.resize(size);
        self.size = Size::new(size.width.max(1), size.height.max(1));
        self.metrics = self.renderer.cell_metrics();
        if let Overlay::Shortcuts(shortcuts) = &mut self.overlay {
            shortcuts.set_visible_rows(shortcuts_visible_rows(self.size, self.metrics));
        } else if let Overlay::Workspaces(ws) = &mut self.overlay {
            ws.set_visible_rows(WORKSPACES_VISIBLE_ROWS);
        } else if let Overlay::Settings(panel) = &mut self.overlay {
            panel.set_color_list_visible_rows(colors_visible_rows(self.size, self.metrics));
        }
        self.window.request_redraw();
    }

    /// Padding in device pixels.
    pub fn padding(&self) -> astraterm_core::Padding {
        padding_of(&self.config, self.scale)
    }

    /// Height of the tab strip, zero when hidden.
    pub fn tab_strip_height(&self) -> u32 {
        tab_strip_height_of(&self.config, self.metrics)
    }

    pub fn status_bar_height(&self) -> u32 {
        status_bar_height_of(&self.config, self.metrics)
    }

    /// Width of the vertical tab strip, zero for the other positions.
    pub fn tab_strip_width(&self) -> u32 {
        tab_strip_width_of(&self.config, self.scale, self.size)
    }

    /// Rectangle available to the terminal panes.
    pub fn terminal_rect(&self) -> Rect {
        terminal_rect_of(&self.config, self.metrics, self.scale, self.size)
    }

    /// Rectangle of the tab strip.
    pub fn tab_strip_rect(&self) -> Rect {
        chrome::strip_rect(
            self.config.appearance.tab_bar_position,
            self.size,
            self.tab_strip_height(),
            self.tab_strip_width(),
            self.status_bar_height(),
        )
    }

    /// Height of one tab in the vertical strip.
    pub fn tab_row_height(&self) -> u32 {
        self.metrics.height + CHROME_PADDING
    }

    /// Cuts a label so it fits in `max_width` device pixels, with an ellipsis.
    pub fn fit_label(&self, label: &str, max_width: u32) -> String {
        chrome::fit_label(label, max_width, self.metrics.width)
    }

    /// Rectangle of the status bar.
    pub fn status_rect(&self) -> Rect {
        chrome::status_rect(
            self.config.appearance.show_status_bar,
            self.size,
            self.status_bar_height(),
        )
    }

    /// Pane rectangles for the active tab.
    pub fn pane_rects(&self) -> Vec<(PaneId, Rect)> {
        let Some(tab) = self.workspace.active_tab() else {
            return Vec::new();
        };
        tab.layout(self.terminal_rect(), self.layout)
            .into_iter()
            .map(|placement| (placement.pane, placement.rect))
            .collect()
    }

    /// Grid size for a pane rectangle.
    pub fn grid_size(&self, rect: Rect) -> (u16, u16) {
        grid_size_of(&self.config, self.metrics, self.scale, rect)
    }

    /// Pane rectangles of the floating terminal, inside its content box.
    ///
    /// Empty while there is no floating terminal or it is hidden: a hidden float
    /// has no on-screen geometry, so nothing is painted, hit-tested or resized
    /// through it.
    pub fn floating_pane_rects(&self) -> Vec<(PaneId, Rect)> {
        let Some(floating) = self.floating.as_ref() else {
            return Vec::new();
        };
        let Some(rect) = self.floating_content_rect() else {
            return Vec::new();
        };
        floating
            .active_tab()
            .layout(rect, self.layout)
            .into_iter()
            .map(|placement| (placement.pane, placement.rect))
            .collect()
    }

    /// Dividers of the floating terminal, in window coordinates.
    pub fn floating_dividers(&self) -> Vec<(SplitId, SplitAxis, Rect)> {
        let Some(floating) = self.floating.as_ref() else {
            return Vec::new();
        };
        let Some(rect) = self.floating_content_rect() else {
            return Vec::new();
        };
        floating.active_tab().dividers(rect, self.layout)
    }

    /// Rectangle of the floating terminal's tab strip, empty when only one tab exists
    /// or the float is hidden.
    pub fn floating_tab_strip_rect(&self) -> Rect {
        let Some(floating) = self.floating.as_ref() else {
            return Rect::default();
        };
        if floating.tab_count() <= 1 {
            return Rect::default();
        }
        let Some(rect) = self.floating_rect() else {
            return Rect::default();
        };
        let height = (self.metrics.height + CHROME_PADDING).min(rect.height / 2);
        Rect::new(rect.x, rect.y, rect.width, height)
    }

    /// Rectangle available to the floating terminal's panes, inset below its tab
    /// strip when multiple tabs are open.
    pub fn floating_content_rect(&self) -> Option<Rect> {
        let rect = self.floating_rect()?;
        let strip = self.floating_tab_strip_rect();
        if strip.is_empty() {
            Some(rect)
        } else {
            Some(Rect::new(
                rect.x,
                rect.y + strip.height as i32,
                rect.width,
                rect.height.saturating_sub(strip.height),
            ))
        }
    }

    /// Tab index at a pointer position inside the floating terminal's tab strip.
    pub fn floating_tab_at(&self, x: f64, y: f64) -> Option<usize> {
        let floating = self.floating.as_ref()?;
        let strip = self.floating_tab_strip_rect();
        if strip.is_empty() || !strip.contains(x, y) {
            return None;
        }
        let widths: Vec<u32> = floating
            .workspace
            .tabs
            .iter()
            .map(|tab| self.tab_width(tab))
            .collect();
        chrome::horizontal_tab_hit(strip, &widths, x)
    }

    /// Pane under a pointer position.
    pub fn pane_at(&self, x: f64, y: f64) -> Option<PaneId> {
        // The floating terminal is drawn over the mosaic, so it answers first and a
        // point inside its box never resolves to the pane behind it.
        if let Some(rect) = self.floating_rect()
            && rect.contains(x, y)
        {
            return pane_at_point(&self.floating_pane_rects(), x, y);
        }
        pane_at_point(&self.pane_rects(), x, y)
    }

    /// Pane under a pointer position, focusing it when it is a floating pane.
    ///
    /// This is what a click resolves through, so a point inside the floating
    /// terminal makes the pane under the pointer the float's active pane instead of
    /// only reporting the hit: without it the float's focus would stay on whichever
    /// pane a split or a close last touched, and the original pane of a split could
    /// never be reached again (S7). A mosaic pane is only resolved — a click there
    /// selects text and never moves the mosaic's focus, which is how it behaved
    /// before the float could hold more than one pane.
    pub fn click_pane(&mut self, x: f64, y: f64) -> Option<PaneId> {
        if !self.floating_rect().is_some_and(|rect| rect.contains(x, y)) {
            return self.pane_at(x, y);
        }
        let rects = self.floating_pane_rects();
        self.floating
            .as_mut()
            .and_then(|floating| floating.focus_at(&rects, x, y))
    }

    /// Makes `pane` the focused pane of the layout that holds it.
    ///
    /// A floating pane focuses inside the float, so this can never hand the float's
    /// focus to a mosaic pane or the mosaic's focus to a float; the keyboard keeps
    /// reaching the pane that was asked for.
    pub fn focus_pane(&mut self, pane: PaneId) -> bool {
        if let Some(floating) = self.floating.as_mut()
            && floating.contains(pane)
        {
            return floating.focus(pane);
        }
        self.workspace
            .active_tab_mut()
            .is_some_and(|tab| tab.focus(pane))
    }

    /// Moves the focus one pane in `direction` inside the layout the keys drive.
    ///
    /// The floating terminal drives the keys while it is visible, so the focus moves
    /// between its panes and stops at the float's edge instead of jumping into the
    /// mosaic behind it.
    pub fn focus_direction(&mut self, direction: FocusDirection) -> bool {
        let layout = self.layout;
        if let Some(rect) = self.floating_content_rect()
            && let Some(floating) = self.floating.as_mut()
        {
            return floating.focus_direction(direction, rect, layout);
        }
        let rect = self.terminal_rect();
        self.workspace
            .active_tab_mut()
            .is_some_and(|tab| tab.focus_direction(direction, rect, layout))
    }

    /// Rectangle of a pane on screen, mosaic or floating.
    pub fn pane_rect(&self, pane: PaneId) -> Option<Rect> {
        if self
            .floating
            .as_ref()
            .is_some_and(|floating| floating.contains(pane))
        {
            return self
                .floating_pane_rects()
                .into_iter()
                .find(|(id, _)| *id == pane)
                .map(|(_, rect)| rect);
        }
        self.pane_rects()
            .into_iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| rect)
    }

    /// The pane's rectangle without its one-pixel focus border.
    ///
    /// `paint::paint_pane` shrinks a framed pane before it places a single cell, and a
    /// pane is framed when the mosaic is split and always when it is the floating
    /// terminal. This is that same inner rectangle, shared by everything that has to
    /// land on the grid instead of on the frame.
    pub fn pane_inner_rect(&self, pane: PaneId) -> Option<Rect> {
        let rect = self.pane_rect(pane)?;
        let bordered = match self.floating.as_ref() {
            Some(floating) if floating.contains(pane) => {
                pane_shows_border(true, floating.pane_count())
            }
            _ => self
                .workspace
                .active_tab()
                .is_some_and(|tab| pane_shows_border(false, tab.pane_count())),
        };
        Some(if bordered { rect.shrunk(1) } else { rect })
    }

    /// Rectangle the platform should anchor the input method's candidate window to.
    ///
    /// `cursor` is the cursor cell of [`WindowUi::focused_pane`]'s session. With no
    /// cursor on screen the answer is a zero-size area inside the same pane (see
    /// [`crate::ime::no_cursor_area`]): there is no cell to follow, so the platform
    /// places the candidate list itself, but it is still told where the terminal is.
    pub fn ime_area(&self, cursor: Option<CursorCell>) -> Rect {
        let padding = self.padding();
        let Some(inner) = self
            .focused_pane()
            .and_then(|pane| self.pane_inner_rect(pane))
        else {
            return ime::no_cursor_area(self.terminal_rect(), padding);
        };
        ime::cursor_area(inner, padding, self.metrics, cursor)
            .unwrap_or_else(|| ime::no_cursor_area(inner, padding))
    }

    /// Cursor cell the renderer draws for the pane that owns the keyboard.
    ///
    /// Read through the engine's cheap accessors instead of a snapshot: a snapshot
    /// walks and allocates the whole visible grid, and this runs on every batch of
    /// output as well as on every key. [`ime::cursor_cell`] owns the rule, and a test
    /// pins it against the snapshot the renderer draws from.
    pub fn cursor_cell(&self, sessions: &SessionManager) -> Option<CursorCell> {
        let engine = &sessions.for_pane(self.focused_pane()?)?.engine;
        let point = engine.cursor_point();
        let (cols, rows) = engine.size();
        ime::cursor_cell(
            point.line.0,
            point.column.0,
            engine.display_offset(),
            cols,
            rows,
            engine.modes().show_cursor,
        )
    }

    /// Tells the platform where the candidate window should follow, when it moved.
    ///
    /// `force` sends the rectangle even when it did not change, for the two moments the
    /// platform has forgotten it: a newly enabled input method and every preedit
    /// update, which re-anchors the popup at the caret. The cost is the same pane
    /// rectangle the frame being drawn already needs — no snapshot, no redraw request —
    /// and the platform is only called when the rectangle actually changed.
    pub fn sync_ime_area(&mut self, sessions: &SessionManager, force: bool) {
        let area = self.ime_area(self.cursor_cell(sessions));
        if !force && !ime::needs_update(self.last_ime_area, area) {
            return;
        }
        self.last_ime_area = Some(area);
        self.window.set_ime_cursor_area(
            PhysicalPosition::new(area.x, area.y),
            PhysicalSize::new(area.width, area.height),
        );
    }

    /// Cell coordinates inside a pane for a pointer position.
    pub fn cell_at(&self, pane: PaneId, x: f64, y: f64) -> Option<(u16, u16)> {
        let rect = self.pane_rect(pane)?;
        let padding = self.padding();
        let origin = (rect.x + padding.x as i32, rect.y + padding.y as i32);
        if x < origin.0 as f64 || y < origin.1 as f64 {
            return None;
        }
        let (col, row) =
            Rect::new(origin.0, origin.1, rect.width, rect.height).to_cell(x, y, self.metrics);
        if col < 0 || row < 0 {
            return None;
        }
        Some((col as u16, row as u16))
    }

    /// Tab index at a pointer position, if the tab strip was hit.
    pub fn tab_at(&self, x: f64, y: f64) -> Option<usize> {
        let strip = self.tab_strip_rect();
        if !strip.contains(x, y) {
            return None;
        }
        if self.config.appearance.tab_bar_position == TabBarPosition::Right {
            return chrome::vertical_tab_hit(
                strip,
                self.tab_row_height(),
                self.workspace.tabs.len(),
                y,
            );
        }
        let widths: Vec<u32> = self
            .workspace
            .tabs
            .iter()
            .map(|tab| self.tab_width(tab))
            .collect();
        chrome::horizontal_tab_hit(strip, &widths, x)
    }

    /// Width of one tab label.
    pub fn tab_width(&self, tab: &Tab) -> u32 {
        let label = self.tab_label(tab);
        let chars = label.chars().count() as f32;
        let extra = if self.config.appearance.compact_tabs {
            16.0
        } else {
            28.0
        };
        ((chars * self.metrics.width) + extra * self.scale).max(48.0 * self.scale) as u32
    }

    /// Label shown in the tab strip.
    pub fn tab_label(&self, tab: &Tab) -> String {
        let mut label = tab_label_of(tab, &self.panes, &self.config.terminal.shell);
        if self.is_tab_broadcasting(tab.id) {
            label.push_str(" [B]");
        }
        label
    }

    /// Whether `tab` currently broadcasts input to all of its panes.
    pub fn is_tab_broadcasting(&self, tab: TabId) -> bool {
        self.broadcast_tabs.contains(&tab)
    }

    /// Whether the currently driven tab broadcasts input to all of its panes.
    pub fn is_broadcasting(&self) -> bool {
        self.is_tab_broadcasting(self.driven_tab_id())
    }

    /// Panes that should receive typed keys and pastes right now.
    pub fn input_target_panes(&self) -> Vec<PaneId> {
        if self.is_broadcasting()
            && let Some(tab) = self.driven_tab()
        {
            return tab.panes();
        }
        self.focused_pane().into_iter().collect()
    }

    /// Currently focused pane of the active tab, ignoring the floating terminal.
    pub fn mosaic_pane(&self) -> Option<PaneId> {
        tab_parent(&self.workspace)
    }

    /// Layout the keyboard drives: the floating terminal's active tab while it is
    /// visible, the active mosaic tab otherwise.
    pub fn driven_tab(&self) -> Option<&Tab> {
        match self.floating.as_ref() {
            Some(floating) if floating.visible => Some(floating.active_tab()),
            _ => self.workspace.active_tab(),
        }
    }

    /// Mutable form of [`WindowUi::driven_tab`].
    pub fn driven_tab_mut(&mut self) -> Option<&mut Tab> {
        match self.floating.as_mut() {
            Some(floating) if floating.visible => Some(floating.active_tab_mut()),
            _ => self.workspace.active_tab_mut(),
        }
    }

    /// Identifier of the tab that currently receives keyboard shortcuts.
    pub fn driven_tab_id(&self) -> TabId {
        match self.floating.as_ref() {
            Some(floating) if floating.visible => floating.active_tab_id(),
            _ => self.workspace.active_tab,
        }
    }

    /// Looks up a tab by identifier across the floating terminal and the mosaic.
    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.floating
            .as_ref()
            .and_then(|floating| floating.tab(id))
            .or_else(|| self.workspace.tab(id))
    }

    /// Mutable lookup of a tab across the floating terminal and the mosaic.
    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        if let Some(tab) = self
            .floating
            .as_mut()
            .and_then(|floating| floating.tab_mut(id))
        {
            return Some(tab);
        }
        self.workspace.tab_mut(id)
    }

    /// Adjusts the ratio of the divider named by its raw identifier.
    ///
    /// A split identifier is unique in the process, so the floating terminal's tree
    /// and the mosaic's are searched in turn and only the owner is resized: dragging
    /// a floating divider never moves a mosaic pane, and the other way round (S7).
    pub fn adjust_split_ratio(&mut self, split: u64, delta: f32) -> bool {
        let layout = self.layout;
        if let Some(rect) = self.floating_content_rect()
            && let Some(floating) = self.floating.as_mut()
            && let Some(id) = split_with_raw(floating.active_tab(), rect, layout, split)
        {
            return floating.active_tab_mut().root.adjust_ratio(id, delta);
        }
        let rect = self.terminal_rect();
        let Some(tab) = self.workspace.active_tab_mut() else {
            return false;
        };
        let Some(id) = split_with_raw(tab, rect, layout, split) else {
            return false;
        };
        tab.root.adjust_ratio(id, delta)
    }

    /// Pane that owns the keyboard right now.
    ///
    /// A visible floating terminal always has the focus; hiding it returns the
    /// keyboard to the mosaic pane the tab had selected all along.
    pub fn focused_pane(&self) -> Option<PaneId> {
        keyboard_pane(self.floating.as_ref(), self.mosaic_pane())
    }

    /// Rectangle of the floating terminal, or `None` when there is none or it is
    /// hidden. It is the single source of truth for drawing, hit testing and the
    /// PTY size of the floating pane.
    pub fn floating_rect(&self) -> Option<Rect> {
        let floating = self.floating.as_ref()?;
        floating
            .visible
            .then(|| chrome::float_rect(self.terminal_rect()))
    }

    /// Sets a transient status message.
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), Instant::now()));
        self.window.request_redraw();
    }

    /// Composes the frame.
    ///
    /// The mosaic is composed first: tab strip, panes, status bar. Everything that
    /// must cover the terminal — the floating terminal and the modal overlays — is
    /// composed into the second layer, which the renderer draws after the mosaic's
    /// glyphs; that is what stops the mosaic's text from painting over the floating
    /// terminal.
    pub fn compose(
        &mut self,
        sessions: &mut SessionManager,
        system: &SystemSnapshot,
        images: &BTreeMap<SessionId, SessionImages>,
    ) -> Frame {
        let opacity = self.config.window.opacity.clamp(0.1, 1.0);
        let mut scene = Scene::with_clear(self.theme.palette.background, opacity);

        self.compose_tab_strip(&mut scene);

        let focused = self.focused_pane();
        let mosaic_broadcasting = self.is_tab_broadcasting(self.workspace.active_tab);
        let rects = self.pane_rects();
        // A mosaic tab frames its panes only once it is split; the images follow the
        // same decision as the glyphs so an image stays on its cells.
        let show_border = pane_shows_border(false, rects.len());
        for (index, (pane, rect)) in rects.iter().enumerate() {
            let live = sessions.for_pane_mut(*pane);
            let Some(session) = live else {
                // A pane without a session (startup failure) still shows its border.
                scene.push_quad(*rect, self.theme.palette.pane_border, 1.0);
                continue;
            };
            let snapshot = session.snapshot();
            let session_id = session.id;
            let in_copy_mode = matches!(&self.overlay, Overlay::CopyMode(cm) if cm.pane == *pane);
            let options = PaintOptions {
                padding: self.padding(),
                draw_cursor: focused == Some(*pane) && self.cursor_phase && !in_copy_mode,
                // The translucent terminal background is painted once by the scene
                // clear; painting the pane background again would compound alpha and
                // make the window look opaque.
                background_alpha: 0.0,
                focused: focused == Some(*pane),
                show_border,
                // Shades are painted as flat blends only when the user asked for
                // foot's substitution; the default keeps the font's dither.
                solid_shades: self.config.font.solid_shades,
            };
            paint::paint_pane(
                &mut scene,
                (index as u64 + 1) * 0x1000,
                *rect,
                &snapshot,
                &self.theme.palette,
                self.metrics,
                options,
                &mut self.renderer.measure(),
            );

            // Images are anchored to buffer lines, so they are drawn from the
            // pane's session and placed on the same grid the glyphs use.
            if let Some(anchored) = images.get(&session_id) {
                self.compose_images(&mut scene, *rect, show_border, &snapshot, anchored);
            }

            if let Some(search) = search_for_pane(focused, *pane, &self.overlay) {
                self.paint_search_highlights(&mut scene, *rect, show_border, &snapshot, search);
            }

            match &self.overlay {
                Overlay::CopyMode(cm) if cm.pane == *pane => {
                    self.paint_copy_mode_cursor(&mut scene, *rect, show_border, &snapshot, cm);
                }
                Overlay::Hints(hints) if hints.pane == *pane => {
                    self.paint_hints_overlay(&mut scene, *rect, show_border, hints);
                }
                _ => {}
            }

            if mosaic_broadcasting {
                let inner = if show_border { rect.shrunk(1) } else { *rect };
                scene.push_quad(
                    Rect::new(inner.x, inner.y, inner.width, 2),
                    BROADCAST_ACCENT,
                    0.95,
                );
            }

            // Both are drawn over the pane's own cells and both belong to the pane that
            // owns the keyboard: the bell's flash marks it, and the composition can only
            // be typed into it.
            if focused == Some(*pane) {
                self.compose_bell_flash(&mut scene, *rect, show_border);
                self.compose_preedit(&mut scene, *rect, show_border, &snapshot);
            }
        }

        self.compose_status_bar(&mut scene, sessions, system);
        let overlay = self.compose_upper_layer(sessions, images);
        Frame { scene, overlay }
    }

    /// Composes the layer drawn after the mosaic: the floating terminal, and the
    /// modal overlays above it.
    ///
    /// Both share one layer because a layer is drawn quads-then-glyphs: the modal
    /// chrome is pushed after the floating terminal's, so a dialog still covers it
    /// exactly as it did while both lived in the mosaic scene, and its own labels
    /// still come last. Nothing covers the floating terminal. The layer is scissored
    /// to its own rectangle (see [`upper_layer_clip`]), so no row of the floating
    /// terminal can paint outside its box.
    fn compose_upper_layer(
        &mut self,
        sessions: &mut SessionManager,
        images: &BTreeMap<SessionId, SessionImages>,
    ) -> Option<Scene> {
        let modal = !matches!(self.overlay, Overlay::None);
        let clip = upper_layer_clip(self.floating_rect(), modal, self.size)?;
        let mut scene = Scene {
            clip: Some(clip),
            ..Scene::default()
        };
        self.compose_floating(&mut scene, sessions, images);
        self.compose_overlay(&mut scene, sessions);
        Some(scene)
    }

    /// Paints the floating terminal into the layer above the mosaic.
    ///
    /// Every floating pane covers its own box with an opaque background, so the
    /// mosaic never shows through its cells, and its rows are clipped to that box by
    /// `paint_pane`'s per-row text bounds. Each pane takes its own scene item id base
    /// (see [`floating_id_base`]), so the shaping cache keeps the floating panes
    /// apart from each other and from the mosaic.
    fn compose_floating(
        &mut self,
        scene: &mut Scene,
        sessions: &mut SessionManager,
        images: &BTreeMap<SessionId, SessionImages>,
    ) {
        let Some(floating) = self.floating.as_ref() else {
            return;
        };
        self.compose_floating_tab_strip(scene);
        let focused = floating.active_pane();
        let floating_broadcasting = self.is_tab_broadcasting(floating.active_tab_id());
        // A floating pane is always framed, split or not: the float is a box drawn
        // over the mosaic, so its border is what separates it from the text behind
        // it. The single-pane float painted one before the float could be split, and
        // its images were inset by it, so the same decision feeds both `paint_pane`
        // and `compose_images` (R3-001).
        let show_border = pane_shows_border(true, floating.pane_count());
        let panes: Vec<(PaneId, SessionId, Rect)> = self
            .floating_pane_rects()
            .into_iter()
            .filter_map(|(pane, rect)| {
                floating
                    .session_of(pane)
                    .map(|session| (pane, session, rect))
            })
            .collect();
        for (index, (pane, session_id, rect)) in panes.into_iter().enumerate() {
            let Some(session) = sessions.get_mut(session_id) else {
                continue;
            };
            let snapshot = session.snapshot();
            let in_copy_mode = matches!(&self.overlay, Overlay::CopyMode(cm) if cm.pane == pane);
            let options = PaintOptions {
                padding: self.padding(),
                // A visible floating terminal always has the focus, so the cursor of
                // its focused pane follows the same blink phase as any other pane.
                draw_cursor: focused == pane && self.cursor_phase && !in_copy_mode,
                // Opaque: the floating terminal covers the mosaic, and the mosaic must
                // not show through its cells.
                background_alpha: 1.0,
                focused: focused == pane,
                show_border,
                solid_shades: self.config.font.solid_shades,
            };
            paint::paint_pane(
                scene,
                floating_id_base(index),
                rect,
                &snapshot,
                &self.theme.palette,
                self.metrics,
                options,
                &mut self.renderer.measure(),
            );
            if let Some(anchored) = images.get(&session_id) {
                self.compose_images(scene, rect, show_border, &snapshot, anchored);
            }
            if let Some(search) = search_for_pane(Some(focused), pane, &self.overlay) {
                self.paint_search_highlights(scene, rect, show_border, &snapshot, search);
            }
            match &self.overlay {
                Overlay::CopyMode(cm) if cm.pane == pane => {
                    self.paint_copy_mode_cursor(scene, rect, show_border, &snapshot, cm);
                }
                Overlay::Hints(hints) if hints.pane == pane => {
                    self.paint_hints_overlay(scene, rect, show_border, hints);
                }
                _ => {}
            }
            if floating_broadcasting {
                let inner = if show_border { rect.shrunk(1) } else { rect };
                scene.push_quad(
                    Rect::new(inner.x, inner.y, inner.width, 2),
                    BROADCAST_ACCENT,
                    0.95,
                );
            }
            if focused == pane {
                self.compose_bell_flash(scene, rect, show_border);
                self.compose_preedit(scene, rect, show_border, &snapshot);
            }
        }
    }

    /// Whether the bell's border flash is on screen right now.
    pub fn bell_flash_active(&self) -> bool {
        self.bell_flash.is_some_and(|until| Instant::now() < until)
    }

    /// Paints the bell's border flash on the focused pane (S6).
    ///
    /// It is an accent-coloured frame just inside the pane's own rectangle, drawn after
    /// the pane's glyphs so nothing can cover it, and confined to that rectangle so a
    /// flash never lights a neighbouring pane or a divider.
    fn compose_bell_flash(&self, scene: &mut Scene, rect: Rect, show_border: bool) {
        if !self.bell_flash_active() {
            return;
        }
        let inner = if show_border { rect.shrunk(1) } else { rect };
        if inner.is_empty() {
            return;
        }
        let thickness = BELL_FLASH_THICKNESS.min(inner.width).min(inner.height);
        let color = self.theme.palette.accent;
        scene.push_quad(
            Rect::new(inner.x, inner.y, inner.width, thickness),
            color,
            1.0,
        );
        scene.push_quad(
            Rect::new(
                inner.x,
                inner.bottom() - thickness as i32,
                inner.width,
                thickness,
            ),
            color,
            1.0,
        );
        scene.push_quad(
            Rect::new(inner.x, inner.y, thickness, inner.height),
            color,
            1.0,
        );
        scene.push_quad(
            Rect::new(
                inner.right() - thickness as i32,
                inner.y,
                thickness,
                inner.height,
            ),
            color,
            1.0,
        );
    }

    /// Paints the input method's composition at the cursor (S4).
    ///
    /// The items are built from the composition's own state and the snapshot's cursor
    /// cell, and they land in the band of the row the cursor is on — which is exactly
    /// how the damage plan learns that this row changed. Nothing is drawn when there is
    /// no composition, so a session that never composes a character looks exactly as it
    /// did before.
    fn compose_preedit(
        &self,
        scene: &mut Scene,
        rect: Rect,
        show_border: bool,
        snapshot: &Snapshot,
    ) {
        let Some(preedit) = self.preedit.as_ref() else {
            return;
        };
        // A hidden cursor is no caret to compose at: `DECTCEM` off means the program
        // asked for no cursor, and the candidate window is already placed by the
        // platform.
        let Some(cursor) = snapshot.cursor.as_ref() else {
            return;
        };
        let inner = if show_border { rect.shrunk(1) } else { rect };
        let cell = CursorCell {
            column: cursor.column,
            row: cursor.row,
        };
        let Some(area) =
            ime::preedit_area(inner, self.padding(), self.metrics, cell, &preedit.text)
        else {
            return;
        };
        push_preedit(
            scene,
            area,
            &preedit.text,
            self.theme.palette.background,
            self.theme.palette.cursor,
            self.theme.palette.foreground,
        );
    }

    /// Queues the images anchored to one pane into the scene.
    ///
    /// The origin, padding and border match `paint::paint_pane`, so an image lands
    /// on the cells it was anchored to instead of a pixel-shifted copy of them. Each
    /// image goes to the layer its `z` names, and each layer is queued in ascending
    /// `z` so the renderer's two passes draw them back to front (S4.5, S4.6).
    fn compose_images(
        &self,
        scene: &mut Scene,
        rect: Rect,
        show_border: bool,
        snapshot: &Snapshot,
        images: &SessionImages,
    ) {
        // Belt and braces around the intake gate: with the option off nothing is
        // decoded, and a frame composed before the next pump must not draw what a
        // previous one left behind either.
        if !self.config.terminal.images || images.is_empty() {
            return;
        }
        let padding = self.padding();
        let inner = if show_border { rect.shrunk(1) } else { rect };
        let grid = ImageGrid {
            origin: (inner.x + padding.x as i32, inner.y + padding.y as i32),
            metrics: self.metrics,
            rows: snapshot.rows,
            cols: snapshot.cols,
            display_offset: snapshot.display_offset,
        };
        let mut layered: Vec<(i32, ImageItem)> = Vec::new();
        for (placement, id, pixels) in images.items() {
            if let Some(item) = image_item(placement, id, pixels, grid) {
                layered.push((placement.z, item));
            }
        }
        // S6/S7/S8: the cells that name a virtual placement draw its slices, and they
        // draw them under the glyphs (a virtual placement carries no `z=`). The index
        // is built once here, so the cell loop below cannot walk the placements.
        let placeholders = images.placeholder_index();
        for (row, column, cell) in placeholder_cells(snapshot) {
            // S6: an unknown image, or one whose pixels are gone, draws nothing.
            let Some(&(placement, texture, pixels)) = placeholders.get(&cell.image_id) else {
                continue;
            };
            if let Some(item) =
                placeholder_item(cell, row, column, placement, texture, pixels, grid)
            {
                layered.push((0, item));
            }
        }
        // The lower layer first: the scene keeps one list with the upper layer at its
        // end, so a later layer cannot split an earlier one in two (see
        // [`Scene::above_start`]).
        let (below, above) = split_image_layers(layered);
        for item in below {
            scene.push_image(item);
        }
        for item in above {
            scene.push_image_above(item);
        }
    }

    fn compose_floating_tab_strip(&self, scene: &mut Scene) {
        let Some(floating) = self.floating.as_ref() else {
            return;
        };
        let strip = self.floating_tab_strip_rect();
        if strip.is_empty() {
            return;
        }
        scene.push_quad(strip, self.theme.palette.tab_bar_background, 1.0);
        let active_id = floating.active_tab_id();
        let mut offset = strip.x + 8;
        for tab in &floating.workspace.tabs {
            let active = tab.id == active_id;
            let width = self.tab_width(tab);
            let tab_rect = Rect::new(offset, strip.y, width, strip.height);
            if active {
                scene.push_quad(tab_rect, self.theme.palette.tab_active_background, 1.0);
                scene.push_quad(
                    Rect::new(tab_rect.x, tab_rect.bottom() - 2, tab_rect.width, 2),
                    self.theme.palette.accent,
                    1.0,
                );
            }
            let label_text = self.fit_label(&self.tab_label(tab), tab_rect.width.saturating_sub(4));
            scene.push_text(TextItem::plain(
                1_400_000 + tab.id.raw(),
                (
                    (offset + 8) as f32,
                    (strip.y + CHROME_PADDING as i32 / 2) as f32,
                ),
                label_text,
                paint::rgba(
                    if active {
                        self.theme.palette.tab_active_foreground
                    } else {
                        self.theme.palette.tab_inactive_foreground
                    },
                    1.0,
                ),
                tab_rect,
            ));
            offset += tab_rect.width as i32;
        }
        scene.push_quad(
            Rect::new(strip.x, strip.bottom() - 1, strip.width, 1),
            self.theme.palette.pane_border,
            1.0,
        );
    }

    fn compose_tab_strip(&self, scene: &mut Scene) {
        let strip = self.tab_strip_rect();
        if strip.is_empty() {
            return;
        }
        scene.push_quad(strip, self.theme.palette.tab_bar_background, 1.0);

        let vertical = self.config.appearance.tab_bar_position == TabBarPosition::Right;
        let mut offset = if vertical { strip.y } else { strip.x + 8 };
        for tab in &self.workspace.tabs {
            let active = tab.id == self.workspace.active_tab;
            let (tab_rect, label_rect, label_pos) = if vertical {
                let height = self.tab_row_height() as i32;
                let rect = Rect::new(strip.x, offset, strip.width, height as u32);
                let label = Rect::new(
                    strip.x + TAB_INDICATOR_WIDTH as i32 + 6,
                    0,
                    strip.width.saturating_sub(TAB_INDICATOR_WIDTH + 12),
                    strip.height,
                );
                (
                    rect,
                    label,
                    (
                        rect.x + TAB_INDICATOR_WIDTH as i32 + 6,
                        offset + CHROME_PADDING as i32 / 2,
                    ),
                )
            } else {
                let width = self.tab_width(tab);
                let rect = Rect::new(offset, strip.y, width, strip.height);
                let label = Rect::new(offset, strip.y, width, strip.height);
                (
                    rect,
                    label,
                    (offset + 8, strip.y + CHROME_PADDING as i32 / 2),
                )
            };

            if active {
                scene.push_quad(tab_rect, self.theme.palette.tab_active_background, 1.0);
                // The active marker follows the strip: a bar under a horizontal tab
                // and a bar on the left edge of a vertical one.
                if vertical {
                    scene.push_quad(
                        Rect::new(tab_rect.x, tab_rect.y, TAB_INDICATOR_WIDTH, tab_rect.height),
                        self.theme.palette.accent,
                        1.0,
                    );
                } else {
                    scene.push_quad(
                        Rect::new(tab_rect.x, tab_rect.bottom() - 2, tab_rect.width, 2),
                        self.theme.palette.accent,
                        1.0,
                    );
                }
            }

            let label_text =
                self.fit_label(&self.tab_label(tab), label_rect.width.saturating_sub(4));
            scene.push_text(TextItem::plain(
                1_000_000 + tab.id.raw(),
                (label_pos.0 as f32, label_pos.1 as f32),
                label_text,
                paint::rgba(
                    if active {
                        self.theme.palette.tab_active_foreground
                    } else {
                        self.theme.palette.tab_inactive_foreground
                    },
                    1.0,
                ),
                label_rect,
            ));

            if vertical {
                offset += tab_rect.height as i32;
                // A subtle separator between stacked tabs.
                if !active {
                    scene.push_quad(
                        Rect::new(strip.x + 8, offset, strip.width.saturating_sub(16), 1),
                        self.theme.palette.pane_border,
                        1.0,
                    );
                }
            } else {
                offset += tab_rect.width as i32;
            }
        }
    }

    fn compose_status_bar(
        &self,
        scene: &mut Scene,
        sessions: &SessionManager,
        system: &SystemSnapshot,
    ) {
        let rect = self.status_rect();
        if rect.is_empty() {
            return;
        }
        scene.push_quad(rect, self.theme.palette.tab_bar_background, 1.0);
        let baseline = (rect.y + CHROME_PADDING as i32 / 2) as f32;

        // Left: what the focused session is doing.
        let mut parts: Vec<String> = Vec::new();
        if let Some(name) = &self.active_workspace {
            parts.push(format!("ws:{name}"));
        }
        if self.is_broadcasting() {
            parts.push("BROADCAST".to_owned());
        }
        if let Some(pane) = self.focused_pane()
            && let Some(session) = sessions.for_pane(pane)
        {
            // S1: the shell's own `OSC 133` marks say whether a command is running and
            // what the last one returned. No marks, no segment: a program that never
            // sends the sequence sees exactly today's status bar.
            if let Some(label) = prompt::prompt_label(
                session.engine.semantic_marks(),
                session.engine.command_started_at(),
                session.engine.last_command_duration(),
                Instant::now(),
            ) {
                parts.push(label);
            }
            if let Some(title) = session.title.clone().or_else(|| session.label.clone()) {
                parts.push(title);
            }
            if let Some(cwd) = &session.cwd {
                parts.push(cwd.display().to_string());
            }
            let (cols, rows) = session.engine.size();
            parts.push(format!("{cols}x{rows}"));
            if session.engine.is_alternate_screen() {
                parts.push("ALT".to_owned());
            }
            if session.engine.has_selection() {
                parts.push("SEL".to_owned());
            }
            if session.search.is_active() {
                parts.push(session.search.indicator());
            }
        }
        if let Some((message, at)) = &self.status
            && at.elapsed() < STATUS_LIFETIME
        {
            parts.push(message.clone());
        }

        let right = self.status_bar_segments(system);
        let left_text = parts.join("  ·  ");
        // The left section never runs under the right one.
        let right_width = right.chars().count() as f32 * self.metrics.width;
        let left_available = (rect.width as f32 - right_width - 24.0).max(0.0) as u32;
        let left_text = self.fit_label(&left_text, left_available);

        scene.push_text(TextItem::plain(
            1_100_000,
            ((rect.x + 8) as f32, baseline),
            left_text,
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));

        if !right.is_empty() {
            let text_width = right.chars().count() as f32 * self.metrics.width;
            let x = (rect.right() as f32 - text_width - 10.0).max(rect.x as f32);
            scene.push_text(TextItem::plain(
                1_100_001,
                (x, baseline),
                right,
                paint::rgba(self.theme.palette.foreground, 1.0),
                rect,
            ));
        }
    }

    /// Right-hand status segments: the hidden floating terminal, CPU, RAM and clock.
    fn status_bar_segments(&self, system: &SystemSnapshot) -> String {
        chrome::status_segments(
            self.floating.as_ref().is_some_and(Floating::is_hidden),
            self.config.appearance.status_bar_cpu,
            self.config.appearance.status_bar_ram,
            self.config.appearance.status_bar_clock,
            &self.config.appearance.clock_format,
            system,
        )
    }

    fn paint_search_highlights(
        &self,
        scene: &mut Scene,
        rect: Rect,
        show_border: bool,
        snapshot: &Snapshot,
        search: &SearchOverlay,
    ) {
        let padding = self.padding();
        let inner = if show_border { rect.shrunk(1) } else { rect };
        let origin_x = inner.x + padding.x as i32;
        let origin_y = inner.y + padding.y as i32;
        let offset = snapshot.display_offset as i32;
        let visible_rows = snapshot.rows as i32;
        for (index, hit) in search.hits.iter().enumerate() {
            let screen_row = hit.line + offset;
            if !(0..visible_rows).contains(&screen_row) {
                continue;
            }
            let y = origin_y + screen_row * self.metrics.height as i32;
            let x = origin_x + (hit.column as f32 * self.metrics.width) as i32;
            let width = ((hit.length as f32) * self.metrics.width).ceil().max(1.0) as u32;
            let color = if index == search.current {
                self.theme.palette.accent
            } else {
                self.theme.palette.selection_background
            };
            scene.push_quad(Rect::new(x, y, width, self.metrics.height), color, 0.65);
        }
    }

    fn paint_copy_mode_cursor(
        &self,
        scene: &mut Scene,
        rect: Rect,
        show_border: bool,
        snapshot: &Snapshot,
        state: &CopyModeState,
    ) {
        let screen_row = state.line + snapshot.display_offset as i32;
        if !(0..snapshot.rows as i32).contains(&screen_row) {
            return;
        }
        let padding = self.padding();
        let inner = if show_border { rect.shrunk(1) } else { rect };
        let origin_x = inner.x + padding.x as i32;
        let origin_y = inner.y + padding.y as i32;
        let x = origin_x + (state.col as f32 * self.metrics.width) as i32;
        let y = origin_y + screen_row * self.metrics.height as i32;
        let width = self.metrics.width.ceil().max(1.0) as u32;
        scene.push_quad(
            Rect::new(x, y, width, self.metrics.height),
            self.theme.palette.accent,
            0.85,
        );
    }

    fn paint_hints_overlay(
        &self,
        scene: &mut Scene,
        rect: Rect,
        show_border: bool,
        hints: &HintsOverlay,
    ) {
        let padding = self.padding();
        let inner = if show_border { rect.shrunk(1) } else { rect };
        let origin_x = inner.x + padding.x as i32;
        let origin_y = inner.y + padding.y as i32;
        let badge_fg = self.theme.palette.accent.contrast_text();
        for (idx, hint) in hints.hints.iter().enumerate() {
            if !hints.typed.is_empty() && !hint.label.starts_with(&hints.typed) {
                continue;
            }
            let y = origin_y + hint.row as i32 * self.metrics.height as i32;
            let x = origin_x + (hint.col as f32 * self.metrics.width) as i32;
            let span_width = ((hint.len as f32) * self.metrics.width).ceil().max(1.0) as u32;
            scene.push_quad(
                Rect::new(x, y, span_width, self.metrics.height),
                self.theme.palette.selection_background,
                0.45,
            );
            let label = hint.label.to_ascii_uppercase();
            let badge_width = ((label.chars().count() as f32) * self.metrics.width + 4.0)
                .ceil()
                .max(1.0) as u32;
            let badge_rect = Rect::new(x, y, badge_width, self.metrics.height);
            scene.push_quad(badge_rect, self.theme.palette.accent, 0.98);
            scene.push_text(TextItem::plain(
                1_700_000 + idx as u64,
                ((x + 2) as f32, y as f32),
                label,
                paint::rgba(badge_fg, 1.0),
                badge_rect,
            ));
        }
    }

    fn compose_overlay(&self, scene: &mut Scene, sessions: &SessionManager) {
        match &self.overlay {
            Overlay::None => {}
            Overlay::Search(search) => {
                let height = self.metrics.height + CHROME_PADDING;
                let rect = Rect::new(
                    0,
                    self.size
                        .height
                        .saturating_sub(height + self.status_bar_height())
                        as i32,
                    self.size.width,
                    height,
                );
                scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.95);
                let text = format!("/{}▏", search.query);
                scene.push_text(TextItem::plain(
                    1_200_000,
                    (
                        (rect.x + 8) as f32,
                        (rect.y + CHROME_PADDING as i32 / 2) as f32,
                    ),
                    text,
                    paint::rgba(self.theme.palette.tab_active_foreground, 1.0),
                    rect,
                ));
                let mut right_parts = Vec::new();
                if search.case_sensitive {
                    right_parts.push("[Aa]".to_owned());
                }
                if search.regex {
                    right_parts.push("[.*]".to_owned());
                }
                let status = if search.regex_error.is_some() {
                    "regex error".to_owned()
                } else if search.query.is_empty() {
                    String::new()
                } else if search.hits.is_empty() {
                    "no match".to_owned()
                } else {
                    format!("{}/{}", search.current + 1, search.hits.len())
                };
                if !status.is_empty() {
                    right_parts.push(status);
                }
                right_parts.push("Alt+C case · Alt+R regex".to_owned());
                let indicator = right_parts.join("  ·  ");
                let color = if search.regex_error.is_some() {
                    astraterm_config::Rgb::new(0xe0, 0x6c, 0x75)
                } else {
                    self.theme.palette.tab_inactive_foreground
                };
                scene.push_text(TextItem::plain(
                    1_200_001,
                    (
                        (rect.right() as f32
                            - (indicator.chars().count() as f32 * self.metrics.width)
                            - 8.0)
                            .max((rect.x + 8) as f32),
                        (rect.y + CHROME_PADDING as i32 / 2) as f32,
                    ),
                    indicator,
                    paint::rgba(color, 1.0),
                    rect,
                ));
            }
            Overlay::Rename(rename) => {
                let height = self.metrics.height + CHROME_PADDING;
                let rect = Rect::new(
                    0,
                    self.size
                        .height
                        .saturating_sub(height + self.status_bar_height())
                        as i32,
                    self.size.width,
                    height,
                );
                scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.95);
                scene.push_text(TextItem::plain(
                    1_210_000,
                    (
                        (rect.x + 8) as f32,
                        (rect.y + CHROME_PADDING as i32 / 2) as f32,
                    ),
                    format!("rename tab: {}▏", rename.buffer),
                    paint::rgba(self.theme.palette.tab_active_foreground, 1.0),
                    rect,
                ));
                scene.push_text(TextItem::plain(
                    1_210_001,
                    (
                        rect.right() as f32 - (28.0 * self.metrics.width) - 8.0,
                        (rect.y + CHROME_PADDING as i32 / 2) as f32,
                    ),
                    "enter save · esc cancel".to_owned(),
                    paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                    rect,
                ));
            }
            Overlay::Confirm(confirm) => {
                let width = (self.size.width as f32 * 0.5).clamp(320.0, 720.0) as u32;
                let line_height = self.metrics.height + CHROME_PADDING;
                let height = line_height * 4;
                let rect = Rect::new(
                    (self.size.width.saturating_sub(width) / 2) as i32,
                    (self.size.height.saturating_sub(height) / 2) as i32,
                    width,
                    height,
                );
                scene.push_quad(rect, self.theme.palette.tab_active_background, 0.98);
                scene.push_quad(
                    Rect::new(rect.x, rect.y, rect.width, 2),
                    self.theme.palette.accent,
                    1.0,
                );
                scene.push_text(TextItem::plain(
                    1_210_000,
                    (
                        (rect.x + 12) as f32,
                        (rect.y + CHROME_PADDING as i32) as f32,
                    ),
                    confirm.message.clone(),
                    paint::rgba(self.theme.palette.foreground, 1.0),
                    rect,
                ));
                scene.push_text(TextItem::plain(
                    1_210_001,
                    (
                        (rect.x + 12) as f32,
                        (rect.y + line_height as i32 * 2) as f32,
                    ),
                    "enter/y confirm   esc/n cancel".to_owned(),
                    paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                    rect,
                ));
            }
            Overlay::Settings(panel) => {
                self.compose_settings(scene, panel, sessions);
            }
            Overlay::Palette(palette) => {
                self.compose_palette(scene, palette);
            }
            Overlay::CopyMode(cm) => {
                self.compose_copy_mode_bar(scene, cm);
            }
            Overlay::Hints(hints) => {
                self.compose_hints_bar(scene, hints);
            }
            Overlay::Shortcuts(shortcuts) => {
                self.compose_shortcuts(scene, shortcuts);
            }
            Overlay::Workspaces(ws) => {
                self.compose_workspaces(scene, ws);
            }
        }
    }

    fn compose_copy_mode_bar(&self, scene: &mut Scene, cm: &CopyModeState) {
        let height = self.metrics.height + CHROME_PADDING;
        let rect = Rect::new(
            0,
            self.size
                .height
                .saturating_sub(height + self.status_bar_height()) as i32,
            self.size.width,
            height,
        );
        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.96);
        let left = if let Some(query) = &cm.inline_search {
            let prefix = if cm.search_forward { '/' } else { '?' };
            format!("[COPY SEARCH] {prefix}{query}▏")
        } else {
            format!("[{}]  line {} col {}", cm.mode.badge(), cm.line, cm.col)
        };
        let baseline = (rect.y + CHROME_PADDING as i32 / 2) as f32;
        scene.push_text(TextItem::plain(
            1_800_000,
            ((rect.x + 8) as f32, baseline),
            left,
            paint::rgba(self.theme.palette.accent, 1.0),
            rect,
        ));
        let help = "hjkl move · v/V/Ctrl+V select · y copy · / search · q/esc exit";
        let help_width = help.chars().count() as f32 * self.metrics.width;
        scene.push_text(TextItem::plain(
            1_800_001,
            (
                (rect.right() as f32 - help_width - 8.0).max((rect.x + 8) as f32),
                baseline,
            ),
            help.to_owned(),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));
    }

    fn compose_hints_bar(&self, scene: &mut Scene, hints: &HintsOverlay) {
        let height = self.metrics.height + CHROME_PADDING;
        let rect = Rect::new(
            0,
            self.size
                .height
                .saturating_sub(height + self.status_bar_height()) as i32,
            self.size.width,
            height,
        );
        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.96);
        let mode = if hints.paste_mode {
            "paste to prompt"
        } else {
            "open / copy"
        };
        let left = if hints.typed.is_empty() {
            format!("[HINTS · {mode}]  {} item(s)", hints.hints.len())
        } else {
            format!("[HINTS · {mode}]  prefix: {}", hints.typed)
        };
        let baseline = (rect.y + CHROME_PADDING as i32 / 2) as f32;
        scene.push_text(TextItem::plain(
            1_810_000,
            ((rect.x + 8) as f32, baseline),
            left,
            paint::rgba(self.theme.palette.accent, 1.0),
            rect,
        ));
        let help = "label open/copy · Shift+label paste · Tab toggle mode · esc cancel";
        let help_width = help.chars().count() as f32 * self.metrics.width;
        scene.push_text(TextItem::plain(
            1_810_001,
            (
                (rect.right() as f32 - help_width - 8.0).max((rect.x + 8) as f32),
                baseline,
            ),
            help.to_owned(),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));
    }

    fn compose_palette(&self, scene: &mut Scene, palette: &PaletteOverlay) {
        scene.push_quad(
            Rect::new(0, 0, self.size.width, self.size.height),
            self.theme.palette.background,
            0.72,
        );

        let width = (self.size.width as f32 * 0.62).clamp(440.0, 820.0) as u32;
        let line_height = (self.metrics.height as f32 * 1.35).max(1.0) as u32;
        let row_count = PALETTE_VISIBLE_ROWS;
        let height = (line_height * (row_count as u32 + 3) + 28)
            .min(self.size.height.saturating_sub(32))
            .max(line_height * 4);
        let rect = Rect::new(
            (self.size.width.saturating_sub(width) / 2) as i32,
            (self.size.height.saturating_sub(height) / 2) as i32,
            width,
            height,
        );

        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.98);
        scene.push_quad(
            Rect::new(rect.x, rect.y, rect.width, 2),
            self.theme.palette.accent,
            1.0,
        );

        let pad_x = rect.x + 14;
        let header_y = rect.y + 10;
        let header_rect = Rect::new(pad_x, header_y, rect.width.saturating_sub(28), line_height);
        let count_text = format!("{}/{}", palette.filtered.len(), palette.items.len());
        let count_width = count_text.chars().count() as f32 * self.metrics.width;
        let prompt_budget = (header_rect.width as f32 - count_width - 16.0).max(0.0) as u32;
        let prompt_text = self.fit_label(&format!("> {}▏", palette.query), prompt_budget);
        scene.push_text(TextItem::plain(
            1_600_000,
            (pad_x as f32, header_y as f32),
            prompt_text,
            paint::rgba(self.theme.palette.tab_active_foreground, 1.0),
            header_rect,
        ));
        scene.push_text(TextItem::plain(
            1_600_001,
            (
                (rect.right() as f32 - 14.0 - count_width).max(pad_x as f32),
                header_y as f32,
            ),
            count_text,
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            header_rect,
        ));

        let sep_y = header_y + line_height as i32 + 2;
        scene.push_quad(
            Rect::new(rect.x + 8, sep_y, rect.width.saturating_sub(16), 1),
            self.theme.palette.pane_border,
            1.0,
        );

        let list_top = sep_y + 6;
        let footer_height = line_height as i32 + 8;
        let max_visible = ((rect.bottom() - footer_height - list_top).max(0) as u32
            / line_height.max(1)) as usize;
        let visible = max_visible.clamp(1, PALETTE_VISIBLE_ROWS);

        if palette.filtered.is_empty() {
            scene.push_text(TextItem::plain(
                1_600_002,
                (pad_x as f32, list_top as f32),
                "No matching command, tab, profile or theme".to_owned(),
                paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                rect,
            ));
        } else {
            for (slot, &item_idx) in palette
                .filtered
                .iter()
                .enumerate()
                .skip(palette.scroll)
                .take(visible)
            {
                let display_row = slot - palette.scroll;
                let y = list_top + display_row as i32 * line_height as i32;
                let item = &palette.items[item_idx];
                let is_selected = slot == palette.selected;
                let row_rect = Rect::new(rect.x + 8, y, rect.width.saturating_sub(16), line_height);

                if is_selected {
                    scene.push_quad(row_rect, self.theme.palette.tab_active_background, 1.0);
                    scene.push_quad(
                        Rect::new(row_rect.x, row_rect.y, TAB_INDICATOR_WIDTH, row_rect.height),
                        self.theme.palette.accent,
                        1.0,
                    );
                }

                let shortcut_width = item.shortcut.chars().count() as f32 * self.metrics.width;
                let reserved = if item.shortcut.is_empty() {
                    24.0
                } else {
                    shortcut_width + 32.0
                };
                let left_budget = (row_rect.width as f32 - reserved).max(0.0) as u32;
                let mut label = format!("[{}] {}", item.category, item.title);
                if !item.subtitle.is_empty() {
                    label.push_str("  ·  ");
                    label.push_str(&item.subtitle);
                }
                let fitted = self.fit_label(&label, left_budget);
                let text_color = if is_selected {
                    self.theme.palette.tab_active_foreground
                } else {
                    self.theme.palette.foreground
                };
                let text_y =
                    y as f32 + (line_height.saturating_sub(self.metrics.height) / 2) as f32;
                scene.push_text(TextItem::plain(
                    1_600_100 + display_row as u64,
                    ((row_rect.x + 10) as f32, text_y),
                    fitted,
                    paint::rgba(text_color, 1.0),
                    row_rect,
                ));

                if !item.shortcut.is_empty() {
                    let shortcut_color = if is_selected {
                        self.theme.palette.accent
                    } else {
                        self.theme.palette.tab_inactive_foreground
                    };
                    scene.push_text(TextItem::plain(
                        1_601_000 + display_row as u64,
                        (
                            (row_rect.right() as f32 - shortcut_width - 10.0)
                                .max((row_rect.x + 10) as f32),
                            text_y,
                        ),
                        item.shortcut.clone(),
                        paint::rgba(shortcut_color, 1.0),
                        row_rect,
                    ));
                }
            }
        }

        let footer_y = rect.bottom() - line_height as i32 - 4;
        scene.push_text(TextItem::plain(
            1_600_003,
            (pad_x as f32, footer_y as f32),
            "enter run  ·  ↑/↓ or ctrl+j/k select  ·  esc cancel".to_owned(),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));
    }

    fn compose_shortcuts(&self, scene: &mut Scene, shortcuts: &ShortcutsOverlay) {
        scene.push_quad(
            Rect::new(0, 0, self.size.width, self.size.height),
            self.theme.palette.background,
            0.78,
        );

        let rect = shortcuts_card_rect(self.size);
        let line_height = (self.metrics.height as f32 * 1.35).max(1.0) as u32;

        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.99);
        scene.push_quad(
            Rect::new(rect.x, rect.y, rect.width, 2),
            self.theme.palette.accent,
            1.0,
        );

        let pad_x = rect.x + 16;
        let inner_width = rect.width.saturating_sub(32);
        let header_y = rect.y + 10;
        let header_rect = Rect::new(pad_x, header_y, inner_width, line_height);

        scene.push_text(TextItem::plain(
            1_900_000,
            (pad_x as f32, header_y as f32),
            "Keyboard Shortcuts".to_owned(),
            paint::rgba(self.theme.palette.accent, 1.0),
            header_rect,
        ));
        let count_text = format!("{}/{}", shortcuts.filtered.len(), shortcuts.rows.len());
        let count_width = count_text.chars().count() as f32 * self.metrics.width;
        scene.push_text(TextItem::plain(
            1_900_001,
            (
                (rect.right() as f32 - 16.0 - count_width).max(pad_x as f32),
                header_y as f32,
            ),
            count_text,
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            header_rect,
        ));

        let filter_y = header_y + line_height as i32 + 2;
        let filter_rect = Rect::new(pad_x, filter_y, inner_width, line_height);
        let filter_text = if shortcuts.query.is_empty() {
            "filter: type to search actions, descriptions or chords…".to_owned()
        } else {
            format!("filter: {}▏", shortcuts.query)
        };
        let filter_color = if shortcuts.query.is_empty() {
            self.theme.palette.tab_inactive_foreground
        } else {
            self.theme.palette.tab_active_foreground
        };
        scene.push_text(TextItem::plain(
            1_900_002,
            (pad_x as f32, filter_y as f32),
            self.fit_label(&filter_text, inner_width),
            paint::rgba(filter_color, 1.0),
            filter_rect,
        ));

        let banner_y = filter_y + line_height as i32;
        let banner_rect = Rect::new(pad_x, banner_y, inner_width, line_height);
        let (banner_text, banner_color) = match &shortcuts.mode {
            ShortcutsMode::Recording { action, .. } => {
                if let Some((msg, is_warn)) = &shortcuts.notice {
                    let color = if *is_warn {
                        BROADCAST_ACCENT
                    } else {
                        self.theme.palette.accent
                    };
                    (msg.clone(), color)
                } else {
                    (
                        format!(
                            "Press new key combination for `{}` (Backspace unbinds · Esc cancels)",
                            action.label()
                        ),
                        self.theme.palette.accent,
                    )
                }
            }
            ShortcutsMode::Browse => match &shortcuts.notice {
                Some((msg, true)) => (msg.clone(), astraterm_config::Rgb::new(0xe0, 0x6c, 0x75)),
                Some((msg, false)) => (msg.clone(), self.theme.palette.accent),
                None => (
                    "Enter records a new key chord · Type anything to filter".to_owned(),
                    self.theme.palette.tab_inactive_foreground,
                ),
            },
        };
        scene.push_text(TextItem::plain(
            1_900_003,
            (pad_x as f32, banner_y as f32),
            self.fit_label(&banner_text, inner_width),
            paint::rgba(banner_color, 1.0),
            banner_rect,
        ));

        let sep_top_y = banner_y + line_height as i32 + 2;
        scene.push_quad(
            Rect::new(rect.x + 8, sep_top_y, rect.width.saturating_sub(16), 1),
            self.theme.palette.pane_border,
            1.0,
        );

        let bottom_reserved = line_height as i32 * 3 + 22;
        let list_top = sep_top_y + 6;
        let list_bottom = rect.bottom() - bottom_reserved;
        let visible = shortcuts_visible_rows_for(rect.height, line_height).clamp(1, 32);

        let recording_action = match &shortcuts.mode {
            ShortcutsMode::Recording { action, .. } => Some(*action),
            ShortcutsMode::Browse => None,
        };

        if shortcuts.filtered.is_empty() {
            scene.push_text(TextItem::plain(
                1_900_007,
                (pad_x as f32, list_top as f32),
                "No shortcuts match the current filter".to_owned(),
                paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                rect,
            ));
        } else {
            for (slot, &row_idx) in shortcuts
                .filtered
                .iter()
                .enumerate()
                .skip(shortcuts.scroll)
                .take(visible)
            {
                let display_row = slot - shortcuts.scroll;
                let y = list_top + display_row as i32 * line_height as i32;
                if y + line_height as i32 > list_bottom {
                    break;
                }
                let row = &shortcuts.rows[row_idx];
                let is_selected = slot == shortcuts.selected;
                let row_rect = Rect::new(rect.x + 8, y, rect.width.saturating_sub(16), line_height);

                if is_selected {
                    scene.push_quad(row_rect, self.theme.palette.tab_active_background, 1.0);
                    scene.push_quad(
                        Rect::new(row_rect.x, row_rect.y, TAB_INDICATOR_WIDTH, row_rect.height),
                        self.theme.palette.accent,
                        1.0,
                    );
                }

                let chord_label = if recording_action == Some(row.action) {
                    "[press keys…]".to_owned()
                } else if row.current_chord.is_empty() {
                    "(unbound)".to_owned()
                } else {
                    row.current_chord.clone()
                };
                let chord_width = chord_label.chars().count() as f32 * self.metrics.width;
                let left_budget = (row_rect.width as f32 - chord_width - 36.0).max(0.0) as u32;
                let custom_mark = if row.is_custom { " *" } else { "" };
                let left_label = format!("[{}] {}{}", row.category, row.label, custom_mark);
                let text_color = if is_selected {
                    self.theme.palette.tab_active_foreground
                } else {
                    self.theme.palette.foreground
                };
                let text_y =
                    y as f32 + (line_height.saturating_sub(self.metrics.height) / 2) as f32;
                scene.push_text(TextItem::plain(
                    1_900_100 + display_row as u64,
                    ((row_rect.x + 10) as f32, text_y),
                    self.fit_label(&left_label, left_budget),
                    paint::rgba(text_color, 1.0),
                    row_rect,
                ));

                let chord_color = if recording_action == Some(row.action) {
                    BROADCAST_ACCENT
                } else if row.is_custom || is_selected {
                    self.theme.palette.accent
                } else {
                    self.theme.palette.tab_inactive_foreground
                };
                scene.push_text(TextItem::plain(
                    1_901_000 + display_row as u64,
                    (
                        (row_rect.right() as f32 - chord_width - 10.0)
                            .max((row_rect.x + 10) as f32),
                        text_y,
                    ),
                    chord_label,
                    paint::rgba(chord_color, 1.0),
                    row_rect,
                ));
            }
        }

        let sep_bot_y = rect.bottom() - bottom_reserved + 2;
        scene.push_quad(
            Rect::new(rect.x + 8, sep_bot_y, rect.width.saturating_sub(16), 1),
            self.theme.palette.pane_border,
            1.0,
        );

        let desc_y = sep_bot_y + 6;
        let meta_y = desc_y + line_height as i32;
        let footer_y = meta_y + line_height as i32 + 2;
        let detail_rect = Rect::new(pad_x, desc_y, inner_width, line_height * 3);

        if let Some(row) = shortcuts.selected_row() {
            scene.push_text(TextItem::plain(
                1_900_004,
                (pad_x as f32, desc_y as f32),
                self.fit_label(row.description, inner_width),
                paint::rgba(self.theme.palette.foreground, 1.0),
                detail_rect,
            ));
            let default_label = if row.default_chord.is_empty() {
                "none"
            } else {
                &row.default_chord
            };
            let meta = if row.is_custom {
                format!(
                    "[keys] {}  ·  default: {}  ·  customized",
                    row.action.as_str(),
                    default_label
                )
            } else {
                format!(
                    "[keys] {}  ·  default: {}",
                    row.action.as_str(),
                    default_label
                )
            };
            scene.push_text(TextItem::plain(
                1_900_005,
                (pad_x as f32, meta_y as f32),
                self.fit_label(&meta, inner_width),
                paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                detail_rect,
            ));
        }

        scene.push_text(TextItem::plain(
            1_900_006,
            (pad_x as f32, footer_y as f32),
            self.fit_label(
                "Enter record · Del unbind · Ctrl+R reset · Ctrl+Shift+R reset all · ↑/↓ move · Esc close",
                inner_width,
            ),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            detail_rect,
        ));
    }

    fn compose_workspaces(&self, scene: &mut Scene, ws: &WorkspacesOverlay) {
        scene.push_quad(
            Rect::new(0, 0, self.size.width, self.size.height),
            self.theme.palette.background,
            0.74,
        );

        let width = (self.size.width as f32 * 0.62).clamp(440.0, 820.0) as u32;
        let line_height = (self.metrics.height as f32 * 1.35).max(1.0) as u32;
        let row_count = ws.visible_rows;
        let height = (line_height * (row_count as u32 + 4) + 32)
            .min(self.size.height.saturating_sub(32))
            .max(line_height * 5);
        let rect = Rect::new(
            (self.size.width.saturating_sub(width) / 2) as i32,
            (self.size.height.saturating_sub(height) / 2) as i32,
            width,
            height,
        );

        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.99);
        scene.push_quad(
            Rect::new(rect.x, rect.y, rect.width, 2),
            self.theme.palette.accent,
            1.0,
        );

        let pad_x = rect.x + 14;
        let inner_width = rect.width.saturating_sub(28);
        let header_y = rect.y + 10;
        let header_rect = Rect::new(pad_x, header_y, inner_width, line_height);

        let header_title = match &ws.active {
            Some(name) => format!("Workspaces  ·  active: {name}"),
            None => "Workspaces".to_owned(),
        };
        scene.push_text(TextItem::plain(
            1_950_000,
            (pad_x as f32, header_y as f32),
            self.fit_label(&header_title, inner_width.saturating_sub(64)),
            paint::rgba(self.theme.palette.accent, 1.0),
            header_rect,
        ));
        let count_text = format!("{}/{}", ws.filtered.len(), ws.items.len());
        let count_width = count_text.chars().count() as f32 * self.metrics.width;
        scene.push_text(TextItem::plain(
            1_950_001,
            (
                (rect.right() as f32 - 14.0 - count_width).max(pad_x as f32),
                header_y as f32,
            ),
            count_text,
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            header_rect,
        ));

        let input_y = header_y + line_height as i32 + 2;
        let input_rect = Rect::new(pad_x, input_y, inner_width, line_height);
        let (input_text, input_color) = match &ws.mode {
            WorkspacesMode::SavePrompt { buffer } => (
                format!("save workspace as: {}▏", buffer),
                self.theme.palette.accent,
            ),
            WorkspacesMode::Browse => {
                if ws.query.is_empty() {
                    (
                        "filter: type to search saved workspaces…".to_owned(),
                        self.theme.palette.tab_inactive_foreground,
                    )
                } else {
                    (
                        format!("filter: {}▏", ws.query),
                        self.theme.palette.tab_active_foreground,
                    )
                }
            }
        };
        scene.push_text(TextItem::plain(
            1_950_002,
            (pad_x as f32, input_y as f32),
            self.fit_label(&input_text, inner_width),
            paint::rgba(input_color, 1.0),
            input_rect,
        ));

        let banner_y = input_y + line_height as i32;
        let banner_rect = Rect::new(pad_x, banner_y, inner_width, line_height);
        let (banner_text, banner_color) = match (&ws.mode, &ws.notice) {
            (WorkspacesMode::SavePrompt { .. }, _) => (
                "Enter saves current windows/tabs/cwds · Esc cancels".to_owned(),
                self.theme.palette.tab_inactive_foreground,
            ),
            (WorkspacesMode::Browse, Some((msg, true))) => {
                (msg.clone(), astraterm_config::Rgb::new(0xe0, 0x6c, 0x75))
            }
            (WorkspacesMode::Browse, Some((msg, false))) => {
                (msg.clone(), self.theme.palette.accent)
            }
            (WorkspacesMode::Browse, None) => (
                "Select a workspace and press Enter, or Ctrl+S to save current layout".to_owned(),
                self.theme.palette.tab_inactive_foreground,
            ),
        };
        scene.push_text(TextItem::plain(
            1_950_003,
            (pad_x as f32, banner_y as f32),
            self.fit_label(&banner_text, inner_width),
            paint::rgba(banner_color, 1.0),
            banner_rect,
        ));

        let sep_y = banner_y + line_height as i32 + 2;
        scene.push_quad(
            Rect::new(rect.x + 8, sep_y, rect.width.saturating_sub(16), 1),
            self.theme.palette.pane_border,
            1.0,
        );

        let list_top = sep_y + 6;
        let footer_height = line_height as i32 + 8;
        let max_visible = ((rect.bottom() - footer_height - list_top).max(0) as u32
            / line_height.max(1)) as usize;
        let visible = max_visible.clamp(1, ws.visible_rows);

        if ws.filtered.is_empty() {
            scene.push_text(TextItem::plain(
                1_950_004,
                (pad_x as f32, list_top as f32),
                "No saved workspaces yet — press Ctrl+S to save the current session".to_owned(),
                paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
                rect,
            ));
        } else {
            for (slot, &idx) in ws.filtered.iter().enumerate().skip(ws.scroll).take(visible) {
                let display_row = slot - ws.scroll;
                let y = list_top + display_row as i32 * line_height as i32;
                let item = &ws.items[idx];
                let is_selected = slot == ws.selected;
                let row_rect = Rect::new(rect.x + 8, y, rect.width.saturating_sub(16), line_height);

                if is_selected {
                    scene.push_quad(row_rect, self.theme.palette.tab_active_background, 1.0);
                    scene.push_quad(
                        Rect::new(row_rect.x, row_rect.y, TAB_INDICATOR_WIDTH, row_rect.height),
                        self.theme.palette.accent,
                        1.0,
                    );
                }

                let meta = format!(
                    "{}w · {}t · {}p{}",
                    item.windows,
                    item.tabs,
                    item.panes,
                    if item.active { "  (active)" } else { "" }
                );
                let meta_width = meta.chars().count() as f32 * self.metrics.width;
                let left_budget = (row_rect.width as f32 - meta_width - 32.0).max(0.0) as u32;
                let text_y =
                    y as f32 + (line_height.saturating_sub(self.metrics.height) / 2) as f32;
                let left_color = if is_selected {
                    self.theme.palette.tab_active_foreground
                } else {
                    self.theme.palette.foreground
                };
                scene.push_text(TextItem::plain(
                    1_950_100 + display_row as u64,
                    ((row_rect.x + 10) as f32, text_y),
                    self.fit_label(&item.name, left_budget),
                    paint::rgba(left_color, 1.0),
                    row_rect,
                ));

                let meta_color = if item.active || is_selected {
                    self.theme.palette.accent
                } else {
                    self.theme.palette.tab_inactive_foreground
                };
                scene.push_text(TextItem::plain(
                    1_951_000 + display_row as u64,
                    (
                        (row_rect.right() as f32 - meta_width - 10.0).max((row_rect.x + 10) as f32),
                        text_y,
                    ),
                    meta,
                    paint::rgba(meta_color, 1.0),
                    row_rect,
                ));
            }
        }

        let footer_y = rect.bottom() - line_height as i32 - 4;
        scene.push_text(TextItem::plain(
            1_950_005,
            (pad_x as f32, footer_y as f32),
            self.fit_label(
                "Enter switch · Ctrl+S save current · Del delete · ↑/↓ move · Esc close",
                inner_width,
            ),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));
    }

    fn compose_settings(
        &self,
        scene: &mut Scene,
        panel: &SettingsPanel,
        _sessions: &SessionManager,
    ) {
        if panel.section == Section::Colors {
            self.compose_colors_section(scene, panel);
            return;
        }

        // Dim the workspace behind the panel but keep it visible for context.
        scene.push_quad(
            Rect::new(0, 0, self.size.width, self.size.height),
            self.theme.palette.background,
            0.86,
        );

        let rect = settings_card_rect(self.size);
        scene.push_quad(rect, self.theme.palette.tab_bar_background, 0.99);
        scene.push_quad(
            Rect::new(rect.x, rect.y, rect.width, 2),
            self.theme.palette.accent,
            1.0,
        );

        // A slightly loose line height reads better for a list of settings.
        let line_height = (self.metrics.height as f32 * 1.30).max(1.0) as i32;
        let left = rect.x + 16;
        let value_column = left + ((rect.width as f32 * 0.34) as i32).max(180);
        let usable_lines = (rect.height.saturating_sub(24) / line_height as u32) as usize;
        let lines = panel.lines();
        let overflow = lines.len().saturating_sub(usable_lines);

        for (index, line) in lines.iter().enumerate() {
            if index < overflow {
                continue;
            }
            let y = rect.y + 14 + (index - overflow) as i32 * line_height;
            let focused = matches!(line.style, PanelStyle::Focused);
            if focused {
                scene.push_quad(
                    Rect::new(
                        rect.x + 6,
                        y - 2,
                        rect.width.saturating_sub(12),
                        line_height as u32,
                    ),
                    self.theme.palette.tab_active_background,
                    1.0,
                );
            }
            let color = match line.style {
                PanelStyle::Tabs => self.theme.palette.accent,
                PanelStyle::Row => self.theme.palette.foreground,
                PanelStyle::Focused => self.theme.palette.tab_active_foreground,
                PanelStyle::Value => self.theme.palette.tab_inactive_foreground,
                PanelStyle::FocusedValue => self.theme.palette.accent,
                PanelStyle::Hint => self.theme.palette.tab_inactive_foreground,
                PanelStyle::Error => astraterm_config::Rgb::new(0xe0, 0x6c, 0x75),
                PanelStyle::Warning => astraterm_config::Rgb::new(0xe5, 0xc0, 0x7b),
                PanelStyle::Editing => self.theme.palette.cursor,
            };
            scene.push_text(TextItem::plain(
                1_300_000 + index as u64,
                (left as f32, y as f32),
                line.text.clone(),
                paint::rgba(color, 1.0),
                rect,
            ));
            if let Some(value) = &line.value {
                let value_color = if focused {
                    self.theme.palette.accent
                } else {
                    self.theme.palette.tab_inactive_foreground
                };
                scene.push_text(TextItem::plain(
                    1_400_000 + index as u64,
                    (value_column as f32, y as f32),
                    value.clone(),
                    paint::rgba(value_color, 1.0),
                    rect,
                ));
            }
        }

        self.compose_settings_feedback(scene);
    }

    fn compose_colors_section(&self, scene: &mut Scene, panel: &SettingsPanel) {
        scene.push_quad(
            Rect::new(0, 0, self.size.width, self.size.height),
            self.theme.palette.background,
            0.86,
        );

        let layout = ColorsLayout::build(self.size, self.metrics, panel);
        let card = layout.card;
        let palette = &self.theme.palette;
        let edited = panel.palette();
        let original = panel.original_palette();
        let entry = panel.palette_entry();
        let current_rgb = entry.get(edited);
        let original_rgb = entry.get(original);

        scene.push_quad(card, palette.tab_bar_background, 0.99);
        draw_quad_outline(scene, card, palette.pane_border, 1.0);
        scene.push_quad(
            Rect::new(card.x, card.y, card.width, 2),
            palette.accent,
            1.0,
        );

        let mut next_id: u64 = 2_000_000;
        macro_rules! push_text {
            ($pos:expr, $text:expr, $color:expr, $clip:expr $(,)?) => {
                scene.push_text(TextItem::plain(
                    next_id,
                    $pos,
                    $text,
                    paint::rgba($color, 1.0),
                    $clip,
                ));
                next_id += 1;
            };
        }

        // 1. Clickable section tabs strip.
        for &(section, tab_rect) in &layout.tabs {
            let active = section == Section::Colors;
            if active {
                scene.push_quad(
                    Rect::new(tab_rect.x, tab_rect.bottom() - 2, tab_rect.width, 2),
                    palette.accent,
                    1.0,
                );
            }
            let text_color = if active {
                palette.accent
            } else {
                palette.tab_inactive_foreground
            };
            push_text!(
                ((tab_rect.x + 6) as f32, (tab_rect.y + 2) as f32),
                section.title().to_owned(),
                text_color,
                tab_rect,
            );
        }

        scene.push_quad(
            Rect::new(
                card.x + 12,
                layout.theme_bar.y - 6,
                card.width.saturating_sub(24),
                1,
            ),
            palette.pane_border,
            1.0,
        );

        // 2. Theme switcher and Save / Reset actions.
        if panel.is_editing_theme_name() {
            let prompt_rect = layout.theme_bar;
            scene.push_quad(prompt_rect, palette.tab_active_background, 1.0);
            draw_quad_outline(scene, prompt_rect, palette.accent, 1.0);
            let buf = panel.edit_buffer().unwrap_or("");
            let msg = format!("Save custom theme as: {buf}▏   (Enter save · Esc cancel)");
            push_text!(
                (
                    (prompt_rect.x + 10) as f32,
                    centered_text_y(prompt_rect, self.metrics),
                ),
                self.fit_label(&msg, prompt_rect.width.saturating_sub(20)),
                palette.accent,
                prompt_rect,
            );
        } else {
            let theme_y = centered_text_y(layout.theme_bar, self.metrics);
            push_text!(
                (layout.theme_bar.x as f32, theme_y),
                "Theme:".to_owned(),
                palette.tab_inactive_foreground,
                layout.theme_bar,
            );
            draw_chip_button(
                scene,
                layout.theme_prev,
                palette.tab_active_background,
                palette.pane_border,
            );
            push_text!(
                (
                    (layout.theme_prev.x + 7) as f32,
                    centered_text_y(layout.theme_prev, self.metrics),
                ),
                "<".to_owned(),
                palette.foreground,
                layout.theme_prev,
            );
            push_text!(
                (
                    (layout.theme_prev.right() + 8) as f32,
                    centered_text_y(layout.theme_bar, self.metrics),
                ),
                self.fit_label(
                    panel.active_theme_name(),
                    (layout.theme_next.x - layout.theme_prev.right() - 16).max(20) as u32,
                ),
                palette.tab_active_foreground,
                layout.theme_bar,
            );
            draw_chip_button(
                scene,
                layout.theme_next,
                palette.tab_active_background,
                palette.pane_border,
            );
            push_text!(
                (
                    (layout.theme_next.x + 7) as f32,
                    centered_text_y(layout.theme_next, self.metrics),
                ),
                ">".to_owned(),
                palette.foreground,
                layout.theme_next,
            );

            draw_chip_button(
                scene,
                layout.save_theme_btn,
                palette.tab_active_background,
                palette.accent,
            );
            push_text!(
                (
                    (layout.save_theme_btn.x + 10) as f32,
                    centered_text_y(layout.save_theme_btn, self.metrics),
                ),
                "Save custom theme".to_owned(),
                palette.tab_active_foreground,
                layout.save_theme_btn,
            );
            draw_chip_button(
                scene,
                layout.reset_theme_btn,
                palette.tab_active_background,
                palette.pane_border,
            );
            push_text!(
                (
                    (layout.reset_theme_btn.x + 10) as f32,
                    centered_text_y(layout.reset_theme_btn, self.metrics),
                ),
                "Reset theme".to_owned(),
                palette.foreground,
                layout.reset_theme_btn,
            );
        }

        scene.push_quad(
            Rect::new(
                card.x + 12,
                layout.body_rect.y - 6,
                card.width.saturating_sub(24),
                1,
            ),
            palette.pane_border,
            1.0,
        );

        // 3. Left column: scrollable list of all 29 theme colour fields.
        for item in &layout.list_rows {
            match item.kind {
                ColorsListRowKind::Header(title) => {
                    push_text!(
                        (
                            (item.rect.x + 4) as f32,
                            centered_text_y(item.rect, self.metrics),
                        ),
                        title.to_owned(),
                        palette.tab_inactive_foreground,
                        item.rect,
                    );
                }
                ColorsListRowKind::Entry(item_entry) => {
                    let selected = item_entry == entry;
                    if selected {
                        scene.push_quad(item.rect, palette.tab_active_background, 1.0);
                        scene.push_quad(
                            Rect::new(
                                item.rect.x,
                                item.rect.y,
                                TAB_INDICATOR_WIDTH,
                                item.rect.height,
                            ),
                            palette.accent,
                            1.0,
                        );
                    }
                    let swatch_size = item.rect.height.saturating_sub(6).clamp(10, 18);
                    let swatch_y = item.rect.y + ((item.rect.height - swatch_size) / 2) as i32;
                    let swatch_rect =
                        Rect::new(item.rect.x + 8, swatch_y, swatch_size, swatch_size);
                    let entry_rgb = item_entry.get(edited);
                    scene.push_quad(swatch_rect, entry_rgb, 1.0);
                    draw_quad_outline(scene, swatch_rect, palette.pane_border, 1.0);

                    let hex = entry_rgb.to_hex();
                    let hex_w = (hex.chars().count() as f32 * self.metrics.width) as u32;
                    let text_y = centered_text_y(item.rect, self.metrics);
                    let label_x = swatch_rect.right() + 8;
                    let label_budget = item
                        .rect
                        .width
                        .saturating_sub((label_x - item.rect.x) as u32 + hex_w + 18);
                    let label_color = if selected {
                        palette.tab_active_foreground
                    } else {
                        palette.foreground
                    };
                    push_text!(
                        (label_x as f32, text_y),
                        self.fit_label(item_entry.label(), label_budget),
                        label_color,
                        item.rect,
                    );
                    let hex_color = if selected {
                        palette.accent
                    } else {
                        palette.tab_inactive_foreground
                    };
                    push_text!(
                        (
                            (item.rect.right() - 12 - hex_w as i32).max(label_x) as f32,
                            text_y
                        ),
                        hex,
                        hex_color,
                        item.rect,
                    );
                }
            }
        }

        // Left column scrollbar track & thumb.
        if layout.scrollbar.height > 8 {
            scene.push_quad(layout.scrollbar, palette.background, 0.7);
            let total = PaletteEntry::ALL.len() as f32;
            let visible = panel.color_list_visible_rows().min(PaletteEntry::ALL.len()) as f32;
            let scroll = panel.color_list_scroll() as f32;
            let thumb_h = ((visible / total) * layout.scrollbar.height as f32)
                .round()
                .clamp(16.0, layout.scrollbar.height as f32) as u32;
            let max_travel = layout.scrollbar.height.saturating_sub(thumb_h) as f32;
            let max_scroll = (total - visible).max(1.0);
            let thumb_y = layout.scrollbar.y + ((scroll / max_scroll) * max_travel).round() as i32;
            scene.push_quad(
                Rect::new(layout.scrollbar.x, thumb_y, layout.scrollbar.width, thumb_h),
                palette.pane_border_focused,
                0.85,
            );
        }

        // Vertical column divider.
        scene.push_quad(layout.divider, palette.pane_border, 1.0);

        // 4. Right column: 2D SV square + Current vs Original comparison.
        let (hue, sat, val) = panel.color_hsv();
        const SV_STEPS: u32 = 20;
        let sq = layout.sv_square;
        for gy in 0..SV_STEPS {
            let y0 = sq.y + (gy * sq.height / SV_STEPS) as i32;
            let y1 = sq.y + ((gy + 1) * sq.height / SV_STEPS) as i32;
            let v_cell = 1.0 - (gy as f32 + 0.5) / SV_STEPS as f32;
            for gx in 0..SV_STEPS {
                let x0 = sq.x + (gx * sq.width / SV_STEPS) as i32;
                let x1 = sq.x + ((gx + 1) * sq.width / SV_STEPS) as i32;
                let s_cell = (gx as f32 + 0.5) / SV_STEPS as f32;
                let cell_rgb = Rgb::from_hsv(hue, s_cell, v_cell);
                scene.push_quad(
                    Rect::new(x0, y0, (x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32),
                    cell_rgb,
                    1.0,
                );
            }
        }
        draw_quad_outline(scene, sq, palette.pane_border, 1.0);
        let cx = sq.x + (sat.clamp(0.0, 1.0) * sq.width.saturating_sub(1) as f32).round() as i32;
        let cy = sq.y
            + ((1.0 - val.clamp(0.0, 1.0)) * sq.height.saturating_sub(1) as f32).round() as i32;
        let ch_color = current_rgb.contrast_text();
        scene.push_quad(
            Rect::new(cx.clamp(sq.x, sq.right() - 1), sq.y, 1, sq.height),
            ch_color,
            0.85,
        );
        scene.push_quad(
            Rect::new(sq.x, cy.clamp(sq.y, sq.bottom() - 1), sq.width, 1),
            ch_color,
            0.85,
        );
        scene.push_quad(
            Rect::new(
                (cx - 3).clamp(sq.x, sq.right() - 7),
                (cy - 3).clamp(sq.y, sq.bottom() - 7),
                7,
                7,
            ),
            Rgb::new(0xe0, 0x4b, 0x4b),
            1.0,
        );
        scene.push_quad(
            Rect::new(
                (cx - 2).clamp(sq.x, sq.right() - 5),
                (cy - 2).clamp(sq.y, sq.bottom() - 5),
                5,
                5,
            ),
            current_rgb,
            1.0,
        );

        let info_title = format!("Editing: {} ({})", entry.label(), entry.toml_key());
        push_text!(
            (layout.info_rect.x as f32, layout.info_rect.y as f32),
            self.fit_label(&info_title, layout.info_rect.width),
            palette.tab_active_foreground,
            layout.info_rect,
        );
        let half_w = layout.compare_rect.width / 2;
        let cur_box = Rect::new(
            layout.compare_rect.x,
            layout.compare_rect.y,
            half_w.max(1),
            layout.compare_rect.height,
        );
        let orig_box = Rect::new(
            cur_box.right(),
            layout.compare_rect.y,
            layout.compare_rect.width.saturating_sub(half_w).max(1),
            layout.compare_rect.height,
        );
        scene.push_quad(cur_box, current_rgb, 1.0);
        scene.push_quad(orig_box, original_rgb, 1.0);
        draw_quad_outline(scene, layout.compare_rect, palette.pane_border, 1.0);
        let cur_fg = current_rgb.contrast_text();
        let orig_fg = original_rgb.contrast_text();
        let box_mid = layout.compare_rect.y + (layout.compare_rect.height as i32 / 2);
        push_text!(
            (
                (cur_box.x + 10) as f32,
                (box_mid - self.metrics.height as i32) as f32
            ),
            "Current".to_owned(),
            cur_fg,
            cur_box,
        );
        push_text!(
            ((cur_box.x + 10) as f32, (box_mid + 2) as f32),
            current_rgb.to_hex().to_ascii_uppercase(),
            cur_fg,
            cur_box,
        );
        push_text!(
            (
                (orig_box.x + 10) as f32,
                (box_mid - self.metrics.height as i32) as f32
            ),
            "Original".to_owned(),
            orig_fg,
            orig_box,
        );
        push_text!(
            ((orig_box.x + 10) as f32, (box_mid + 2) as f32),
            original_rgb.to_hex().to_ascii_uppercase(),
            orig_fg,
            orig_box,
        );

        // 5. HEX toolbar row.
        draw_chip_button(
            scene,
            layout.hex_tag,
            palette.background,
            palette.pane_border,
        );
        push_text!(
            (
                (layout.hex_tag.x + 8) as f32,
                centered_text_y(layout.hex_tag, self.metrics),
            ),
            "HEX".to_owned(),
            palette.tab_inactive_foreground,
            layout.hex_tag,
        );

        let hex_border = if panel.is_editing_hex() {
            palette.accent
        } else {
            palette.pane_border
        };
        draw_chip_button(scene, layout.hex_box, palette.background, hex_border);
        let hex_display = if panel.is_editing_hex() {
            format!("{}▏", panel.edit_buffer().unwrap_or(""))
        } else {
            current_rgb.to_hex().to_ascii_uppercase()
        };
        push_text!(
            (
                (layout.hex_box.x + 10) as f32,
                centered_text_y(layout.hex_box, self.metrics),
            ),
            self.fit_label(&hex_display, layout.hex_box.width.saturating_sub(16)),
            if panel.is_editing_hex() {
                palette.accent
            } else {
                palette.foreground
            },
            layout.hex_box,
        );

        draw_chip_button(
            scene,
            layout.copy_btn,
            palette.tab_active_background,
            palette.pane_border,
        );
        push_text!(
            (
                (layout.copy_btn.x + 10) as f32,
                centered_text_y(layout.copy_btn, self.metrics),
            ),
            "Copy".to_owned(),
            palette.foreground,
            layout.copy_btn,
        );
        draw_chip_button(
            scene,
            layout.revert_btn,
            palette.tab_active_background,
            palette.pane_border,
        );
        push_text!(
            (
                (layout.revert_btn.x + 10) as f32,
                centered_text_y(layout.revert_btn, self.metrics),
            ),
            "Revert".to_owned(),
            palette.foreground,
            layout.revert_btn,
        );

        // 6. RGB / HSV / HSL model radio buttons.
        for &(model, m_rect) in &layout.model_btns {
            let active = panel.color_model() == model;
            let dot = if active { "(●)" } else { "(○)" };
            let label = format!("{dot} {}", model.label());
            push_text!(
                (m_rect.x as f32, centered_text_y(m_rect, self.metrics)),
                label,
                if active {
                    palette.accent
                } else {
                    palette.tab_inactive_foreground
                },
                m_rect,
            );
        }

        // 7. Three channel sliders with gradient tracks & `<` / `>` steppers.
        let labels = panel.color_model().channel_labels();
        let values = panel.channel_values();
        let fracs = panel.channel_fractions();
        for ch in 0..3 {
            let row = layout.sliders[ch];
            let active_ch = panel.active_slider() == ch;
            let lbl = format!("{}: {:>3}", labels[ch], values[ch]);
            push_text!(
                (row.label.x as f32, centered_text_y(row.label, self.metrics)),
                lbl,
                if active_ch {
                    palette.accent
                } else {
                    palette.foreground
                },
                row.label,
            );

            draw_chip_button(
                scene,
                row.dec,
                palette.tab_active_background,
                palette.pane_border,
            );
            push_text!(
                (
                    (row.dec.x + 6) as f32,
                    centered_text_y(row.dec, self.metrics)
                ),
                "<".to_owned(),
                palette.foreground,
                row.dec,
            );

            const TRACK_STEPS: u32 = 24;
            let tr = row.track;
            for step in 0..TRACK_STEPS {
                let x0 = tr.x + (step * tr.width / TRACK_STEPS) as i32;
                let x1 = tr.x + ((step + 1) * tr.width / TRACK_STEPS) as i32;
                let t = (step as f32 + 0.5) / TRACK_STEPS as f32;
                let c = panel.channel_preview_rgb(ch, t);
                scene.push_quad(
                    Rect::new(x0, tr.y, (x1 - x0).max(1) as u32, tr.height),
                    c,
                    1.0,
                );
            }
            draw_quad_outline(
                scene,
                tr,
                if active_ch {
                    palette.accent
                } else {
                    palette.pane_border
                },
                1.0,
            );
            let thumb_w = 8u32;
            let tx = tr.x
                + (fracs[ch].clamp(0.0, 1.0) * tr.width.saturating_sub(thumb_w) as f32).round()
                    as i32;
            let thumb = Rect::new(tx, tr.y - 2, thumb_w, tr.height + 4);
            scene.push_quad(thumb, palette.tab_active_foreground, 1.0);
            draw_quad_outline(scene, thumb, Rgb::BLACK, 1.0);

            draw_chip_button(
                scene,
                row.inc,
                palette.tab_active_background,
                palette.pane_border,
            );
            push_text!(
                (
                    (row.inc.x + 6) as f32,
                    centered_text_y(row.inc, self.metrics)
                ),
                ">".to_owned(),
                palette.foreground,
                row.inc,
            );
        }

        // 8. Hue spectrum bar.
        const HUE_STEPS: u32 = 48;
        let hb = layout.hue_bar;
        for step in 0..HUE_STEPS {
            let x0 = hb.x + (step * hb.width / HUE_STEPS) as i32;
            let x1 = hb.x + ((step + 1) * hb.width / HUE_STEPS) as i32;
            let h_val = ((step as f32 + 0.5) / HUE_STEPS as f32) * 360.0;
            scene.push_quad(
                Rect::new(x0, hb.y, (x1 - x0).max(1) as u32, hb.height),
                Rgb::from_hsv(h_val, 1.0, 1.0),
                1.0,
            );
        }
        draw_quad_outline(scene, hb, palette.pane_border, 1.0);
        let h_thumb_x = hb.x
            + ((hue / 360.0).clamp(0.0, 1.0) * hb.width.saturating_sub(6) as f32).round() as i32;
        let h_thumb = Rect::new(h_thumb_x, hb.y - 2, 6, hb.height + 4);
        scene.push_quad(h_thumb, palette.tab_active_foreground, 1.0);
        draw_quad_outline(scene, h_thumb, Rgb::BLACK, 1.0);

        // 9. Quick-swatch strip of all 16 ANSI colours.
        for (slot, &sw_rect) in layout.swatches.iter().enumerate() {
            let sw_color = edited.ansi[slot];
            scene.push_quad(sw_rect, sw_color, 1.0);
            let is_match = sw_color == current_rgb;
            draw_quad_outline(
                scene,
                sw_rect,
                if is_match {
                    palette.accent
                } else {
                    palette.pane_border
                },
                1.0,
            );
            if is_match {
                let marker_h = sw_rect.height.saturating_sub(10).max(6);
                let marker_y = sw_rect.y + ((sw_rect.height - marker_h) / 2) as i32;
                let marker_x = sw_rect.x + (sw_rect.width as i32 / 2) - 1;
                scene.push_quad(
                    Rect::new(marker_x, marker_y, 3, marker_h),
                    sw_color.contrast_text(),
                    1.0,
                );
            }
        }

        // 10. Optional status message + footer hints.
        if let Some(msg) = panel.message() {
            let msg_rect = Rect::new(
                layout.footer_rect.x,
                layout.footer_rect.y - self.metrics.height as i32 - 4,
                layout.footer_rect.width,
                self.metrics.height + 2,
            );
            push_text!(
                (msg_rect.x as f32, msg_rect.y as f32),
                self.fit_label(msg, msg_rect.width),
                palette.accent,
                msg_rect,
            );
        }
        push_text!(
            (layout.footer_rect.x as f32, layout.footer_rect.y as f32),
            self.fit_label(
                "↑/↓ field  ·  Click/drag picker & sliders  ·  M RGB/HSV/HSL  ·  Enter edit hex  ·  Ctrl+S save theme  ·  Esc close",
                layout.footer_rect.width,
            ),
            palette.tab_inactive_foreground,
            layout.footer_rect,
        );
        let _ = next_id;

        self.compose_settings_feedback(scene);
    }

    /// Repaints the transient status message above the modal dim.
    ///
    /// The settings panel dims every pixel behind it, including the status bar,
    /// so a save or reload notice written there would be unreadable while the
    /// panel is open. Painting it again last keeps the confirmation legible in
    /// the place where the user already looks for status.
    fn compose_settings_feedback(&self, scene: &mut Scene) {
        let Some((message, at)) = &self.status else {
            return;
        };
        if at.elapsed() >= STATUS_LIFETIME {
            return;
        }
        let height = self.status_bar_height();
        let rect = Rect::new(
            0,
            self.size.height.saturating_sub(height) as i32,
            self.size.width,
            height,
        );
        scene.push_quad(rect, self.theme.palette.tab_bar_background, 1.0);
        scene.push_text(TextItem::plain(
            1_500_000,
            (
                (rect.x + 8) as f32,
                (rect.y + CHROME_PADDING as i32 / 2) as f32,
            ),
            message.clone(),
            paint::rgba(self.theme.palette.tab_inactive_foreground, 1.0),
            rect,
        ));
    }

    /// Whether the cursor should blink right now (used to schedule wakeups).
    pub fn should_blink(&self) -> bool {
        self.config.appearance.cursor_blink
            && !self.config.performance.low_power_mode
            && matches!(self.overlay, Overlay::None)
    }

    /// Advances the blink phase.
    pub fn toggle_cursor_phase(&mut self) {
        self.cursor_phase = !self.cursor_phase;
        self.window.request_redraw();
    }
}

fn shortcuts_card_rect(size: Size) -> Rect {
    let width = (size.width as f32 * 0.78).clamp(580.0, 1100.0) as u32;
    let height = (size.height as f32 * 0.84).clamp(400.0, 920.0) as u32;
    Rect::new(
        (size.width.saturating_sub(width) / 2) as i32,
        (size.height.saturating_sub(height) / 2) as i32,
        width,
        height,
    )
}

fn shortcuts_visible_rows_for(card_height: u32, line_height: u32) -> usize {
    let reserved = 10 + line_height * 6 + 32;
    (card_height.saturating_sub(reserved) / line_height.max(1)) as usize
}

/// Number of shortcut rows that fit comfortably inside the floating shortcuts card.
pub fn shortcuts_visible_rows(size: Size, metrics: CellMetrics) -> usize {
    let card = shortcuts_card_rect(size);
    let line_height = (metrics.height as f32 * 1.35).max(1.0) as u32;
    shortcuts_visible_rows_for(card.height, line_height).clamp(4, 32)
}

/// Pushes the instructions that paint one composition at the cursor (S4).
///
/// The composition covers the cells it stands on with the terminal background, marks
/// its end with the cursor colour and writes its text on top, all confined to `area`.
/// It is a free function so the exact instructions — and therefore the bands the damage
/// plan rebuilds — are assertable without a window: the whole item set is clipped to the
/// one row the composition occupies.
pub fn push_preedit(
    scene: &mut Scene,
    area: Rect,
    text: &str,
    background: astraterm_config::Rgb,
    marker: astraterm_config::Rgb,
    foreground: astraterm_config::Rgb,
) {
    if area.is_empty() {
        return;
    }
    scene.push_quad(area, background, 1.0);
    scene.push_quad(
        Rect::new(area.x, area.bottom() - 1, area.width, 1),
        marker,
        1.0,
    );
    scene.push_text(TextItem::plain(
        PREEDIT_ID,
        (area.x as f32, area.y as f32),
        text.to_owned(),
        paint::rgba(foreground, 1.0),
        area,
    ));
}

/// Finds all occurrences of `query` in the visible rows.
///
/// Matching is plain substring matching with optional case folding, mirroring the
/// scrollback search semantics.
#[cfg(test)]
pub fn find_in_snapshot(
    snapshot: &Snapshot,
    query: &str,
    case_sensitive: bool,
) -> Vec<(usize, usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle: Vec<char> = query.chars().collect();
    let mut hits = Vec::new();
    for (row, line) in snapshot.lines.iter().enumerate() {
        let text = line.text();
        let chars: Vec<char> = text.chars().collect();
        if needle.len() > chars.len() {
            continue;
        }
        for index in 0..=(chars.len() - needle.len()) {
            let matches = needle.iter().enumerate().all(|(offset, expected)| {
                let actual = chars[index + offset];
                if case_sensitive {
                    actual == *expected
                } else {
                    actual.to_lowercase().eq(expected.to_lowercase())
                }
            });
            if matches {
                hits.push((row, index, needle.len()));
            }
        }
    }
    hits
}

/// Layout configuration derived from appearance settings.
pub fn layout_config(config: &Config) -> LayoutConfig {
    LayoutConfig {
        divider: config.appearance.divider_thickness.max(1),
        gap: config.appearance.pane_gap,
        min_pane_width: 80,
        min_pane_height: 40,
    }
}

/// Label shown in the tab strip for `tab`.
///
/// An explicit manual `tab.title` always wins; otherwise the active pane's
/// `display_title` (application title, else directory name, else shell) is used.
pub fn tab_label_of(tab: &Tab, panes: &BTreeMap<PaneId, Pane>, shell: &str) -> String {
    if !tab.title.is_empty() {
        return tab.title.clone();
    }
    let pane = tab.zoomed.unwrap_or(tab.active_pane);
    match panes.get(&pane) {
        Some(meta) => {
            let title = meta.display_title(shell);
            if tab.zoomed.is_some() {
                format!("{title} [z]")
            } else {
                title
            }
        }
        None => "shell".to_owned(),
    }
}

/// Returns the active search overlay only for the pane that owns keyboard focus,
/// so highlights computed against the focused pane never bleed onto sibling splits
/// or onto mosaic panes behind a visible floating terminal.
fn search_for_pane(
    focused: Option<PaneId>,
    pane: PaneId,
    overlay: &Overlay,
) -> Option<&SearchOverlay> {
    if focused != Some(pane) {
        return None;
    }
    match overlay {
        Overlay::Search(search) => Some(search),
        _ => None,
    }
}

/// Split identifier of `tab`'s divider whose raw value is `raw`.
///
/// The identifier itself is the workspace crate's, which keeps it private behind
/// `raw`; the divider list is how the UI gets a real one back from [`SplitIdRef`].
fn split_with_raw(tab: &Tab, rect: Rect, config: LayoutConfig, raw: u64) -> Option<SplitId> {
    tab.dividers(rect, config)
        .into_iter()
        .find(|(split, _, _)| split.raw() == raw)
        .map(|(split, _, _)| split)
}

/// What the application should do with a window when a session's child exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCleanup {
    /// Another pane survives in the same tab: close just this pane.
    ClosePane(PaneId),
    /// This was the tab's only pane but another tab exists: close the tab.
    CloseTab(TabId),
    /// This is the last pane of the last tab: keep it visible, close nothing.
    KeepOpen,
}

/// Decides the cleanup for an exited session.
///
/// Keeping the metadata of a pane that cannot be closed is what prevents a zombie
/// pane: a pane with no session and no metadata neither renders nor closes.
pub fn plan_exit_cleanup(workspace: &WindowState, pane: PaneId) -> ExitCleanup {
    let Some(tab) = workspace
        .tabs
        .iter()
        .find(|tab| tab.panes().contains(&pane))
    else {
        return ExitCleanup::KeepOpen;
    };
    if tab.pane_count() > 1 {
        return ExitCleanup::ClosePane(pane);
    }
    if workspace.tabs.len() > 1 {
        return ExitCleanup::CloseTab(tab.id);
    }
    ExitCleanup::KeepOpen
}

// --- Terminal images ---------------------------------------------------------

/// Generation carried by every image item.
///
/// A decoded image never changes its bytes, so its generation never changes
/// either and a redraw reuses the texture the cache already holds. A different
/// image arrives as a different `id`, which is what forces an upload; deriving
/// the generation from the frame counter would re-upload every image on every
/// frame.
pub const IMAGE_GENERATION: u64 = 1;

/// Cells an image covers, from its pixel size and the pane's cell metrics.
///
/// The anchoring model stores sizes in cells, so an image is rounded up to whole
/// cells (a 100x50 image in 8x16 cells is 13 columns by 4 rows) and never
/// occupies zero cells.
pub fn image_cells(pixels: (u32, u32), metrics: CellMetrics) -> (u16, u16) {
    let cell_width = metrics.width.max(1.0);
    let cell_height = metrics.height.max(1) as f32;
    let columns = (pixels.0 as f32 / cell_width).ceil().max(1.0);
    let rows = (pixels.1 as f32 / cell_height).ceil().max(1.0);
    (clamp_cells(columns), clamp_cells(rows))
}

fn clamp_cells(value: f32) -> u16 {
    value.min(u16::MAX as f32) as u16
}

/// Cells a placement asked for with `c=`/`r=`, or the automatic count when it named
/// none (S4.1).
///
/// `c=0` and `r=0` never reach here as `Some`: the decoder normalises them to the
/// automatic size. A cell count of zero still cannot be drawn, so the box is at least
/// one cell and at most what `u16` can name — the same clamp the automatic path uses.
fn hint_cells(named: Option<u32>, automatic: u16) -> u16 {
    match named {
        Some(cells) => cells.clamp(1, u16::MAX as u32) as u16,
        None => automatic,
    }
}

/// Cell box of one placement, from kitty's `c=`/`r=` and the image's own pixels.
///
/// With both named, the box is exactly what the sender asked for. With one named,
/// the other one follows the image's aspect ratio, so naming only the width never
/// distorts the picture (S9.4). With neither, the box is the automatic one, which is
/// the size every placement had before `c=`/`r=` were read (S9.7).
fn placement_cells(hints: PlacementHints, pixels: (u32, u32), metrics: CellMetrics) -> (u16, u16) {
    let (natural_cols, natural_rows) = image_cells(pixels, metrics);
    let cell_width = metrics.width.max(1.0);
    let cell_height = metrics.height.max(1) as f32;
    let width = pixels.0.max(1) as f32;
    let height = pixels.1.max(1) as f32;
    match (hints.columns, hints.rows) {
        (None, None) => (natural_cols, natural_rows),
        (Some(columns), Some(rows)) => (
            hint_cells(Some(columns), natural_cols),
            hint_cells(Some(rows), natural_rows),
        ),
        (Some(columns), None) => {
            let columns = hint_cells(Some(columns), natural_cols);
            let box_width = columns as f32 * cell_width;
            let rows = (box_width * height / width / cell_height).ceil().max(1.0);
            (columns, clamp_cells(rows))
        }
        (None, Some(rows)) => {
            let rows = hint_cells(Some(rows), natural_rows);
            let box_height = rows as f32 * cell_height;
            let columns = (box_height * width / height / cell_width).ceil().max(1.0);
            (clamp_cells(columns), rows)
        }
    }
}

/// The placement one kitty header asks for at `anchor_line`/`column`.
///
/// One place builds the geometry for both a transfer that draws (`a=T`) and a later
/// placement (`a=p`), so the two cannot disagree about what a field means (S9.1,
/// S9.5).
fn placement_from_hints(
    protocol: ImageProtocol,
    anchor_line: i32,
    column: usize,
    hints: PlacementHints,
    pixels: (u32, u32),
    metrics: CellMetrics,
) -> ImagePlacement {
    let (cols, rows) = placement_cells(hints, pixels, metrics);
    ImagePlacement {
        protocol,
        anchor_line,
        column: column.min(u16::MAX as usize) as u16,
        cols,
        rows,
        source: SourceRect {
            x: hints.x,
            y: hints.y,
            width: hints.width,
            height: hints.height,
        },
        origin: (hints.offset_x, hints.offset_y),
        scaled: hints.columns.is_some() || hints.rows.is_some(),
        z: hints.z,
        placement_id: hints.placement_id,
    }
}

/// The cell grid an image is anchored to, in device pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageGrid {
    /// Top-left corner of the first cell of the pane.
    pub origin: (i32, i32),
    /// Cell metrics of the pane.
    pub metrics: CellMetrics,
    /// Rows the pane shows.
    pub rows: u16,
    /// Columns the pane shows.
    pub cols: u16,
    /// Lines scrolled back from the live bottom, so an image follows the view.
    pub display_offset: usize,
}

/// Destination rectangle and source sub-rectangle of one drawn image.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageRect {
    /// Where it lands on the canvas, in device pixels, clipped to the grid.
    pub rect: Rect,
    /// Source sub-rectangle as `u0, v0, u1, v1`, for the part that is visible.
    pub uv: [f32; 4],
}

/// Places one anchored image on the grid, clipping what falls outside it.
///
/// `pixels` is the image's own size. Two independent things decide the result
/// (S9.4, S9.5):
///
/// * the **source rectangle** (`x=`, `y=`, `w=`, `h=`) names which pixels of the
///   image the placement shows. It is narrowed to the pixels that exist, and the
///   texture coordinates come from it and from nothing else;
/// * the **cell box** (`c=`, `r=`) names where the result lands. A box the sender
///   named is a scale target: the source is fitted into it preserving its aspect ratio
///   and centred, so it letterboxes or pillarboxes instead of being cropped (S9.4).
///   The automatic box — the one no `c=`/`r=` asked for — keeps stretching the image
///   to whole cells exactly as it always did (S9.7).
///
/// The placement's `origin` is kitty's capital `X=`/`Y=`: it slides the drawn
/// rectangle inside the anchor cell, and never moves the source window (S9.5).
///
/// The two clips compose in the order S4.9 fixes: the source is first narrowed to the
/// pixels that exist, then the drawn rectangle is narrowed to the grid. A placement
/// whose source window starts past the image's pixels draws nothing at all and
/// returns `None` (S4.3).
///
/// Returns `None` when no part of it is on the grid: scrolled past the top, below
/// the last row, past the last column or outside its own image. Culling here is what
/// keeps a stale anchor from drawing over the chrome or a neighbouring pane, because
/// the image pipeline has no clip rectangle of its own.
pub fn image_rect(
    placement: &ImagePlacement,
    pixels: (u32, u32),
    grid: ImageGrid,
) -> Option<ImageRect> {
    let (source_x, source_y, source_width, source_height) =
        source_pixels(placement.source, pixels)?;
    let image_width = pixels.0.max(1) as f32;
    let image_height = pixels.1.max(1) as f32;
    let u0 = source_x / image_width;
    let v0 = source_y / image_height;
    let du = source_width / image_width;
    let dv = source_height / image_height;

    if placement.scaled {
        return scaled_rect(
            placement,
            grid,
            (source_width, source_height),
            [u0, v0, du, dv],
        );
    }

    let total_rows = placement.rows.max(1) as i32;
    let total_columns = placement.cols.max(1) as i32;
    let screen_row = placement.anchor_line + grid.display_offset as i32;
    let column = placement.column as i32;

    let top = screen_row.max(0);
    let bottom = (screen_row + total_rows).min(grid.rows as i32);
    let left = column.max(0);
    let right = (column + total_columns).min(grid.cols as i32);
    if bottom <= top || right <= left {
        return None;
    }

    let cell_width = grid.metrics.width.max(1.0);
    let cell_height = grid.metrics.height.max(1) as i32;

    // Column edges are truncated and the width is rounded up, exactly like
    // `paint::paint_cell_backgrounds` and the glyph positions: a fractional cell
    // width must not shift an image a pixel away from the text it sits behind. The
    // origin then slides the rectangle inside the anchor cell.
    let x = grid.origin.0 + (left as f32 * cell_width) as i32 + placement.origin.0 as i32;
    let y = grid.origin.1 + top * cell_height + placement.origin.1 as i32;
    let width = (((right - left) as f32) * cell_width).ceil().max(1.0) as u32;
    let height = (bottom - top) as u32 * cell_height as u32;

    // What the pane shows of the box, as a fraction of it: the grid clip narrows the
    // source rectangle in the same proportion as it narrows the rectangle itself.
    let visible_left = (left - column) as f32 / total_columns as f32;
    let visible_top = (top - screen_row) as f32 / total_rows as f32;
    let visible_right = (right - column) as f32 / total_columns as f32;
    let visible_bottom = (bottom - screen_row) as f32 / total_rows as f32;

    Some(ImageRect {
        rect: Rect::new(x, y, width, height),
        uv: [
            u0 + visible_left * du,
            v0 + visible_top * dv,
            u0 + visible_right * du,
            v0 + visible_bottom * dv,
        ],
    })
}

/// The part of the image [`SourceRect`] names, in pixels, narrowed to the image.
///
/// `None` when the rectangle names no pixel at all: a source that starts at or past
/// the last row or column, or one whose width or height is zero (S4.3).
fn source_pixels(source: SourceRect, pixels: (u32, u32)) -> Option<(f32, f32, f32, f32)> {
    let (image_width, image_height) = (pixels.0.max(1), pixels.1.max(1));
    if source.x >= image_width || source.y >= image_height {
        return None;
    }
    let width = source
        .width
        .unwrap_or(image_width - source.x)
        .min(image_width - source.x);
    let height = source
        .height
        .unwrap_or(image_height - source.y)
        .min(image_height - source.y);
    if width == 0 || height == 0 {
        return None;
    }
    Some((
        source.x as f32,
        source.y as f32,
        width as f32,
        height as f32,
    ))
}

/// Draws a placement whose `c=`/`r=` box is a scale target (S9.4).
///
/// The source is scaled to fit the box preserving its aspect ratio and centred in
/// it, so a wider box leaves bars at the sides and a taller one leaves bars above and
/// below. The grid clip only narrows the result, and it narrows the texture
/// coordinates with it, so the drawn rectangle and the uv stay proportional.
fn scaled_rect(
    placement: &ImagePlacement,
    grid: ImageGrid,
    source: (f32, f32),
    uv: [f32; 4],
) -> Option<ImageRect> {
    let total_rows = placement.rows.max(1) as f32;
    let total_columns = placement.cols.max(1) as f32;
    let screen_row = placement.anchor_line + grid.display_offset as i32;
    let column = placement.column as i32;
    let cell_width = grid.metrics.width.max(1.0);
    let cell_height = grid.metrics.height.max(1) as f32;

    let box_x = grid.origin.0 as f32 + column as f32 * cell_width + placement.origin.0 as f32;
    let box_y = grid.origin.1 as f32 + screen_row as f32 * cell_height + placement.origin.1 as f32;
    let box_width = total_columns * cell_width;
    let box_height = total_rows * cell_height;

    let (source_width, source_height) = source;
    let scale = (box_width / source_width).min(box_height / source_height);
    let drawn_width = source_width * scale;
    let drawn_height = source_height * scale;
    let left = box_x + (box_width - drawn_width) / 2.0;
    let top = box_y + (box_height - drawn_height) / 2.0;

    let pane_left = grid.origin.0 as f32;
    let pane_top = grid.origin.1 as f32;
    let pane_right = pane_left + grid.cols as f32 * cell_width;
    let pane_bottom = pane_top + grid.rows as f32 * cell_height;
    let visible_left = left.max(pane_left);
    let visible_top = top.max(pane_top);
    let visible_right = (left + drawn_width).min(pane_right);
    let visible_bottom = (top + drawn_height).min(pane_bottom);
    if visible_right <= visible_left || visible_bottom <= visible_top {
        return None;
    }

    let [u0, v0, du, dv] = uv;
    Some(ImageRect {
        rect: Rect::new(
            visible_left as i32,
            visible_top as i32,
            (visible_right - visible_left).ceil().max(1.0) as u32,
            (visible_bottom - visible_top).ceil().max(1.0) as u32,
        ),
        uv: [
            u0 + (visible_left - left) / drawn_width * du,
            v0 + (visible_top - top) / drawn_height * dv,
            u0 + (visible_right - left) / drawn_width * du,
            v0 + (visible_bottom - top) / drawn_height * dv,
        ],
    })
}

/// Whether a placement's source window starts past the image's own pixels, so no
/// part of it can be drawn (S4.3).
///
/// The window's origin only ever moves right and down, so it is entirely outside as
/// soon as it starts at or past the last pixel of either axis. The size (`w=`/`h=`)
/// does not matter here: a window that starts inside but ends outside shows the part
/// that exists.
pub fn source_window_is_outside(origin: (u32, u32), pixels: (u32, u32)) -> bool {
    origin.0 >= pixels.0 || origin.1 >= pixels.1
}

/// Scene item for one anchored image, or `None` when it is not on screen.
pub fn image_item(
    placement: &ImagePlacement,
    id: u64,
    pixels: &Arc<ImagePixels>,
    grid: ImageGrid,
) -> Option<ImageItem> {
    let placed = image_rect(placement, (pixels.width, pixels.height), grid)?;
    Some(ImageItem::new(id, placed.rect, Arc::clone(pixels), IMAGE_GENERATION).with_uv(placed.uv))
}

// --- Unicode placeholders (S6, S7, S8) --------------------------------------

/// One placeholder cell resolved against its diacritics and its neighbours.
///
/// `image_id` is the image the cell names and `row`/`column` are the cell's
/// coordinates inside that image's grid — in other words, which slice of the picture
/// the cell shows (S8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceholderCell {
    pub image_id: u32,
    pub row: u32,
    pub column: u32,
}

/// The image id a placeholder cell's foreground colour names (S6).
///
/// A palette index is the id's low byte, because 256-colour mode has only eight bits
/// to spend on it; a truecolour value is the whole 24-bit id. A cell left at the
/// theme's default foreground names no image at all, and draws nothing.
fn placeholder_image_id(color: SnapshotColor) -> Option<u32> {
    match color {
        SnapshotColor::Default => None,
        SnapshotColor::Indexed(index) => Some(u32::from(index)),
        SnapshotColor::Rgb(r, g, b) => {
            Some((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
        }
    }
}

/// Resolves one placeholder cell, applying the protocol's left-to-right inheritance
/// for missing trailing diacritics (S6).
///
/// The spec document states the rule as: "Missing trailing diacritics are inherited
/// from the cell to the left, under three conditions spelled out in the protocol
/// (same foreground and underline colours, and the expected row/column
/// continuation). Left-to-right application means a client may send only the row
/// diacritic of the first column." All three are enforced here:
///
/// * the foreground colour — the image id — must be the same as the left cell's;
/// * the underline colour — the placement id — is not recorded per cell by this
///   terminal, so it is the same everywhere and the condition holds by construction;
/// * the continuation must be the expected one: an inherited column is the left
///   cell's column plus one in the same row, so a jump is not a continuation.
///
/// `left` is the resolved placeholder of the cell immediately to the left and its
/// foreground colour, or `None` when that cell was not a placeholder.
fn resolve_placeholder(
    cell: &CellSnapshot,
    left: Option<(SnapshotColor, PlaceholderCell)>,
) -> Option<PlaceholderCell> {
    let low = placeholder_image_id(cell.fg)?;
    // Up to three diacritics, in the order the protocol gives them: row, column and
    // the most significant byte of the image id. An index past the end of the table
    // is not a diacritic this terminal knows, so the cell draws nothing (S6).
    let mut given: [Option<u32>; 3] = [None; 3];
    for (slot, diacritic) in given.iter_mut().zip(cell.zerowidth()) {
        *slot = Some(u32::try_from(kitty_diacritics::index_of(*diacritic)?).ok()?);
    }
    let left = left.filter(|(fg, _)| *fg == cell.fg).map(|(_, cell)| cell);
    let row = match given[0] {
        Some(row) => row,
        // Not even a row diacritic: the run continues the row to the left, and with
        // no cell to the left there is nothing to continue.
        None => left?.row,
    };
    // A row starts a new run, so a cell with no diacritic and no cell to its left is
    // column 0 — the form kitty's documentation sends for the first cell of a line.
    let column = match given[1] {
        Some(column) => column,
        None => match left {
            Some(left) if left.row == row => left.column.checked_add(1)?,
            // A left cell in another row is a jump, not a continuation.
            Some(_) => return None,
            None => 0,
        },
    };
    // A missing third diacritic is the left cell's most significant byte, which is
    // zero for every id a 24-bit colour or a palette index can name.
    let msb = match given[2] {
        Some(msb) => msb,
        None => left.map_or(0, |left| left.image_id >> 24),
    };
    // The third diacritic is a byte of the id, so an index past 255 is not one: the
    // table runs to 296, and shifting that into the top byte of a `u32` would wrap it
    // into a different image id instead of drawing nothing (S6).
    if msb > u8::MAX as u32 {
        return None;
    }
    Some(PlaceholderCell {
        image_id: low | (msb << 24),
        row,
        column,
    })
}

/// Every placeholder cell of the visible rows, in reading order (S6).
///
/// One entry per cell at most, so the result is bounded by the grid the pane shows —
/// at most `rows × cols` entries — and the vector grows only for cells that resolve,
/// which is what keeps a frame with no placeholders from allocating at all (S8).
/// Inverse and a `zerowidth` that does not decode are the cell's own problem: neither
/// stops the run, because the cell to the left of a broken one is still a
/// placeholder.
pub fn placeholder_cells(snapshot: &Snapshot) -> Vec<(usize, usize, PlaceholderCell)> {
    let mut cells = Vec::new();
    for (row, line) in snapshot.lines.iter().enumerate() {
        // Inheritance is left to right inside one row and never across rows: a run
        // that wrapped would have sent the row diacritic again.
        let mut left: Option<(SnapshotColor, PlaceholderCell)> = None;
        for (column, cell) in line.cells.iter().enumerate() {
            if cell.ch != paint::PLACEHOLDER_GLYPH {
                left = None;
                continue;
            }
            let resolved = resolve_placeholder(cell, left);
            if let Some(placeholder) = resolved {
                cells.push((row, column, placeholder));
            }
            left = resolved.map(|placeholder| (cell.fg, placeholder));
        }
    }
    cells
}

/// Scene item for one placeholder cell, or `None` when it draws nothing (S6, S8).
///
/// The cell's own screen position is the rectangle: the client moved the image by
/// moving the text, and the diacritics only say which slice goes in that cell. The
/// slice is the cell's fraction of the box — not of the picture — so a box larger than
/// the image's natural cell count simply shows each slice in a larger cell, and a cell
/// whose coordinates fall outside the box is skipped rather than clamped.
pub fn placeholder_item(
    cell: PlaceholderCell,
    screen_row: usize,
    screen_column: usize,
    placement: &VirtualPlacement,
    texture: u64,
    pixels: &Arc<ImagePixels>,
    grid: ImageGrid,
) -> Option<ImageItem> {
    if screen_row >= grid.rows as usize || screen_column >= grid.cols as usize {
        return None;
    }
    // `c=`/`r=` are the box the sender named; an absent one is the cell count the
    // pixels imply, which is the default the protocol gives it (S5).
    let (natural_columns, natural_rows) = image_cells((pixels.width, pixels.height), grid.metrics);
    let columns = u32::from(hint_cells(placement.columns, natural_columns)).max(1);
    let rows = u32::from(hint_cells(placement.rows, natural_rows)).max(1);
    if cell.column >= columns || cell.row >= rows {
        return None;
    }

    let cell_width = grid.metrics.width.max(1.0);
    let cell_height = grid.metrics.height.max(1);
    let rect = Rect::new(
        grid.origin.0 + (screen_column as f32 * cell_width) as i32,
        grid.origin.1 + screen_row as i32 * cell_height as i32,
        cell_width.ceil() as u32,
        cell_height,
    );
    let uv = [
        cell.column as f32 / columns as f32,
        cell.row as f32 / rows as f32,
        (cell.column + 1) as f32 / columns as f32,
        (cell.row + 1) as f32 / rows as f32,
    ];
    Some(ImageItem::new(texture, rect, Arc::clone(pixels), IMAGE_GENERATION).with_uv(uv))
}

/// Splits one pane's images into the layer under the glyphs and the layer over
/// them, each ordered by `z` ascending (S4.5, S4.6).
///
/// `z` decides the layer and never arrival: `0`, negative and absent stay under the
/// text, which is where every image drawn before this slice was, and only a
/// positive `z` lifts the image over the glyphs. Putting `0` on top instead would
/// have brought every image that already worked to the front in one step (S4.5).
/// The sort is stable, so images at the same `z` keep the order they arrived in
/// (S3.10).
pub fn split_image_layers(items: Vec<(i32, ImageItem)>) -> (Vec<ImageItem>, Vec<ImageItem>) {
    let mut below = Vec::new();
    let mut above = Vec::new();
    for (z, item) in items {
        if z > 0 {
            above.push((z, item));
        } else {
            below.push((z, item));
        }
    }
    below.sort_by_key(|(z, _)| *z);
    above.sort_by_key(|(z, _)| *z);
    (
        below.into_iter().map(|(_, item)| item).collect(),
        above.into_iter().map(|(_, item)| item).collect(),
    )
}

/// Whether the anchors still name lines on the screen that is now displayed.
///
/// An image is anchored to buffer lines of the grid it arrived on, and the primary
/// and alternate grids have independent lines: entering the alternate screen
/// discards the primary anchors, and leaving it discards the alternate ones.
/// Nothing is re-anchored, because the model can only drop.
pub fn images_survive_alt_switch(was_alternate: bool, is_alternate: bool) -> bool {
    was_alternate == is_alternate
}

/// One anchored image and the texture it draws with.
///
/// It carries no identity of its own: the registration key (`i=`) lives once, in
/// [`ImageStore::images`], so the registry and the pixels can never disagree about
/// which image an id names. The `serial` is what keeps the two lists paired when an
/// eviction removes an entry from the middle of the registry (S9.3).
struct AnchoredImage {
    /// Registration key of the [`StoredImage`] these pixels belong to.
    serial: u64,
    /// Texture identifier, assigned once so the cache never re-uploads it.
    /// A replacement renews it, because the bytes behind it changed.
    id: u64,
    pixels: Arc<ImagePixels>,
}

/// Most query answers one [`SessionImages::intake`] call may queue (S5.6).
///
/// This is the one place where a program's bytes end up being written into a
/// program's own PTY, so the answer channel is bounded on frequency as well as on
/// size: a sender that asks a thousand times gets eight answers and one count of
/// the rest.
pub const MAX_REPLIES_PER_CALL: usize = 8;

/// Most bytes one query answer may occupy (S5.6).
///
/// A kitty answer is `ESC _ G i=<id>;OK ESC \\`, so the fixed format is far below
/// this bound; it exists so the bound is enforced by the code and not by the
/// current wording of the answer.
pub const MAX_REPLY_BYTES: usize = 512;

/// The terminator every kitty answer ends with (`ESC \\`, the APC string
/// terminator).
const KITTY_APC_END: &[u8] = b"\x1b\\";

/// The decoded images of one session: anchors, pixels and a byte budget.
///
/// [`ImageStore`] holds the anchoring model (budget, eviction, drop rules) and this
/// type holds the pixels for each registered image *image for image*, so an image is
/// only ever drawn with the bytes that produced it however many placements draw it.
pub struct SessionImages {
    store: ImageStore,
    /// Pixels of `store.images()`, in the same order and with the same length.
    images: Vec<AnchoredImage>,
    /// Reassembly state for kitty chunked transfers (`m=1`), which are several
    /// sequences for one image. It belongs to the session: when the session closes
    /// the decoder is dropped, so a buffer left in flight cannot outlive it.
    decoder: ImageDecoder,
    /// Last texture identifier handed out; never reused, so an evicted id cannot
    /// come back with different pixels.
    next_id: u64,
    /// `line_range().0` when the anchors were moved last.
    top_line: i32,
    /// Alternate-screen flag observed at the last intake.
    alternate_screen: bool,
    /// Answers to the kitty queries of the last intake call, waiting for the caller
    /// that owns the PTY to write them (S5.6).
    ///
    /// This type never writes anything: the bytes leave through
    /// [`SessionImages::take_replies`] and the application sends them down the path
    /// it already uses for protocol replies, so the only writer into the child's
    /// process is the one that always was.
    replies: Vec<Vec<u8>>,
    /// Query answers dropped because the queue was full. A separate counter from
    /// [`SessionImages::dropped`] on purpose: that one counts what the image path
    /// lost — anchors, placements and, since P5, payloads that did not decode — and
    /// an answer nobody asked to keep is not one. Both are diagnostics and neither
    /// is shown in the UI.
    dropped_replies: usize,
    /// Anchors dropped so far because the buffer line they named stopped existing,
    /// by any of the rules that can lose a line: a resize the reflow did not carry
    /// them through, truncated history, or the alternate screen replacing the grid.
    /// It also counts a kitty placement discarded because the image it names was
    /// never registered (S3.4) or because its `x=`/`y=` put the source window past
    /// the image's own pixels (S4.3): nothing is drawn for either, so they were
    /// thrown away for a reason and hiding it would make the counter lie. Since P5 it
    /// counts one thing more, on every transport including `t=d`: a payload that
    /// failed to decode, because a refused image is an image the session stopped
    /// drawing. Clearing because the option is off is not counted: that is a policy,
    /// not a line that went away. This is a diagnostic counter, never shown in the UI.
    dropped: usize,
}

impl SessionImages {
    /// An empty store for `session`, with [`ImageStore`]'s default budget.
    pub fn new(session: SessionId, top_line: i32) -> Self {
        Self::with_budget(session, top_line, ImageStore::default().budget())
    }

    /// Same, with an explicit byte budget for the decoded pixels.
    pub fn with_budget(session: SessionId, top_line: i32, budget: usize) -> Self {
        Self {
            store: ImageStore::new(budget),
            images: Vec::new(),
            decoder: ImageDecoder::new(),
            // Session ids are unique in the process, so the high half of the
            // identifier keeps texture keys unique across panes without a second
            // allocator.
            next_id: session.raw() << 32,
            top_line,
            alternate_screen: false,
            replies: Vec::new(),
            dropped_replies: 0,
            dropped: 0,
        }
    }

    /// Anchors dropped so far because the buffer line they named stopped existing,
    /// plus the placements discarded because their image was not registered (S3.4)
    /// or because they wanted pixels the image does not have (S4.3), plus the
    /// payloads that did not decode on any transport (P5). The unit is what the
    /// session stopped drawing, not images: a placement that never existed, a payload
    /// that never became pixels and an anchor whose line went away are all things that
    /// are no longer on screen.
    pub fn dropped_anchors(&self) -> usize {
        self.dropped
    }

    /// Query answers dropped so far because the queue was full (S5.6).
    ///
    /// Counted apart from [`SessionImages::dropped_anchors`] because the units
    /// differ: an answer that did not fit is not an anchor that stopped being drawn.
    pub fn dropped_replies(&self) -> usize {
        self.dropped_replies
    }

    /// Drains the answers to the kitty queries of the last intake call.
    ///
    /// The caller writes them to the child, because this type deliberately knows
    /// nothing about the PTY (S5.6). Each element is one complete APC sequence, so
    /// writing them in order can never interleave two answers inside one another
    /// (S5.5).
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.replies)
    }

    /// Re-pairs the pixels with the registry after a mutation that can evict an
    /// image.
    ///
    /// An eviction is not always the oldest entry: an image that draws nothing goes
    /// first (S9.3), so the surviving positions cannot be assumed. The registration
    /// serial survives the mutation, which is what lets the pixels follow their image
    /// without a second copy of the registry.
    fn resync(&mut self) {
        let mut pool: Vec<(u64, u64, Arc<ImagePixels>)> = std::mem::take(&mut self.images)
            .into_iter()
            .map(|image| (image.serial, image.id, image.pixels))
            .collect();
        self.images = self
            .store
            .images()
            .iter()
            .filter_map(|stored| {
                let index = pool
                    .iter()
                    .position(|(serial, _, _)| *serial == stored.serial)?;
                let (serial, id, pixels) = pool.remove(index);
                Some(AnchoredImage { serial, id, pixels })
            })
            .collect();
    }

    /// Pairs `pixels` with the newest registration, unless making room already
    /// evicted it.
    fn attach_pixels(&mut self, pixels: Arc<ImagePixels>) {
        let Some(serial) = self
            .store
            .images()
            .iter()
            .rev()
            .find(|stored| {
                !self
                    .images
                    .iter()
                    .any(|image| image.serial == stored.serial)
            })
            .map(|stored| stored.serial)
        else {
            return;
        };
        self.next_id += 1;
        self.images.push(AnchoredImage {
            serial,
            id: self.next_id,
            pixels,
        });
    }

    /// Anchors a decoded image and keeps its pixels for drawing.
    ///
    /// The byte total comes from the pixels, never from the caller, so the budget
    /// cannot be lied about. Returns `false` when the image alone exceeds the
    /// budget: the store then holds nothing and no pixels are kept.
    pub fn insert(&mut self, placement: ImagePlacement, pixels: Arc<ImagePixels>) -> bool {
        self.insert_identified(placement, pixels, None)
    }

    /// Same as [`SessionImages::insert`], recording the identity the protocol gave
    /// the image.
    ///
    /// `image_id` is kitty's `i=`, and it is what makes a re-transmission under the
    /// same id replace the pixels of this image instead of anchoring another one
    /// (S3.3). `None` means the protocol named no image, so this one is never the
    /// target of a placement or a replacement.
    fn insert_identified(
        &mut self,
        placement: ImagePlacement,
        pixels: Arc<ImagePixels>,
        image_id: Option<u32>,
    ) -> bool {
        if !self.store.insert(image_id, pixels.byte_len(), placement) {
            return false;
        }
        // Making room can evict an image from anywhere in the registry, so the
        // pixels are re-paired before the new one is added.
        self.resync();
        self.attach_pixels(pixels);
        true
    }

    /// Registers an image a kitty `a=t` transmitted without it being drawn (S9.1).
    ///
    /// The pixels are kept image for image with the registry, so a later `a=p` draws
    /// them without decoding anything again. The image anchors nothing, so it is not
    /// counted as an anchored image and the grid rules cannot drop it (S9.2).
    fn store_without_placement(&mut self, image_id: Option<u32>, pixels: Arc<ImagePixels>) -> bool {
        if !self.store.store(image_id, pixels.byte_len()) {
            return false;
        }
        self.resync();
        self.attach_pixels(pixels);
        true
    }

    /// Replaces the pixels of the image that `image_id` names, keeping its
    /// placements where they are.
    ///
    /// A kitty `a=T` under an `i=` it already sent updates an image in place (S3.3),
    /// so the anchors and their cells do not move and nothing new is registered.
    /// The texture key is renewed because the bytes behind it changed; that forces
    /// one upload of the new pixels and releases the old texture. Returns `false`
    /// when no live image carries that id, or when the new pixels alone exceed the
    /// budget, so the caller can anchor a new image instead.
    fn replace_pixels(&mut self, image_id: u32, pixels: Arc<ImagePixels>) -> bool {
        let Some(index) = self.position(image_id) else {
            return false;
        };
        let serial = self.store.images()[index].serial;
        let registered = self.store.len();
        if !self.store.replace(image_id, pixels.byte_len()) {
            return false;
        }
        // Growing an image can push the total over the budget, and then the eviction
        // takes an image that draws nothing before the oldest one (S9.3). Whatever it
        // took is counted and its pixels go with it.
        self.dropped += registered - self.store.len();
        self.resync();
        self.next_id += 1;
        if let Some(image) = self.images.iter_mut().find(|image| image.serial == serial) {
            image.id = self.next_id;
            image.pixels = pixels;
        }
        true
    }

    /// Every placement with the texture that draws it, image by image.
    ///
    /// Images come in registration order and each one's placements in arrival
    /// order (S3.10). That is the arrival order, not the drawing order: the composer
    /// sorts by `z` before it hands anything to the renderer (S4.6). Every placement
    /// of one image carries the same `Arc` and the same texture key, so drawing it
    /// twice uploads nothing (S3.2).
    ///
    /// A virtual placement (`U=1`) is not one of these: it has no anchor, so it never
    /// joins this iterator and a stream that only creates them draws nothing.
    pub fn items(&self) -> impl Iterator<Item = (&ImagePlacement, u64, &Arc<ImagePixels>)> + '_ {
        self.store
            .images()
            .iter()
            .zip(self.images.iter())
            .flat_map(|(stored, image)| {
                stored
                    .placements
                    .iter()
                    .map(move |placement| (placement, image.id, &image.pixels))
            })
    }

    /// The virtual placements recorded so far, oldest first (S5).
    ///
    /// These draw nothing on their own: they are the prototypes the `U+10EEEE` cells
    /// of their image refer to, so the cell scan of a later slice is what reads this
    /// list. Until then it is the one place a `U=1` sequence is visible, which is why
    /// [`SessionImages::items`] stays empty for one.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn virtual_placements(&self) -> &[VirtualPlacement] {
        self.store.virtual_placements()
    }

    /// The virtual placement each image id draws, keyed by that id, with the texture
    /// that draws it and the pixels themselves (S6).
    ///
    /// Built once per compose pass instead of once per cell: one walk over the
    /// recorded virtual placements — a list the store already caps at
    /// `MAX_VIRTUAL_PLACEMENTS` — and then a cell costs one hash lookup. That is what
    /// bounds a frame by the cells the pane shows plus one pass over the placements,
    /// rather than by cells × placements.
    ///
    /// A cell's underline colour would select among an image's virtual placements;
    /// this terminal keeps no per-cell underline colour, so the id alone is the key —
    /// the case the protocol answers with "any virtual placement of that image" — and
    /// the first one recorded is the one used. An image with no virtual placement, or
    /// one whose pixels are gone, is absent from the index and its cells draw nothing.
    #[allow(clippy::type_complexity)]
    pub fn placeholder_index(&self) -> HashMap<u32, (&VirtualPlacement, u64, &Arc<ImagePixels>)> {
        let mut index: HashMap<u32, (&VirtualPlacement, u64, &Arc<ImagePixels>)> =
            HashMap::with_capacity(self.store.virtual_placements().len());
        for placement in self.store.virtual_placements() {
            let image_id = placement.image_id;
            // The oldest virtual placement of an image is the one that draws, so a
            // later one never replaces it.
            if index.contains_key(&image_id) {
                continue;
            }
            let Some(stored) = self.position(image_id).and_then(|at| self.images.get(at)) else {
                continue;
            };
            index.insert(image_id, (placement, stored.id, &stored.pixels));
        }
        index
    }

    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    /// Drops every anchor and its pixels, and every virtual placement.
    ///
    /// This is the policy entry point — `terminal.images` is off — so it forgets
    /// everything the program asked for, including the `U=1` prototypes a kitty
    /// delete selector would leave standing (S9). `d=a` does **not** come through
    /// here: it clears the registry with [`ImageStore::clear`] and leaves them alone.
    pub fn clear(&mut self) {
        self.store.clear();
        self.store.clear_virtual_placements();
        self.images.clear();
    }

    /// Drains the image sequences the session captured and anchors what decodes.
    ///
    /// The placement geometry comes from the kitty header: `c=`/`r=` name the cell
    /// box (a scale target when either is present), lowercase `x=`/`y=`/`w=`/`h=` the
    /// source rectangle, capital `X=`/`Y=` the offset inside the anchor cell and `z=`
    /// the layer, while an absent field keeps the automatic size the pixels imply
    /// (S4.1, S4.5, S9.4, S9.5).
    ///
    /// Returns how many images were anchored: a kitty `a=p` only adds a placement
    /// to an image that is already registered, so it counts as none (S3.2), and an
    /// `a=t` transfer registers its image without drawing it, so it counts as none
    /// either (S9.1).
    ///
    /// Two of the sequences change nothing you can see and are handled here as well:
    /// `a=q` queues an answer for the caller to write to the child (S5.1) and `a=d`
    /// removes images from the whole buffer (S5.2). The answers wait in
    /// [`SessionImages::take_replies`], because this type never touches the PTY.
    ///
    /// `enabled` is `terminal.images`: when it is off the payloads are drained and
    /// dropped **without decoding**, which is the point of the option — the bytes
    /// come from whatever program is running, including a remote host over SSH.
    pub fn intake(
        &mut self,
        engine: &mut TerminalEngine,
        metrics: CellMetrics,
        enabled: bool,
    ) -> usize {
        let messages = engine.take_images();
        self.follow_alt_screen(engine.is_alternate_screen());
        self.follow_buffer(engine.line_range().0);
        if !enabled {
            self.clear();
            return 0;
        }
        let limits = DecodeLimits::default();
        let mut stored = 0;
        for captured in messages {
            // S11.1: each sequence carries the cursor that was in force where it
            // appeared, so a client that saves the cursor, moves it, draws and
            // restores it still gets its image on the cell it asked for.
            let cursor = captured.cursor;
            let message = captured.message;
            // A refused payload is a dropped image: the decoder reports the reason
            // and nothing else uses it, so a malformed or oversized sequence can
            // never panic and never draws half an image (S5.2, S5.3). `Ok(None)` is
            // a kitty `m=1` chunk: accepted, still in flight, no image yet (S1.1).
            let decoded = match self.decoder.decode(&message, &limits) {
                Ok(Some(decoded)) => decoded,
                // A kitty `m=1` chunk is accepted and still in flight: it is not a
                // dropped image.
                Ok(None) => continue,
                // A refused payload is a dropped image (P5). The decoder names why — a
                // transport this terminal will not read, a path outside the policy, an
                // oversized or malformed payload — and the session counts it instead of
                // discarding it in silence.
                Err(_) => {
                    self.dropped += 1;
                    continue;
                }
            };
            let image = match decoded {
                // `a=p` draws an image that already arrived: one more placement for
                // it and no pixels at all (S3.2). A placement that names an image
                // the registry never received has nothing to draw, so it is
                // discarded and counted instead of creating half an image (S3.4).
                Decoded::Placement { image_id, hints } => {
                    if !self.place(
                        image_id,
                        message.protocol,
                        cursor.line.0,
                        cursor.column.0,
                        metrics,
                        hints,
                    ) {
                        self.dropped += 1;
                    }
                    continue;
                }
                // S5: `a=p,U=1` asks for a virtual placement, the prototype the
                // placeholder cells of that image refer to. It is recorded apart from
                // the anchored placements and the cursor is not touched, so a `U=1`
                // stream changes nothing on screen (S10).
                Decoded::VirtualPlacement { image_id, hints } => {
                    if !self.record_virtual(image_id, hints) {
                        self.dropped += 1;
                    }
                    continue;
                }
                Decoded::Image(image) => image,
                // The two control actions of S5 draw nothing and change the pixels
                // of nothing: one is answered, the other removes images.
                Decoded::Query {
                    image_id,
                    quiet,
                    loaded,
                } => {
                    self.answer_query(image_id, quiet, loaded);
                    continue;
                }
                Decoded::Delete(selector) => {
                    self.delete(selector);
                    continue;
                }
            };
            let (width, height) = (image.width, image.height);
            let Some(pixels) = ImagePixels::new(width, height, image.rgba) else {
                continue;
            };
            // Combined transmit + virtual placement (`a=T, U=1`): `ratatui-image`
            // (used by `fist`) transmits pixel chunks and declares the virtual
            // placement in the same command instead of sending `a=t` followed by
            // `a=p, U=1`. Register/update the pixels without anchoring, then record the
            // virtual placement (which also supersedes any prior anchored placements
            // of that image).
            if image.virtual_placement {
                let Some(image_id) = image.image_id else {
                    self.dropped += 1;
                    continue;
                };
                let pixels = Arc::new(pixels);
                let registered = self.replace_pixels(image_id, Arc::clone(&pixels))
                    || self.store_without_placement(Some(image_id), pixels);
                if !registered || !self.record_virtual(image_id, image.hints) {
                    self.dropped += 1;
                }
                continue;
            }
            // S9.1: `a=t` transmits without drawing. The image is registered with its
            // pixels and no placement, so the cursor cell stays clean and a later
            // `a=p` draws it exactly once. A re-transmission under the same id still
            // updates the pixels of the image it names (S3.3).
            if !image.display {
                let pixels = Arc::new(pixels);
                if let Some(image_id) = image.image_id
                    && self.replace_pixels(image_id, Arc::clone(&pixels))
                {
                    continue;
                }
                self.store_without_placement(image.image_id, pixels);
                continue;
            }
            // A source window that starts past the image's own pixels draws nothing,
            // so the placement is discarded and counted rather than anchored as an
            // image nobody can see (S4.3). It applies to the transfer and to the
            // replacement alike: an `a=T` whose `x=`/`y=` fall outside says nothing
            // about pixels the registry could draw.
            if source_window_is_outside((image.hints.x, image.hints.y), (width, height)) {
                self.dropped += 1;
                continue;
            }
            let pixels = Arc::new(pixels);
            // A kitty `i=` that already names a live image is an in-place update:
            // the pixels are swapped and every placement drawing that image keeps
            // drawing, so nothing new is anchored or counted (S3.3).
            if let Some(image_id) = image.image_id
                && self.replace_pixels(image_id, Arc::clone(&pixels))
            {
                continue;
            }
            let placement = placement_from_hints(
                message.protocol,
                cursor.line.0,
                cursor.column.0,
                image.hints,
                (width, height),
                metrics,
            );
            // Only an image the protocol named can be replaced; one it did not name
            // goes through `insert`, which registers it without an identity. Both
            // paths keep the pixels and their placement paired.
            let anchored = match image.image_id {
                Some(image_id) => self.insert_identified(placement, pixels, Some(image_id)),
                None => self.insert(placement, pixels),
            };
            if anchored {
                stored += 1;
            }
        }
        stored
    }

    /// Queues the answer to one kitty query (S5.1, S5.6).
    ///
    /// The answer is the `i=` the sender named and one fixed word: `OK` when the
    /// registry holds that image and `ENOENT` when it does not. Nothing else — no
    /// byte of the payload, no separator the sender wrote — reaches it, which is what
    /// makes writing it into the program's PTY safe.
    ///
    /// The quiet level decides whether there is an answer at all (S5.3): `0` answers
    /// always, `1` answers only the missing-image case, `2` answers nothing. An answer
    /// that does not fit the queue is dropped and counted in
    /// [`SessionImages::dropped_replies`].
    /// Queues the answer to one `a=q` (S5.1, S5.6).
    ///
    /// The word reports whether the payload the sender attached would have loaded,
    /// which is what the probe every client sends is asking. It is never built from
    /// the payload itself: only the numeric id and one of two fixed strings reach
    /// the PTY.
    fn answer_query(&mut self, image_id: u32, quiet: u8, loaded: bool) {
        let wanted = match quiet {
            2 => false,
            1 => !loaded,
            _ => true,
        };
        if !wanted {
            return;
        }
        if self.replies.len() >= MAX_REPLIES_PER_CALL {
            self.dropped_replies += 1;
            return;
        }
        let word = if loaded {
            "OK"
        } else {
            "EINVAL:invalid image data"
        };
        let mut reply = format!("\x1b_Gi={image_id};{word}").into_bytes();
        reply.extend_from_slice(KITTY_APC_END);
        if reply.len() > MAX_REPLY_BYTES {
            self.dropped_replies += 1;
            return;
        }
        self.replies.push(reply);
    }

    /// Applies one kitty delete to the whole buffer (S5.2, S5.8).
    ///
    /// `d=a` removes every image with every placement it drew, wherever in the buffer
    /// those placements are; the id selector removes one image, which is the same
    /// thing scoped to the id it names. The anchors that go are counted, because the
    /// program owns what it drew and the session reports what it stopped drawing
    /// (D4). A delete that names an id the registry never held has nothing to draw
    /// and nothing to count, so it changes nothing.
    ///
    /// A `p=` in the header narrows the id selector to one placement of that image,
    /// and then only the anchoring goes: the pixels stay registered, so the `a=p` a
    /// client sends next draws them again without re-transmitting anything (S3).
    fn delete(&mut self, selector: DeleteSelector) {
        match selector {
            DeleteSelector::All => {
                self.dropped += self.anchor_count();
                // S9: `d=a` is a selector, and no selector but `d=i` reaches a virtual
                // placement, so the registry is cleared here instead of through
                // `clear`, which is the session policy and does forget them.
                self.store.clear();
                self.images.clear();
            }
            DeleteSelector::Image(image_id) => {
                // An image registered without a placement goes too: it is registered
                // state the sender named, and a delete releases it (S9.2). It has no
                // anchors, so the count does not move for it.
                self.dropped += self.store.remove_image(image_id);
                self.resync();
            }
            DeleteSelector::Placement {
                image_id,
                placement_id,
            } => {
                // No registry entry changes, so the pixels stay paired with their
                // image and nothing has to be re-synced: the image is left registered
                // even when this was its last placement (S3).
                self.dropped += self.store.remove_placement(image_id, placement_id);
            }
        }
    }

    /// Index of the image the kitty id names, in both `store.images()` and
    /// [`SessionImages::images`], which are kept image for image.
    fn position(&self, image_id: u32) -> Option<usize> {
        self.store
            .images()
            .iter()
            .position(|image| image.image_id == Some(image_id))
    }

    /// Adds one placement of the image `image_id` names at `cursor` (S3.2).
    ///
    /// The geometry is the placement's own, not the transfer's: `c=`/`r=` name its
    /// cell box, the lowercase `x=`/`y=`/`w=`/`h=` its source rectangle, capital
    /// `X=`/`Y=` its offset inside the anchor cell and `z=` its layer (S4.1, S4.5,
    /// S9.4, S9.5). It applies to an image that arrived with `a=t` exactly as it does
    /// to one that drew immediately (S9.1). Returns whether the image was registered;
    /// a placement for an unknown image, or one whose source window falls outside the
    /// pixels, changes nothing (S3.4, S4.3).
    fn place(
        &mut self,
        image_id: u32,
        protocol: ImageProtocol,
        anchor_line: i32,
        column: usize,
        metrics: CellMetrics,
        hints: PlacementHints,
    ) -> bool {
        let Some(index) = self.position(image_id) else {
            return false;
        };
        let pixels = (
            self.images[index].pixels.width,
            self.images[index].pixels.height,
        );
        if source_window_is_outside((hints.x, hints.y), pixels) {
            return false;
        }
        let placement = placement_from_hints(protocol, anchor_line, column, hints, pixels, metrics);
        self.store.place(image_id, placement)
    }

    /// Records the virtual placement a kitty `a=p,U=1` names (S5).
    ///
    /// The image keeps its pixels and gains no anchor: the record goes to the virtual
    /// list, which [`SessionImages::items`] does not iterate, so the sequence draws
    /// nothing until the placeholder cells are mapped. A virtual placement that names
    /// an image the registry never received has nothing to refer to, so it is
    /// discarded and the caller counts it (S3.4).
    fn record_virtual(&mut self, image_id: u32, hints: PlacementHints) -> bool {
        let recorded = self.store.place_virtual(VirtualPlacement {
            image_id,
            placement_id: hints.placement_id,
            columns: hints.columns,
            rows: hints.rows,
        });
        if recorded {
            // S9: a client that declares the image virtual is saying its cells draw it
            // now, so an anchor of the same image would show the same picture twice, at
            // two scales, one over the other. Only that image's anchors go: the pixels,
            // the registration and the virtual placements stay, and no other image is
            // touched. Those anchors were drawn, so they are counted the way every other
            // removed placement is.
            self.dropped += self.store.forget_anchored_placements(image_id);
        }
        recorded
    }

    /// Drops the anchors when the screen underneath them changed.
    ///
    /// Returns whether anything was dropped.
    pub fn follow_alt_screen(&mut self, is_alternate: bool) -> bool {
        let survived = images_survive_alt_switch(self.alternate_screen, is_alternate);
        self.alternate_screen = is_alternate;
        if survived {
            return false;
        }
        // The grid the anchors were numbered against is gone, so every anchor now
        // names a line that does not exist on the screen being shown. An image that
        // draws nowhere has no anchor to lose and stays registered for a later `a=p`
        // (S9.2), which is why this keeps what `retain` keeps instead of clearing.
        self.retain(|_| false);
        true
    }

    /// Follows the buffer as lines enter or leave its history.
    ///
    /// `top_line` is the oldest line the buffer still holds
    /// ([`TerminalEngine::line_range`]'s first value, negative while there is
    /// scrollback). When new history appears above the screen every existing line
    /// number decreases by the same amount, so the anchors move with it. When
    /// history is *discarded* the remaining lines stay where they are, so nothing
    /// is moved; the anchors that named discarded lines are dropped instead.
    pub fn follow_buffer(&mut self, top_line: i32) {
        let delta = top_line - self.top_line;
        self.top_line = top_line;
        if delta < 0 && !self.images.is_empty() {
            self.shift(delta);
        }
        self.remove_before(top_line);
    }

    /// Drops the anchors above `line`.
    ///
    /// The same rule as [`ImageStore::remove_before`], applied here because the
    /// store cannot report which placements it kept and the pixels have to follow
    /// their placement.
    pub fn remove_before(&mut self, line: i32) {
        self.retain(|placement| placement.anchor_line >= line);
    }

    /// Drops the anchors whose buffer line a resize removed, and returns how many.
    ///
    /// Called after a resize with the buffer range the reflow left behind
    /// ([`TerminalEngine::line_range`]). Nothing is re-anchored: recovering where a
    /// line moved would need an old-to-new map that `alacritty_terminal` does not
    /// expose, so an image the reflow shifted keeps pointing at its old line number
    /// (S5.3). What the resize must not do is throw away an anchor that still has a
    /// line: an anchor in the scrollback keeps its image, and drawing it is already
    /// culled by `image_rect` until the view scrolls back to it (S5.1).
    pub fn drop_evicted(&mut self, range: (i32, i32)) -> usize {
        let (top, bottom) = range;
        self.retain(|placement| (top..=bottom).contains(&placement.anchor_line))
    }

    /// Moves every placement of every image by `delta` lines.
    fn shift(&mut self, delta: i32) {
        self.store.shift_anchors(delta);
    }

    /// Keeps only the placements the predicate accepts, with their pixels, and
    /// counts the anchors it dropped.
    ///
    /// The store applies the predicate image by image and placement by placement,
    /// so the decisions it takes land exactly on the flattened `images x
    /// placements` order this type keeps. Recording them is what pairs the
    /// surviving pixels with their image; an image whose every placement went takes
    /// its pixels with it (S3.6).
    fn retain(&mut self, mut keep: impl FnMut(&ImagePlacement) -> bool) -> usize {
        let mut decisions = Vec::new();
        self.store.retain_anchored(|placement| {
            let kept = keep(placement);
            decisions.push(kept);
            kept
        });
        let dropped = decisions.iter().filter(|&&decision| !decision).count();
        // An image with no placement contributes no decision and is kept by the
        // store; re-pairing keeps its pixels for the `a=p` that may still come
        // (S9.2).
        self.resync();
        self.dropped += dropped;
        dropped
    }

    /// Placements the registry holds, the unit the drop rules count in: losing an
    /// image loses every anchor it drew.
    fn anchor_count(&self) -> usize {
        self.store
            .images()
            .iter()
            .map(|image| image.placements.len())
            .sum()
    }
}

/// Detects an http(s) URL on the cell under `column`.
///
/// The word containing the column is extracted and accepted only when it starts
/// with a web scheme, so a click never launches anything the text did not show.
pub fn url_at(text: &str, column: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if column >= chars.len() || chars[column].is_whitespace() {
        return None;
    }
    let mut start = column;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = column;
    while end + 1 < chars.len() && !chars[end + 1].is_whitespace() {
        end += 1;
    }
    let word: String = chars[start..=end].iter().collect();
    let trimmed = word.trim_end_matches(['.', ',', ')', ']', ';', '\'', '"']);
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("http://") || lowered.starts_with("https://") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

/// What a click resolved to, and what the platform opener answered.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickOpen {
    /// The destination the click resolved to.
    pub url: String,
    /// The opener's verdict, reported in the status bar by the caller.
    pub result: Result<(), String>,
}

/// Resolves what a click on the cell under `column` opens.
///
/// A cell that carries an `OSC 8` hyperlink contributes that destination, and
/// only that destination: it wins over the visible characters so a label can
/// differ from its target. The destination comes from the program, so it is
/// screened with the same allow-list the opener enforces, and a refused scheme
/// resolves to nothing rather than falling back to text the program only
/// displayed. A cell with no hyperlink keeps the text-detection behaviour of
/// [`url_at`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn link_target(
    cell: Option<&CellSnapshot>,
    line: &RowSnapshot,
    column: usize,
) -> Option<String> {
    match cell.and_then(CellSnapshot::hyperlink) {
        Some(uri) => linux::is_safe_url(uri).then(|| uri.to_owned()),
        None => url_at(&line.text(), column),
    }
}

/// Resolves the click and hands the result to `open` exactly once.
///
/// `open` is the platform opener in the application and a recorder in the tests,
/// so the click path needs no GUI to be exercised. It is called only for a URL
/// [`link_target`] accepted, and never with an empty or refused destination.
#[cfg_attr(not(test), allow(dead_code))]
pub fn open_clicked_url<F>(
    cell: Option<&CellSnapshot>,
    line: &RowSnapshot,
    column: usize,
    open: F,
) -> Option<ClickOpen>
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let url = link_target(cell, line, column)?;
    let result = open(&url);
    Some(ClickOpen { url, result })
}

/// Destination resolved from a `Ctrl`+click on a terminal cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClickTarget {
    Url(String),
    Path(PathBuf),
}

/// Result of resolving and opening a click target (URL or local path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickTargetOpen {
    pub display: String,
    pub result: Result<(), String>,
}

fn token_at(text: &str, column: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if column >= chars.len() || chars[column].is_whitespace() {
        return None;
    }
    let mut start = column;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = column;
    while end + 1 < chars.len() && !chars[end + 1].is_whitespace() {
        end += 1;
    }
    let word: String = chars[start..=end].iter().collect();
    let trimmed = word
        .trim_start_matches(['(', '<', '[', '{', '\'', '"', '`'])
        .trim_end_matches([')', '>', ']', '}', '\'', '"', '`', '.', ',', ';']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Resolves what a `Ctrl`+click on `column` opens: a web URL, an `OSC 8` `file://`
/// target, or an existing local file path (resolved against `cwd`).
pub fn click_target(
    cell: Option<&CellSnapshot>,
    line: &RowSnapshot,
    column: usize,
    cwd: Option<&Path>,
) -> Option<ClickTarget> {
    if let Some(uri) = cell.and_then(CellSnapshot::hyperlink) {
        if linux::is_safe_url(uri) {
            return Some(ClickTarget::Url(uri.to_owned()));
        }
        if let Some(path) = linux::parse_file_uri(uri)
            && path.exists()
        {
            return Some(ClickTarget::Path(path));
        }
        return None;
    }

    let text = line.text();
    if let Some(url) = url_at(&text, column) {
        return Some(ClickTarget::Url(url));
    }
    let token = token_at(&text, column)?;
    linux::resolve_local_path(&token, cwd).map(ClickTarget::Path)
}

/// Resolves the click target and dispatches either `open_url` or `open_path`.
pub fn open_clicked_target<FU, FP>(
    cell: Option<&CellSnapshot>,
    line: &RowSnapshot,
    column: usize,
    cwd: Option<&Path>,
    open_url: FU,
    open_path: FP,
) -> Option<ClickTargetOpen>
where
    FU: FnOnce(&str) -> Result<(), String>,
    FP: FnOnce(&Path) -> Result<(), String>,
{
    match click_target(cell, line, column, cwd)? {
        ClickTarget::Url(url) => Some(ClickTargetOpen {
            result: open_url(&url),
            display: url,
        }),
        ClickTarget::Path(path) => {
            let display = path.display().to_string();
            let result = open_path(&path);
            Some(ClickTargetOpen { display, result })
        }
    }
}

/// Interactive hit regions for one row inside the three channel sliders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliderRowRects {
    pub label: Rect,
    pub dec: Rect,
    pub track: Rect,
    pub inc: Rect,
}

/// Row kind rendered inside the left-hand 29-field colour list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorsListRowKind {
    Header(&'static str),
    Entry(PaletteEntry),
}

/// Positioned row in the left-hand colour list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorsListRow {
    pub rect: Rect,
    pub kind: ColorsListRowKind,
}

/// Concrete target hit by a pointer press inside the `Colours & themes` view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorsHit {
    SectionTab(Section),
    ThemePrev,
    ThemeNext,
    SaveTheme,
    ResetTheme,
    Entry(PaletteEntry),
    SvSquare,
    HexBox,
    CopyHex,
    RevertColor,
    Model(ColorModel),
    SliderDec(usize),
    SliderInc(usize),
    SliderTrack(usize),
    HueBar,
    AnsiSwatch(usize),
}

/// Deterministic rectangle layout shared by rendering and mouse hit-testing
/// for the interactive `Colours & themes` picker.
#[derive(Clone, Debug)]
pub struct ColorsLayout {
    pub card: Rect,
    pub tabs: Vec<(Section, Rect)>,
    pub theme_bar: Rect,
    pub theme_prev: Rect,
    pub theme_next: Rect,
    pub save_theme_btn: Rect,
    pub reset_theme_btn: Rect,
    pub body_rect: Rect,
    pub scrollbar: Rect,
    pub divider: Rect,
    pub list_rows: Vec<ColorsListRow>,
    pub sv_square: Rect,
    pub info_rect: Rect,
    pub compare_rect: Rect,
    pub hex_tag: Rect,
    pub hex_box: Rect,
    pub copy_btn: Rect,
    pub revert_btn: Rect,
    pub model_btns: [(ColorModel, Rect); 3],
    pub sliders: [SliderRowRects; 3],
    pub hue_bar: Rect,
    pub swatches: [Rect; 16],
    pub footer_rect: Rect,
}

/// Modal card rectangle used by the Settings overlay.
pub fn settings_card_rect(size: Size) -> Rect {
    let max_w = size.width.saturating_sub(24).max(320) as f32;
    let max_h = size.height.saturating_sub(24).max(240) as f32;
    let width = (size.width as f32 * 0.84).clamp(720.0, 1240.0).min(max_w) as u32;
    let height = (size.height as f32 * 0.86).clamp(480.0, 960.0).min(max_h) as u32;
    Rect::new(
        (size.width.saturating_sub(width) / 2) as i32,
        (size.height.saturating_sub(height) / 2) as i32,
        width,
        height,
    )
}

/// Number of colour field rows that comfortably fit in the left-hand list.
pub fn colors_visible_rows(size: Size, metrics: CellMetrics) -> usize {
    let card = settings_card_rect(size);
    let line_h = (metrics.height as f32 * 1.30).max(16.0) as u32;
    let row_h = (metrics.height + 6).max(20);
    let reserved_v = line_h * 3 + 56;
    let usable_h = card.height.saturating_sub(reserved_v);
    let max_rows = (usable_h / row_h.max(1)) as usize;
    max_rows.saturating_sub(2).clamp(6, 22)
}

fn colors_tab_rects(card: Rect, metrics: CellMetrics) -> Vec<(Section, Rect)> {
    let tab_y = card.y + 8;
    let tab_h = (metrics.height + 6).max(22);
    let mut x = card.x + 12;
    let mut out = Vec::with_capacity(Section::ALL.len());
    for section in Section::ALL {
        let label_w = (section.title().chars().count() as f32 * metrics.width).ceil() as u32;
        let tab_w = label_w + 12;
        if x + tab_w as i32 > card.right() - 12 {
            break;
        }
        out.push((section, Rect::new(x, tab_y, tab_w, tab_h)));
        x += tab_w as i32 + 4;
    }
    out
}

/// Resolves a click on the top section tab bar in any Settings section.
pub fn hit_test_settings_tab(
    size: Size,
    metrics: CellMetrics,
    active_section: Section,
    x: f64,
    y: f64,
) -> Option<Section> {
    let card = settings_card_rect(size);
    if active_section == Section::Colors {
        return colors_tab_rects(card, metrics)
            .into_iter()
            .find(|(_, rect)| rect.contains(x, y))
            .map(|(section, _)| section);
    }

    let line_height = (metrics.height as f32 * 1.30).max(1.0) as u32;
    let tab_y = card.y + 12;
    if y < tab_y as f64 || y > (tab_y + line_height as i32 + 4) as f64 {
        return None;
    }
    let left = card.x + 16;
    let mut col = 1usize; // leading space in " [Appearance]   Fonts ..."
    for section in Section::ALL {
        let len = if section == active_section {
            section.title().chars().count() + 2
        } else {
            section.title().chars().count()
        };
        let rx = left + (col as f32 * metrics.width).floor() as i32 - 4;
        let rw = ((len as f32 * metrics.width).ceil() as u32) + 8;
        if Rect::new(rx, tab_y, rw, line_height + 4).contains(x, y) {
            return Some(section);
        }
        col += len + 3; // "   " separator
    }
    None
}

impl ColorsLayout {
    pub fn build(size: Size, metrics: CellMetrics, panel: &SettingsPanel) -> Self {
        let card = settings_card_rect(size);
        let tabs = colors_tab_rects(card, metrics);
        let cw = metrics.width.max(6.0);
        let ch = metrics.height.max(12);
        let btn_h = (ch + 8).clamp(22, 30);

        let tabs_bottom = tabs.first().map_or(card.y + 30, |(_, r)| r.bottom());
        let theme_bar = Rect::new(
            card.x + 14,
            tabs_bottom + 10,
            card.width.saturating_sub(28),
            btn_h,
        );
        let theme_label_w = (7.0 * cw).ceil() as i32;
        let arrow_w = (cw * 2.5).ceil().max(22.0) as u32;
        let theme_prev = Rect::new(theme_bar.x + theme_label_w, theme_bar.y, arrow_w, btn_h);
        let reset_w = (11.0 * cw + 20.0).ceil() as u32;
        let save_w = (17.0 * cw + 20.0).ceil() as u32;
        let reset_theme_btn = Rect::new(
            theme_bar.right() - reset_w as i32,
            theme_bar.y,
            reset_w,
            btn_h,
        );
        let save_theme_btn = Rect::new(
            reset_theme_btn.x - 8 - save_w as i32,
            theme_bar.y,
            save_w,
            btn_h,
        );
        let name_budget =
            ((save_theme_btn.x - theme_prev.right() - 28).max(80)).min((cw * 20.0).ceil() as i32);
        let theme_next = Rect::new(
            theme_prev.right() + name_budget,
            theme_bar.y,
            arrow_w,
            btn_h,
        );

        let footer_h = ch + 4;
        let footer_rect = Rect::new(
            card.x + 14,
            card.bottom() - footer_h as i32 - 8,
            card.width.saturating_sub(28),
            footer_h,
        );

        let body_top = theme_bar.bottom() + 10;
        let body_bottom = footer_rect.y - ch as i32 - 10;
        let body_h = (body_bottom - body_top).max(200) as u32;
        let body_rect = Rect::new(card.x + 14, body_top, card.width.saturating_sub(28), body_h);

        let left_w = ((body_rect.width as f32 * 0.41) as u32).clamp(240, 440);
        let scroll_w = 6u32;
        let list_rect = Rect::new(
            body_rect.x,
            body_rect.y,
            left_w.saturating_sub(scroll_w + 6),
            body_h,
        );
        let scrollbar = Rect::new(list_rect.right() + 4, list_rect.y, scroll_w, body_h);
        let divider = Rect::new(scrollbar.right() + 8, body_rect.y, 1, body_h);

        let row_h = (ch + 6).clamp(20, 26);
        let mut list_rows = Vec::new();
        let mut ry = list_rect.y;
        let start = panel
            .color_list_scroll()
            .min(PaletteEntry::ALL.len().saturating_sub(1));
        let mut prev_group: Option<PaletteGroup> = None;
        for &entry in &PaletteEntry::ALL[start..] {
            let group = entry.group();
            if prev_group != Some(group) {
                if ry + row_h as i32 > list_rect.bottom() {
                    break;
                }
                list_rows.push(ColorsListRow {
                    rect: Rect::new(list_rect.x, ry, list_rect.width, row_h),
                    kind: ColorsListRowKind::Header(group.title()),
                });
                ry += row_h as i32;
                prev_group = Some(group);
            }
            if ry + row_h as i32 > list_rect.bottom() {
                break;
            }
            list_rows.push(ColorsListRow {
                rect: Rect::new(list_rect.x, ry, list_rect.width, row_h),
                kind: ColorsListRowKind::Entry(entry),
            });
            ry += row_h as i32;
        }

        let right_x = divider.right() + 12;
        let right_w = (body_rect.right() - right_x).max(280) as u32;
        let sq_size = (body_h as f32 * 0.40)
            .clamp(120.0, 178.0)
            .min((right_w as f32 * 0.42).max(110.0)) as u32;
        let sv_square = Rect::new(right_x, body_rect.y, sq_size, sq_size);

        let info_x = sv_square.right() + 14;
        let info_w = (body_rect.right() - info_x).max(120) as u32;
        let info_rect = Rect::new(info_x, sv_square.y, info_w, ch + 4);
        let compare_rect = Rect::new(
            info_x,
            info_rect.bottom() + 6,
            info_w,
            sq_size.saturating_sub(ch + 10).max(56),
        );

        let toolbar_y = sv_square.bottom() + 10;
        let hex_tag_w = (3.0 * cw + 16.0).ceil() as u32;
        let hex_tag = Rect::new(right_x, toolbar_y, hex_tag_w, btn_h);
        let revert_w = (6.0 * cw + 20.0).ceil() as u32;
        let copy_w = (4.0 * cw + 20.0).ceil() as u32;
        let revert_btn = Rect::new(
            right_x + right_w as i32 - revert_w as i32,
            toolbar_y,
            revert_w,
            btn_h,
        );
        let copy_btn = Rect::new(revert_btn.x - 6 - copy_w as i32, toolbar_y, copy_w, btn_h);
        let hex_box_x = hex_tag.right() + 6;
        let hex_box = Rect::new(
            hex_box_x,
            toolbar_y,
            (copy_btn.x - hex_box_x - 8).max(80) as u32,
            btn_h,
        );

        let radio_y = hex_box.bottom() + 8;
        let radio_h = (ch + 4).max(20);
        let radio_item_w = (right_w / 3).max(60);
        let model_btns = [
            (
                ColorModel::Rgb,
                Rect::new(right_x, radio_y, radio_item_w, radio_h),
            ),
            (
                ColorModel::Hsv,
                Rect::new(
                    right_x + radio_item_w as i32,
                    radio_y,
                    radio_item_w,
                    radio_h,
                ),
            ),
            (
                ColorModel::Hsl,
                Rect::new(
                    right_x + (radio_item_w * 2) as i32,
                    radio_y,
                    right_w.saturating_sub(radio_item_w * 2),
                    radio_h,
                ),
            ),
        ];

        let sliders_top = radio_y + radio_h as i32 + 6;
        let slider_h = (ch + 2).clamp(18, 24);
        let slider_gap = 6i32;
        let lbl_w = (7.5 * cw).ceil().max(58.0) as u32;
        let step_w = (cw * 2.2).ceil().max(20.0) as u32;
        let build_slider = |idx: usize| -> SliderRowRects {
            let sy = sliders_top + idx as i32 * (slider_h as i32 + slider_gap);
            let label = Rect::new(right_x, sy, lbl_w, slider_h);
            let dec = Rect::new(label.right() + 4, sy, step_w, slider_h);
            let inc = Rect::new(
                right_x + right_w as i32 - step_w as i32,
                sy,
                step_w,
                slider_h,
            );
            let track_x = dec.right() + 4;
            let track = Rect::new(
                track_x,
                sy + 2,
                (inc.x - track_x - 4).max(40) as u32,
                slider_h.saturating_sub(4),
            );
            SliderRowRects {
                label,
                dec,
                track,
                inc,
            }
        };
        let sliders = [build_slider(0), build_slider(1), build_slider(2)];

        let hue_top = sliders[2].label.bottom() + 10;
        let hue_h = ((body_rect.bottom() - hue_top) / 2).clamp(18, 26) as u32;
        let hue_bar = Rect::new(right_x, hue_top, right_w, hue_h);

        let sw_top = hue_bar.bottom() + 8;
        let sw_h = (body_rect.bottom() - sw_top).clamp(20, 34) as u32;
        let sw_gap = 2u32;
        let total_gaps = sw_gap * 15;
        let tile_w = (right_w.saturating_sub(total_gaps) / 16).max(8);
        let swatches: [Rect; 16] = std::array::from_fn(|i| {
            let sx = right_x + (i as u32 * (tile_w + sw_gap)) as i32;
            let w = if i == 15 {
                (right_x + right_w as i32 - sx).max(tile_w as i32) as u32
            } else {
                tile_w
            };
            Rect::new(sx, sw_top, w, sw_h)
        });

        Self {
            card,
            tabs,
            theme_bar,
            theme_prev,
            theme_next,
            save_theme_btn,
            reset_theme_btn,
            body_rect,
            scrollbar,
            divider,
            list_rows,
            sv_square,
            info_rect,
            compare_rect,
            hex_tag,
            hex_box,
            copy_btn,
            revert_btn,
            model_btns,
            sliders,
            hue_bar,
            swatches,
            footer_rect,
        }
    }

    pub fn sv_at(&self, x: f64, y: f64) -> (f32, f32) {
        let r = self.sv_square;
        let w = r.width.saturating_sub(1).max(1) as f64;
        let h = r.height.saturating_sub(1).max(1) as f64;
        let sat = ((x - r.x as f64) / w).clamp(0.0, 1.0) as f32;
        let val = (1.0 - (y - r.y as f64) / h).clamp(0.0, 1.0) as f32;
        (sat, val)
    }

    pub fn hue_at(&self, x: f64) -> f32 {
        let r = self.hue_bar;
        let w = r.width.saturating_sub(1).max(1) as f64;
        let frac = ((x - r.x as f64) / w).clamp(0.0, 1.0) as f32;
        (frac * 359.99).clamp(0.0, 359.99)
    }

    pub fn slider_fraction_at(&self, channel: usize, x: f64) -> f32 {
        let r = self.sliders[channel.min(2)].track;
        let w = r.width.saturating_sub(1).max(1) as f64;
        ((x - r.x as f64) / w).clamp(0.0, 1.0) as f32
    }

    pub fn hit_test(&self, x: f64, y: f64) -> Option<ColorsHit> {
        for &(section, rect) in &self.tabs {
            if rect.contains(x, y) {
                return Some(ColorsHit::SectionTab(section));
            }
        }
        if self.theme_prev.contains(x, y) {
            return Some(ColorsHit::ThemePrev);
        }
        if self.theme_next.contains(x, y) {
            return Some(ColorsHit::ThemeNext);
        }
        if self.save_theme_btn.contains(x, y) {
            return Some(ColorsHit::SaveTheme);
        }
        if self.reset_theme_btn.contains(x, y) {
            return Some(ColorsHit::ResetTheme);
        }
        for row in &self.list_rows {
            if let ColorsListRowKind::Entry(entry) = row.kind
                && row.rect.contains(x, y)
            {
                return Some(ColorsHit::Entry(entry));
            }
        }
        if self.sv_square.contains(x, y) {
            return Some(ColorsHit::SvSquare);
        }
        if self.hex_box.contains(x, y) {
            return Some(ColorsHit::HexBox);
        }
        if self.copy_btn.contains(x, y) {
            return Some(ColorsHit::CopyHex);
        }
        if self.revert_btn.contains(x, y) {
            return Some(ColorsHit::RevertColor);
        }
        for &(model, rect) in &self.model_btns {
            if rect.contains(x, y) {
                return Some(ColorsHit::Model(model));
            }
        }
        for (idx, row) in self.sliders.iter().enumerate() {
            if row.dec.contains(x, y) {
                return Some(ColorsHit::SliderDec(idx));
            }
            if row.inc.contains(x, y) {
                return Some(ColorsHit::SliderInc(idx));
            }
            if row.track.contains(x, y) {
                return Some(ColorsHit::SliderTrack(idx));
            }
        }
        if self.hue_bar.contains(x, y) {
            return Some(ColorsHit::HueBar);
        }
        for (slot, rect) in self.swatches.iter().enumerate() {
            if rect.contains(x, y) {
                return Some(ColorsHit::AnsiSwatch(slot));
            }
        }
        None
    }
}

fn draw_quad_outline(scene: &mut Scene, rect: Rect, color: Rgb, alpha: f32) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    scene.push_quad(Rect::new(rect.x, rect.y, rect.width, 1), color, alpha);
    scene.push_quad(
        Rect::new(rect.x, rect.bottom() - 1, rect.width, 1),
        color,
        alpha,
    );
    scene.push_quad(Rect::new(rect.x, rect.y, 1, rect.height), color, alpha);
    scene.push_quad(
        Rect::new(rect.right() - 1, rect.y, 1, rect.height),
        color,
        alpha,
    );
}

fn draw_chip_button(scene: &mut Scene, rect: Rect, fill: Rgb, border: Rgb) {
    scene.push_quad(rect, fill, 1.0);
    draw_quad_outline(scene, rect, border, 1.0);
}

fn centered_text_y(rect: Rect, metrics: CellMetrics) -> f32 {
    rect.y as f32 + (rect.height.saturating_sub(metrics.height) as f32 * 0.5).floor()
}

#[cfg(test)]
mod tests {
    use super::*;
    use astraterm_terminal::engine::EngineOptions;
    use astraterm_terminal::image::{ImageProtocol, MAX_VIRTUAL_PLACEMENTS};
    use astraterm_terminal::{SearchHit, TerminalEngine};

    fn snapshot(text: &str) -> Snapshot {
        let mut engine = TerminalEngine::new(EngineOptions {
            cols: 40,
            rows: 4,
            ..Default::default()
        });
        engine.process(text.as_bytes());
        engine.snapshot()
    }

    #[test]
    fn finds_occurrences_in_visible_rows() {
        let snapshot = snapshot("alpha beta alpha\r\nsecond alpha");
        let hits = find_in_snapshot(&snapshot, "alpha", false);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0], (0, 0, 5));
        assert_eq!(hits[1], (0, 11, 5));
        assert_eq!(hits[2], (1, 7, 5));
    }

    #[test]
    fn search_is_case_insensitive_by_default() {
        let snapshot = snapshot("Alpha");
        assert_eq!(find_in_snapshot(&snapshot, "alpha", false).len(), 1);
        assert!(find_in_snapshot(&snapshot, "alpha", true).is_empty());
    }

    #[test]
    fn empty_query_matches_nothing() {
        let snapshot = snapshot("anything");
        assert!(find_in_snapshot(&snapshot, "", false).is_empty());
    }

    #[test]
    fn url_detection_respects_the_clicked_column() {
        let text = "see https://example.com/docs for details";
        assert_eq!(url_at(text, 6).as_deref(), Some("https://example.com/docs"));
        assert_eq!(url_at(text, 0), None, "`see` is not a URL");
        assert_eq!(url_at(text, 30), None, "a plain word is not a URL");
        assert_eq!(url_at(text, 3), None, "whitespace selects nothing");
        assert_eq!(url_at(text, 999), None);
    }

    #[test]
    fn url_detection_strips_trailing_punctuation() {
        let text = "(see https://example.com/a).";
        assert_eq!(url_at(text, 20).as_deref(), Some("https://example.com/a"));
    }

    #[test]
    fn url_detection_ignores_non_web_words() {
        let text = "ssh user@host and mailto:x@y";
        assert_eq!(url_at(text, 2), None);
    }

    /// Runs the click path for the cell under `column`, recording every URL the
    /// opener is handed. Nothing is launched: the opener is the seam.
    fn click(snapshot: &Snapshot, column: u16) -> (Option<super::ClickOpen>, Vec<String>) {
        let mut opened = Vec::new();
        let outcome = super::open_clicked_url(
            snapshot.cell(column, 0),
            &snapshot.lines[0],
            column as usize,
            |url| {
                opened.push(url.to_owned());
                Ok(())
            },
        );
        (outcome, opened)
    }

    #[test]
    fn a_click_on_a_linked_cell_opens_the_hyperlink() {
        // B6: the visible text and the destination disagree on purpose, so a
        // path that still scans the text opens the wrong URL.
        let snapshot = snapshot(
            "\x1b]8;;https://link.example/target\x1b\\https://text.example/page\x1b]8;;\x1b\\",
        );
        let (outcome, opened) = click(&snapshot, 0);
        assert_eq!(
            opened,
            vec!["https://link.example/target".to_owned()],
            "the opener is asked once, for the hyperlink and not for the text"
        );
        let outcome = outcome.expect("a linked click resolves to a URL");
        assert_eq!(outcome.url, "https://link.example/target");
        assert!(outcome.result.is_ok());
    }

    #[test]
    fn a_click_on_an_unlinked_cell_still_opens_the_visible_url() {
        // Pins the behaviour the hyperlink path must not disturb.
        let snapshot = snapshot("see https://example.com/docs for details");
        let (outcome, opened) = click(&snapshot, 6);
        assert_eq!(opened, vec!["https://example.com/docs".to_owned()]);
        assert!(outcome.is_some_and(|outcome| outcome.result.is_ok()));
    }

    #[test]
    fn an_unlinked_non_url_cell_opens_nothing() {
        let snapshot = snapshot("see https://example.com/docs for details");
        let (outcome, opened) = click(&snapshot, 0);
        assert!(outcome.is_none());
        assert!(opened.is_empty(), "`see` is not a URL");
    }

    #[test]
    fn a_refused_scheme_never_reaches_the_opener() {
        // The destination is program-controlled. Only the schemes the opener
        // already accepts may pass, and a refused link does not fall back to the
        // visible text either: the link wins even when it is refused.
        for uri in ["file:///etc/passwd", "javascript:alert(1)", "ssh://host/x"] {
            let text = format!("\x1b]8;;{uri}\x1b\\https://text.example/page\x1b]8;;\x1b\\");
            let snapshot = snapshot(&text);
            let (outcome, opened) = click(&snapshot, 0);
            assert!(outcome.is_none(), "{uri} must be refused");
            assert!(
                opened.is_empty(),
                "{uri} must never reach the opener, not even as the text URL"
            );
        }
    }

    #[test]
    fn click_target_resolves_existing_local_paths_and_file_uris() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "astraterm-click-path-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.md");
        std::fs::write(&file, "# hi\n").unwrap();

        let snap = snapshot("open (notes.md:12) or missing.txt");
        let mut opened_paths = Vec::new();
        let outcome = super::open_clicked_target(
            snap.cell(6, 0),
            &snap.lines[0],
            6,
            Some(&dir),
            |_| panic!("should not open URL"),
            |p| {
                opened_paths.push(p.to_path_buf());
                Ok(())
            },
        );
        assert!(outcome.is_some_and(|o| o.result.is_ok()));
        assert_eq!(opened_paths, vec![file.clone()]);

        // Missing path opens nothing.
        assert!(
            super::click_target(snap.cell(23, 0), &snap.lines[0], 23, Some(&dir)).is_none(),
            "missing.txt should not resolve"
        );

        // OSC 8 file:// URI for an existing file resolves to Path, while javascript: is refused.
        let osc8 = snapshot(&format!(
            "\x1b]8;;file://{}\x1b\\notes\x1b]8;;\x1b\\",
            file.display()
        ));
        assert_eq!(
            super::click_target(osc8.cell(1, 0), &osc8.lines[0], 1, Some(&dir)),
            Some(super::ClickTarget::Path(file))
        );
        let refused = snapshot("\x1b]8;;javascript:alert(1)\x1b\\notes.md\x1b]8;;\x1b\\");
        assert!(
            super::click_target(refused.cell(1, 0), &refused.lines[0], 1, Some(&dir)).is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_window_geometry_is_computed_before_the_ui_exists() {
        let config = Config::default();
        // Cell 10x20 at scale 1: the top strip is 20 + 6 = 26 tall, the default
        // padding is 12x10 and the status bar is off, so a 800x600 window has
        // 776x554 pixels of cells: 77 columns and 27 rows.
        let metrics = CellMetrics {
            width: 10.0,
            height: 20,
            baseline: 14.0,
        };
        let grid = initial_grid(&config, metrics, 1.0, Size::new(800, 600));
        assert_eq!(grid, Some((77, 27)));
        assert_ne!(
            grid,
            Some((80, 24)),
            "the historical default is not the grid the window paints"
        );
    }

    #[test]
    fn a_window_without_a_reported_size_has_no_initial_grid() {
        let config = Config::default();
        let metrics = CellMetrics {
            width: 10.0,
            height: 20,
            baseline: 14.0,
        };
        assert_eq!(initial_grid(&config, metrics, 1.0, Size::new(0, 0)), None);
        assert_eq!(
            initial_grid(&config, metrics, 1.0, Size::new(800, 0)),
            None,
            "a zero height is no more usable than a zero window"
        );
    }

    #[test]
    fn blink_gate_fires_twice_per_period() {
        let start = Instant::now();
        let (toggle, next) = blink_due_with(start, None, CURSOR_BLINK_PERIOD);
        assert!(toggle, "the first check arms the timer");
        assert_eq!(next, start + CURSOR_BLINK_PERIOD);

        let (toggle, next_same) = blink_due_with(
            start + Duration::from_millis(100),
            Some(next),
            CURSOR_BLINK_PERIOD,
        );
        assert!(!toggle, "no toggle before the deadline");
        assert_eq!(next_same, next);

        let (toggle, next_after) = blink_due_with(next, Some(next), CURSOR_BLINK_PERIOD);
        assert!(toggle, "toggles exactly at the deadline");
        assert_eq!(next_after, next + CURSOR_BLINK_PERIOD);
    }

    #[test]
    fn a_composition_damages_exactly_the_row_it_is_painted_on() {
        use astraterm_config::Rgb;
        use astraterm_renderer::damage::{Bands, Geometry, plan};

        // Three text rows of 16 px on an 8 px grid: the bands are the rows.
        let geometry = Geometry::new((160, 48), 16, [0.0, 0.0, 0.0, 1.0]);
        let mut before = Scene::default();
        for row in 0..3u32 {
            before.push_text(TextItem::plain(
                u64::from(row) + 1,
                (0.0, (row * 16) as f32),
                "aaaaaaaaaaaaaaaaaaaa",
                paint::rgba(Rgb::new(0xff, 0xff, 0xff), 1.0),
                Rect::new(0, (row * 16) as i32, 160, 16),
            ));
        }
        let mut after = before.clone();
        // A composition of three cells at column 2 of row 1: exactly one row's worth
        // of pixels, which is what makes it one band.
        push_preedit(
            &mut after,
            Rect::new(16, 16, 24, 16),
            "あいう",
            Rgb::new(0x10, 0x10, 0x10),
            Rgb::new(0xff, 0x88, 0x00),
            Rgb::new(0xff, 0xff, 0xff),
        );

        let previous = Bands::record(&before, None, geometry);
        let current = Bands::record(&after, None, geometry);
        let damage = plan(Some(&previous), &current);
        assert_eq!(
            damage.bands(),
            &[1],
            "the composition is a change of the cursor row, and of nothing else"
        );
    }

    #[test]
    fn blink_gate_does_not_burst_after_a_long_stall() {
        let start = Instant::now();
        let deadline = start + CURSOR_BLINK_PERIOD;
        let late = start + CURSOR_BLINK_PERIOD * 10;
        let (toggle, next) = blink_due_with(late, Some(deadline), CURSOR_BLINK_PERIOD);
        assert!(toggle);
        assert!(
            next > late,
            "the next deadline is in the future, so no burst"
        );
    }

    #[test]
    fn rename_buffer_is_trimmed_and_bounded() {
        let mut rename = RenameOverlay::new(TabId::from_raw(1), "work");
        rename.push(' ');
        rename.push('x');
        assert_eq!(rename.committed_title(), "work x");
        for _ in 0..200 {
            rename.push('y');
        }
        assert!(rename.buffer.chars().count() <= 120);
        rename.pop();
        assert!(rename.buffer.ends_with('y'));
    }

    #[test]
    fn empty_rename_clears_the_title() {
        let rename = RenameOverlay::new(TabId::from_raw(1), "   ");
        assert_eq!(rename.committed_title(), "");
    }

    #[test]
    fn exit_cleanup_closes_a_pane_when_siblings_remain() {
        let first = PaneId::from_raw(1);
        let second = PaneId::from_raw(2);
        let mut tab = Tab::new("t", first);
        tab.split_focused(SplitAxis::Vertical, second);
        let workspace = WindowState::new(WindowId::from_raw(1), tab);
        assert_eq!(
            plan_exit_cleanup(&workspace, second),
            ExitCleanup::ClosePane(second)
        );
    }

    #[test]
    fn exit_cleanup_closes_the_tab_when_it_is_the_only_pane_but_not_the_only_tab() {
        let first = PaneId::from_raw(1);
        let other = PaneId::from_raw(2);
        let tab = Tab::new("one", first);
        let mut workspace = WindowState::new(WindowId::from_raw(1), tab);
        workspace.add_tab(Tab::new("two", other));
        let tab_id = workspace.tabs[0].id;
        assert_eq!(
            plan_exit_cleanup(&workspace, first),
            ExitCleanup::CloseTab(tab_id)
        );
    }

    #[test]
    fn exit_cleanup_keeps_the_last_pane_of_the_last_tab() {
        let only = PaneId::from_raw(1);
        let workspace = WindowState::new(WindowId::from_raw(1), Tab::new("only", only));
        assert_eq!(
            plan_exit_cleanup(&workspace, only),
            ExitCleanup::KeepOpen,
            "the last pane must stay rendered instead of becoming a zombie"
        );
    }

    #[test]
    fn exit_cleanup_ignores_unknown_panes() {
        let workspace =
            WindowState::new(WindowId::from_raw(1), Tab::new("only", PaneId::from_raw(1)));
        assert_eq!(
            plan_exit_cleanup(&workspace, PaneId::from_raw(99)),
            ExitCleanup::KeepOpen
        );
    }

    #[test]
    fn layout_config_maps_appearance_settings() {
        let mut config = Config::default();
        config.appearance.divider_thickness = 3;
        config.appearance.pane_gap = 4;
        let layout = layout_config(&config);
        assert_eq!(layout.divider, 3);
        assert_eq!(layout.gap, 4);
    }

    #[test]
    fn tab_label_tracks_active_pane_cwd_and_respects_manual_title() {
        let first = PaneId::from_raw(10);
        let second = PaneId::from_raw(11);
        let mut tab = Tab::new(String::new(), first);
        let mut panes = BTreeMap::new();
        let mut meta_first = Pane::new(first);
        meta_first.cwd = Some(std::path::PathBuf::from("/home/alex_buelvas"));
        panes.insert(first, meta_first);

        assert_eq!(tab_label_of(&tab, &panes, "/bin/zsh"), "alex_buelvas");

        // Navigating to a subdirectory updates the derived tab label.
        panes.get_mut(&first).unwrap().cwd = Some(std::path::PathBuf::from(
            "/home/alex_buelvas/Projects/Github/astraterm",
        ));
        assert_eq!(tab_label_of(&tab, &panes, "/bin/zsh"), "astraterm");

        // Splitting focuses the new pane and follows its directory.
        tab.split_focused(SplitAxis::Vertical, second);
        let mut meta_second = Pane::new(second);
        meta_second.cwd = Some(std::path::PathBuf::from("/tmp"));
        panes.insert(second, meta_second);
        assert_eq!(tab_label_of(&tab, &panes, "/bin/zsh"), "tmp");

        // Manual rename overrides the derived label; clearing it restores the live directory.
        tab.title = "pinned".to_owned();
        assert_eq!(tab_label_of(&tab, &panes, "/bin/zsh"), "pinned");
        tab.title.clear();
        assert_eq!(tab_label_of(&tab, &panes, "/bin/zsh"), "tmp");
    }

    #[test]
    fn search_highlights_apply_only_to_the_focused_pane() {
        let left = PaneId::from_raw(1);
        let right = PaneId::from_raw(2);
        let float_pane = PaneId::from_raw(3);
        let search = Overlay::Search(SearchOverlay {
            query: "bun".to_owned(),
            hits: vec![SearchHit {
                line: 0,
                column: 2,
                length: 3,
            }],
            current: 0,
            case_sensitive: false,
            ..SearchOverlay::default()
        });

        assert!(
            search_for_pane(Some(left), left, &search).is_some(),
            "focused split receives search highlights"
        );
        assert!(
            search_for_pane(Some(left), right, &search).is_none(),
            "unfocused sibling split must not paint highlights from the focused pane"
        );
        assert!(
            search_for_pane(Some(float_pane), left, &search).is_none(),
            "mosaic panes behind a visible float must not paint the float's highlights"
        );
        assert!(
            search_for_pane(Some(left), left, &Overlay::None).is_none(),
            "no search overlay means no highlights"
        );
    }

    #[test]
    fn per_pane_search_states_stay_independent_across_splits() {
        let left = PaneId::from_raw(1);
        let right = PaneId::from_raw(2);
        let mut searches: BTreeMap<PaneId, SearchOverlay> = BTreeMap::new();
        searches.insert(
            left,
            SearchOverlay {
                query: "bun".to_owned(),
                hits: vec![SearchHit {
                    line: 0,
                    column: 2,
                    length: 3,
                }],
                current: 0,
                case_sensitive: false,
                ..SearchOverlay::default()
            },
        );
        searches.insert(
            right,
            SearchOverlay {
                query: "cargo".to_owned(),
                hits: vec![SearchHit {
                    line: 1,
                    column: 0,
                    length: 5,
                }],
                current: 0,
                case_sensitive: false,
                ..SearchOverlay::default()
            },
        );

        let left_overlay = Overlay::Search(searches.get(&left).cloned().unwrap());
        let right_overlay = Overlay::Search(searches.get(&right).cloned().unwrap());
        assert_eq!(
            search_for_pane(Some(left), left, &left_overlay).map(|s| s.query.as_str()),
            Some("bun")
        );
        assert!(search_for_pane(Some(left), right, &left_overlay).is_none());
        assert_eq!(
            search_for_pane(Some(right), right, &right_overlay).map(|s| s.query.as_str()),
            Some("cargo")
        );
    }

    #[test]
    fn scrollback_search_hit_projects_into_viewport_only_when_scrolled_into_view() {
        let hit = SearchHit {
            line: -3,
            column: 2,
            length: 4,
        };
        let rows = 10i32;
        assert!(!(0..rows).contains(&hit.line));
        assert!((0..rows).contains(&(hit.line + 5)));
        assert_eq!(hit.line + 5, 2);
        assert!(!(0..rows).contains(&(hit.line + 20)));
    }

    // --- Terminal images ---------------------------------------------------

    /// A 2x2 raw RGBA kitty image (`f=32`, `s=2`, `v=2`).
    ///
    /// Kitty's raw format needs no PNG encoder in the test binary: the base64
    /// body of sixteen zero bytes is a constant, and every pixel is transparent.
    const KITTY_IMAGE: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";

    /// The same 2x2 raw RGBA image as [`KITTY_IMAGE`], split over three APCs.
    ///
    /// The base64 body of sixteen zero bytes (`AAAAAAAAAAAAAAAAAAAAAA==`) is cut in
    /// 8, 6 and 8 symbols: the first two chunks carry `m=1` and the last closes the
    /// transfer with `m=0`. `s=`, `v=` and `f=` appear only in the first one.
    const KITTY_CHUNKED: [(&[u8], bool); 3] = [
        (b"\x1b_Ga=T,f=32,s=2,v=2,i=7,m=1;AAAAAAAA\x1b\\", true),
        (b"\x1b_Gi=7,m=1;AAAAAAAA\x1b\\", true),
        (b"\x1b_Gi=7,m=0;AAAAAA==\x1b\\", false),
    ];

    fn image_metrics() -> CellMetrics {
        CellMetrics {
            width: 8.0,
            height: 16,
            baseline: 12.0,
        }
    }

    /// A kitty `f=32` transfer of `width * height` transparent pixels, with `hints`
    /// appended to the header.
    ///
    /// A raw RGBA buffer of zeroes encodes as a run of `AAAA` triples, so a test can
    /// name an image far larger than a literal would comfortably fit and still needs
    /// no base64 encoder: every byte it encodes is zero.
    fn kitty_zeros(width: u32, height: u32, hints: &str) -> Vec<u8> {
        kitty_zeros_as("T", width, height, hints)
    }

    /// The same transfer under `a=<action>`: `T` draws it and `t` only registers it
    /// for a later `a=p` (S9.1).
    fn kitty_zeros_as(action: &str, width: u32, height: u32, hints: &str) -> Vec<u8> {
        let bytes = (width as usize) * (height as usize) * 4;
        let mut body = "AAAA".repeat(bytes / 3);
        match bytes % 3 {
            1 => body.push_str("AA=="),
            2 => body.push_str("AAA="),
            _ => {}
        }
        let header = if hints.is_empty() {
            String::new()
        } else {
            format!(",{hints}")
        };
        format!("\x1b_Ga={action},f=32,s={width},v={height}{header};{body}\x1b\\").into_bytes()
    }

    /// One scene item of layer `z`, identified by `id`.
    fn layered(z: i32, id: u64) -> (i32, ImageItem) {
        let image = pixels(2, 2, 1);
        let item = image_item(&with_z(anchored(0, 0, 1, 1), z), id, &image, image_grid())
            .expect("on screen");
        (z, item)
    }

    fn ids(items: &[ImageItem]) -> Vec<u64> {
        items.iter().map(|item| item.id).collect()
    }

    fn anchored(anchor_line: i32, column: u16, cols: u16, rows: u16) -> ImagePlacement {
        ImagePlacement {
            protocol: ImageProtocol::Kitty,
            anchor_line,
            column,
            cols,
            rows,
            source: SourceRect::default(),
            origin: (0, 0),
            scaled: false,
            z: 0,
            placement_id: None,
        }
    }

    /// The same placement, showing only `width`x`height` pixels of the image from
    /// `(x, y)`: kitty's lowercase `x=`, `y=`, `w=` and `h=`, which select the
    /// source rectangle and never move the drawing (S9.5).
    fn showing(
        mut placement: ImagePlacement,
        x: u32,
        y: u32,
        width: Option<u32>,
        height: Option<u32>,
    ) -> ImagePlacement {
        placement.source = SourceRect {
            x,
            y,
            width,
            height,
        };
        placement
    }

    /// The pixel size of a `cols x rows` block of cells, which is the size an
    /// automatic placement derives its own cells from.
    fn cells_px(cols: u16, rows: u16) -> (u32, u32) {
        let metrics = image_metrics();
        (
            (cols as f32 * metrics.width) as u32,
            rows as u32 * metrics.height,
        )
    }

    /// The same placement, in the layer kitty's `z=` names.
    fn with_z(mut placement: ImagePlacement, z: i32) -> ImagePlacement {
        placement.z = z;
        placement
    }

    fn image_grid() -> ImageGrid {
        ImageGrid {
            origin: (10, 20),
            metrics: image_metrics(),
            rows: 4,
            cols: 10,
            display_offset: 0,
        }
    }

    fn pixels(width: u32, height: u32, red: u8) -> Arc<ImagePixels> {
        let rgba = vec![red; (width * height * 4) as usize];
        Arc::new(ImagePixels::new(width, height, rgba).expect("matching RGBA buffer"))
    }

    fn image_engine() -> TerminalEngine {
        TerminalEngine::new(EngineOptions {
            cols: 20,
            rows: 5,
            ..Default::default()
        })
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn an_image_covers_whole_cells() {
        assert_eq!(image_cells((100, 50), image_metrics()), (13, 4));
        assert_eq!(
            image_cells((16, 32), image_metrics()),
            (2, 2),
            "exact multiples keep their cell count"
        );
        assert_eq!(
            image_cells((1, 1), image_metrics()),
            (1, 1),
            "a sub-cell image still occupies one cell"
        );
        assert_eq!(image_cells((0, 0), image_metrics()), (1, 1));
    }

    #[test]
    fn a_visible_image_covers_its_cells() {
        let placed = image_rect(&anchored(1, 2, 3, 2), cells_px(3, 2), image_grid())
            .expect("inside the grid");
        assert_eq!(placed.rect, Rect::new(26, 36, 24, 32));
        assert_eq!(placed.uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn scrolling_back_moves_the_image_down_with_the_text() {
        let grid = ImageGrid {
            display_offset: 2,
            ..image_grid()
        };
        let placed =
            image_rect(&anchored(1, 0, 1, 1), cells_px(1, 1), grid).expect("still on screen");
        assert_eq!(
            placed.rect,
            Rect::new(10, 68, 8, 16),
            "row 1 plus two lines of scrollback"
        );
    }

    #[test]
    fn an_image_scrolled_past_the_top_is_culled() {
        assert_eq!(
            image_rect(&anchored(-2, 0, 1, 2), cells_px(1, 2), image_grid()),
            None
        );
        assert_eq!(
            image_rect(&anchored(4, 0, 1, 1), cells_px(1, 1), image_grid()),
            None,
            "the row below the last one is outside the grid"
        );
        assert_eq!(
            image_rect(&anchored(0, 10, 2, 1), cells_px(2, 1), image_grid()),
            None,
            "the column past the last one is outside the grid"
        );
    }

    #[test]
    fn a_partially_visible_image_is_clipped_instead_of_overflowing() {
        let top = image_rect(&anchored(-1, 0, 2, 3), cells_px(2, 3), image_grid())
            .expect("two rows visible");
        assert_eq!(top.rect, Rect::new(10, 20, 16, 32));
        assert_close(top.uv[1], 1.0 / 3.0);
        assert_close(top.uv[3], 1.0);

        let bottom = image_rect(&anchored(3, 0, 1, 3), cells_px(1, 3), image_grid())
            .expect("one row visible");
        assert_eq!(bottom.rect, Rect::new(10, 68, 8, 16));
        assert_close(bottom.uv[1], 0.0);
        assert_close(bottom.uv[3], 1.0 / 3.0);
    }

    #[test]
    fn an_image_wider_than_the_grid_is_clipped() {
        let placed = image_rect(&anchored(0, 8, 4, 1), cells_px(4, 1), image_grid())
            .expect("two columns visible");
        assert_eq!(placed.rect, Rect::new(74, 20, 16, 16));
        assert_close(placed.uv[2], 0.5);
    }

    #[test]
    fn a_cell_box_scales_the_image_instead_of_cropping() {
        // S9.4: `c=`/`r=` name the box the image is scaled into, not a window it is
        // cropped to. A 32x32 image is 4x2 cells on its own; asked for 2x1 it fills
        // those two cells and still shows all of itself.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(60), engine.line_range().0);
        engine.process(&kitty_zeros(32, 32, "c=2,r=1"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!((placement.cols, placement.rows), (2, 1));
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(0, 0, 16, 16), "the whole box");
        assert_eq!(
            item.uv,
            [0.0, 0.0, 1.0, 1.0],
            "and the whole image inside it"
        );
    }

    #[test]
    fn a_single_cell_dimension_keeps_the_aspect_ratio() {
        // S9.4: with only `c=`, the rows follow the image's aspect ratio rather than
        // its natural cell count. A 16x32 image asked for four columns needs four
        // rows to keep its own proportions.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(61), engine.line_range().0);
        engine.process(&kitty_zeros(16, 32, "c=4"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(
            (placement.cols, placement.rows),
            (4, 4),
            "the missing dimension follows the picture, not its natural cell count"
        );
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(0, 0, 32, 64));
        assert_eq!(item.uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn both_cell_dimensions_letterbox_the_image() {
        // S9.4: with both dimensions the image is scaled to fit and centred in the
        // box, so a square picture asked for a wide box is pillarboxed instead of
        // stretched or cropped.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(62), engine.line_range().0);
        engine.process(&kitty_zeros(32, 32, "c=4,r=1"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(
            (placement.cols, placement.rows),
            (4, 1),
            "the cells are the ones the header named, not the ones the pixels imply"
        );
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(
            item.rect,
            Rect::new(8, 0, 16, 16),
            "a 32-pixel box holds a centred 16-pixel picture"
        );
        assert_eq!(item.uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn the_source_rectangle_selects_the_texture_coordinates() {
        // S9.5: `x=`, `y=`, `w=` and `h=` name the part of the image the placement
        // shows. They reach the texture coordinates and never move the drawing.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(63), engine.line_range().0);
        engine.process(&kitty_zeros(32, 32, "x=8,y=8,w=16,h=8"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(
            placement.source,
            SourceRect {
                x: 8,
                y: 8,
                width: Some(16),
                height: Some(8),
            },
            "the source rectangle is its own field, not a cell offset"
        );
        assert_eq!(placement.origin, (0, 0), "the drawing did not move");
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(0, 0, 32, 32));
        assert_eq!(item.uv, [0.25, 0.25, 0.75, 0.5]);
    }

    #[test]
    fn capital_x_and_y_shift_the_image_inside_its_cell() {
        // S9.5: `X=`/`Y=` are the pixel offset inside the anchor cell. They move the
        // drawing and leave the source window alone.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(64), engine.line_range().0);
        engine.process(&kitty_zeros(16, 16, "X=4,Y=8"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(placement.origin, (4, 8));
        assert_eq!(placement.source, SourceRect::default());
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(4, 8, 16, 16));
        assert_eq!(item.uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn lowercase_x_and_y_no_longer_shift_it() {
        // S9.5 corrects the swap: lowercase `x=`/`y=` select the source rectangle, so
        // they move the texture coordinates and not the drawing.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(65), engine.line_range().0);
        engine.process(&kitty_zeros(16, 16, "x=4,y=8"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(placement.origin, (0, 0), "the drawing stays in its cell");
        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(0, 0, 16, 16), "not moved");
        assert_eq!(item.uv, [0.25, 0.5, 1.0, 1.0], "the source starts there");
    }

    #[test]
    fn an_image_with_z_negative_stays_below_the_text_and_positive_goes_above() {
        // S4.5: `z` decides the layer. Zero stays under the text, because that is
        // where every image drawn before `z` existed was; only a positive value lifts
        // one over the glyphs, and a negative one keeps it under them.
        let (below, above) = split_image_layers(vec![layered(0, 3), layered(-4, 1), layered(2, 2)]);
        assert_eq!(
            ids(&below),
            vec![1, 3],
            "the negative z is the furthest back"
        );
        assert_eq!(ids(&above), vec![2], "only z > 0 goes over the glyphs");

        // The layer reaches the placement from the header, so `z=2` on the wire is
        // what puts an image over the text and `z=-2` is what keeps it under them.
        for (hint, layer) in [("z=2", 2), ("z=-2", -2)] {
            let mut engine = image_engine();
            let mut images = SessionImages::new(SessionId::from_raw(43), engine.line_range().0);
            engine.process(&kitty_zeros(16, 16, hint));
            assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
            let (placement, _, _) = images.items().next().expect("one anchored image");
            assert_eq!(placement.z, layer, "{hint}");
        }
    }

    #[test]
    fn images_of_one_layer_are_painted_in_z_order() {
        // S4.6 and S3.10: within a layer `z` decides the order and not arrival, so the
        // image that arrives last can still be the one painted first, and two images
        // at the same `z` keep the order they arrived in.
        let (below, above) = split_image_layers(vec![
            layered(0, 10),
            layered(-2, 11),
            layered(5, 20),
            layered(1, 21),
            layered(0, 12),
        ]);
        assert_eq!(
            ids(&below),
            vec![11, 10, 12],
            "ascending z, arrival order at equal z"
        );
        assert_eq!(ids(&above), vec![21, 20]);
    }

    #[test]
    fn the_case_without_hints_draws_exactly_where_it_did_before() {
        // S9.7: the automatic placement is the only one that existed before `c=`,
        // `r=`, `x=`, `y=`, `w=` and `h=`, so its rectangle and texture coordinates
        // are the contract this slice must not touch. A 100x50 image in 8x16 cells is
        // 13x4 cells, of which a 10x4 pane shows the first ten columns.
        let image = (100, 50);
        assert_eq!(image_cells(image, image_metrics()), (13, 4));
        let placed = image_rect(&anchored(0, 0, 13, 4), image, image_grid()).expect("visible");
        assert_eq!(placed.rect, Rect::new(10, 20, 80, 64));
        assert_eq!(placed.uv, [0.0, 0.0, 10.0 / 13.0, 1.0]);
    }

    #[test]
    fn an_image_whose_source_window_starts_past_its_pixels_draws_nothing() {
        // S4.3: an origin outside the image names no source pixels at all, so there is
        // nothing to draw and the placement is discarded and counted instead of
        // anchoring an image nobody can see.
        assert_eq!(
            image_rect(
                &showing(anchored(0, 0, 2, 2), 16, 0, None, None),
                cells_px(2, 2),
                image_grid()
            ),
            None
        );

        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(42), engine.line_range().0);
        engine.process(&kitty_zeros(16, 16, "x=16"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 0);
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the discarded placement is counted"
        );

        // A later `a=p` that names the same origin is discarded the same way, and the
        // image it names keeps the one placement it had.
        engine.process(&kitty_zeros(16, 16, "i=7"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(b"\x1b_Ga=p,i=7,x=16\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 1, "no second placement was added");
        assert_eq!(images.dropped_anchors(), 2);
    }

    #[test]
    fn an_item_keeps_one_upload_generation_per_image() {
        let image = pixels(2, 2, 1);
        let first = image_item(&anchored(0, 0, 1, 1), 7, &image, image_grid()).expect("visible");
        let second = image_item(&anchored(0, 0, 1, 1), 7, &image, image_grid()).expect("visible");
        assert_eq!(first.id, 7);
        assert_eq!(
            first.generation, second.generation,
            "the generation must not change with the frame"
        );
        assert_eq!(first.rect, second.rect);
        assert!(Arc::ptr_eq(&first.pixels, &second.pixels));
    }

    #[test]
    fn the_alternate_screen_invalidates_every_anchor() {
        assert!(images_survive_alt_switch(false, false));
        assert!(images_survive_alt_switch(true, true));
        assert!(
            !images_survive_alt_switch(false, true),
            "entering the alternate screen drops the primary anchors"
        );
        assert!(
            !images_survive_alt_switch(true, false),
            "leaving it drops the alternate anchors"
        );
    }

    #[test]
    fn a_decoded_image_keeps_one_identity_across_frames() {
        let mut images = SessionImages::new(SessionId::from_raw(4), 0);
        assert!(images.insert(anchored(2, 0, 2, 1), pixels(16, 16, 3)));
        let first: Vec<(u64, usize)> = images
            .items()
            .map(|(_, id, pixels)| (id, pixels.rgba.len()))
            .collect();
        let second: Vec<(u64, usize)> = images
            .items()
            .map(|(_, id, pixels)| (id, pixels.rgba.len()))
            .collect();
        assert_eq!(first, second, "identifiers are assigned once, at insert");
        assert_eq!(first.len(), 1);
        assert!(first[0].0 > 0);
    }

    #[test]
    fn an_image_stored_without_a_placement_survives_a_scroll() {
        // S9.2: an image that draws nothing has no anchor to lose, so the grid rules
        // leave it alone. One that loses its only placement does go, as before.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(69), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(!images.is_empty(), "registered without a placement");

        images.follow_buffer(-10);
        images.remove_before(-5);
        images.drop_evicted((-10, 40));
        assert!(
            !images.is_empty(),
            "the rules that drop anchors must not drop an image without one"
        );
        assert_eq!(images.dropped_anchors(), 0);

        // The alternate screen is one of those rules too: it loses the grid the
        // anchors came from, not an image that has no anchor (S9.2).
        images.follow_alt_screen(true);
        assert!(!images.is_empty(), "the alternate screen kept it");
        images.follow_alt_screen(false);
        assert!(!images.is_empty(), "and so did going back");

        // The same rules still drop an image that *has* an anchor when it loses it.
        let drawn_line = {
            engine.process(&kitty_zeros(16, 16, "i=8"));
            assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
            images
                .items()
                .last()
                .expect("the drawn image")
                .0
                .anchor_line
        };
        images.remove_before(drawn_line + 1);
        assert_eq!(images.items().count(), 0, "the anchored image is gone");
        assert_eq!(images.dropped_anchors(), 1);
        assert!(!images.is_empty(), "only the stored image is left");

        // And its pixels are still there for a later placement.
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 1);
    }

    #[test]
    fn the_budget_evicts_the_oldest_image_first() {
        let mut images = SessionImages::with_budget(SessionId::from_raw(5), 0, 64);
        assert!(images.insert(anchored(1, 0, 1, 1), pixels(4, 4, 10)));
        assert!(images.insert(anchored(2, 0, 1, 1), pixels(4, 4, 20)));

        let kept: Vec<u8> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba[0])
            .collect();
        assert_eq!(kept, vec![20], "64 bytes of budget hold one 4x4 image");
        let bytes: usize = images.items().map(|(_, _, pixels)| pixels.byte_len()).sum();
        assert_eq!(bytes, 64, "the budget accounts for the decoded pixels");
        let anchor = images.items().next().expect("one image").0.anchor_line;
        assert_eq!(anchor, 2);
    }

    #[test]
    fn an_image_larger_than_the_budget_is_refused() {
        let mut images = SessionImages::with_budget(SessionId::from_raw(6), 0, 32);
        assert!(!images.insert(anchored(1, 0, 1, 1), pixels(4, 4, 1)));
        assert!(images.is_empty());
        assert_eq!(images.items().count(), 0);
    }

    #[test]
    fn lines_that_scroll_into_history_move_the_anchors() {
        let mut images = SessionImages::new(SessionId::from_raw(7), 0);
        assert!(images.insert(anchored(4, 0, 1, 1), pixels(2, 2, 9)));

        images.follow_buffer(-3);

        let anchor = images.items().next().expect("one image").0.anchor_line;
        assert_eq!(
            anchor, 1,
            "the line the image sits on moved up with the content"
        );
        assert_eq!(images.items().count(), 1, "the texture is kept");
    }

    #[test]
    fn discarding_history_drops_the_anchors_that_left_the_buffer() {
        let mut images = SessionImages::new(SessionId::from_raw(8), -4);
        assert!(images.insert(anchored(-2, 0, 1, 1), pixels(2, 2, 1)));
        assert!(images.insert(anchored(1, 0, 1, 1), pixels(2, 2, 2)));

        // Clearing the scrollback moves the top back to the live screen; anchors
        // that named discarded lines must not survive it.
        images.follow_buffer(0);

        let kept: Vec<u8> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba[0])
            .collect();
        assert_eq!(kept, vec![2]);
        let anchor = images.items().next().expect("one image").0.anchor_line;
        assert_eq!(anchor, 1);
    }

    #[test]
    fn entering_and_leaving_the_alternate_screen_drops_the_anchors() {
        let mut images = SessionImages::new(SessionId::from_raw(9), 0);
        assert!(images.insert(anchored(0, 0, 1, 1), pixels(2, 2, 1)));

        images.follow_alt_screen(true);
        assert!(images.is_empty(), "the primary anchors are dropped");

        assert!(images.insert(anchored(0, 0, 1, 1), pixels(2, 2, 2)));
        images.follow_alt_screen(true);
        assert_eq!(
            images.items().count(),
            1,
            "staying on the same screen keeps them"
        );

        images.follow_alt_screen(false);
        assert!(images.is_empty(), "the alternate anchors are dropped");
    }

    #[test]
    fn an_anchor_the_resize_pushed_off_screen_keeps_its_image() {
        let mut images = SessionImages::new(SessionId::from_raw(20), 0);
        // A 24-row screen over a buffer whose oldest line is -30: line 30 has no
        // cell on screen but is a real buffer line, and -6 is in the scrollback.
        assert!(images.insert(anchored(-6, 0, 1, 1), pixels(2, 2, 1)));
        assert!(images.insert(anchored(30, 0, 1, 1), pixels(2, 2, 2)));

        let dropped = images.drop_evicted((-30, 60));

        let kept: Vec<u8> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba[0])
            .collect();
        assert_eq!(
            kept,
            vec![1, 2],
            "an anchor keeps its image while its line exists in the buffer"
        );
        assert_eq!(dropped, 0);
        assert_eq!(images.dropped_anchors(), 0);
    }

    #[test]
    fn a_resize_drops_and_counts_the_anchors_beyond_the_buffer() {
        let mut images = SessionImages::new(SessionId::from_raw(21), 0);
        assert!(images.insert(anchored(-2, 0, 1, 1), pixels(2, 2, 1)));
        assert!(images.insert(anchored(50, 0, 1, 1), pixels(2, 2, 2)));

        let dropped = images.drop_evicted((-20, 40));

        let kept: Vec<u8> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba[0])
            .collect();
        assert_eq!(kept, vec![1], "line 50 is past the last buffer line");
        assert_eq!(dropped, 1);
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the drop is counted instead of happening silently"
        );
    }

    #[test]
    fn a_resize_without_images_drops_and_counts_nothing() {
        let mut images = SessionImages::new(SessionId::from_raw(22), 0);

        assert_eq!(images.drop_evicted((-20, 40)), 0);

        assert!(images.is_empty());
        assert_eq!(images.items().count(), 0);
        assert_eq!(images.dropped_anchors(), 0);
    }

    #[test]
    fn replacing_the_oldest_image_with_bigger_pixels_evicts_it_instead_of_panicking() {
        // A replacement that outgrows the budget evicts from the front like any
        // insert, and the front can be the image being replaced. The pixels of an
        // evicted placement are simply gone, and that is counted — before this was
        // checked, the index arithmetic underflowed and took the terminal down.
        const ID_1: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=1;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const ID_2: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=2;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        // 5x1 RGBA is 20 bytes: it fits the 32-byte budget on its own, but not
        // together with the 16 bytes of image 2.
        const BIGGER_ID_1: &[u8] = b"\x1b_Ga=T,f=32,s=5,v=1,i=1;AAAAAAAAAAAAAAAAAAAAAAAAAAA=\x1b\\";

        let mut engine = image_engine();
        let mut images =
            SessionImages::with_budget(SessionId::from_raw(34), engine.line_range().0, 32);
        engine.process(ID_1);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(ID_2);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        engine.process(BIGGER_ID_1);
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "the replacement of an evicted image anchors nothing new"
        );
        let kept: Vec<usize> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba.len())
            .collect();
        assert_eq!(
            kept,
            vec![16],
            "only the image that was not replaced survives"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the anchor the replacement evicted is counted"
        );
    }

    #[test]
    fn the_same_image_id_replaces_its_pixels_instead_of_adding_an_anchor() {
        // S3.3: kitty lets a sender re-transmit an image under an id it already
        // used — that is how a program updates a picture in place. The anchor and
        // its placement stay where they were, the pixels change, and the texture
        // key is renewed so the new bytes are uploaded once.
        const FIRST: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=42;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const SECOND: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=42;/////////////////////w==\x1b\\";

        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(31), engine.line_range().0);

        engine.process(FIRST);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        let (line, first_id, first_pixel) = {
            let (placement, id, pixels) = images.items().next().expect("one image");
            (placement.anchor_line, id, pixels.rgba[0])
        };
        assert_eq!(first_pixel, 0);

        engine.process(SECOND);
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "the pixels were replaced, no second image was anchored"
        );
        let kept: Vec<(i32, u64, u8)> = images
            .items()
            .map(|(placement, id, pixels)| (placement.anchor_line, id, pixels.rgba[0]))
            .collect();
        assert_eq!(kept.len(), 1, "still one image");
        assert_eq!(kept[0].0, line, "the anchor did not move");
        assert_eq!(kept[0].2, 0xff, "the pixels are the new ones");
        assert_ne!(kept[0].1, first_id, "a new texture key forces one upload");
    }

    #[test]
    fn an_image_without_an_id_is_never_replaced() {
        // Two transfers that name no image are two images: there is no id to match
        // them by, and guessing by position would make a program that draws the
        // same picture twice show it once.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(32), engine.line_range().0);

        engine.process(KITTY_IMAGE);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(KITTY_IMAGE);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        assert_eq!(images.items().count(), 2);
    }

    #[test]
    fn a_replacement_that_outgrows_the_budget_evicts_and_counts_the_oldest() {
        // S3.5: the budget applies to the registration, and a replacement can make
        // an image bigger. The rebuild then evicts from the front like any insert,
        // and the anchor it loses is counted instead of vanishing silently.
        const SMALL_42: &[u8] = b"\x1b_Ga=T,f=32,s=1,v=1,i=42;AAAAAA==\x1b\\";
        const SMALL_43: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=43;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const SMALL_44: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=44;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const GROWN_43: &[u8] = b"\x1b_Ga=T,f=32,s=4,v=4,i=43;EREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREREQ==\x1b\\";

        let mut engine = image_engine();
        // The three originals are 4, 16 and 16 bytes, well under an 80-byte budget;
        // the replacement is 64, which fits on its own but pushes the total to 84.
        let mut images =
            SessionImages::with_budget(SessionId::from_raw(33), engine.line_range().0, 80);

        engine.process(SMALL_42);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(SMALL_43);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(SMALL_44);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        assert_eq!(
            images.dropped_anchors(),
            0,
            "every original fits the budget"
        );

        engine.process(GROWN_43);
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "the replacement anchors nothing new"
        );
        let kept: Vec<usize> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba.len())
            .collect();
        assert_eq!(
            kept,
            vec![64, 16],
            "the rebuilt pixels stay paired with their placements and only the \
             oldest anchor makes room for the growth"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the anchor the rebuild evicted is counted"
        );
    }

    #[test]
    fn a_captured_kitty_image_is_anchored_and_drawn() {
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(11), engine.line_range().0);

        engine.process(KITTY_IMAGE);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, id, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(placement.protocol, ImageProtocol::Kitty);
        assert_eq!((placement.cols, placement.rows), (1, 1));
        assert_eq!(placement.anchor_line, engine.cursor_point().line.0);
        assert_eq!(pixels.byte_len(), 2 * 2 * 4);

        let grid = ImageGrid {
            origin: (0, 0),
            metrics: image_metrics(),
            rows: 5,
            cols: 20,
            display_offset: 0,
        };
        let item = image_item(placement, id, pixels, grid).expect("on screen");
        assert_eq!(item.rect, Rect::new(0, 0, 8, 16));
    }

    #[test]
    fn a_transfer_without_display_stores_without_drawing() {
        // S9.1: `a=t` only transmits. The image waits in the registry with no
        // placement, and it is the later `a=p` that draws it — a client that
        // transmits and then places must not paint twice, once at the cursor.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(66), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a transfer without display anchors nothing"
        );
        assert_eq!(images.items().count(), 0, "and draws nothing");
        assert!(
            !images.is_empty(),
            "but the image is registered, ready for a placement"
        );

        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.items().count(),
            1,
            "the placement draws the pixels the transfer registered"
        );
    }

    #[test]
    fn a_transfer_and_display_draws_immediately() {
        // S9.1's other half, which must not change: `a=T` transmit and draw.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(67), engine.line_range().0);

        engine.process(&kitty_zeros_as("T", 16, 16, "i=7"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        assert_eq!(images.items().count(), 1);
    }

    #[test]
    fn a_refused_file_transport_is_counted_as_dropped() {
        // P5: a refusal is a dropped image, not a silent `continue`. `t=f` with a
        // relative path is refused by P1 before anything is opened, and the session
        // must count it.
        const REFUSED: &[u8] = b"\x1b_Ga=t,t=f,f=100;cmVsLnBuZw==\x1b\\";
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(77), engine.line_range().0);

        engine.process(REFUSED);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.dropped, 1, "the refusal is counted");
        assert!(images.is_empty());
    }

    #[test]
    fn images_are_discarded_without_decoding_when_the_option_is_off() {
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(12), engine.line_range().0);

        engine.process(KITTY_IMAGE);
        assert_eq!(images.intake(&mut engine, image_metrics(), false), 0);
        assert!(images.is_empty());
        assert!(
            engine.take_images().is_empty(),
            "the payloads are drained, not left to accumulate"
        );
    }

    #[test]
    fn a_placement_lands_where_the_program_moved_the_cursor() {
        // S11.1-S11.4, the `rsille` shape (L19): save the cursor, move to the cell
        // the picture belongs to, transfer, place, restore. The placement must land
        // on the cell the program asked for, not on the prompt cursor `ESC 8` left.
        const PLACEMENT: &[u8] = b"\x1b_Ga=p,i=3\x1b\\";

        let mut stream = Vec::new();
        stream.extend_from_slice(b"\x1b7");
        stream.extend_from_slice(b"\x1b[3;5H");
        stream.extend(kitty_zeros_as("T", 16, 16, "i=3"));
        stream.extend_from_slice(PLACEMENT);
        stream.extend_from_slice(b"\x1b8");

        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(68), engine.line_range().0);
        let home = engine.cursor_point();
        engine.process(&stream);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let anchors: Vec<(i32, u16)> = images
            .items()
            .map(|(placement, _, _)| (placement.anchor_line, placement.column))
            .collect();
        assert_eq!(
            anchors,
            vec![(2, 4), (2, 4)],
            "the transfer and the placement both land on row 3, column 5"
        );
        assert_eq!(
            engine.cursor_point(),
            home,
            "and the restore still brings the cursor home"
        );
    }

    #[test]
    fn a_single_image_without_cursor_moves_draws_where_it_did_before() {
        // S11.4: a read with one image and no cursor movement anchors exactly where
        // the batch-wide snapshot used to put it.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(69), engine.line_range().0);

        engine.process(b"text");
        engine.process(&kitty_zeros(16, 16, ""));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        let (placement, _, _) = images.items().next().expect("one anchored image");
        assert_eq!(
            (placement.anchor_line, placement.column),
            (0, 4),
            "the cursor after `text`, which is where it was before this change too"
        );
    }

    #[test]
    fn a_refused_payload_leaves_the_session_usable() {
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(13), engine.line_range().0);

        // An unfinished chunked transfer produces no image on its own, and a
        // truncated iTerm2 payload is simply broken: both are dropped silently.
        engine.process(b"\x1b_Ga=T,f=32,s=2,v=2,m=1,i=9;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\");
        engine.process(b"\x1b]1337;File=inline=1:not-base64!\x07");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(images.is_empty());

        engine.process(b"still fine");
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.lines[0].text().trim_end(), "still fine");
    }

    #[test]
    fn a_kitty_transfer_split_over_sequences_is_one_image() {
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(14), engine.line_range().0);

        // One 2x2 RGBA image sent as three APCs: the first two carry `m=1`, the last
        // closes the transfer. Only the last one can anchor a placement.
        for (sequence, more) in KITTY_CHUNKED {
            engine.process(sequence);
            let anchored = images.intake(&mut engine, image_metrics(), true);
            if more {
                assert_eq!(anchored, 0, "an m=1 chunk is not an image yet");
            } else {
                assert_eq!(anchored, 1, "the final chunk completes the image");
            }
        }
        let (placement, _, pixels) = images.items().next().expect("one anchored image");
        assert_eq!(placement.protocol, ImageProtocol::Kitty);
        assert_eq!((placement.cols, placement.rows), (1, 1));
        assert_eq!(pixels.byte_len(), 2 * 2 * 4);
    }

    #[test]
    fn a_placement_for_a_known_image_draws_it_again_without_new_pixels() {
        // S3.2: `a=p` names an image that already arrived and only adds a placement.
        // The pixels are not decoded again, so both placements draw one texture.
        const TRANSFER: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=7;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const PLACEMENT: &[u8] = b"\x1b_Ga=p,i=7\x1b\\";

        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(34), engine.line_range().0);

        engine.process(TRANSFER);
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        // The second placement lands on another line: no new image, no new pixels.
        engine.process(b"\n\r");
        engine.process(PLACEMENT);
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a placement anchors no image"
        );
        assert_eq!(images.dropped_anchors(), 0);

        let drawn: Vec<(i32, u16, *const ImagePixels, u64)> = images
            .items()
            .map(|(placement, id, pixels)| {
                (
                    placement.anchor_line,
                    placement.column,
                    Arc::as_ptr(pixels),
                    id,
                )
            })
            .collect();
        assert_eq!(drawn.len(), 2, "one image, two placements");
        assert_ne!(
            drawn[0].0, drawn[1].0,
            "the second placement sits at the cursor line it arrived on"
        );
        assert_eq!(
            drawn[0].2, drawn[1].2,
            "both placements draw the same decoded pixels"
        );
        assert_eq!(
            drawn[0].3, drawn[1].3,
            "and the same texture key, so nothing is uploaded twice"
        );
    }

    #[test]
    fn a_placement_for_an_unknown_image_is_dropped_and_counted() {
        // S3.4 and S3.9: a placement that names an image the registry never
        // received has nothing to draw, so it is discarded and counted instead of
        // creating half an image.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(35), engine.line_range().0);

        engine.process(b"\x1b_Ga=p,i=99\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(images.is_empty(), "an unknown image draws nothing");
        assert_eq!(images.items().count(), 0);
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the discarded placement is counted, not swallowed"
        );
    }

    #[test]
    fn a_placement_for_a_replaced_image_keeps_the_new_pixels() {
        // S3.3 with S3.2: a replacement changes the image, not the registration, so
        // every placement of that id draws the new pixels.
        const FIRST: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=44;AAAAAAAAAAAAAAAAAAAAAA==\x1b\\";
        const PLACEMENT: &[u8] = b"\x1b_Ga=p,i=44\x1b\\";
        const SECOND: &[u8] = b"\x1b_Ga=T,f=32,s=2,v=2,i=44;/////////////////////w==\x1b\\";

        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(36), engine.line_range().0);

        engine.process(FIRST);
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\n\r");
        engine.process(PLACEMENT);
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(images.items().count(), 2);

        engine.process(SECOND);
        images.intake(&mut engine, image_metrics(), true);
        let drawn: Vec<u8> = images
            .items()
            .map(|(_, _, pixels)| pixels.rgba[0])
            .collect();
        assert_eq!(
            drawn,
            vec![0xff, 0xff],
            "both placements draw the replaced pixels"
        );
    }

    #[test]
    fn an_image_sequence_does_not_reach_the_grid_as_text() {
        let mut engine = image_engine();
        engine.process(KITTY_IMAGE);
        let snapshot = engine.snapshot();
        assert_eq!(
            snapshot.lines[0].text().trim_end(),
            "",
            "the payload is captured, not printed"
        );
    }

    // --- kitty control actions (S5) ---------------------------------------

    /// A kitty `a=q` asking about `image_id`, with an optional quiet level.
    fn kitty_query(image_id: u32, quiet: Option<u8>) -> Vec<u8> {
        match quiet {
            Some(quiet) => format!("\x1b_Ga=q,i={image_id},q={quiet}\x1b\\"),
            None => format!("\x1b_Ga=q,i={image_id}\x1b\\"),
        }
        .into_bytes()
    }

    /// A kitty `a=d` for `image_id` with no `d=`, which is the id-only selector.
    fn kitty_delete(image_id: u32) -> Vec<u8> {
        format!("\x1b_Ga=d,i={image_id}\x1b\\").into_bytes()
    }

    /// A 2x2 raw RGBA kitty image under the id `image_id`.
    fn kitty_image(image_id: u32) -> Vec<u8> {
        kitty_zeros(2, 2, &format!("i={image_id}"))
    }

    /// A kitty `a=p,U=1` virtual placement of `image_id`, with `hints` appended to
    /// the header. It has no anchor and draws nothing (S5).
    fn kitty_virtual_placement(image_id: u32, hints: &str) -> Vec<u8> {
        let hints = if hints.is_empty() {
            String::new()
        } else {
            format!(",{hints}")
        };
        format!("\x1b_Ga=p,U=1,i={image_id}{hints}\x1b\\").into_bytes()
    }

    /// One placeholder cell whose foreground names image `index`, followed by the
    /// diacritics `diacritics` as table indices (S6).
    fn placeholder_cell(index: u8, diacritics: &[usize]) -> String {
        let mut text = format!("\x1b[38;5;{index}m\u{10EEEE}");
        for index in diacritics {
            text.push(kitty_diacritics::diacritic_at(*index).expect("a table entry"));
        }
        text
    }

    /// A session holding the image `image_id` and the virtual placement `hints`
    /// describes, ready for a placeholder stream to be written into it.
    fn placeholder_session(image_id: u32, hints: &str) -> (TerminalEngine, SessionImages) {
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(80), engine.line_range().0);
        engine.process(&kitty_zeros_as("t", 16, 32, &format!("i={image_id}")));
        engine.process(&kitty_virtual_placement(image_id, hints));
        images.intake(&mut engine, image_metrics(), true);
        (engine, images)
    }

    /// The placeholder items `compose_images` queues for one pane.
    ///
    /// A faithful copy of that loop's body: it builds no `WindowUi` (composing one
    /// needs a real window), so the index, the scan, the lookup and the geometry under
    /// test are exactly the ones the composer runs, reached with a snapshot from a real
    /// engine.
    fn placeholder_items(
        snapshot: &Snapshot,
        images: &SessionImages,
        grid: ImageGrid,
    ) -> Vec<ImageItem> {
        let mut items = Vec::new();
        let placeholders = images.placeholder_index();
        for (row, column, cell) in placeholder_cells(snapshot) {
            let Some(&(placement, texture, pixels)) = placeholders.get(&cell.image_id) else {
                continue;
            };
            if let Some(item) =
                placeholder_item(cell, row, column, placement, texture, pixels, grid)
            {
                items.push(item);
            }
        }
        items
    }

    /// The probe every client sends to find out whether this terminal speaks kitty
    /// graphics: a query carrying a real 1x1 RGB image.
    fn kitty_query_probe(image_id: u32, quiet: Option<u8>) -> Vec<u8> {
        let quiet = quiet.map(|quiet| format!(",q={quiet}")).unwrap_or_default();
        format!("\x1b_Ga=q,i={image_id},s=1,v=1,f=24,t=d{quiet};AAAA\x1b\\").into_bytes()
    }

    #[test]
    fn a_query_probe_answers_ok_and_stores_nothing() {
        // S5.1: `a=q` is "can you load this?", so the payload decides the word. The
        // id is echoed, never looked up, and the image is not kept — a client's
        // feature probe must never leave anything behind.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(51), engine.line_range().0);

        engine.process(&kitty_query_probe(8, None));
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a query anchors no image"
        );
        assert_eq!(
            images.take_replies(),
            vec![b"\x1b_Gi=8;OK\x1b\\".to_vec()],
            "the answer is the id plus OK, never ENOENT for an id nobody stored"
        );
        assert_eq!(images.items().count(), 0, "a query stores nothing");
    }

    #[test]
    fn a_query_with_an_undecodable_payload_answers_einval() {
        // The failure word names the problem with a fixed string: nothing the sender
        // wrote ever reaches the bytes sent to the PTY (S5.6).
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(52), engine.line_range().0);

        engine.process(b"\x1b_Ga=q,i=9;ZZZZ\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.take_replies(),
            vec![b"\x1b_Gi=9;EINVAL:invalid image data\x1b\\".to_vec()]
        );
        assert_eq!(images.items().count(), 0);
    }

    #[test]
    fn a_query_with_q_2_answers_nothing() {
        // S5.3: `q=2` is the sender saying it wants no answer at all, and that holds
        // for the error case too — silence is the point of the level.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(53), engine.line_range().0);

        engine.process(&kitty_image(7));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(&kitty_query(7, Some(2)));
        engine.process(&kitty_query(8, Some(2)));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.take_replies().is_empty(),
            "q=2 is answered with silence for a known and an unknown image alike"
        );
        assert_eq!(images.dropped_replies(), 0, "nothing was refused either");
    }

    #[test]
    fn a_query_with_q_1_answers_only_the_error() {
        // S5.3: `q=1` is "answer only if something went wrong", and what can go
        // wrong is the load, not the id being unknown.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(54), engine.line_range().0);

        engine.process(&kitty_query_probe(7, Some(1)));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.take_replies().is_empty(),
            "the payload loaded, so q=1 stays silent"
        );

        engine.process(b"\x1b_Ga=q,i=8,q=1;ZZZZ\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.take_replies(),
            vec![b"\x1b_Gi=8;EINVAL:invalid image data\x1b\\".to_vec()],
            "the failed load is the case q=1 exists for"
        );
    }

    #[test]
    fn the_reply_queue_is_bounded() {
        // S5.6: the channel is capped per intake call, because it is the one place
        // where untrusted bytes get written into a program's PTY. The answers that do
        // not fit are dropped and counted instead of queueing without limit.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(55), engine.line_range().0);

        engine.process(&kitty_image(7));
        images.intake(&mut engine, image_metrics(), true);

        for _ in 0..9 {
            engine.process(&kitty_query_probe(7, None));
        }
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);

        let replies = images.take_replies();
        assert_eq!(replies.len(), MAX_REPLIES_PER_CALL, "eight of nine fit");
        assert!(
            replies
                .iter()
                .all(|reply| reply == b"\x1b_Gi=7;OK\x1b\\" && reply.len() <= MAX_REPLY_BYTES),
            "every answer is one whole sequence within the byte bound"
        );
        assert_eq!(
            images.dropped_replies(),
            1,
            "the answer that did not fit is counted, not forgotten"
        );
        assert_eq!(
            images.dropped_anchors(),
            0,
            "a dropped answer is not a lost anchor"
        );
    }

    #[test]
    fn a_reply_never_carries_bytes_from_the_payload() {
        // S5.6 and D3: this is the only path that writes bytes into a program's PTY,
        // so the answer is built from the numeric `i=` and a fixed word and from
        // nothing else. A payload full of separators, terminators and words that look
        // like answers must not reach it.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(56), engine.line_range().0);

        engine.process(&kitty_image(7));
        images.intake(&mut engine, image_metrics(), true);

        // A payload that claims to be an answer, with `;` separators and text in it.
        // It is not a valid image, so the load fails — and the failure word is still a
        // fixed string that carries none of it.
        engine.process(b"\x1b_Ga=q,i=7;ENOENT;\x1b\\\x1b]0;pwned\x07;text\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.take_replies(),
            vec![b"\x1b_Gi=7;EINVAL:invalid image data\x1b\\".to_vec()],
            "exactly one answer, built from the id and the fixed word"
        );

        // The same payload against an id nobody registered: the word depends on the
        // payload, never on what is stored, so the shape is identical.
        engine.process(b"\x1b_Ga=q,i=99;OK;text-here\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        let replies = images.take_replies();
        assert_eq!(
            replies,
            vec![b"\x1b_Gi=99;EINVAL:invalid image data\x1b\\".to_vec()]
        );
        let text = String::from_utf8(replies.concat()).expect("ascii answers");
        for smuggled in ["text", "pwned", ";;", "\x07"] {
            assert!(
                !text.contains(smuggled),
                "the answer carries no payload byte: {smuggled:?} in {text:?}"
            );
        }
        assert_eq!(
            text.matches(';').count(),
            1,
            "the only separator is the one the protocol requires"
        );
    }

    #[test]
    fn a_delete_removes_the_image_everywhere_and_counts_the_anchors() {
        // S5.8 and D4: the deletion is immediate across the whole buffer, so the
        // placement that scrolled into the history goes with the one on screen, and
        // the anchors it removed are counted.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(57), engine.line_range().0);

        engine.process(&kitty_image(7));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        // Ten new lines on a five-row screen push that anchor into the scrollback and
        // leave the cursor ten lines below it.
        engine.process(b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n");
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);

        let anchored: Vec<i32> = images.items().map(|(p, _, _)| p.anchor_line).collect();
        assert_eq!(anchored.len(), 2, "one image, two placements");
        assert!(
            anchored[0] < 0,
            "the first placement scrolled into the history"
        );
        assert_eq!(
            anchored[1],
            engine.cursor_point().line.0,
            "the second one is where the cursor is now"
        );
        assert_eq!(images.dropped_anchors(), 0);

        engine.process(&kitty_delete(7));
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a delete anchors nothing"
        );
        assert_eq!(images.items().count(), 0, "no placement survives it");
        assert!(images.is_empty(), "the image and its pixels are released");
        assert_eq!(
            images.dropped_anchors(),
            2,
            "the anchors the deletion removed are counted"
        );
    }

    #[test]
    fn deleting_with_the_uppercase_selector_removes_the_image() {
        // S9.6: kitty spells the same selectors in both cases — `d=A` is `d=a` and
        // `d=I` is `d=i`. This terminal always frees the pixels, so the case only
        // decides which images the delete names, never how much it releases.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(68), engine.line_range().0);

        engine.process(&kitty_image(7));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(b"\x1b_Ga=d,d=I,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(images.is_empty(), "the named image is gone");
        assert_eq!(images.dropped_anchors(), 1);

        engine.process(&kitty_image(8));
        engine.process(&kitty_image(9));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 2);
        engine.process(b"\x1b_Ga=d,d=A\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(images.is_empty(), "the uppercase all-selector clears them");
        assert_eq!(images.dropped_anchors(), 3);
    }

    #[test]
    fn a_delete_of_an_unknown_image_counts_nothing() {
        // S5.8: a delete for an id the registry never held removes no anchor, so it
        // must not inflate the counter that reports lost anchors either.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(58), engine.line_range().0);

        engine.process(&kitty_image(7));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);

        engine.process(&kitty_delete(99));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 1, "the other image is untouched");
        assert_eq!(images.dropped_anchors(), 0);

        // An explicit `d=a` with nothing to delete counts nothing either.
        engine.process(&kitty_delete(7));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=d,d=a\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(images.is_empty());
        assert_eq!(
            images.dropped_anchors(),
            1,
            "only the anchor of the image that existed is counted"
        );
    }

    #[test]
    fn a_delete_of_one_placement_keeps_the_image_and_its_pixels() {
        // S3: this is the `snacks.nvim` hide — `a=d, d=i, i=…, p=…` — and that client
        // marks the image as already sent, so it never transmits the bytes again. The
        // delete has to drop one placement and nothing else, or the picture it places
        // next draws nothing.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(71), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 1);

        engine.process(b"\x1b_Ga=d,d=i,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.items().count(),
            0,
            "the one placement the delete named is gone"
        );
        assert!(
            !images.is_empty(),
            "but the image stays registered with the pixels it already cost"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the anchor the deletion removed is counted"
        );

        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.items().count(),
            1,
            "the pixels were still there to draw"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "placing an image drops nothing"
        );
    }

    #[test]
    fn a_unicode_placeholder_stream_draws_nothing_and_leaves_the_grid_intact() {
        // S5 with S10: `U=1` used to be refused. It is accepted now and still draws
        // nothing — the cells that would show the image are what the next slice maps —
        // so the anchored items stay empty and the text around the sequences is what
        // the grid shows.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(75), engine.line_range().0);

        engine.process(b"before");
        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        engine.process(&kitty_virtual_placement(7, "c=2,r=1,p=3"));
        engine.process(b"after");

        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a virtual placement anchors nothing"
        );
        assert_eq!(images.items().count(), 0, "nothing that draws can see it");
        assert_eq!(
            images.dropped_anchors(),
            0,
            "it is not a placement that went missing either"
        );
        assert_eq!(
            images.virtual_placements(),
            [VirtualPlacement {
                image_id: 7,
                placement_id: Some(3),
                columns: Some(2),
                rows: Some(1),
            }],
            "the prototype the cells of image 7 refer to"
        );
        let snapshot = engine.snapshot();
        assert_eq!(
            snapshot.lines[0].text().trim_end(),
            "beforeafter",
            "the grid is exactly the text, with nothing drawn over it"
        );
    }

    #[test]
    fn a_virtual_placement_supersedes_the_anchors_of_its_image() {
        // S5 with S9: `a=p,U=1` is the client saying the image is now drawn by the
        // cells that name it. An anchor of the same image would draw the same pixels a
        // second time, at another scale, over the grid — the picture twice, which is
        // the bug this rule removes.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(86), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 32, "i=7"));
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(
            images.items().count(),
            1,
            "the anchored placement draws the image once"
        );

        engine.process(&kitty_virtual_placement(7, "c=2,r=1"));
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a virtual placement anchors nothing"
        );
        assert_eq!(
            images.items().count(),
            0,
            "the anchored placement of that image is gone"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the anchor it superseded was drawn before, so it is counted like any drop"
        );
        let text = format!(
            "{}{}",
            placeholder_cell(7, &[0, 0, 0]),
            placeholder_cell(7, &[0, 1]),
        );
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();
        assert_eq!(
            placeholder_items(&snapshot, &images, image_grid()).len(),
            2,
            "the placeholder grid is what draws the picture now, one slice per cell"
        );
    }

    #[test]
    fn a_virtual_placement_leaves_the_anchors_of_other_images_alone() {
        // S9: the rule names one image. A second image's placements, and the virtual
        // placements of the first, are not part of what a `U=1` supersedes, so an
        // anchor beside a placeholder grid still draws.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(87), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        engine.process(&kitty_zeros_as("t", 16, 16, "i=8"));
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        let anchored = images.items().next().expect("image 7 is anchored").1;

        engine.process(&kitty_virtual_placement(8, "c=1,r=1"));
        images.intake(&mut engine, image_metrics(), true);
        let surviving: Vec<u64> = images.items().map(|(_, id, _)| id).collect();
        assert_eq!(
            surviving,
            [anchored],
            "image 7 keeps its anchor, and image 8 gained none"
        );
        assert_eq!(images.dropped_anchors(), 0, "nothing was superseded");

        engine.process(placeholder_cell(8, &[0, 0, 0]).as_bytes());
        let snapshot = engine.snapshot();
        assert_eq!(
            placeholder_items(&snapshot, &images, image_grid()).len(),
            1,
            "image 8 draws through its placeholder cell"
        );
        assert_eq!(
            images.items().count(),
            1,
            "the anchored image is still there beside the grid"
        );
    }

    #[test]
    fn a_combined_transfer_virtual_placement_registers_and_draws_via_placeholders() {
        // `ratatui-image` (`fist`) transmits chunked `a=T,U=1` with a 32-bit `i=` and
        // immediately writes `U+10EEEE` cells with 24-bit fg + 3rd diacritic MSB +
        // left-to-right inheritance.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(90), engine.line_range().0);

        // First anchor an older copy of the same 32-bit id (`0x51878ECD` = 1367837389).
        engine.process(&kitty_zeros(16, 32, "i=1367837389"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        assert_eq!(images.items().count(), 1);

        // Now re-transmit via chunked `a=T,U=1` (`q=2`, closing chunk omits `i=`).
        // 16x32 RGBA = 2048 bytes = 682*3 + 2 -> 682*"AAAA" + "AAA=".
        let mut payload = "AAAA".repeat(16 * 32 * 4 / 3);
        payload.push_str("AAA=");
        let (first, rest) = payload.split_at(payload.len() / 2);
        engine.process(
            format!("\x1b_Gq=2,i=1367837389,a=T,U=1,f=32,t=d,s=16,v=32,m=1;{first}\x1b\\")
                .as_bytes(),
        );
        engine.process(format!("\x1b_Gq=2,m=0;{rest}\x1b\\").as_bytes());

        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a combined virtual placement anchors nothing"
        );
        assert_eq!(
            images.items().count(),
            0,
            "the prior anchored placement of the same image was superseded"
        );
        assert_eq!(images.dropped_anchors(), 1);
        assert_eq!(
            images.virtual_placements(),
            [VirtualPlacement {
                image_id: 1367837389,
                placement_id: None,
                columns: None,
                rows: None,
            }]
        );

        let truecolor_placeholder = |id: u32, diacritics: &[usize]| -> String {
            let r = (id >> 16) & 0xff;
            let g = (id >> 8) & 0xff;
            let b = id & 0xff;
            let mut text = format!("\x1b[38;2;{r};{g};{b}m\u{10EEEE}");
            for &index in diacritics {
                text.push(kitty_diacritics::diacritic_at(index).expect("a table entry"));
            }
            text
        };
        let text = format!(
            "{}{}\r\n{}{}",
            truecolor_placeholder(1367837389, &[0, 0, 0x51]),
            truecolor_placeholder(1367837389, &[]),
            truecolor_placeholder(1367837389, &[1, 0, 0x51]),
            truecolor_placeholder(1367837389, &[]),
        );
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();
        let items = placeholder_items(&snapshot, &images, image_grid());
        assert_eq!(
            items.len(),
            4,
            "all four placeholder cells draw slices of the 32-bit image id"
        );
        assert_eq!(items[0].uv, [0.0, 0.0, 0.5, 0.5]);
        assert_eq!(items[1].uv, [0.5, 0.0, 1.0, 0.5]);
        assert_eq!(items[2].uv, [0.0, 0.5, 0.5, 1.0]);
        assert_eq!(items[3].uv, [0.5, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn an_oversized_combined_transfer_virtual_placement_is_dropped_without_virtual_record() {
        let mut engine = image_engine();
        // Tiny budget (16 bytes) so a 16x16 RGBA image (1024 bytes) fails registration.
        let mut images =
            SessionImages::with_budget(SessionId::from_raw(91), engine.line_range().0, 16);

        engine.process(&kitty_zeros(16, 16, "U=1,i=7"));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.dropped_anchors(), 1);
        assert!(images.is_empty());
        assert!(images.virtual_placements().is_empty());
    }

    #[test]
    fn a_virtual_placement_declared_before_an_anchor_does_not_supersede_it() {
        // S5 with S9, reverse order: the rule is one-directional. A virtual placement
        // recorded first forgets nothing (there is no anchor yet), and the anchor that
        // arrives afterwards is kept and drawn beside the grid. Pins today's behaviour.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(88), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 32, "i=7"));
        engine.process(&kitty_virtual_placement(7, "c=2,r=1"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(
            images.items().count(),
            1,
            "the later anchor is not superseded"
        );
        assert_eq!(images.dropped_anchors(), 0, "nothing was superseded");

        engine.process(placeholder_cell(7, &[0, 0, 0]).as_bytes());
        let snapshot = engine.snapshot();
        assert_eq!(placeholder_items(&snapshot, &images, image_grid()).len(), 1);
    }

    #[test]
    fn a_superseded_image_draws_again_on_a_later_placement_and_loses_its_bytes_to_a_delete() {
        // S9.2: the supersede took the anchor, not the image. A later `a=p` draws the
        // same pixels without retransmitting, and `d=i` still releases them.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(89), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 32, "i=7"));
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        engine.process(&kitty_virtual_placement(7, "c=2,r=1"));
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(images.items().count(), 0);

        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(images.items().count(), 1, "the pixels were kept");

        engine.process(&kitty_delete(7));
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(images.items().count(), 0, "d=i still releases the bytes");
        assert!(images.virtual_placements().is_empty());
    }

    #[test]
    fn a_placeholder_grid_draws_one_slice_per_cell() {
        // S6 with S8: four cells naming a 2x2 virtual placement draw four slices, each
        // in its own cell and each one quarter of the picture. The diacritics of the
        // later cells are inherited from the cell to the left, which is the form a
        // client actually sends.
        let (mut engine, images) = placeholder_session(7, "");
        let text = format!(
            "{}{}\r\n{}{}",
            placeholder_cell(7, &[0, 0, 0]),
            placeholder_cell(7, &[0, 1]),
            placeholder_cell(7, &[1, 0, 0]),
            placeholder_cell(7, &[1]),
        );
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();

        let cells: Vec<PlaceholderCell> = placeholder_cells(&snapshot)
            .into_iter()
            .map(|(_, _, cell)| cell)
            .collect();
        assert_eq!(
            cells,
            [
                PlaceholderCell {
                    image_id: 7,
                    row: 0,
                    column: 0,
                },
                PlaceholderCell {
                    image_id: 7,
                    row: 0,
                    column: 1,
                },
                PlaceholderCell {
                    image_id: 7,
                    row: 1,
                    column: 0,
                },
                PlaceholderCell {
                    image_id: 7,
                    row: 1,
                    column: 1,
                },
            ],
            "the run is complete once the missing diacritics are inherited"
        );

        let items = placeholder_items(&snapshot, &images, image_grid());
        let rects: Vec<Rect> = items.iter().map(|item| item.rect).collect();
        assert_eq!(
            rects,
            [
                Rect::new(10, 20, 8, 16),
                Rect::new(18, 20, 8, 16),
                Rect::new(10, 36, 8, 16),
                Rect::new(18, 36, 8, 16),
            ],
            "one slice per placeholder cell, in the cell the glyph occupies"
        );
        let uvs: Vec<[f32; 4]> = items.iter().map(|item| item.uv).collect();
        assert_close(uvs[0][2], 0.5);
        assert_close(uvs[1][0], 0.5);
        assert_close(uvs[2][3], 1.0);
        assert_close(uvs[3][2], 1.0);
        assert_eq!(uvs[0], [0.0, 0.0, 0.5, 0.5], "the top left quarter");
        assert_eq!(uvs[3], [0.5, 0.5, 1.0, 1.0], "the bottom right quarter");
        assert_eq!(
            ids(&items),
            [items[0].id; 4],
            "one texture key for the image, so four slices upload nothing"
        );
    }

    #[test]
    fn a_placeholder_grid_larger_than_its_box_draws_only_the_cells_inside() {
        // S8: the box is `c=`x`r=`. A cell whose coordinates fall outside it shows no
        // slice of the picture, while the cells inside keep their own.
        let (mut engine, images) = placeholder_session(7, "c=1,r=1");
        let text = format!(
            "{}{}\r\n{}{}",
            placeholder_cell(7, &[0, 0, 0]),
            placeholder_cell(7, &[0, 1]),
            placeholder_cell(7, &[1, 0, 0]),
            placeholder_cell(7, &[1]),
        );
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();

        assert_eq!(placeholder_cells(&snapshot).len(), 4, "four cells decode");
        let items = placeholder_items(&snapshot, &images, image_grid());
        assert_eq!(items.len(), 1, "only the cell inside the 1x1 box draws");
        assert_eq!(items[0].rect, Rect::new(10, 20, 8, 16));
        assert_eq!(
            items[0].uv,
            [0.0, 0.0, 1.0, 1.0],
            "the box is the whole image"
        );
    }

    #[test]
    fn a_placeholder_whose_high_byte_is_not_a_byte_draws_nothing() {
        // S6: the third diacritic carries a byte of the image id. The diacritic table has
        // 297 entries, so index 296 is a valid diacritic and still not a byte; shifting it
        // into the top byte of a `u32` wraps it into a different image id instead of
        // drawing nothing, and this cell would then show another image's pixels.
        let (mut engine, images) = placeholder_session(7, "c=1,r=1");
        engine.process(placeholder_cell(7, &[0, 0, 0]).as_bytes());
        let snapshot = engine.snapshot();
        assert_eq!(
            placeholder_items(&snapshot, &images, image_grid()).len(),
            1,
            "a high byte of zero names this image"
        );

        let (mut engine, images) = placeholder_session(7, "c=1,r=1");
        engine.process(placeholder_cell(7, &[0, 0, 296]).as_bytes());
        let snapshot = engine.snapshot();
        assert!(
            placeholder_items(&snapshot, &images, image_grid()).is_empty(),
            "an index past 255 is not a byte of the id"
        );
    }

    #[test]
    fn a_placeholder_naming_an_unknown_image_draws_nothing() {
        // S6: an image id no virtual placement names has no pixels to show, so the
        // cells that refer to it draw nothing rather than the first image at hand.
        let (mut engine, images) = placeholder_session(7, "");
        engine.process(
            format!(
                "{}{}",
                placeholder_cell(9, &[0, 0, 0]),
                placeholder_cell(9, &[0, 1]),
            )
            .as_bytes(),
        );
        let snapshot = engine.snapshot();

        assert_eq!(
            placeholder_cells(&snapshot).len(),
            2,
            "both cells decode: the id is readable, only its image is missing"
        );
        assert!(
            placeholder_items(&snapshot, &images, image_grid()).is_empty(),
            "an unknown image draws nothing"
        );
    }

    #[test]
    fn a_placeholder_run_inherits_its_neighbours_diacritics() {
        // S6: a client sends the full triple once and lets the rest inherit. A cell
        // with no diacritics at all inherits the row and takes the next column, which
        // is the whole point of applying the run left to right.
        let (mut engine, images) = placeholder_session(7, "");
        let mut text = placeholder_cell(7, &[0, 0, 0]);
        text.push_str(&placeholder_cell(7, &[]));
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();

        let cells: Vec<PlaceholderCell> = placeholder_cells(&snapshot)
            .into_iter()
            .map(|(_, _, cell)| cell)
            .collect();
        assert_eq!(
            cells,
            [
                PlaceholderCell {
                    image_id: 7,
                    row: 0,
                    column: 0,
                },
                PlaceholderCell {
                    image_id: 7,
                    row: 0,
                    column: 1,
                },
            ],
            "the second cell inherits the row and takes the next column"
        );
        assert_eq!(
            placeholder_items(&snapshot, &images, image_grid()).len(),
            2,
            "and both cells draw"
        );
    }

    #[test]
    fn a_placeholder_row_whose_first_cell_carries_only_the_row_diacritic_draws() {
        // S6: this is the form kitty's own documentation sends — the row diacritic on
        // the first cell of the line and no diacritics on the cells after it. With no
        // cell to the left there is nothing to inherit the column from, so the cell
        // starts its row at column 0 instead of being dropped.
        let (mut engine, images) = placeholder_session(7, "c=3,r=2");
        let text = format!(
            "{}{}{}\r\n{}{}{}",
            placeholder_cell(7, &[0]),
            placeholder_cell(7, &[]),
            placeholder_cell(7, &[]),
            placeholder_cell(7, &[1]),
            placeholder_cell(7, &[]),
            placeholder_cell(7, &[]),
        );
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();

        let cells: Vec<PlaceholderCell> = placeholder_cells(&snapshot)
            .into_iter()
            .map(|(_, _, cell)| cell)
            .collect();
        let expected: Vec<PlaceholderCell> = (0..2)
            .flat_map(|row| (0..3).map(move |column| (row, column)))
            .map(|(row, column)| PlaceholderCell {
                image_id: 7,
                row,
                column,
            })
            .collect();
        assert_eq!(
            cells, expected,
            "both rows decode from a lone row diacritic, three columns each"
        );

        let items = placeholder_items(&snapshot, &images, image_grid());
        let rects: Vec<Rect> = items.iter().map(|item| item.rect).collect();
        assert_eq!(
            rects,
            [
                Rect::new(10, 20, 8, 16),
                Rect::new(18, 20, 8, 16),
                Rect::new(26, 20, 8, 16),
                Rect::new(10, 36, 8, 16),
                Rect::new(18, 36, 8, 16),
                Rect::new(26, 36, 8, 16),
            ],
            "all six cells draw their slice where the glyph sits"
        );
        for (index, item) in items.iter().enumerate() {
            let (row, column) = (index / 3, index % 3);
            let expected = [
                column as f32 / 3.0,
                row as f32 / 2.0,
                (column + 1) as f32 / 3.0,
                (row + 1) as f32 / 2.0,
            ];
            for (actual, expected) in item.uv.iter().zip(expected) {
                assert_close(*actual, expected);
            }
        }
    }

    #[test]
    fn a_placeholder_with_no_virtual_placement_draws_nothing_among_many() {
        // S6: the cells name image 9, which has no virtual placement at all, while the
        // session holds a full complement of them for image 7. Nothing draws. The
        // composer answers that with one map from image id to placement, built once
        // per frame over the virtual placements, so a screen full of these cells costs
        // the cells themselves plus that one pass and never cells × placements.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(82), engine.line_range().0);
        engine.process(&kitty_zeros_as("t", 16, 32, "i=7"));
        for placement_id in 0..MAX_VIRTUAL_PLACEMENTS {
            engine.process(&kitty_virtual_placement(7, &format!("p={placement_id}")));
        }
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(
            images.virtual_placements().len(),
            MAX_VIRTUAL_PLACEMENTS,
            "a full complement of virtual placements is recorded"
        );

        // The whole visible grid, every cell naming the image that is not there.
        let mut text = String::new();
        for row in 0..5 {
            if row > 0 {
                text.push_str("\r\n");
            }
            for column in 0..20 {
                text.push_str(&placeholder_cell(9, &[row, column, 0]));
            }
        }
        engine.process(text.as_bytes());
        let snapshot = engine.snapshot();

        assert_eq!(
            placeholder_cells(&snapshot).len(),
            100,
            "every cell of the visible grid decodes: only its image is missing"
        );
        assert!(
            placeholder_items(&snapshot, &images, image_grid()).is_empty(),
            "an image with no virtual placement draws nothing, however many others exist"
        );
    }

    #[test]
    fn a_virtual_placement_survives_delete_all_and_dies_with_the_image() {
        // S9: `d=a` clears the registry and never touches a virtual placement, while
        // `d=i` names the image and removes it with its pixels.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(76), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        engine.process(&kitty_virtual_placement(7, "p=3"));
        images.intake(&mut engine, image_metrics(), true);
        assert_eq!(images.virtual_placements().len(), 1);

        engine.process(b"\x1b_Ga=d,d=a\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 0, "d=a cleared every image");
        assert_eq!(
            images.virtual_placements().len(),
            1,
            "and left the virtual placement it never named"
        );

        engine.process(&kitty_delete(7));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.virtual_placements().is_empty(),
            "d=i removes it, registered image or not"
        );
        assert_eq!(
            images.dropped_anchors(),
            0,
            "a virtual placement drew nothing, so its removal counts nothing"
        );
    }

    #[test]
    fn a_virtual_placement_of_an_unknown_image_is_counted_as_dropped() {
        // S3.4 with S5: a `U=1` naming an image the registry never received has no
        // pixels for its cells to show, so it is discarded and counted like any
        // other anchor the session could not keep — and the intended list stays empty.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(77), engine.line_range().0);

        engine.process(&kitty_virtual_placement(8, "c=2,r=1,p=3"));
        assert_eq!(
            images.intake(&mut engine, image_metrics(), true),
            0,
            "a virtual placement anchors nothing"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "the refused record is counted, not discarded in silence"
        );
        assert!(
            images.virtual_placements().is_empty(),
            "an image nobody stored has no prototype"
        );
    }

    #[test]
    fn a_move_or_a_delete_of_one_identity_leaves_the_sibling_placement_alone() {
        // S2 with S3: two placements of one image, `p=3` and `p=4`. Re-placing one
        // and deleting the other must each touch only the pair it names; a single
        // placement cannot prove that, because a store that replaced the whole list,
        // or a delete that cleared every placement, passes that version.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(74), engine.line_range().0);
        let placed = |images: &SessionImages| -> Vec<(Option<u32>, i32)> {
            images
                .items()
                .map(|(placement, _, _)| (placement.placement_id, placement.anchor_line))
                .collect()
        };

        engine.process(&kitty_zeros_as("t", 4, 4, "i=7"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\n\n\r");
        engine.process(b"\x1b_Ga=p,i=7,p=4\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        let before = placed(&images);
        assert_eq!(before.len(), 2, "two identities of one image draw");

        // The same `p=` two lines further down moves that placement and only it;
        // stacking a second copy is the ghost that landed over the neighbouring pane
        // in the report (S1).
        engine.process(b"\n\n\r");
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            placed(&images),
            vec![(Some(3), before[1].1 + 2), (Some(4), before[1].1)],
            "the re-placed identity moved; its sibling kept its anchor"
        );

        engine.process(b"\x1b_Ga=d,d=i,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            placed(&images),
            vec![(Some(4), before[1].1)],
            "only the identity the delete named stopped drawing"
        );
        assert!(!images.is_empty(), "the image kept the pixels it had");
        assert_eq!(images.dropped_anchors(), 1);

        // And because those pixels never left, the deleted identity draws again.
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            placed(&images),
            vec![(Some(4), before[1].1), (Some(3), before[1].1 + 2)],
            "the deleted identity draws again without re-sending anything"
        );
        assert_eq!(
            images.dropped_anchors(),
            1,
            "placing an image drops nothing"
        );
    }

    #[test]
    fn a_delete_of_the_image_without_a_placement_id_still_releases_its_bytes() {
        // S4: without `p=` the id selector keeps its meaning — the image, its
        // placements and the bytes they drew all go, and a placement that names it
        // afterwards has nothing to draw.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(72), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        images.intake(&mut engine, image_metrics(), true);

        engine.process(b"\x1b_Ga=d,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.is_empty(),
            "the image and the bytes it cost are released"
        );
        assert_eq!(images.dropped_anchors(), 1);

        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(
            images.items().count(),
            0,
            "there are no pixels left to draw"
        );
        assert_eq!(
            images.dropped_anchors(),
            2,
            "and the placement that could not draw is counted"
        );

        // S3 authorises the placement delete for `d=i` only, so the same header
        // without that selector keeps the baseline meaning: it deletes the image and
        // the bytes behind its placement, and nothing is left to draw.
        engine.process(&kitty_zeros_as("t", 16, 16, "i=8"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=8,p=3\x1b\\");
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=d,i=8,p=3\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.is_empty(),
            "without `d=i` the whole image goes, not one placement of it"
        );
        assert_eq!(images.items().count(), 0);
    }

    #[test]
    fn a_delete_of_every_image_still_clears_identities_placements_and_bytes() {
        // S4: `d=a` is untouched. It removes the placements that carry a `p=` and the
        // pixels alike, and it keeps counting the anchors it stopped drawing.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(73), engine.line_range().0);

        engine.process(&kitty_zeros_as("t", 16, 16, "i=7"));
        images.intake(&mut engine, image_metrics(), true);
        engine.process(b"\x1b_Ga=p,i=7,p=3\x1b\\");
        engine.process(b"\x1b_Ga=p,i=7,p=4\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert_eq!(images.items().count(), 2, "two identities, two placements");

        engine.process(b"\x1b_Ga=d,d=a\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        assert!(
            images.is_empty(),
            "the image, its placements and its bytes all go"
        );
        assert_eq!(images.items().count(), 0);
        assert_eq!(images.dropped_anchors(), 2);
    }

    #[test]
    fn a_transfer_and_a_placement_produce_no_replies() {
        // S5.6 preserves the previous behaviour of everything that is not a query:
        // only `a=q` puts bytes in the reply queue, so a program that never asks is
        // never answered.
        let mut engine = image_engine();
        let mut images = SessionImages::new(SessionId::from_raw(59), engine.line_range().0);

        engine.process(&kitty_image(7));
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 1);
        engine.process(b"\x1b_Ga=p,i=7\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);
        engine.process(b"\x1b_Ga=d,i=99\x1b\\");
        assert_eq!(images.intake(&mut engine, image_metrics(), true), 0);

        assert!(images.take_replies().is_empty());
        assert_eq!(images.dropped_replies(), 0);
    }

    #[test]
    fn colors_layout_fits_inside_card_and_hits_all_interactive_controls() {
        let mut config = Config::default();
        config.appearance.theme = "midnight".to_owned();
        let mut panel = SettingsPanel::new(&config, astraterm_config::builtin_themes(), Vec::new());
        panel.select_section(Section::Colors);
        let size = Size::new(1280, 800);
        let metrics = CellMetrics {
            width: 9.0,
            height: 18,
            baseline: 14.0,
        };
        panel.set_color_list_visible_rows(colors_visible_rows(size, metrics));
        let layout = ColorsLayout::build(size, metrics, &panel);

        assert!(layout.card.width >= 720);
        assert!(layout.sv_square.right() <= layout.card.right());
        assert!(layout.hue_bar.right() <= layout.card.right());
        assert!(layout.swatches[15].right() <= layout.card.right());

        let hit_center = |r: Rect| {
            layout.hit_test(
                r.x as f64 + r.width as f64 * 0.5,
                r.y as f64 + r.height as f64 * 0.5,
            )
        };
        assert_eq!(hit_center(layout.sv_square), Some(ColorsHit::SvSquare));
        assert_eq!(hit_center(layout.hue_bar), Some(ColorsHit::HueBar));
        assert_eq!(hit_center(layout.hex_box), Some(ColorsHit::HexBox));
        assert_eq!(hit_center(layout.copy_btn), Some(ColorsHit::CopyHex));
        assert_eq!(hit_center(layout.revert_btn), Some(ColorsHit::RevertColor));
        assert_eq!(
            hit_center(layout.save_theme_btn),
            Some(ColorsHit::SaveTheme)
        );
        assert_eq!(
            hit_center(layout.reset_theme_btn),
            Some(ColorsHit::ResetTheme)
        );
        for (slot, &rect) in layout.swatches.iter().enumerate() {
            assert_eq!(hit_center(rect), Some(ColorsHit::AnsiSwatch(slot)));
        }
        assert_eq!(
            hit_test_settings_tab(
                size,
                metrics,
                Section::Colors,
                layout.tabs[2].1.x as f64 + 16.0,
                layout.tabs[2].1.y as f64 + 8.0,
            ),
            Some(Section::Colors)
        );
        // " [Appearance]   Fonts   Colours & themes" starts Colours at col 24.
        assert_eq!(
            hit_test_settings_tab(
                size,
                metrics,
                Section::Appearance,
                layout.card.x as f64 + 16.0 + 26.0 * metrics.width as f64,
                layout.card.y as f64 + 16.0,
            ),
            Some(Section::Colors)
        );
    }
}

#[cfg(test)]
mod floating_tests {
    use super::*;

    /// A floating terminal with a fixed session, visible unless asked otherwise.
    fn floating(visible: bool) -> Floating {
        let mut floating = Floating::new(PaneId::from_raw(7), SessionId::from_raw(21));
        floating.set_visible(visible);
        floating
    }

    /// Layout with no gap, so a float divider sits exactly on a pane edge.
    fn config() -> LayoutConfig {
        LayoutConfig {
            divider: 2,
            gap: 0,
            min_pane_width: 100,
            min_pane_height: 60,
        }
    }

    /// The rectangle the mosaic and the floating terminal are laid out in.
    fn content() -> Rect {
        Rect::new(0, 24, 1200, 800)
    }

    /// A floating terminal with two panes, split vertically.
    fn split_floating() -> (Floating, PaneId, PaneId) {
        let mut floating = floating(true);
        let first = PaneId::from_raw(7);
        let second = PaneId::from_raw(8);
        assert!(floating.split_active(SplitAxis::Vertical, second, SessionId::from_raw(22)));
        (floating, first, second)
    }

    #[test]
    fn the_first_press_creates_and_the_next_ones_hide_and_show_the_same_session() {
        assert_eq!(plan_floating_press(None), FloatingPress::Create);

        let mut open = floating(true);
        assert_eq!(plan_floating_press(Some(&open)), FloatingPress::Hide);
        open.set_visible(false);
        assert!(open.is_hidden());
        assert_eq!(
            open.session_of(PaneId::from_raw(7)),
            Some(SessionId::from_raw(21)),
            "hiding never replaces the session, so the shell keeps its state"
        );

        assert_eq!(plan_floating_press(Some(&open)), FloatingPress::Show);
        open.set_visible(true);
        assert!(open.visible);
        assert_eq!(
            open.session_of(PaneId::from_raw(7)),
            Some(SessionId::from_raw(21)),
            "showing reuses the session that stayed alive"
        );
    }

    #[test]
    fn hiding_hands_the_keyboard_back_to_the_mosaic() {
        let mosaic = Some(PaneId::from_raw(3));
        assert_eq!(
            keyboard_pane(Some(&floating(true)), mosaic),
            Some(PaneId::from_raw(7)),
            "a visible floating terminal always owns the focus"
        );
        assert_eq!(
            keyboard_pane(Some(&floating(false)), mosaic),
            mosaic,
            "hiding it returns the focus to the mosaic pane that kept it"
        );
        assert_eq!(keyboard_pane(None, mosaic), mosaic);
    }

    #[test]
    fn the_floating_terminal_owns_every_pane_it_holds() {
        let (open, first, second) = split_floating();
        assert!(closes_floating(Some(&open), first));
        assert!(
            closes_floating(Some(&open), second),
            "every pane of the float's own layout is a floating pane"
        );
        assert!(
            !closes_floating(Some(&open), PaneId::from_raw(3)),
            "a mosaic pane is never a floating one"
        );
        assert!(!closes_floating(None, PaneId::from_raw(7)));
        // Once destroyed there is no floating left, so focus resolves to the mosaic.
        assert_eq!(
            keyboard_pane(None, Some(PaneId::from_raw(3))),
            Some(PaneId::from_raw(3))
        );
    }

    /// T5/S7: a split while the float owns the keys joins the float's layout and
    /// leaves the mosaic's pane count alone; with the float hidden the mosaic is
    /// the layout the keyboard drives.
    #[test]
    fn a_split_while_the_float_has_the_keyboard_adds_a_pane_to_the_float() {
        let mosaic_pane = PaneId::from_raw(3);
        let mut workspace =
            WindowState::new(WindowId::from_raw(1), Tab::new("mosaic", mosaic_pane));

        let mut float = floating(true);
        assert!(split_lands_in_floating(Some(&float)));
        assert_eq!(
            keyboard_pane(Some(&float), tab_parent(&workspace)),
            Some(PaneId::from_raw(7))
        );

        let second = PaneId::from_raw(8);
        assert!(float.split_active(SplitAxis::Vertical, second, SessionId::from_raw(22)));

        assert_eq!(float.pane_count(), 2);
        assert_eq!(float.panes(), vec![PaneId::from_raw(7), second]);
        assert_eq!(float.session_of(second), Some(SessionId::from_raw(22)));
        assert_eq!(
            workspace.pane_count(),
            1,
            "the mosaic keeps its single pane: the split never reached it (S5)"
        );

        // The reverse: with the float hidden the mosaic is what the keys drive, and
        // the split lands there.
        let float = floating(false);
        assert!(!split_lands_in_floating(Some(&float)));
        assert!(!split_lands_in_floating(None));
        let tab = workspace.active_tab_mut().expect("an active tab");
        assert!(
            tab.split_focused(SplitAxis::Horizontal, PaneId::from_raw(9))
                .is_some()
        );
        assert_eq!(workspace.pane_count(), 2);
        assert_eq!(float.pane_count(), 1, "the float stayed as it was");
    }

    /// T5/S7: closing one floating pane keeps the others, and the last pane is the
    /// caller's cue to destroy the float and its sessions.
    #[test]
    fn closing_one_floating_pane_keeps_the_float_and_the_last_one_ends_it() {
        let (mut float, first, second) = split_floating();

        assert!(float.close_pane(second));
        assert_eq!(float.pane_count(), 1);
        assert_eq!(float.panes(), vec![first]);
        assert_eq!(
            float.session_ids().collect::<Vec<_>>(),
            vec![SessionId::from_raw(21)],
            "the closed pane's session leaves with it"
        );
        assert_eq!(float.active_pane(), first, "the survivor takes the focus");
        assert_eq!(float.session_of(second), None);

        assert!(
            !float.close_pane(first),
            "the last pane is refused, so the caller destroys the float"
        );
        assert_eq!(float.pane_count(), 1);
        assert_eq!(float.session_of(first), Some(SessionId::from_raw(21)));
    }

    #[test]
    fn closing_an_unknown_floating_pane_keeps_every_pane() {
        let (mut float, _, second) = split_floating();
        assert!(!float.close_pane(PaneId::from_raw(99)));
        assert_eq!(float.pane_count(), 2);
        assert_eq!(float.session_of(second), Some(SessionId::from_raw(22)));
    }

    /// The rectangles the floating panes are drawn at, inside the float box.
    fn float_rects(float: &Floating) -> Vec<(PaneId, Rect)> {
        let rect = chrome::float_rect(content());
        float
            .active_tab()
            .layout(rect, config())
            .into_iter()
            .map(|placement| (placement.pane, placement.rect))
            .collect()
    }

    /// Centre of one floating pane, which is where a click lands on it.
    fn float_centre(rects: &[(PaneId, Rect)], pane: PaneId) -> (f64, f64) {
        let (_, rect) = rects
            .iter()
            .find(|(id, _)| *id == pane)
            .expect("the pane has a rectangle inside the float");
        (
            (rect.x + rect.width as i32 / 2) as f64,
            (rect.y + rect.height as i32 / 2) as f64,
        )
    }

    /// T5/S7 + R3-002: clicking a floating pane makes it the float's active pane —
    /// the pointer resolves the pane *and* focuses it — so `keyboard_pane` reports
    /// the pane that was clicked instead of the one the split left focused.
    #[test]
    fn a_click_inside_a_floating_pane_makes_it_the_active_floating_pane() {
        let (mut float, first, second) = split_floating();
        let mosaic = Some(PaneId::from_raw(3));
        assert_eq!(
            float.active_pane(),
            second,
            "the split focused the new pane"
        );

        for pane in [first, second] {
            let rects = float_rects(&float);
            let (x, y) = float_centre(&rects, pane);
            assert_eq!(float.focus_at(&rects, x, y), Some(pane));
            assert_eq!(float.active_pane(), pane, "{pane:?} is the click target");
            assert_eq!(
                keyboard_pane(Some(&float), mosaic),
                Some(pane),
                "the keys follow the pane the user clicked"
            );
        }

        // A point that hits no floating pane must not move the focus: a miss is not
        // a silent focus change.
        let rects = float_rects(&float);
        assert_eq!(float.focus_at(&rects, -5.0, -5.0), None);
        assert_eq!(float.active_pane(), second);
    }

    /// T5/S7 + R3-002: the focus commands move between floating panes while the
    /// float owns the keys, and they stop at its edges instead of reaching a mosaic
    /// pane behind it.
    #[test]
    fn the_focus_commands_move_between_floating_panes_and_stop_at_the_edges() {
        let (mut float, first, second) = split_floating();
        let rect = chrome::float_rect(content());
        let mosaic = Some(PaneId::from_raw(3));
        assert_eq!(float.active_pane(), second);

        assert!(
            float.focus_direction(FocusDirection::Left, rect, config()),
            "there is a floating pane to the left"
        );
        assert_eq!(float.active_pane(), first);
        assert_eq!(keyboard_pane(Some(&float), mosaic), Some(first));

        assert!(
            !float.focus_direction(FocusDirection::Left, rect, config()),
            "nothing lies left of the first floating pane"
        );
        assert_eq!(
            float.active_pane(),
            first,
            "the focus stays put at the edge"
        );

        assert!(float.focus_direction(FocusDirection::Right, rect, config()));
        assert_eq!(float.active_pane(), second);
        assert!(!float.focus_direction(FocusDirection::Right, rect, config()));
        assert_eq!(float.active_pane(), second);

        // A vertical split has nothing above or below, so up and down stop at the
        // float's edge instead of resolving a mosaic pane.
        assert!(!float.focus_direction(FocusDirection::Up, rect, config()));
        assert!(!float.focus_direction(FocusDirection::Down, rect, config()));
        assert_eq!(float.active_pane(), second);
        assert_eq!(keyboard_pane(Some(&float), mosaic), Some(second));
    }

    /// T5/S7 + R3-002: a freshly split float has a well-defined active pane, the
    /// pane that was active before the split can be clicked back, and hiding and
    /// showing the float keeps that focus.
    #[test]
    fn a_freshly_split_float_has_an_active_pane_and_the_old_one_can_be_clicked_back() {
        let mosaic = Some(PaneId::from_raw(3));
        for axis in [SplitAxis::Vertical, SplitAxis::Horizontal] {
            let mut float = floating(true);
            let first = float.active_pane();
            let second = PaneId::from_raw(8);
            assert!(float.split_active(axis, second, SessionId::from_raw(22)));
            assert_eq!(
                float.active_pane(),
                second,
                "{axis:?}: the new pane of a split is the one the keys reach"
            );
            assert_eq!(float.panes(), vec![first, second]);

            let rects = float_rects(&float);
            let (x, y) = float_centre(&rects, first);
            assert_eq!(float.focus_at(&rects, x, y), Some(first));
            assert_eq!(
                float.active_pane(),
                first,
                "{axis:?}: clicking the pane the split pushed out of focus works"
            );
            assert_eq!(keyboard_pane(Some(&float), mosaic), Some(first));

            float.set_visible(false);
            assert_eq!(keyboard_pane(Some(&float), mosaic), mosaic);
            float.set_visible(true);
            assert_eq!(
                keyboard_pane(Some(&float), mosaic),
                Some(first),
                "{axis:?}: showing the float restores the pane that was active"
            );
        }
    }

    /// R3-001: a one-pane float paints a border and insets its images by it, exactly
    /// as the single-pane float always did, so splitting the float never moves the
    /// images of the pane that was already there.
    #[test]
    fn a_single_pane_float_still_insets_its_images_by_its_border() {
        let one = floating(true);
        let (two, _, _) = split_floating();
        assert_eq!(one.pane_count(), 1);
        assert_eq!(two.pane_count(), 2);

        assert!(
            pane_shows_border(true, one.pane_count()),
            "the float keeps its border with a single pane, so its images are inset"
        );
        assert_eq!(
            pane_shows_border(true, one.pane_count()),
            pane_shows_border(true, two.pane_count()),
            "the image origin must not move when a split appears"
        );
        // The mosaic keeps its own rule: a lone pane fills its area, a split is framed.
        assert!(!pane_shows_border(false, 1));
        assert!(pane_shows_border(false, 2));
    }

    /// T5/S7: the floating panes tile the float box, and each one is resolved on its
    /// own rectangle and divider instead of the whole float being one pane.
    #[test]
    fn floating_panes_tile_the_float_box_and_are_hit_tested_on_their_own_rects() {
        let (float, _, _) = split_floating();
        let rect = chrome::float_rect(content());
        let rects: Vec<(PaneId, Rect)> = float
            .active_tab()
            .layout(rect, config())
            .into_iter()
            .map(|placement| (placement.pane, placement.rect))
            .collect();
        assert_eq!(rects.len(), 2);

        for (pane, pane_rect) in &rects {
            let centre_x = (pane_rect.x + pane_rect.width as i32 / 2) as f64;
            let centre_y = (pane_rect.y + pane_rect.height as i32 / 2) as f64;
            assert!(
                rect.contains(centre_x, centre_y),
                "{pane:?} must stay inside the float box"
            );
            assert_eq!(pane_at_point(&rects, centre_x, centre_y), Some(*pane));
            assert_eq!(
                float.active_tab().pane_rect(*pane, rect, config()),
                Some(*pane_rect),
                "each pane has its own rectangle, not the whole float"
            );
            assert_ne!(
                *pane_rect, rect,
                "a split float never gives a pane the whole box"
            );
        }

        let dividers = float.active_tab().dividers(rect, config());
        assert_eq!(dividers.len(), 1, "one divider for two floating panes");
        let (split, axis, divider) = dividers[0];
        assert_eq!(axis, SplitAxis::Vertical);
        let drag = divider_drag_at(
            &dividers,
            rect,
            2.0,
            divider.x as f64,
            divider.y as f64 + 1.0,
        )
        .expect("the floor of the divider is grabbable");
        match drag {
            DragState::Divider {
                split: SplitIdRef(raw),
                axis,
                extent,
                ..
            } => {
                assert_eq!(raw, split.raw(), "the drag names this very split");
                assert_eq!(axis, SplitAxis::Vertical);
                assert_eq!(
                    extent, rect.width as f64,
                    "a float drag is normalised by the float box, not the window"
                );
            }
            other => panic!("expected a divider drag, got {other:?}"),
        }
    }

    /// T5/S7: every floating pane paints under its own scene item id base, wide
    /// enough apart that the shaping cache cannot confuse them.
    #[test]
    fn every_floating_pane_gets_its_own_scene_id_base() {
        let bases: Vec<u64> = (0..4).map(floating_id_base).collect();
        assert_eq!(
            bases[0], FLOATING_ID_BASE,
            "the first pane keeps the base a single-pane float always used"
        );
        let mut sorted = bases.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            bases.len(),
            "the bases are distinct: {bases:?}"
        );
        // `paint_pane` puts the cursor at `base + 0x10_000`, so the stride has to be
        // wider than that offset plus the tallest pane.
        const { assert!(FLOATING_PANE_STRIDE > 0x10_000) };
        assert!(
            bases[0] > 1_500_000,
            "the float range starts above every fixed chrome range"
        );
    }

    /// T5/S7: a floating divider belongs to the float's tree alone, so dragging it
    /// never resizes a mosaic pane even when both are laid out in the same rectangle.
    #[test]
    fn a_divider_is_resolved_by_exactly_one_split_tree() {
        let rect = chrome::float_rect(content());
        let (float, _, _) = split_floating();
        let float_split = float.active_tab().dividers(rect, config())[0].0;
        assert_eq!(
            split_with_raw(float.active_tab(), rect, config(), float_split.raw()),
            Some(float_split)
        );

        let mut mosaic = Tab::new("mosaic", PaneId::from_raw(3));
        assert!(
            mosaic
                .split_focused(SplitAxis::Vertical, PaneId::from_raw(4))
                .is_some()
        );
        assert_eq!(
            split_with_raw(&mosaic, rect, config(), float_split.raw()),
            None,
            "the mosaic does not own the float's divider"
        );
    }

    /// T4/S6: a new tab inherits the active tab, never the floating pane.
    #[test]
    fn a_new_tab_names_the_active_tab_as_its_parent() {
        let mosaic_pane = PaneId::from_raw(3);
        let workspace = WindowState::new(WindowId::from_raw(1), Tab::new("mosaic", mosaic_pane));
        let float = floating(true);

        // The premise of the bug: the float owns the keyboard, so the focus is its
        // pane and not the pane of the active tab.
        assert_eq!(
            keyboard_pane(Some(&float), tab_parent(&workspace)),
            Some(PaneId::from_raw(7))
        );
        assert_eq!(tab_parent(&workspace), Some(mosaic_pane));
        assert_ne!(
            tab_parent(&workspace),
            Some(float.active_pane()),
            "the floating pane's directory must not leak into a mosaic tab"
        );
    }

    /// S6: the parent is the *active* tab's pane even when another tab exists.
    #[test]
    fn the_tab_parent_follows_the_active_tab_and_its_focused_pane() {
        let first = PaneId::from_raw(3);
        let other = PaneId::from_raw(5);
        let mut workspace = WindowState::new(WindowId::from_raw(1), Tab::new("one", first));
        workspace.add_tab(Tab::new("two", other));
        assert_eq!(tab_parent(&workspace), Some(other), "the new tab is active");

        workspace.select_index(0);
        assert_eq!(tab_parent(&workspace), Some(first));

        // A zoomed pane is what the user sees as focused, so it is the parent even
        // when another pane holds `active_pane` behind the zoom.
        let tab = workspace.active_tab_mut().expect("an active tab");
        let split = PaneId::from_raw(6);
        assert!(tab.split_focused(SplitAxis::Vertical, split).is_some());
        tab.focus(first);
        tab.toggle_zoom();
        assert!(tab.focus(split), "focus moves behind the zoom");
        assert_eq!(tab.active_pane, split);
        assert_eq!(tab.zoomed, Some(first));
        assert_eq!(tab_parent(&workspace), Some(first));
    }

    /// PRESERVE: with no floating terminal the mosaic still answers for the pane.
    #[test]
    fn without_a_float_the_mosaic_pane_is_the_tab_parent() {
        let mosaic_pane = PaneId::from_raw(3);
        let workspace = WindowState::new(WindowId::from_raw(1), Tab::new("mosaic", mosaic_pane));
        assert_eq!(
            keyboard_pane(None, tab_parent(&workspace)),
            Some(mosaic_pane)
        );
        assert!(!split_lands_in_floating(None));
        assert!(pane_at_point(&[], 1.0, 1.0).is_none(), "no rects, no hit");
    }

    #[test]
    fn floating_supports_multiple_tabs_navigation_reordering_and_close() {
        let mut float = floating(true);
        let first_pane = float.active_pane();
        let first_tab = float.active_tab_id();
        assert_eq!(float.tab_count(), 1);
        assert_eq!(float.close_tab(first_tab), None);

        let second_pane = PaneId::from_raw(30);
        let second_session = SessionId::from_raw(30);
        let second_tab = float.add_tab(second_pane, second_session);
        assert_eq!(float.tab_count(), 2);
        assert_eq!(float.active_tab_id(), second_tab);
        assert_eq!(float.active_pane(), second_pane);
        assert!(float.contains(first_pane));
        assert!(float.contains(second_pane));
        assert_eq!(float.panes(), vec![first_pane, second_pane]);

        // Switching and reordering tabs inside the float.
        assert!(float.previous_tab());
        assert_eq!(float.active_tab_id(), first_tab);
        assert_eq!(float.active_pane(), first_pane);
        assert!(float.next_tab());
        assert_eq!(float.active_tab_id(), second_tab);
        assert!(float.move_tab(1, 0));
        assert_eq!(float.active_index(), Some(0));
        assert!(float.select_index(1));
        assert_eq!(float.active_tab_id(), first_tab);

        // Focusing a pane from an inactive floating tab brings that tab forward.
        assert!(float.focus(second_pane));
        assert_eq!(float.active_tab_id(), second_tab);

        // Closing the active tab removes only its panes/sessions and focuses its neighbour.
        let removed = float.close_tab(second_tab).expect("non-last tab closes");
        assert_eq!(removed, vec![(second_pane, second_session)]);
        assert_eq!(float.tab_count(), 1);
        assert_eq!(float.active_tab_id(), first_tab);
        assert!(!float.contains(second_pane));
        assert_eq!(float.session_of(second_pane), None);

        // Closing the only pane of a tab when another tab exists closes just that tab.
        let third_pane = PaneId::from_raw(31);
        let third_session = SessionId::from_raw(31);
        let _third_tab = float.add_tab(third_pane, third_session);
        assert_eq!(float.tab_count(), 2);
        assert!(float.close_pane(third_pane));
        assert_eq!(float.tab_count(), 1);
        assert_eq!(float.active_tab_id(), first_tab);
        assert!(
            !float.close_pane(first_pane),
            "last pane of last tab ends float"
        );
    }

    #[test]
    fn detaching_floating_panes_handles_splits_multiple_tabs_and_empty_state() {
        let (mut float, first, second) = split_floating();
        let detached = float.detach_pane(second).expect("split pane detaches");
        assert_eq!(detached, (SessionId::from_raw(22), false));
        assert_eq!(float.pane_count(), 1);
        assert_eq!(float.active_pane(), first);
        assert_eq!(float.session_of(second), None);

        let third = PaneId::from_raw(55);
        let third_session = SessionId::from_raw(55);
        float.add_tab(third, third_session);
        assert_eq!(float.tab_count(), 2);

        let detached_tab = float
            .detach_pane(third)
            .expect("tab pane detaches and closes empty tab");
        assert_eq!(detached_tab, (third_session, false));
        assert_eq!(float.tab_count(), 1);
        assert_eq!(float.active_pane(), first);

        let detached_last = float.detach_pane(first).expect("last pane reports empty");
        assert_eq!(detached_last, (SessionId::from_raw(21), true));
        assert!(float.sessions.is_empty());
    }
}

#[cfg(test)]
mod upper_layer_tests {
    use super::*;

    #[test]
    fn nothing_is_drawn_above_the_mosaic_without_a_float_or_a_modal() {
        assert_eq!(upper_layer_clip(None, false, Size::new(800, 600)), None);
    }

    #[test]
    fn a_visible_float_confines_the_layer_to_its_own_rect() {
        let float = Rect::new(120, 90, 640, 420);
        assert_eq!(
            upper_layer_clip(Some(float), false, Size::new(800, 600)),
            Some(float)
        );
    }

    #[test]
    fn the_float_layer_stays_inside_the_window_content() {
        let size = Size::new(1280, 800);
        let content = Rect::new(0, 30, 1280, 740);
        let float = chrome::float_rect(content);
        let clip = upper_layer_clip(Some(float), false, size).expect("a visible float has a layer");
        assert!(clip.x >= 0 && clip.y >= 0, "{clip:?}");
        assert!(clip.right() <= size.width as i32, "{clip:?}");
        assert!(clip.bottom() <= size.height as i32, "{clip:?}");
    }

    #[test]
    fn a_modal_overlay_keeps_the_whole_window() {
        let size = Size::new(800, 600);
        let window = Rect::new(0, 0, 800, 600);
        assert_eq!(
            upper_layer_clip(Some(Rect::new(10, 10, 100, 100)), true, size),
            Some(window),
            "a dialog dims the whole window, so it must not be scissored to the float"
        );
        assert_eq!(upper_layer_clip(None, true, size), Some(window));
    }
}
