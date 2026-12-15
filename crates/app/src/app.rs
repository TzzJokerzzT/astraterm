//! The application: event loop, command dispatch and subsystem wiring.
//!
//! This is the only layer that knows about every other subsystem. The event loop
//! stays event-driven: PTY threads wake it through an `EventLoopProxy`, redraws
//! happen only when something changed, and the only timers are the cursor blink and
//! the configuration-watcher debounce.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use astraterm_config::keys::{ActionId, Keymap};
use astraterm_config::schema::{BellMode, Config, Osc52Mode, should_notify};
use astraterm_config::service::{ConfigService, ConfigWatcher, ReloadOutcome, SaveError};
use astraterm_config::themes::{Theme, available_themes};
use astraterm_core::events::{AppCommand, ExitReason, SessionEvent};
use astraterm_core::{PaneId, ProfileId, SessionId, Size, SplitAxis, TabId, WindowId};
use astraterm_platform::clipboard::{
    Clipboard, ClipboardWriter, Paste as ClipboardPaste, Selection as ClipboardSelection,
};
use astraterm_platform::linux;
use astraterm_platform::notifications::{MAX_BODY_CHARS, MAX_TITLE_CHARS, Notifications, sanitize};
use astraterm_platform::paths::StatePaths;
use astraterm_platform::system::SystemMonitor;
use astraterm_settings_ui::panel::{PanelAction, PanelKey, Section, SettingsPanel};
use astraterm_terminal::input::{
    self, KeyEventType, MouseEvent, MouseKind, TermKey, encode_key, encode_mouse,
};
use astraterm_terminal::snapshot::ModeFlags;
use astraterm_workspace::snapshot::{
    WindowSnapshot, WorkspaceSnapshot, restore_window, snapshot_window,
};
use astraterm_workspace::{Pane, Tab, WindowState};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{ImePurpose, UserAttentionType, Window, WindowId as WinitWindowId};

use crate::cli::Cli;
use crate::copy_mode::{self, CopyKey, CopyModeOutcome};
use crate::copy_on_select::{CopyOnSelect, gesture_target};
use crate::hints::{self, HintKind, HintStep, HintsOverlay};
use crate::ipc::{IpcRequest, IpcResponse, IpcServer};
use crate::keys;
use crate::palette::{
    PaletteItem, PaletteKind, PaletteOverlay, VISIBLE_ROWS as PALETTE_VISIBLE_ROWS,
};
use crate::paste;
use crate::prefs::{FONT_SIZE_STEP, Preferences, next_font_size};
use crate::shortcuts::{ShortcutsMode, ShortcutsMutation, ShortcutsOverlay};
use crate::ui::{
    ClickInfo, ColorDragTarget, ColorsHit, ColorsLayout, ConfirmDialog, DragState, ExitCleanup,
    Floating, FloatingPress, Overlay, PendingAction, RenameOverlay, SessionImages, WindowUi,
    closes_floating, colors_visible_rows, divider_drag_at, hit_test_settings_tab,
    open_clicked_target, plan_exit_cleanup, plan_floating_press, split_lands_in_floating,
};
use crate::workspaces::{self, WorkspacesMode, WorkspacesOverlay};

/// Selection the explicit copy and the keyboard paste always use.
///
/// Pointing copy-on-select at the primary selection changes the gesture only: an
/// explicit `ctrl+shift+c` is a request for the regular clipboard, the one every other
/// application reads, so it never follows `terminal.copy_on_select_target`.
const EXPLICIT_CLIPBOARD: ClipboardSelection = ClipboardSelection::Clipboard;

/// Selection a middle-button press pastes.
///
/// The X11/Wayland convention: the middle button pastes what was selected last, which is
/// the primary selection, the one a copy-on-select gesture configured for `primary`
/// fills. The read runs on the paste thread like every other paste, so an empty primary
/// selection only produces its status message and never blocks the frame.
const MIDDLE_CLICK_PASTE_SELECTION: ClipboardSelection = ClipboardSelection::Primary;

/// Characters of notification body repeated in the status bar.
///
/// The body itself is bounded by [`MAX_BODY_CHARS`], but the status bar has one
/// line, so the status message keeps only its beginning.
const STATUS_NOTIFICATION_CHARS: usize = 80;

/// Grid a session starts at when the window has no usable size yet.
///
/// Only used before the compositor has reported a size; the retry in `sync_sizes`
/// replaces it with the real grid on the first event that carries one.
const FALLBACK_GRID: (u16, u16) = (80, 24);

/// Minimum gap between two delivered notifications from the same session.
///
/// A program can print thousands of `OSC 9` sequences in one 32 KiB PTY read.
/// Without this gate each one would sanitise its text, repaint every window and
/// spawn a helper process, so a remote host could freeze the window.
const NOTIFICATION_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// winit's button names mapped onto the encoder's (S12: the press and the motion that
/// follows it must name the same button).
fn input_button(button: MouseButton) -> input::MouseButton {
    match button {
        MouseButton::Left => input::MouseButton::Left,
        MouseButton::Middle => input::MouseButton::Middle,
        MouseButton::Right => input::MouseButton::Right,
        _ => input::MouseButton::None,
    }
}

/// Whether a motion event belongs to the application instead of the UI (S12).
///
/// `?1003` (any motion) reports every cell the pointer enters, `?1002` (drag) only while a
/// button is down, and `?1000` (click only) never. `Shift` keeps the pointer for the
/// selection exactly as it does for a press (S12.4).
fn motion_report(modes: ModeFlags, held: Option<input::MouseButton>, shifted: bool) -> bool {
    if shifted || !modes.mouse_reporting() {
        return false;
    }
    modes.mouse_motion || (modes.mouse_drag && held.is_some())
}

/// The cell the application was last told the pointer is over (S12.3).
///
/// A pixel-level `CursorMoved` is not a cell-level event: remembering the last cell sent
/// turns a drag into one event per cell crossed instead of one per frame, which is what
/// keeps a motion-reporting program from saturating its PTY.
#[derive(Clone, Copy, Debug, Default)]
struct MotionCell(Option<(PaneId, u16, u16)>);

impl MotionCell {
    /// Records `cell` and answers whether it differs from the one already reported.
    fn changed(&mut self, cell: (PaneId, u16, u16)) -> bool {
        if self.0 == Some(cell) {
            return false;
        }
        self.0 = Some(cell);
        true
    }

    /// Drops the remembered cell, so the next motion is delivered even if it stays put.
    fn forget(&mut self) {
        self.0 = None;
    }
}

/// Whether a session may deliver a notification at `now`.
fn notification_due(last: Option<&Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(*last) >= NOTIFICATION_MIN_INTERVAL)
}

/// What one `BEL` does, from the configuration and the machine's speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BellAction {
    /// `bell = "none"`: no status message, no flash, no sound.
    Nothing,
    /// Ring the speaker and draw nothing.
    Ring,
    /// The status message plus the focused pane's border flash.
    Flash,
}

/// Decides what a bell does.
///
/// The audible mode degrades to the visual one when nothing on the machine can ring
/// it: a bell that is neither heard nor seen is the one outcome the setting must not
/// produce, and the report says so instead of leaving it silent.
fn bell_action(mode: BellMode, speaker_available: bool) -> BellAction {
    match mode {
        BellMode::None => BellAction::Nothing,
        BellMode::Visual => BellAction::Flash,
        BellMode::Audible if speaker_available => BellAction::Ring,
        BellMode::Audible => BellAction::Flash,
    }
}

/// Minimum gap before an identical save or reload notice is repeated.
///
/// The watcher already debounces file events, but one burst can still reach the
/// event loop more than once. Repeating an identical notice would repaint the
/// window and file another desktop notification for the same event.
const FEEDBACK_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// Whether the notice `message` may be shown again at `now`.
///
/// A different message always passes: only an identical repeat is coalesced.
fn feedback_due(last: Option<&(String, Instant)>, message: &str, now: Instant) -> bool {
    match last {
        Some((previous, at)) if previous == message => {
            now.duration_since(*at) >= FEEDBACK_MIN_INTERVAL
        }
        _ => true,
    }
}

/// Text for one settings save: what was written, or the real error.
///
/// The error is the underlying failure (validation, the external-change guard,
/// the writer, the theme file), so a failed save says why instead of a generic
/// "could not save".
fn save_feedback(what: &str, result: Result<(), String>) -> String {
    match result {
        Ok(()) => format!("{what} saved"),
        Err(error) => format!("could not save {what}: {error}"),
    }
}

/// Text for one configuration reload; `None` when the file did not change.
///
/// An invalid edit keeps its previous wording: the parse error is what tells the
/// user why the old configuration is still in force.
fn reload_feedback(outcome: &ReloadOutcome) -> Option<String> {
    match outcome {
        ReloadOutcome::Unchanged => None,
        ReloadOutcome::Reloaded(_) | ReloadOutcome::Reset(_) => Some("config reloaded".to_owned()),
        ReloadOutcome::Invalid(issues) => Some(match issues.first() {
            Some(issue) => format!("config error: {}", issue.describe()),
            None => "config error".to_owned(),
        }),
    }
}

/// Directory a pane created from another pane starts in.
///
/// The live value wins: `Pane::cwd` is written once when the pane is created and is
/// never refreshed, while `Session::cwd` follows the child's own process. `recorded`
/// is the fallback for a pane whose session is already gone.
fn parent_directory(recorded: Option<PathBuf>, live: Option<PathBuf>) -> Option<PathBuf> {
    live.or(recorded)
}

/// Events the application sends itself from other threads.
#[derive(Clone, Debug)]
pub enum UserEvent {
    /// New terminal output or an exit status is available.
    Wake,
    /// The configuration file changed on disk.
    ConfigChanged,
    /// A clipboard read finished off the event loop and is ready to send.
    ///
    /// `Ok` is the text the clipboard held or the path an image was written to, so an
    /// image paste reaches the terminal as a path any program can read.
    PasteReady {
        window: WinitWindowId,
        pane: PaneId,
        result: Result<ClipboardPaste, String>,
    },
    /// A queued clipboard write failed; the message belongs in the status bar.
    ///
    /// The write itself runs on the clipboard worker, so its outcome arrives after the
    /// frame that asked for it and cannot be returned by the call.
    ClipboardWriteFailed {
        window: WinitWindowId,
        message: String,
    },
    /// Remote-control command arriving from the Unix domain socket IPC thread.
    Ipc {
        request: IpcRequest,
        reply: crossbeam_channel::Sender<IpcResponse>,
    },
}

/// Application state shared by all windows.
pub struct Application {
    config: ConfigService,
    keymap: Keymap,
    clipboard: Clipboard,
    /// Every clipboard write goes through this worker: opening the native handle,
    /// setting the selection and any wait inside the library all happen off the UI
    /// thread, and the handle stays alive there for as long as the worker does.
    clipboard_writer: ClipboardWriter,
    /// The copy-on-select trigger: a selection is copied when the gesture ends.
    copy_on_select: CopyOnSelect,
    sessions: astraterm_session::SessionManager,
    windows: BTreeMap<WinitWindowId, WindowUi>,
    focused: Option<WinitWindowId>,
    /// Windows that currently hold the input focus.
    ///
    /// Deliberately distinct from `focused`: that one names the window keybindings
    /// act on, is set once and is never cleared when focus moves away, so it cannot
    /// answer "is the user looking at this window right now?".
    focused_windows: BTreeSet<WinitWindowId>,
    /// Last delivered notification per session, so a flood of OSC 9 costs one
    /// comparison each instead of a redraw and a process per sequence.
    last_notification: BTreeMap<SessionId, Instant>,
    /// Last save or reload notice, so a burst of identical ones is shown once.
    last_feedback: Option<(String, Instant)>,
    /// Desktop notification backend. Degrades silently when `notify-send` is absent.
    notifications: Notifications,
    proxy: EventLoopProxy<UserEvent>,
    cli: Cli,
    mods: ModifiersState,
    /// Next key is delivered verbatim instead of being interpreted as a shortcut.
    literal_next: bool,
    state_paths: StatePaths,
    _config_watcher: Option<ConfigWatcher>,
    watcher_deadline: Option<Instant>,
    font_size_override: Option<f32>,
    quitting: bool,
    started: bool,
    /// Last known pointer position, in device pixels.
    cursor: Option<(f64, f64)>,
    /// Button held down right now, so a motion event names the button the drag belongs
    /// to (S12). Cleared by the release that ends the gesture.
    mouse_held: Option<input::MouseButton>,
    /// Cell the application was last told the pointer is over (S12.3).
    mouse_cell: MotionCell,
    /// When the cursor blink should toggle next.
    blink_deadline: Option<Instant>,
    /// CPU/RAM/clock readings for the status bar, sampled at most once per second.
    system: SystemMonitor,
    /// When the status bar readings should be refreshed next.
    system_deadline: Option<Instant>,
    /// Decoded images of each session, anchored to buffer lines. Only filled when
    /// `terminal.images` is on; dropped when the session closes.
    images: BTreeMap<SessionId, SessionImages>,
    /// The speaker, for `[terminal] bell = "audible"`.
    ///
    /// Resolved once at startup from what exists on this machine, and rung on its own
    /// worker: a missing or wedged sound server can only ever answer `false` here,
    /// which is where the visual bell takes over.
    bell: astraterm_platform::bell::Bell,
    /// When the last frame reached the screen, for the idle frame budget (S10).
    last_draw: Option<Instant>,
    /// Idle work is owed a frame the budget deferred, so the next pass draws it.
    idle_pending: bool,
    /// Name of the currently active saved workspace, if any.
    active_workspace: Option<String>,
    /// Unix domain socket listener for `astraterm msg` remote control.
    _ipc_server: Option<IpcServer>,
}

impl Application {
    /// Builds the application from the CLI.
    pub fn new(cli: Cli, proxy: EventLoopProxy<UserEvent>) -> anyhow::Result<Self> {
        let config_path = cli
            .config
            .clone()
            .unwrap_or_else(astraterm_config::default_config_path);
        // Make the first run discoverable: write a documented default file.
        if cli.config.is_none()
            && let Err(error) = astraterm_config::defaults::ensure_config_file(&config_path)
        {
            tracing::warn!(error = %error, "could not write the default configuration");
        }

        let service = ConfigService::load(&config_path);
        if let Some(error) = service.load_error() {
            tracing::error!(error = %error, "configuration could not be parsed; using defaults");
        }
        for issue in service.issues() {
            tracing::warn!("{}", issue.describe());
        }

        let keymap = Keymap::build(&service.config().keys);

        let (watcher_tx, watcher_rx) = crossbeam_channel::unbounded();
        let config_watcher = match ConfigWatcher::watch(&config_path, watcher_tx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::warn!(error = %error, "configuration file watching is unavailable");
                None
            }
        };

        {
            let rx = watcher_rx;
            let proxy = proxy.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("astraterm-config-watch".to_owned())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        if proxy.send_event(UserEvent::ConfigChanged).is_err() {
                            break;
                        }
                    }
                })
            {
                tracing::warn!(error = %error, "configuration watcher thread could not start");
            }
        }

        let state_paths = StatePaths::resolve();
        if let Err(error) = state_paths.ensure() {
            tracing::warn!(error = %error, "could not create the state directory");
        }
        crate::prompt::prune_stale_scrollback_files(&std::env::temp_dir());
        let preferences = Preferences::load(&state_paths.preferences_file());

        let ipc_proxy = proxy.clone();
        let ipc_server = match IpcServer::start(state_paths.ipc_socket_path(), move |request| {
            let (tx, rx) = crossbeam_channel::bounded(1);
            if ipc_proxy
                .send_event(UserEvent::Ipc { request, reply: tx })
                .is_err()
            {
                return IpcResponse::err("application event loop is closed");
            }
            rx.recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| IpcResponse::err("timed out waiting for event loop"))
        }) {
            Ok(server) => server,
            Err(error) => {
                tracing::warn!(error = %error, "IPC socket listener could not start");
                None
            }
        };

        // One worker for every clipboard write, started before the first frame so a
        // selection never has to wait for it.
        let clipboard = Clipboard::detect();
        let clipboard_writer = clipboard.writer();

        Ok(Self {
            config: service,
            keymap,
            clipboard,
            clipboard_writer,
            copy_on_select: CopyOnSelect::default(),
            sessions: astraterm_session::SessionManager::new(),
            windows: BTreeMap::new(),
            focused: None,
            focused_windows: BTreeSet::new(),
            last_notification: BTreeMap::new(),
            last_feedback: None,
            notifications: Notifications::new(),
            proxy,
            cli,
            mods: ModifiersState::empty(),
            literal_next: false,
            state_paths,
            _config_watcher: config_watcher,
            watcher_deadline: None,
            font_size_override: preferences.sanitized_font_size(),
            quitting: false,
            started: false,
            cursor: None,
            mouse_held: None,
            mouse_cell: MotionCell::default(),
            blink_deadline: None,
            system: SystemMonitor::new(),
            system_deadline: None,
            images: BTreeMap::new(),
            bell: astraterm_platform::bell::Bell::detect(),
            last_draw: None,
            idle_pending: false,
            active_workspace: None,
            _ipc_server: ipc_server,
        })
    }

    fn theme(&self) -> Theme {
        astraterm_config::themes::resolve_theme(
            &self.config.config().appearance.theme,
            self.config.themes_dir(),
        )
    }

    // --- Window creation -----------------------------------------------------

    fn load_workspace_snapshot(&self, config: &Config) -> Option<WorkspaceSnapshot> {
        if !config.workspace.restore_on_startup {
            return None;
        }
        let path = self.state_paths.workspace_file();
        let text = std::fs::read_to_string(&path).ok()?;
        match toml::from_str::<WorkspaceSnapshot>(&text) {
            Ok(snapshot) if !snapshot.windows.is_empty() => Some(snapshot),
            Ok(_) => None,
            Err(_) => {
                tracing::warn!(path = %path.display(), "workspace metadata is invalid; starting fresh");
                None
            }
        }
    }

    fn create_window_from_snapshot(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_snapshot: Option<&WindowSnapshot>,
    ) -> anyhow::Result<()> {
        self.create_window_with_profile(event_loop, window_snapshot, None)
    }

    fn create_window_with_profile(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_snapshot: Option<&WindowSnapshot>,
        profile: Option<ProfileId>,
    ) -> anyhow::Result<()> {
        let base_config = self.effective_config();
        // A profile named on the command line applies to fresh windows.
        let cli_profile = self
            .cli
            .profile
            .as_deref()
            .and_then(|name| profile_id_by_name(&base_config, name));
        if self.cli.profile.is_some() && cli_profile.is_none() {
            tracing::warn!(
                profile = ?self.cli.profile,
                "the requested profile does not exist in the configuration"
            );
        }
        let effective_profile = profile
            .or(cli_profile)
            .or_else(|| window_snapshot.and_then(|ws| snapshot_primary_profile(ws, &base_config)));
        let (config, theme) = resolve_window_config_and_theme(
            &base_config,
            self.config.themes_dir(),
            effective_profile,
            self.font_size_override,
        );
        let mut attributes = PlatformName::apply(Window::default_attributes())
            .with_title("AstraTerm")
            .with_maximized(config.window.startup_maximized)
            // Always translucent: the surface alpha mode is fixed at creation, and the
            // painted alpha (from `[window] opacity`) decides how much shows through,
            // so the settings panel can change opacity without a new window.
            .with_transparent(true)
            .with_decorations(config.window.show_window_controls);
        attributes = match restored_window_size(window_snapshot, &config) {
            Some((w, h)) => attributes.with_inner_size(PhysicalSize::new(w, h)),
            None => attributes.with_inner_size(LogicalSize::new(
                config.window.width as f64,
                config.window.height as f64,
            )),
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        // Composed text reaches the terminal as raw bytes, not as key events:
        // dead keys (`´` then `a`), and every character an input method composes.
        // The terminal purpose tells the platform this is not prose, so no
        // candidate box is offered for ordinary typing.
        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Terminal);
        // The icon comes from the same logo the desktop entry installs, and the app
        // identity matches `StartupWMClass`/`Icon` so the launcher and the window
        // switcher show it instead of a generic placeholder.
        window.set_window_icon(window_icon());

        let renderer = astraterm_renderer::Renderer::new(
            window.clone(),
            event_loop.owned_display_handle(),
            astraterm_renderer::RendererOptions {
                font: config.font.clone(),
                scale: window.scale_factor() as f32,
                transparent: true,
                low_power: config.performance.low_power_mode,
            },
        )?;
        let metrics = renderer.cell_metrics();
        // Sessions are created before the window's UI state exists, so the winsize they
        // start with is derived from the window rectangle with the same geometry the
        // first `sync_sizes` will use (S5). The renderer's size is what `WindowUi::new`
        // stores, so the two cannot disagree; when the compositor has not reported a
        // usable size yet, fall back to the historical 80x24 and let the retry in
        // `sync_sizes` correct it once a real size arrives.
        let grid = crate::ui::initial_grid(&config, metrics, renderer.scale(), renderer.size())
            .unwrap_or(FALLBACK_GRID);

        let (workspace, panes) = match window_snapshot {
            Some(ws) => self.restored_window_workspace(ws, &config, metrics, grid),
            None => self.fresh_workspace(&config, metrics, effective_profile, grid),
        };

        let mut ui = WindowUi::new(window, renderer, workspace, panes, theme, config, metrics);
        ui.active_workspace = self.active_workspace.clone();
        ui.window_profile = effective_profile;
        for pane in ui.panes.keys().copied().collect::<Vec<_>>() {
            if let Some(session) = self.sessions.for_pane(pane) {
                ui.session_bindings.insert(pane, session.id);
            }
        }
        let winit_id = ui.window.id();
        self.focused = Some(winit_id);
        self.windows.insert(winit_id, ui);
        self.sync_sizes(winit_id);
        if let Some(ui) = self.windows.get(&winit_id) {
            ui.window.request_redraw();
        }
        Ok(())
    }

    /// Creates a workspace with a single tab and one session.
    ///
    /// `grid` is the grid the window paints, so it is also the winsize the child
    /// starts with.
    fn fresh_workspace(
        &mut self,
        config: &Config,
        metrics: astraterm_core::CellMetrics,
        profile: Option<ProfileId>,
        grid: (u16, u16),
    ) -> (WindowState, BTreeMap<PaneId, Pane>) {
        let (cols, rows) = grid;
        let pane = PaneId::next();
        let profile_name = profile
            .and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize))
            .map(|profile| profile.name.clone());
        let profile_ref = profile_name
            .as_deref()
            .and_then(|name| config.profiles.iter().find(|profile| profile.name == name));
        let cell = (
            metrics.width.round().max(1.0) as u16,
            metrics.height.max(1) as u16,
        );
        let mut spec = astraterm_session::session_spec(
            config,
            profile_ref,
            profile,
            self.cli.working_directory.clone(),
            cols,
            rows,
            cell,
        );
        if !self.cli.command.is_empty() {
            // A CLI command is an argument vector, never a shell string.
            spec.pty.program = self.cli.command[0].clone();
            spec.pty.args = self.cli.command[1..].to_vec();
        }
        let session = self.sessions.create(pane, &spec, cols, rows);

        let mut meta = Pane::new(pane);
        meta.profile = profile;
        meta.cwd = spec.pty.cwd.clone();
        if let Some(title) = &self.cli.title {
            meta.title = title.clone();
        } else if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        if let Err(error) = &session {
            tracing::error!(error = %error, "could not start the shell; the pane shows an empty session");
            meta.title = format!("failed: {error}");
        }

        let mut panes = BTreeMap::new();
        panes.insert(pane, meta);
        let mut tab = Tab::new(String::new(), pane);
        if let Some(title) = &self.cli.title {
            tab.title = title.clone();
        }
        (WindowState::new(WindowId::next(), tab), panes)
    }

    /// Rebuilds one persisted window layout, recreating fresh sessions in each
    /// pane's saved working directory (never processes).
    fn restored_window_workspace(
        &mut self,
        window_snapshot: &WindowSnapshot,
        config: &Config,
        metrics: astraterm_core::CellMetrics,
        grid: (u16, u16),
    ) -> (WindowState, BTreeMap<PaneId, Pane>) {
        let Some(restored) = restore_window(window_snapshot, PaneId::next) else {
            return self.fresh_workspace(config, metrics, None, grid);
        };

        let (cols, rows) = grid;
        let mut panes = BTreeMap::new();
        for (pane, meta) in &restored.panes {
            let profile_id = meta
                .profile
                .as_deref()
                .and_then(|name| {
                    config
                        .profiles
                        .iter()
                        .position(|profile| profile.name == name)
                })
                .map(|index| ProfileId::from_raw(index as u64 + 1));
            let profile_ref =
                profile_id.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
            let cell = (
                metrics.width.round().max(1.0) as u16,
                metrics.height.max(1) as u16,
            );
            let mut spec = astraterm_session::session_spec_inheriting(
                config,
                profile_ref,
                profile_id,
                meta.cwd.clone(),
                cols,
                rows,
                cell,
            );
            if !self.cli.command.is_empty() {
                spec.pty.program = self.cli.command[0].clone();
                spec.pty.args = self.cli.command[1..].to_vec();
            }
            if let Err(error) = self.sessions.create(*pane, &spec, cols, rows) {
                tracing::warn!(error = %error, "could not recreate a session");
            }
            let mut pane_meta = Pane::new(*pane);
            pane_meta.cwd = spec.pty.cwd.clone();
            pane_meta.profile = profile_id;
            pane_meta.title = meta.label.clone().unwrap_or_default();
            panes.insert(*pane, pane_meta);
        }

        let mut workspace = WindowState {
            id: restored.window_id,
            tabs: restored.tabs,
            active_tab: TabId::from_raw(0),
        };
        if let Some(tab) = workspace.tabs.get(restored.active_index) {
            workspace.active_tab = tab.id;
        }
        (workspace, panes)
    }

    // --- Session plumbing ----------------------------------------------------

    /// Pumps output for every session and handles the resulting events.
    fn pump(&mut self) {
        let report = self.sessions.pump();
        let osc52_mode = self.config.config().terminal.osc52;
        for text in report.clipboard_stores {
            if allow_osc52_clipboard_store(osc52_mode, &text) {
                let _ = self
                    .clipboard_writer
                    .set(ClipboardSelection::Clipboard, &text);
            }
        }
        // Drain and answer kitty `a=q` probes before writing VT parser replies (`DA1`,
        // `DSR`, `CPR`). Clients such as `ratatui-image` (`fist`) send the kitty query
        // followed by `CSI c` / `CSI 6 n` in one write and use the trailing `DA1`/`CPR`
        // reply as the end-of-probe sentinel; writing `DA1`/`CPR` first makes them miss
        // the `OK` answer and conclude the terminal has no kitty graphics support.
        self.intake_images();
        for (session, bytes) in report.replies {
            self.sessions.reply(session, &bytes);
        }
        for event in self.sessions.drain_events() {
            self.handle_session_event(event);
        }
        self.prune_closed_images();
        if report.bytes_processed > 0 || report.exits > 0 {
            for ui in self.windows.values_mut() {
                ui.window.request_redraw();
                // Output is what moves the cursor, so the candidate window follows it
                // here instead of on a poll.
                ui.sync_ime_area(&self.sessions, false);
            }
        }
    }

    /// Drops decoded pixel stores for sessions that have closed.
    fn prune_closed_images(&mut self) {
        // A closed session must not keep its decoded pixels alive. Session ids are
        // never reused, so a stale entry can never become live again. The map is
        // only walked when it holds something, which is never the case while the
        // option is off.
        if !self.images.is_empty() {
            let live: Vec<SessionId> = self.sessions.iter().map(|session| session.id).collect();
            self.images.retain(|id, _| live.contains(id));
        }
    }

    /// Drains the image sequences every session captured in the last pump.
    ///
    /// This is the only path from untrusted bytes to the GPU, so it is gated on
    /// `terminal.images`: with the option off the payloads are drained and dropped
    /// without being decoded. A refused payload is a dropped image, never a panic.
    fn intake_images(&mut self) {
        let enabled = self.config.config().terminal.images;
        // Answers to kitty queries are collected here and written after the loop, for
        // the same reason `pump` collects the PTY replies it finds: the writer is the
        // session manager's, which is the one component that already writes into a
        // child's process. Nothing else may open that path (S5.6).
        let mut replies: Vec<(SessionId, Vec<u8>)> = Vec::new();
        for session in self.sessions.iter_mut() {
            let pane = session.pane;
            let id = session.id;
            // The cell metrics of the pane decide how many cells an image covers;
            // a session whose window is already gone falls back to the defaults.
            let metrics = self
                .windows
                .values()
                .find(|ui| {
                    ui.panes.contains_key(&pane)
                        || ui
                            .floating
                            .as_ref()
                            .is_some_and(|floating| floating.owns_session(id))
                })
                .map(|ui| ui.metrics)
                .unwrap_or_default();
            let top_line = session.engine.line_range().0;
            let images = self
                .images
                .entry(id)
                .or_insert_with(|| SessionImages::new(id, top_line));
            let refused_before = images.dropped_replies();
            images.intake(&mut session.engine, metrics, enabled);
            // A program that asks more often than the queue accepts is answered only
            // the first few times; the rest are counted instead of queueing without
            // limit, and reported here rather than silently dropped (S5.6).
            let refused = images.dropped_replies() - refused_before;
            if refused > 0 {
                tracing::debug!(
                    session = ?id,
                    refused,
                    total = images.dropped_replies(),
                    "kitty query answers exceeded the reply queue and were dropped"
                );
            }
            // The queue is bounded by `intake` itself and every element is one whole
            // APC sequence, so they go out one per write and in stream order (S5.5).
            for reply in images.take_replies() {
                replies.push((id, reply));
            }
        }
        // `Session::write_urgent`, the same path `pump` uses for protocol replies: it
        // queues one `Input::Data` per answer and waits a bounded time for room, so a
        // full input queue costs a counted drop instead of a stalled event loop.
        for (id, reply) in replies {
            self.sessions.reply(id, &reply);
        }
    }

    fn handle_session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Output { session } => {
                let changed = self.sessions.get_mut(session).and_then(|session| {
                    session
                        .refresh_cwd()
                        .then(|| (session.pane, session.cwd.clone()))
                });
                if let Some((pane, cwd)) = changed {
                    self.sync_pane_cwd(pane, cwd);
                }
            }
            SessionEvent::Title { session, title } => {
                if let Some(session) = self.sessions.get_mut(session) {
                    session.title = title.clone();
                }
                self.refresh_titles();
            }
            SessionEvent::Notification {
                session,
                title,
                body,
            } => self.handle_notification(session, title, body),
            SessionEvent::Bell { session } => {
                let label = self
                    .sessions
                    .get_mut(session)
                    .map(|session| {
                        session.bell = true;
                        session
                            .title
                            .clone()
                            .or_else(|| session.label.clone())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                // Read live, so a configuration saved a moment ago decides this bell
                // without waiting for a restart.
                let mode = self.config.config().terminal.bell;
                match bell_action(mode, self.bell.available()) {
                    BellAction::Nothing => return,
                    // The speaker is rung on its own worker; a ring that cannot be
                    // queued falls through to the screen instead of being lost.
                    BellAction::Ring if self.bell.ring() => {
                        tracing::trace!(?session, "bell rung on the speaker");
                        return;
                    }
                    BellAction::Ring | BellAction::Flash => {}
                }
                if mode == BellMode::Audible {
                    tracing::debug!("no audible bell backend; answering the bell on screen");
                }
                // Visual: today's status message, plus the focused pane's border.
                let now = Instant::now();
                for ui in self.windows.values_mut() {
                    ui.status = Some((format!("bell: {label}"), now));
                    ui.window.request_redraw();
                }
                if let Some(window_id) = self.window_for_session(session) {
                    self.with_window(window_id, |ui| {
                        ui.bell_flash = Some(now + crate::ui::BELL_FLASH_DURATION);
                        ui.window.request_redraw();
                    });
                }
            }
            SessionEvent::ColorQuery { session, index } => {
                let theme = self.theme();
                let rgb = match index {
                    256 => theme.palette.foreground,
                    257 => theme.palette.background,
                    index => theme.palette.ansi_color(index as u8),
                };
                let bytes = astraterm_terminal::TerminalEngine::encode_color_reply(
                    index,
                    (rgb.r, rgb.g, rgb.b),
                );
                self.sessions.reply(session, &bytes);
            }
            SessionEvent::Exited { session, reason } => self.handle_exit(session, reason),
        }
    }

    /// Expires the bell flashes whose time is up, and says how long the next one runs.
    ///
    /// Returns the wait until the earliest flash still on screen, so the loop can wake
    /// up and repaint the pane without it. A flash that just expired owes a frame, and
    /// receives one here.
    fn expire_bell_flash(&mut self, now: Instant) -> Option<Duration> {
        let mut next: Option<Instant> = None;
        for ui in self.windows.values_mut() {
            let Some(until) = ui.bell_flash else { continue };
            if now >= until {
                ui.bell_flash = None;
                ui.window.request_redraw();
            } else if next.is_none_or(|next| until < next) {
                next = Some(until);
            }
        }
        next.map(|until| until.saturating_duration_since(now))
    }

    /// Turns one OSC 9 / OSC 777 request into a status message and, when the
    /// policy allows it, a window attention hint plus a desktop notification.
    ///
    /// The text comes from whatever runs in the terminal, including a remote host:
    /// it is sanitized here, before it reaches the status bar or `notify-send`, and
    /// it is never executed. The default policy only fires while the window showing
    /// the session does not have focus, so a program cannot interrupt the work in
    /// progress.
    fn handle_notification(&mut self, session: SessionId, title: Option<String>, body: String) {
        // Gate first: sanitising, painting every window and spawning a helper are
        // what turn a stream of OSC 9 sequences into a frozen UI.
        let now = Instant::now();
        if !notification_due(self.last_notification.get(&session), now) {
            return;
        }
        self.last_notification.insert(session, now);

        let label = self
            .sessions
            .get(session)
            .map(|session| {
                session
                    .title
                    .clone()
                    .or_else(|| session.label.clone())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let body = sanitize(&body, MAX_BODY_CHARS);
        let title = title
            .map(|title| sanitize(&title, MAX_TITLE_CHARS))
            .filter(|title| !title.is_empty());

        // The status line follows the bell: every window shows what happened, even
        // when the notification itself is suppressed.
        let status = if body.is_empty() {
            format!("notify: {label}")
        } else {
            format!("notify: {}", sanitize(&body, STATUS_NOTIFICATION_CHARS))
        };
        for ui in self.windows.values_mut() {
            ui.status = Some((status.clone(), Instant::now()));
            ui.window.request_redraw();
        }

        let window_id = self.window_for_session(session);
        let window_focused = window_id.is_some_and(|id| self.focused_windows.contains(&id));
        if !should_notify(self.config.config().notifications.on, window_focused) {
            return;
        }
        if let Some(ui) = window_id.and_then(|id| self.windows.get(&id)) {
            ui.window
                .request_user_attention(Some(UserAttentionType::Informational));
        }
        let title = title.unwrap_or_else(|| {
            if label.is_empty() {
                "AstraTerm".to_owned()
            } else {
                sanitize(&label, MAX_TITLE_CHARS)
            }
        });
        self.notifications.send(&title, &body);
    }

    /// Shows a transient notice in `window_id`, dropping an identical repeat
    /// inside [`FEEDBACK_MIN_INTERVAL`].
    ///
    /// Returns whether the notice was shown, so the caller only files a desktop
    /// notification for a notice that actually happened.
    fn show_feedback(&mut self, window_id: Option<WinitWindowId>, message: &str) -> bool {
        let now = Instant::now();
        if !feedback_due(self.last_feedback.as_ref(), message, now) {
            return false;
        }
        self.last_feedback = Some((message.to_owned(), now));
        if let Some(window_id) = window_id {
            self.with_window(window_id, |ui| ui.set_status(message));
        }
        true
    }

    /// Shows a save or reload notice and, under the `[notifications] on` policy,
    /// files one desktop notification when the window does not have focus.
    ///
    /// The status line is the in-app feedback; the desktop notification is for a
    /// window the user is not looking at, which is the usual case for a reload
    /// triggered by an external edit.
    fn announce_feedback(
        &mut self,
        window_id: Option<WinitWindowId>,
        title: &str,
        message: String,
    ) {
        if !self.show_feedback(window_id, &message) {
            return;
        }
        let window_focused = window_id.is_some_and(|id| self.focused_windows.contains(&id));
        if !should_notify(self.config.config().notifications.on, window_focused) {
            return;
        }
        if let Some(ui) = window_id.and_then(|id| self.windows.get(&id)) {
            ui.window
                .request_user_attention(Some(UserAttentionType::Informational));
        }
        self.notifications.send(title, &message);
    }

    /// Shows a settings-panel message in the panel footer and announces it.
    ///
    /// The footer keeps the text for as long as the panel is open, while the
    /// status line expires; a failed save keeps both.
    fn panel_feedback(&mut self, window_id: WinitWindowId, message: String) {
        self.with_window(window_id, |ui| {
            if let Overlay::Settings(panel) = &mut ui.overlay {
                panel.set_message(message.clone());
            }
        });
        self.announce_feedback(Some(window_id), "AstraTerm", message);
    }

    /// First window whose panes are bound to `session`, if any.
    fn window_for_session(&self, session: SessionId) -> Option<WinitWindowId> {
        self.windows
            .iter()
            .find(|(_, ui)| ui.session_bindings.values().any(|bound| *bound == session))
            .map(|(id, _)| *id)
    }

    fn handle_exit(&mut self, session_id: SessionId, reason: ExitReason) {
        let close_pane = self.config.config().workspace.close_pane_when_shell_exits;
        let Some(pane) = self.sessions.get(session_id).map(|session| session.pane) else {
            return;
        };
        let description = reason.describe();

        // The floating terminal is outside the split tree, so its exit cannot be
        // planned as a mosaic pane close: the exited pane leaves the float's own
        // layout, and the last one destroys the float so the next toggle opens a
        // fresh shell.
        let floating_window = self
            .windows
            .iter()
            .find(|(_, ui)| {
                ui.floating
                    .as_ref()
                    .is_some_and(|floating| floating.owns_session(session_id))
            })
            .map(|(window_id, _)| *window_id);
        if let Some(window_id) = floating_window {
            self.close_floating_pane(window_id, pane);
            self.with_window(window_id, |ui| {
                ui.set_status(format!("floating session {description}"));
            });
            return;
        }

        if close_pane {
            let mut changed = Vec::new();
            let mut kept_open = false;
            let mut remove_session = false;
            for window_id in self.windows.keys().copied().collect::<Vec<_>>() {
                let plan = self
                    .windows
                    .get(&window_id)
                    .map(|ui| plan_exit_cleanup(&ui.workspace, pane));
                match plan {
                    Some(ExitCleanup::ClosePane(pane)) => {
                        let closed = self
                            .with_window(window_id, |ui| {
                                let closed = ui
                                    .workspace
                                    .active_tab_mut()
                                    .map(|tab| tab.close_pane(pane))
                                    .unwrap_or(false);
                                if closed {
                                    ui.panes.remove(&pane);
                                    ui.session_bindings.remove(&pane);
                                    ui.searches.remove(&pane);
                                    ui.window.request_redraw();
                                }
                                closed
                            })
                            .unwrap_or(false);
                        if closed {
                            changed.push(window_id);
                            remove_session = true;
                        }
                    }
                    Some(ExitCleanup::CloseTab(tab)) => {
                        let closed = self
                            .with_window(window_id, |ui| {
                                let panes = ui
                                    .workspace
                                    .tab(tab)
                                    .map(|tab| tab.panes())
                                    .unwrap_or_default();
                                let closed = ui.workspace.close_tab(tab);
                                if closed {
                                    for pane in panes {
                                        ui.panes.remove(&pane);
                                        ui.session_bindings.remove(&pane);
                                        ui.searches.remove(&pane);
                                    }
                                    ui.window.request_redraw();
                                }
                                closed
                            })
                            .unwrap_or(false);
                        if closed {
                            changed.push(window_id);
                            remove_session = true;
                        }
                    }
                    Some(ExitCleanup::KeepOpen) | None => {
                        // The last pane of the last tab keeps its session and metadata so
                        // the final screen stays readable; nothing is stripped.
                        kept_open = true;
                    }
                }
            }
            for window_id in changed {
                self.sync_sizes(window_id);
                self.with_window(window_id, |ui| {
                    ui.status = Some((format!("session {description}"), Instant::now()));
                });
            }
            if kept_open {
                for ui in self.windows.values_mut() {
                    if ui.panes.contains_key(&pane) {
                        ui.status = Some((
                            format!("session {description} — close the tab to dismiss"),
                            Instant::now(),
                        ));
                        ui.window.request_redraw();
                    }
                }
            }
            if remove_session {
                self.sessions.close(session_id);
            }
            self.persist_workspace();
        }
    }

    fn refresh_titles(&mut self) {
        let titles: Vec<(WinitWindowId, String)> = self
            .windows
            .values()
            .filter_map(|ui| {
                let pane = ui.focused_pane()?;
                let session = self.sessions.for_pane(pane)?;
                let label = session
                    .title
                    .clone()
                    .or_else(|| session.label.clone())
                    .unwrap_or_else(|| "AstraTerm".to_owned());
                Some((ui.window.id(), format!("{label} — AstraTerm")))
            })
            .collect();
        for (window_id, title) in titles {
            if let Some(ui) = self.windows.get(&window_id) {
                ui.window.set_title(&title);
            }
        }
    }

    /// Pushes the grid size of every visible pane to its PTY.
    ///
    /// The floating terminal's panes see their own sizes: the rectangles its own split
    /// tree lays out inside `float_rect`, never the size of the window (S7). A hidden
    /// floating terminal is not resized at all, so hiding it never reflows its
    /// buffers.
    fn sync_sizes(&mut self, window_id: WinitWindowId) {
        let Some((sizes, cell)) = self.windows.get(&window_id).map(|ui| {
            let sizes: Vec<(PaneId, (u16, u16))> = ui
                .pane_rects()
                .into_iter()
                .chain(ui.floating_pane_rects())
                .map(|(pane, rect)| (pane, ui.grid_size(rect)))
                .collect();
            let cell = (
                ui.metrics.width.round().max(1.0) as u16,
                ui.metrics.height.max(1) as u16,
            );
            (sizes, cell)
        }) else {
            return;
        };
        let mut resized = false;
        let mut resized_grids: Vec<(SessionId, (i32, i32))> = Vec::new();
        // The engine matching the grid is not evidence that the child's winsize does,
        // so a session whose PTY never took the last winsize is retried here (S5).
        for (pane, (cols, rows)) in sizes {
            if let Some(session) = self.sessions.for_pane_mut(pane)
                && (session.engine.size() != (cols, rows) || !session.pty_matches(cols, rows))
            {
                session.resize(cols, rows, cell.0, cell.1);
                resized_grids.push((session.id, session.engine.line_range()));
                resized = true;
            }
        }
        // A resize reflows the buffer and an image anchor is a bare line number, so
        // the anchors the new grid kept are kept with it, off screen or not: the
        // drawing path already culls what the view does not show, and scrolling back
        // brings the image along (S5.1). Only the anchors whose line the reflow
        // removed go, and that is counted on the session (S5.2).
        for (session, range) in resized_grids {
            if let Some(images) = self.images.get_mut(&session) {
                let dropped = images.drop_evicted(range);
                if dropped > 0 {
                    tracing::debug!(
                        session = ?session,
                        dropped,
                        total = images.dropped_anchors(),
                        lines = ?range,
                        "resize removed image anchors whose buffer line is gone"
                    );
                }
            }
        }
        if resized && let Some(ui) = self.windows.get(&window_id) {
            ui.window.request_redraw();
        }
        // Every caller got here because the rectangles the terminal is painted in
        // changed, and the IME candidate window follows one of those cells, so it is
        // refreshed from the same call instead of from each site.
        self.sync_ime_area(window_id);
    }

    fn sync_all_sizes(&mut self) {
        for id in self.windows.keys().copied().collect::<Vec<_>>() {
            self.sync_sizes(id);
        }
    }

    /// Pushes the rectangle the input method's candidate window follows, when it moved.
    fn sync_ime_area(&mut self, window_id: WinitWindowId) {
        self.update_ime_area(window_id, false);
    }

    /// Pushes it even when it did not move.
    ///
    /// The platform forgets the caret at the start of every input-method session, and a
    /// preedit re-anchors the candidate window, so those two moments re-send it.
    fn resend_ime_area(&mut self, window_id: WinitWindowId) {
        self.update_ime_area(window_id, true);
    }

    fn update_ime_area(&mut self, window_id: WinitWindowId, force: bool) {
        if let Some(ui) = self.windows.get_mut(&window_id) {
            ui.sync_ime_area(&self.sessions, force);
        }
    }

    /// Runs `f` with mutable access to one window, without holding the borrow while
    /// other subsystems are touched.
    fn with_window<R>(
        &mut self,
        window_id: WinitWindowId,
        f: impl FnOnce(&mut WindowUi) -> R,
    ) -> Option<R> {
        self.windows.get_mut(&window_id).map(f)
    }

    fn active_context(&self) -> Option<(WinitWindowId, Option<PaneId>, TabId)> {
        let window_id = self.focused?;
        let ui = self.windows.get(&window_id)?;
        Some((window_id, ui.focused_pane(), ui.driven_tab_id()))
    }

    fn floating_is_visible(&self, window_id: WinitWindowId) -> bool {
        self.windows
            .get(&window_id)
            .is_some_and(|ui| split_lands_in_floating(ui.floating.as_ref()))
    }

    // --- Commands ------------------------------------------------------------

    /// Dispatches one application command.
    pub fn dispatch(&mut self, event_loop: &ActiveEventLoop, command: AppCommand) {
        let Some((window_id, focused_pane, active_tab)) = self.active_context() else {
            return;
        };

        match command {
            AppCommand::Quit => self.request_quit(event_loop, PendingAction::Quit),
            AppCommand::CloseWindow { .. } => self.request_close_window(event_loop, window_id),
            AppCommand::NewWindow { profile } => {
                if let Err(error) = self.create_window_with_profile(event_loop, None, profile) {
                    tracing::error!(error = %error, "could not open a new window");
                }
            }
            AppCommand::NewTab { profile } => {
                let result = if self.floating_is_visible(window_id) {
                    self.open_floating_tab(window_id, profile)
                } else {
                    self.open_tab(window_id, profile)
                };
                if let Err(error) = result {
                    tracing::error!(error = %error, "could not create a tab");
                }
            }
            AppCommand::CloseTab { .. } => {
                if self.floating_is_visible(window_id) {
                    self.close_floating_tab(window_id, active_tab);
                } else {
                    self.request_close_tab(window_id, active_tab);
                }
            }
            AppCommand::ClosePane { .. } => {
                if let Some(pane) = focused_pane {
                    // The floating terminal is not in the split tree, so closing one of
                    // its panes closes it inside the float, and closing the last one
                    // destroys the float and its sessions (S7).
                    let floats = self
                        .windows
                        .get(&window_id)
                        .is_some_and(|ui| closes_floating(ui.floating.as_ref(), pane));
                    if floats {
                        self.close_floating_pane(window_id, pane);
                    } else {
                        self.request_close_pane(window_id, pane);
                    }
                }
            }
            AppCommand::SplitPane { axis, .. } => {
                tracing::debug!(?axis, ?focused_pane, "split requested");
                // A visible floating terminal owns the keys, so the split lands inside
                // it and the mosaic keeps its panes; otherwise a new pane joins the
                // mosaic (S7).
                let floats = self
                    .windows
                    .get(&window_id)
                    .is_some_and(|ui| split_lands_in_floating(ui.floating.as_ref()));
                let result = if floats {
                    self.split_floating(window_id, axis)
                } else {
                    match self
                        .windows
                        .get(&window_id)
                        .and_then(WindowUi::mosaic_pane)
                        .or(focused_pane)
                    {
                        Some(pane) => self.split_pane(window_id, pane, axis),
                        None => {
                            tracing::debug!("no focused pane to split");
                            Ok(())
                        }
                    }
                };
                if let Err(error) = result {
                    tracing::error!(error = %error, "could not split the pane");
                }
            }
            AppCommand::FocusPane { pane } => {
                // The focus follows the layout that holds the pane: a floating pane
                // focuses inside the float and a mosaic pane inside its tab, so the
                // keyboard keeps reaching the pane that was asked for (S7).
                let focused = self
                    .with_window(window_id, |ui| ui.focus_pane(pane))
                    .unwrap_or(false);
                if focused {
                    self.sync_search_to_focus(window_id);
                    self.with_window(window_id, |ui| ui.window.request_redraw());
                }
            }
            AppCommand::FocusDirection { direction } => {
                // While the float is visible it owns the keys, so the focus moves
                // between its panes and stops at its edge instead of reaching the
                // mosaic behind it (S7).
                self.with_window(window_id, |ui| {
                    ui.focus_direction(direction);
                    ui.window.request_redraw();
                });
                self.sync_search_to_focus(window_id);
            }
            AppCommand::NextTab => {
                if self.floating_is_visible(window_id) {
                    self.with_window(window_id, |ui| {
                        if let Some(floating) = ui.floating.as_mut() {
                            floating.next_tab();
                        }
                    });
                } else {
                    self.with_window(window_id, |ui| ui.workspace.next_tab());
                }
                self.after_tab_change(window_id);
            }
            AppCommand::PreviousTab => {
                if self.floating_is_visible(window_id) {
                    self.with_window(window_id, |ui| {
                        if let Some(floating) = ui.floating.as_mut() {
                            floating.previous_tab();
                        }
                    });
                } else {
                    self.with_window(window_id, |ui| ui.workspace.previous_tab());
                }
                self.after_tab_change(window_id);
            }
            AppCommand::SelectTab { index } => {
                if self.floating_is_visible(window_id) {
                    self.with_window(window_id, |ui| {
                        if let Some(floating) = ui.floating.as_mut() {
                            floating.select_index(index);
                        }
                    });
                } else {
                    self.with_window(window_id, |ui| ui.workspace.select_index(index));
                }
                self.after_tab_change(window_id);
            }
            AppCommand::MoveTab { from, to } => {
                let floats = self.floating_is_visible(window_id);
                self.with_window(window_id, |ui| {
                    if floats {
                        if let Some(floating) = ui.floating.as_mut() {
                            floating.move_tab(from, to);
                        }
                    } else {
                        ui.workspace.move_tab(from, to);
                    }
                    ui.window.request_redraw();
                });
                if !floats {
                    self.persist_workspace();
                }
            }
            AppCommand::RenameTab { tab, title } => {
                // An empty title means "ask the user"; a non-empty one is a direct set.
                if title.is_empty() {
                    let current = self
                        .windows
                        .get(&window_id)
                        .and_then(|ui| ui.tab(tab))
                        .map(|tab| tab.title.clone())
                        .unwrap_or_default();
                    self.with_window(window_id, |ui| {
                        ui.overlay = Overlay::Rename(RenameOverlay::new(tab, &current));
                        ui.window.request_redraw();
                    });
                } else {
                    let is_mosaic = self
                        .with_window(window_id, |ui| {
                            if let Some(target) = ui.tab_mut(tab) {
                                target.title = title;
                            }
                            ui.window.request_redraw();
                            ui.workspace.tab(tab).is_some()
                        })
                        .unwrap_or(false);
                    if is_mosaic {
                        self.persist_workspace();
                    }
                }
            }
            AppCommand::MoveTabRelative { delta } => {
                let floats = self.floating_is_visible(window_id);
                let moved = self
                    .with_window(window_id, |ui| {
                        let (active, count) = if floats {
                            let Some(floating) = ui.floating.as_ref() else {
                                return false;
                            };
                            (floating.active_index(), floating.tab_count())
                        } else {
                            (ui.workspace.active_index(), ui.workspace.tabs.len())
                        };
                        let Some(from) = active else {
                            return false;
                        };
                        let to = (from as i32 + delta).clamp(0, count as i32 - 1) as usize;
                        if floats {
                            ui.floating
                                .as_mut()
                                .is_some_and(|floating| floating.move_tab(from, to))
                        } else {
                            ui.workspace.move_tab(from, to)
                        }
                    })
                    .unwrap_or(false);
                if moved {
                    self.with_window(window_id, |ui| ui.window.request_redraw());
                    if !floats {
                        self.persist_workspace();
                    }
                }
            }
            AppCommand::ResizeDivider {
                axis,
                delta_percent,
            } => {
                let split = self.focused_split(window_id, axis);
                if let Some(split) = split {
                    self.with_window(window_id, |ui| {
                        if let Some(tab) = ui.driven_tab_mut() {
                            tab.root.adjust_ratio(split, delta_percent as f32 / 100.0);
                        }
                    });
                    self.sync_sizes(window_id);
                    self.with_window(window_id, |ui| ui.window.request_redraw());
                }
            }
            AppCommand::EqualizeSplits => {
                self.with_window(window_id, |ui| {
                    if let Some(tab) = ui.driven_tab_mut() {
                        tab.root.equalize();
                    }
                });
                self.sync_sizes(window_id);
                self.with_window(window_id, |ui| ui.window.request_redraw());
            }
            AppCommand::ToggleZoom => {
                self.with_window(window_id, |ui| {
                    if let Some(tab) = ui.driven_tab_mut() {
                        tab.toggle_zoom();
                    }
                });
                self.sync_sizes(window_id);
                self.with_window(window_id, |ui| ui.window.request_redraw());
            }
            AppCommand::CopySelection => self.copy_selection(window_id),
            AppCommand::Paste => self.paste(window_id, EXPLICIT_CLIPBOARD),
            AppCommand::Search { .. } => {
                let saved = self
                    .windows
                    .get(&window_id)
                    .and_then(|ui| {
                        let pane = ui.focused_pane()?;
                        Some(ui.searches.get(&pane).cloned().unwrap_or_default())
                    })
                    .unwrap_or_default();
                let query = saved.query.clone();
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::Search(saved);
                    ui.window.request_redraw();
                });
                if !query.is_empty() {
                    self.refresh_highlights(window_id, &query);
                }
            }
            AppCommand::SearchNext => self.step_search(window_id, true),
            AppCommand::SearchPrevious => self.step_search(window_id, false),
            AppCommand::CloseSearch => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::None;
                    ui.window.request_redraw();
                });
            }
            AppCommand::ScrollLines { delta } => {
                if let Some(pane) = focused_pane
                    && let Some(session) = self.sessions.for_pane_mut(pane)
                {
                    let rows = session.engine.size().1 as i32;
                    let delta = match delta {
                        i32::MAX => rows,
                        i32::MIN => -rows,
                        other => other,
                    };
                    session.engine.scroll_display(delta);
                }
                self.with_window(window_id, |ui| ui.window.request_redraw());
            }
            AppCommand::ScrollToBottom => {
                if let Some(pane) = focused_pane
                    && let Some(session) = self.sessions.for_pane_mut(pane)
                {
                    session.engine.scroll_to(true);
                }
                self.with_window(window_id, |ui| ui.window.request_redraw());
            }
            AppCommand::JumpToPrompt { forward } => {
                if let Some(pane) = focused_pane {
                    self.jump_to_prompt(window_id, pane, forward);
                }
            }
            AppCommand::IncreaseFontSize => self.change_font_size(FONT_SIZE_STEP),
            AppCommand::DecreaseFontSize => self.change_font_size(-FONT_SIZE_STEP),
            AppCommand::ResetFontSize => {
                self.font_size_override = None;
                self.apply_config();
                self.persist_preferences();
            }
            AppCommand::OpenSettings => self.open_settings(window_id),
            AppCommand::ReloadConfig => self.reload_config(),
            AppCommand::ToggleStatusBar => {
                let value = !self.config.config().appearance.show_status_bar;
                if let Err(error) = self.config.update(|config| {
                    config.appearance.show_status_bar = value;
                }) {
                    tracing::warn!(error = %error, "could not persist the status bar setting");
                }
                self.apply_config();
            }
            AppCommand::ToggleFloating => self.toggle_floating(window_id),
            AppCommand::ConfirmClose => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::None;
                    ui.window.request_redraw();
                });
            }
            AppCommand::SendLiteralNext => {
                self.literal_next = true;
                self.with_window(window_id, |ui| {
                    ui.set_status("next key goes to the terminal");
                });
            }
            AppCommand::SwapPane { forward } => self.swap_pane(window_id, forward),
            AppCommand::MovePaneToNewTab => self.move_pane_to_new_tab(window_id),
            AppCommand::TogglePaneFloating => self.toggle_pane_floating(window_id),
            AppCommand::ToggleBroadcast => self.toggle_broadcast(window_id),
            AppCommand::OpenCommandPalette => self.open_command_palette(window_id),
            AppCommand::EnterCopyMode => self.enter_copy_mode(window_id),
            AppCommand::OpenQuickHints => self.open_quick_hints(window_id),
            AppCommand::OpenKeyboardShortcuts => self.open_keyboard_shortcuts(window_id),
            AppCommand::CopyLastOutput => self.copy_last_output(window_id),
            AppCommand::EditScrollback => self.edit_scrollback(window_id),
            AppCommand::OpenWorkspaces => self.open_workspaces_overlay(window_id),
        }

        // Any command can move the focus, the cursor, the split rectangles or the cell
        // metrics the candidate window follows; doing it once here keeps every arm from
        // having to remember it. It is a no-op when nothing moved.
        self.sync_ime_area(window_id);
    }

    /// Scrolls the focused pane's viewport to the previous or the next prompt (S1).
    ///
    /// The marks come from the engine, which drops the ones whose rows the buffer no
    /// longer has, so a row this reads is always a row the buffer still holds. With no
    /// marks — a program that never sends `OSC 133` — the jump does nothing and says
    /// nothing, which is the whole of the pre-shell-integration behaviour.
    fn jump_to_prompt(&mut self, window_id: WinitWindowId, pane: PaneId, forward: bool) {
        let Some(session) = self.sessions.for_pane_mut(pane) else {
            return;
        };
        let (_, rows) = session.engine.size();
        let offset = session.engine.display_offset();
        let Some(target) =
            crate::prompt::jump_offset(session.engine.semantic_marks(), offset, rows, forward)
        else {
            return;
        };
        // The jump is a scroll like any other, so it moves the viewport the same way a
        // wheel or a page key does and lands inside the scrollback the engine keeps.
        let delta = target as i64 - offset as i64;
        if delta != 0 {
            session
                .engine
                .scroll_display(delta.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        }
        // `dispatch` refreshes the candidate window's rectangle after every command, so
        // the jump only has to ask for the frame.
        self.with_window(window_id, |ui| ui.window.request_redraw());
    }

    /// Divider the resize shortcuts act on, in the layout the keyboard drives.
    fn swap_pane(&mut self, window_id: WinitWindowId, forward: bool) {
        let floats = self.floating_is_visible(window_id);
        let swapped = self
            .with_window(window_id, |ui| {
                let ok = ui
                    .driven_tab_mut()
                    .is_some_and(|tab| tab.swap_focused(forward));
                if ok {
                    ui.window.request_redraw();
                }
                ok
            })
            .unwrap_or(false);
        if swapped {
            self.sync_sizes(window_id);
            if !floats {
                self.persist_workspace();
            }
            self.refresh_titles();
        }
    }

    fn move_pane_to_new_tab(&mut self, window_id: WinitWindowId) {
        enum Outcome {
            Moved(String),
            Status(&'static str),
        }
        let outcome = self.with_window(window_id, |ui| {
            let Some(pane) = ui.focused_pane() else {
                return Outcome::Status("no focused pane");
            };
            if split_lands_in_floating(ui.floating.as_ref()) {
                let old_tab = ui.driven_tab_id();
                let Some((_, now_empty)) = ui
                    .floating
                    .as_mut()
                    .and_then(|floating| floating.detach_pane(pane))
                else {
                    return Outcome::Status("could not detach floating pane");
                };
                if now_empty {
                    ui.floating = None;
                    ui.broadcast_tabs.remove(&old_tab);
                } else if let Some(floating) = ui.floating.as_mut() {
                    if floating.tab(old_tab).is_none() {
                        ui.broadcast_tabs.remove(&old_tab);
                    }
                    floating.set_visible(false);
                }
                ui.workspace.add_tab(Tab::new(String::new(), pane));
                ui.window.request_redraw();
                return Outcome::Moved("moved pane to new tab".to_owned());
            }

            let Some(tab) = ui.workspace.active_tab_mut() else {
                return Outcome::Status("no active tab");
            };
            if tab.pane_count() <= 1 {
                return Outcome::Status("pane is already in its own tab");
            }
            if !tab.close_pane(pane) {
                return Outcome::Status("could not detach pane from tab");
            }
            ui.workspace.add_tab(Tab::new(String::new(), pane));
            ui.window.request_redraw();
            Outcome::Moved("moved pane to new tab".to_owned())
        });
        match outcome {
            Some(Outcome::Moved(message)) => {
                self.after_tab_change(window_id);
                self.persist_workspace();
                self.with_window(window_id, |ui| ui.set_status(message));
            }
            Some(Outcome::Status(message)) => {
                self.with_window(window_id, |ui| ui.set_status(message));
            }
            None => {}
        }
    }

    fn toggle_pane_floating(&mut self, window_id: WinitWindowId) {
        enum Outcome {
            Moved(String),
            Status(&'static str),
        }
        let outcome = self.with_window(window_id, |ui| {
            let Some(pane) = ui.focused_pane() else {
                return Outcome::Status("no focused pane");
            };
            if split_lands_in_floating(ui.floating.as_ref()) {
                let old_tab = ui.driven_tab_id();
                let Some((_, now_empty)) = ui
                    .floating
                    .as_mut()
                    .and_then(|floating| floating.detach_pane(pane))
                else {
                    return Outcome::Status("could not detach floating pane");
                };
                if now_empty {
                    ui.floating = None;
                    ui.broadcast_tabs.remove(&old_tab);
                } else if let Some(floating) = ui.floating.as_mut() {
                    if floating.tab(old_tab).is_none() {
                        ui.broadcast_tabs.remove(&old_tab);
                    }
                    floating.set_visible(false);
                }
                let attached = ui
                    .workspace
                    .active_tab_mut()
                    .and_then(|tab| tab.split_focused(SplitAxis::Vertical, pane))
                    .is_some();
                if !attached {
                    ui.workspace.add_tab(Tab::new(String::new(), pane));
                }
                ui.window.request_redraw();
                return Outcome::Moved("moved pane to workspace".to_owned());
            }

            if ui.workspace.pane_count() <= 1 {
                return Outcome::Status("cannot float the only mosaic pane");
            }
            let Some(session_id) = ui.session_bindings.get(&pane).copied() else {
                return Outcome::Status("pane has no active session");
            };
            let tab_id = ui.workspace.active_tab;
            let detached_from_tab = ui
                .workspace
                .active_tab_mut()
                .is_some_and(|tab| tab.close_pane(pane));
            if !detached_from_tab {
                if !ui.workspace.close_tab(tab_id) {
                    return Outcome::Status("cannot detach the last tab");
                }
                ui.broadcast_tabs.remove(&tab_id);
            }
            if let Some(floating) = ui.floating.as_mut() {
                floating.add_tab(pane, session_id);
                floating.set_visible(true);
            } else {
                ui.floating = Some(Floating::new(pane, session_id));
            }
            ui.window.request_redraw();
            Outcome::Moved("moved pane to floating terminal".to_owned())
        });
        match outcome {
            Some(Outcome::Moved(message)) => {
                self.after_tab_change(window_id);
                self.persist_workspace();
                self.with_window(window_id, |ui| ui.set_status(message));
            }
            Some(Outcome::Status(message)) => {
                self.with_window(window_id, |ui| ui.set_status(message));
            }
            None => {}
        }
    }

    fn toggle_broadcast(&mut self, window_id: WinitWindowId) {
        self.with_window(window_id, |ui| {
            let tab_id = ui.driven_tab_id();
            let pane_count = ui.driven_tab().map_or(0, Tab::pane_count);
            if ui.broadcast_tabs.remove(&tab_id) {
                ui.set_status("broadcast disabled");
            } else {
                ui.broadcast_tabs.insert(tab_id);
                ui.set_status(format!("broadcast enabled ({pane_count} pane(s))"));
            }
        });
    }

    /// Divider the resize shortcuts act on, in the layout the keyboard drives.
    fn focused_split(
        &self,
        window_id: WinitWindowId,
        axis: SplitAxis,
    ) -> Option<astraterm_workspace::tree::SplitId> {
        let ui = self.windows.get(&window_id)?;
        let tab = ui.driven_tab()?;
        // The dividers live in the rectangle their layout was computed in: the
        // floating box for the float, the terminal area otherwise.
        let rect = if split_lands_in_floating(ui.floating.as_ref()) {
            ui.floating_content_rect()?
        } else {
            ui.terminal_rect()
        };
        let dividers = tab.dividers(rect, ui.layout);
        let pane = ui.focused_pane();
        let matching: Vec<_> = dividers
            .into_iter()
            .filter(|(_, divider_axis, _)| *divider_axis == axis)
            .collect();
        // Prefer a divider that touches the focused pane, otherwise use the first.
        matching
            .iter()
            .find(|(_, _, divider)| {
                pane.and_then(|pane| tab.pane_rect(pane, rect, ui.layout))
                    .map(|pane_rect| {
                        (pane_rect.bottom() - divider.y).abs() <= 2
                            || (pane_rect.y - divider.y).abs() <= 2
                            || (pane_rect.right() - divider.x).abs() <= 2
                            || (pane_rect.x - divider.x).abs() <= 2
                    })
                    .unwrap_or(false)
            })
            .or_else(|| matching.first())
            .map(|(split, _, _)| *split)
    }

    fn after_tab_change(&mut self, window_id: WinitWindowId) {
        self.sync_sizes(window_id);
        self.sync_search_to_focus(window_id);
        self.with_window(window_id, |ui| ui.window.request_redraw());
        self.sync_ime_area(window_id);
        self.refresh_titles();
    }

    /// Loads the newly focused pane's saved search state when the search bar is open.
    fn sync_search_to_focus(&mut self, window_id: WinitWindowId) {
        let next = self.windows.get(&window_id).and_then(|ui| {
            if !matches!(ui.overlay, Overlay::Search(_)) {
                return None;
            }
            let pane = ui.focused_pane()?;
            Some(ui.searches.get(&pane).cloned().unwrap_or_default())
        });
        let Some(saved) = next else { return };
        let query = saved.query.clone();
        self.with_window(window_id, |ui| {
            ui.overlay = Overlay::Search(saved);
            ui.window.request_redraw();
        });
        if !query.is_empty() {
            self.refresh_highlights(window_id, &query);
        }
    }

    fn step_search(&mut self, window_id: WinitWindowId, forward: bool) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let (is_overlay_open, mut overlay) = match self.windows.get(&window_id) {
            Some(ui) => match &ui.overlay {
                Overlay::Search(search) => (true, search.clone()),
                Overlay::None => {
                    let Some(saved) = ui.searches.get(&pane).cloned() else {
                        return;
                    };
                    if saved.query.is_empty() {
                        return;
                    }
                    (false, saved)
                }
                _ => return,
            },
            None => return,
        };
        if overlay.hits.is_empty()
            && !overlay.query.is_empty()
            && overlay.regex_error.is_none()
            && let Some(session) = self.sessions.for_pane(pane)
        {
            match astraterm_terminal::search::find_all(
                &session.engine,
                &overlay.query,
                overlay.case_sensitive,
                overlay.regex,
            ) {
                Ok(hits) => overlay.hits = hits,
                Err(error) => {
                    overlay.regex_error = Some(error);
                    return;
                }
            }
        }
        if overlay.hits.is_empty() {
            return;
        }
        let count = overlay.hits.len();
        overlay.current = if forward {
            (overlay.current + 1) % count
        } else {
            (overlay.current + count - 1) % count
        };
        let line = overlay.hits[overlay.current].line;
        if let Some(session) = self.sessions.for_pane_mut(pane) {
            let rows = session.engine.size().1 as i32;
            let offset = session.engine.display_offset() as i32;
            let (top, _) = session.engine.line_range();
            let max_offset = (-top).max(0);
            let desired = (rows / 2 - line).clamp(0, max_offset);
            let delta = desired - offset;
            if delta != 0 {
                session.engine.scroll_display(delta);
            }
        }
        self.with_window(window_id, |ui| {
            ui.searches.insert(pane, overlay.clone());
            if is_overlay_open {
                ui.overlay = Overlay::Search(overlay);
            }
            ui.window.request_redraw();
        });
    }

    /// Updates the cached directory on `pane` and requests a redraw when it changed.
    fn sync_pane_cwd(&mut self, pane: PaneId, cwd: Option<PathBuf>) -> bool {
        for ui in self.windows.values_mut() {
            if let Some(meta) = ui.panes.get_mut(&pane) {
                if meta.cwd != cwd {
                    meta.cwd = cwd;
                    ui.window.request_redraw();
                    return true;
                }
                return false;
            }
        }
        false
    }

    /// Live working directory of `pane`, falling back to the directory recorded
    /// when the pane was created.
    ///
    /// `Session::cwd` is refreshed from `/proc/<pid>/cwd`, while `Pane::cwd` mirrors
    /// it for tab labels and persistence: forcing an immediate refresh here guarantees
    /// a newly opened tab or split sees the latest `cd` even inside the throttle window.
    fn parent_live_cwd(
        &mut self,
        pane: Option<PaneId>,
        recorded: Option<PathBuf>,
    ) -> Option<PathBuf> {
        let refreshed = pane.and_then(|pane_id| {
            let session = self.sessions.for_pane_mut(pane_id)?;
            let changed = session.refresh_cwd_now();
            Some((pane_id, changed, session.cwd.clone()))
        });
        let live = if let Some((pane_id, changed, cwd)) = refreshed {
            if changed {
                self.sync_pane_cwd(pane_id, cwd.clone());
            }
            cwd
        } else {
            None
        };
        parent_directory(recorded, live)
    }

    fn open_tab(
        &mut self,
        window_id: WinitWindowId,
        profile: Option<ProfileId>,
    ) -> anyhow::Result<()> {
        self.open_tab_with_options(window_id, profile, None, None, Vec::new())
    }

    fn open_tab_with_options(
        &mut self,
        window_id: WinitWindowId,
        profile: Option<ProfileId>,
        cwd_override: Option<PathBuf>,
        title_override: Option<String>,
        command_override: Vec<String>,
    ) -> anyhow::Result<()> {
        let config = self.config.config().clone();
        let Some((cols, rows, cell, parent, recorded_cwd)) =
            self.windows.get(&window_id).map(|ui| {
                let (cols, rows) = ui.grid_size(ui.terminal_rect());
                // The parent is the active tab's pane, not the pane that owns the
                // keyboard: while the floating terminal is visible the keyboard is the
                // float's and its directory must not leak into a mosaic tab (S6).
                let parent = ui.mosaic_pane();
                let recorded_cwd = parent
                    .and_then(|pane| ui.panes.get(&pane))
                    .and_then(|meta| meta.cwd.clone());
                (
                    cols,
                    rows,
                    (
                        ui.metrics.width.round().max(1.0) as u16,
                        ui.metrics.height.max(1) as u16,
                    ),
                    parent,
                    recorded_cwd,
                )
            })
        else {
            return Ok(());
        };

        // A new tab starts where the active tab's focused pane is now, not where that
        // pane was created (S3, S4, S6), unless the caller specified an explicit directory.
        let initial_cwd = cwd_override.or_else(|| self.parent_live_cwd(parent, recorded_cwd));
        let profile_ref =
            profile.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
        let mut spec = astraterm_session::session_spec_inheriting(
            &config,
            profile_ref,
            profile,
            initial_cwd,
            cols,
            rows,
            cell,
        );
        if !command_override.is_empty() {
            spec.pty.program = command_override[0].clone();
            spec.pty.args = command_override[1..].to_vec();
        }
        let pane = PaneId::next();
        let session = self.sessions.create(pane, &spec, cols, rows)?;

        let mut meta = Pane::new(pane);
        meta.profile = profile;
        meta.cwd = spec.pty.cwd.clone();
        if let Some(title) = &title_override {
            meta.title = title.clone();
        } else if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        self.with_window(window_id, |ui| {
            ui.workspace
                .add_tab(Tab::new(title_override.unwrap_or_default(), pane));
            ui.panes.insert(pane, meta);
            ui.session_bindings.insert(pane, session);
            ui.window.request_redraw();
        });
        self.sync_sizes(window_id);
        self.persist_workspace();
        self.refresh_titles();
        Ok(())
    }

    fn split_pane(
        &mut self,
        window_id: WinitWindowId,
        pane: PaneId,
        axis: SplitAxis,
    ) -> anyhow::Result<()> {
        self.split_pane_with_options(window_id, pane, axis, None, Vec::new())
    }

    fn split_pane_with_options(
        &mut self,
        window_id: WinitWindowId,
        pane: PaneId,
        axis: SplitAxis,
        cwd_override: Option<PathBuf>,
        command_override: Vec<String>,
    ) -> anyhow::Result<()> {
        let config = self.config.config().clone();
        let Some((cols, rows, cell, recorded_cwd, profile_id)) =
            self.windows.get(&window_id).map(|ui| {
                let (cols, rows) = ui.grid_size(ui.terminal_rect());
                let recorded_cwd = ui.panes.get(&pane).and_then(|meta| meta.cwd.clone());
                let profile_id = ui.panes.get(&pane).and_then(|meta| meta.profile);
                (
                    cols,
                    rows,
                    (
                        ui.metrics.width.round().max(1.0) as u16,
                        ui.metrics.height.max(1) as u16,
                    ),
                    recorded_cwd,
                    profile_id,
                )
            })
        else {
            return Ok(());
        };

        let initial_cwd = cwd_override.or_else(|| self.parent_live_cwd(Some(pane), recorded_cwd));
        let profile_ref =
            profile_id.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
        let new_pane = PaneId::next();
        let mut spec = astraterm_session::session_spec_inheriting(
            &config,
            profile_ref,
            profile_id,
            initial_cwd,
            (cols / 2).max(1),
            rows,
            cell,
        );
        if !command_override.is_empty() {
            spec.pty.program = command_override[0].clone();
            spec.pty.args = command_override[1..].to_vec();
        }
        let session = self
            .sessions
            .create(new_pane, &spec, (cols / 2).max(1), rows)?;

        let split = self
            .with_window(window_id, |ui| {
                ui.workspace
                    .active_tab_mut()
                    .and_then(|tab| tab.split_focused(axis, new_pane))
                    .is_some()
            })
            .unwrap_or(false);
        if !split {
            tracing::warn!(?pane, ?axis, "split_focused refused the new pane");
            self.sessions.close(session);
            return Ok(());
        }

        let mut meta = Pane::new(new_pane);
        meta.cwd = spec.pty.cwd.clone();
        meta.profile = profile_id;
        if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        self.with_window(window_id, |ui| {
            ui.panes.insert(new_pane, meta);
            ui.session_bindings.insert(new_pane, session);
            ui.window.request_redraw();
        });
        self.sync_sizes(window_id);
        self.persist_workspace();
        self.refresh_titles();
        Ok(())
    }

    /// `toggle-floating`: creates, shows or hides the window's floating terminal.
    ///
    /// The three states are deliberate and small:
    ///
    /// * nothing open yet — create its own session and show it;
    /// * visible — hide it, leaving the session and its PTY untouched;
    /// * hidden — show it again with the shell state it kept.
    ///
    /// Hiding never resizes or writes to the session, so a long-running job in the
    /// floating shell keeps running at the size it had.
    fn toggle_floating(&mut self, window_id: WinitWindowId) {
        let Some(press) = self
            .windows
            .get(&window_id)
            .map(|ui| plan_floating_press(ui.floating.as_ref()))
        else {
            return;
        };
        match press {
            FloatingPress::Create => {
                if let Err(error) = self.open_floating(window_id) {
                    tracing::error!(error = %error, "could not open the floating terminal");
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("floating terminal failed: {error}"));
                    });
                }
            }
            FloatingPress::Hide => {
                self.with_window(window_id, |ui| {
                    if let Some(floating) = ui.floating.as_mut() {
                        floating.set_visible(false);
                    }
                    ui.window.request_redraw();
                });
            }
            FloatingPress::Show => {
                self.with_window(window_id, |ui| {
                    if let Some(floating) = ui.floating.as_mut() {
                        floating.set_visible(true);
                    }
                    ui.window.request_redraw();
                });
                // The window may have changed size while it was hidden, so the PTY
                // catches up with the rectangle before the first frame is drawn.
                self.sync_sizes(window_id);
            }
        }
    }

    /// Creates the floating terminal: its own session, the spec a new pane gets.
    ///
    /// The session is created at the grid that fits the floating rectangle, never at
    /// the size of the window, so it starts at the size it is drawn at.
    fn open_floating(&mut self, window_id: WinitWindowId) -> anyhow::Result<()> {
        let config = self.config.config().clone();
        let Some((cols, rows, cell, mosaic, recorded_cwd, profile_id)) =
            self.windows.get(&window_id).map(|ui| {
                let (cols, rows) = ui.grid_size(crate::chrome::float_rect(ui.terminal_rect()));
                let mosaic = ui.mosaic_pane();
                let recorded_cwd = mosaic
                    .and_then(|pane| ui.panes.get(&pane))
                    .and_then(|meta| meta.cwd.clone());
                let profile_id = mosaic
                    .and_then(|pane| ui.panes.get(&pane))
                    .and_then(|meta| meta.profile);
                (
                    cols,
                    rows,
                    (
                        ui.metrics.width.round().max(1.0) as u16,
                        ui.metrics.height.max(1) as u16,
                    ),
                    mosaic,
                    recorded_cwd,
                    profile_id,
                )
            })
        else {
            return Ok(());
        };

        // The floating terminal opens where the pane behind it is now (S1, S4).
        let live_cwd = self.parent_live_cwd(mosaic, recorded_cwd);
        let profile_ref =
            profile_id.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
        let pane = PaneId::next();
        let spec = astraterm_session::session_spec_inheriting(
            &config,
            profile_ref,
            profile_id,
            live_cwd,
            cols,
            rows,
            cell,
        );
        let session = self.sessions.create(pane, &spec, cols, rows)?;

        // The metadata and the binding keep the floating session in the window's
        // lifecycle: closing or destroying the window closes it like any other pane.
        let mut meta = Pane::new(pane);
        meta.cwd = spec.pty.cwd.clone();
        meta.profile = profile_id;
        if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        self.with_window(window_id, |ui| {
            ui.panes.insert(pane, meta);
            ui.session_bindings.insert(pane, session);
            ui.floating = Some(Floating::new(pane, session));
            ui.window.request_redraw();
        });
        self.sync_sizes(window_id);
        Ok(())
    }

    /// Opens a new tab inside the visible floating terminal, inheriting the active
    /// floating pane's live directory.
    fn open_floating_tab(
        &mut self,
        window_id: WinitWindowId,
        profile: Option<ProfileId>,
    ) -> anyhow::Result<()> {
        let config = self.config.config().clone();
        let Some((cols, rows, cell, parent, recorded_cwd)) =
            self.windows.get(&window_id).and_then(|ui| {
                let rect = ui.floating_content_rect()?;
                let (cols, rows) = ui.grid_size(rect);
                let parent = ui.floating.as_ref()?.active_pane();
                let recorded_cwd = ui.panes.get(&parent).and_then(|meta| meta.cwd.clone());
                Some((
                    cols,
                    rows,
                    (
                        ui.metrics.width.round().max(1.0) as u16,
                        ui.metrics.height.max(1) as u16,
                    ),
                    parent,
                    recorded_cwd,
                ))
            })
        else {
            return Ok(());
        };

        let live_cwd = self.parent_live_cwd(Some(parent), recorded_cwd);
        let profile_ref =
            profile.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
        let spec = astraterm_session::session_spec_inheriting(
            &config,
            profile_ref,
            profile,
            live_cwd,
            cols,
            rows,
            cell,
        );
        let pane = PaneId::next();
        let session = self.sessions.create(pane, &spec, cols, rows)?;

        let mut meta = Pane::new(pane);
        meta.profile = profile;
        meta.cwd = spec.pty.cwd.clone();
        if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        self.with_window(window_id, |ui| {
            if let Some(floating) = ui.floating.as_mut() {
                floating.add_tab(pane, session);
                ui.panes.insert(pane, meta);
                ui.session_bindings.insert(pane, session);
                ui.window.request_redraw();
            }
        });
        // Adding a second tab introduces the floating tab strip, so existing floating
        // tabs also shrink slightly to make room for it.
        self.sync_sizes(window_id);
        self.refresh_titles();
        Ok(())
    }

    /// Splits the focused pane of the floating terminal (S7).
    ///
    /// The new pane joins the float's own layout, so the mosaic's pane count, ratios
    /// and sizes stay exactly as they were, and nothing about the float is persisted
    /// (S5).
    fn split_floating(&mut self, window_id: WinitWindowId, axis: SplitAxis) -> anyhow::Result<()> {
        let config = self.config.config().clone();
        let Some((cols, rows, cell, parent, recorded_cwd, profile_id)) =
            self.windows.get(&window_id).and_then(|ui| {
                let rect = ui.floating_content_rect()?;
                let (cols, rows) = ui.grid_size(rect);
                let parent = ui.floating.as_ref()?.active_pane();
                let meta = ui.panes.get(&parent);
                Some((
                    cols,
                    rows,
                    (
                        ui.metrics.width.round().max(1.0) as u16,
                        ui.metrics.height.max(1) as u16,
                    ),
                    parent,
                    meta.and_then(|meta| meta.cwd.clone()),
                    meta.and_then(|meta| meta.profile),
                ))
            })
        else {
            return Ok(());
        };

        // A floating split inherits the focused floating pane's live directory just like
        // mosaic splits, new tabs, and the float itself; an explicit `WorkingDirectory::Path`
        // still wins.
        let cwd = self.parent_live_cwd(Some(parent), recorded_cwd);
        let profile_ref =
            profile_id.and_then(|id| config.profiles.get(id.raw().saturating_sub(1) as usize));
        let new_pane = PaneId::next();
        // The first guess is the half a split of this axis leaves behind; the exact
        // grid follows in `sync_sizes` once the layout exists.
        let (start_cols, start_rows) = match axis {
            SplitAxis::Vertical => ((cols / 2).max(1), rows),
            SplitAxis::Horizontal => (cols, (rows / 2).max(1)),
        };
        let spec = astraterm_session::session_spec_inheriting(
            &config,
            profile_ref,
            profile_id,
            cwd,
            start_cols,
            start_rows,
            cell,
        );
        let session = self
            .sessions
            .create(new_pane, &spec, start_cols, start_rows)?;

        let split = self
            .with_window(window_id, |ui| {
                ui.floating
                    .as_mut()
                    .is_some_and(|floating| floating.split_active(axis, new_pane, session))
            })
            .unwrap_or(false);
        if !split {
            tracing::warn!(?axis, "the floating terminal refused the new pane");
            self.sessions.close(session);
            return Ok(());
        }

        let mut meta = Pane::new(new_pane);
        meta.cwd = spec.pty.cwd.clone();
        meta.profile = profile_id;
        if let Some(label) = spec.label.clone() {
            meta.title = label;
        }
        self.with_window(window_id, |ui| {
            ui.panes.insert(new_pane, meta);
            ui.session_bindings.insert(new_pane, session);
            ui.window.request_redraw();
        });
        self.sync_sizes(window_id);
        Ok(())
    }

    /// Closes one pane of the floating terminal.
    ///
    /// Closing a pane that is not the last one leaves the float with its remaining
    /// panes; closing the last one destroys the float and its sessions, exactly as the
    /// single-pane float did (S7).
    fn close_floating_pane(&mut self, window_id: WinitWindowId, pane: PaneId) {
        let Some(session) = self.windows.get(&window_id).and_then(|ui| {
            let floating = ui.floating.as_ref()?;
            // A pane the float does not hold is not closed here: failing to close it
            // must not be mistaken for "this was the last pane".
            if !floating.contains(pane) {
                return None;
            }
            floating.session_of(pane)
        }) else {
            return;
        };
        let closed = self
            .with_window(window_id, |ui| {
                let closed = ui
                    .floating
                    .as_mut()
                    .is_some_and(|floating| floating.close_pane(pane));
                if closed {
                    ui.panes.remove(&pane);
                    ui.session_bindings.remove(&pane);
                    ui.searches.remove(&pane);
                    ui.window.request_redraw();
                }
                closed
            })
            .unwrap_or(false);
        if !closed {
            self.close_floating(window_id);
            return;
        }
        self.sessions.close(session);
        self.last_notification.remove(&session);
        self.sync_sizes(window_id);
    }

    /// Destroys the floating terminal and every session it holds.
    ///
    /// Used when its last pane closes and by the exit of a single-pane float's shell.
    /// Focus needs no bookkeeping: with no floating terminal left the keyboard resolves
    /// to the mosaic, exactly as before it was opened.
    fn close_floating(&mut self, window_id: WinitWindowId) {
        let Some((panes, sessions)) = self.windows.get(&window_id).and_then(|ui| {
            let floating = ui.floating.as_ref()?;
            Some((floating.panes(), floating.session_ids().collect::<Vec<_>>()))
        }) else {
            return;
        };
        self.with_window(window_id, |ui| {
            ui.floating = None;
            for pane in panes {
                ui.panes.remove(&pane);
                ui.session_bindings.remove(&pane);
                ui.searches.remove(&pane);
            }
            ui.window.request_redraw();
        });
        for session in sessions {
            self.sessions.close(session);
            self.last_notification.remove(&session);
        }
        self.sync_sizes(window_id);
        self.refresh_titles();
    }

    /// Closes one floating tab, or destroys the floating terminal if it was the last.
    fn close_floating_tab(&mut self, window_id: WinitWindowId, tab: TabId) {
        let Some(removed) = self
            .with_window(window_id, |ui| {
                let removed = ui
                    .floating
                    .as_mut()
                    .and_then(|floating| floating.close_tab(tab));
                if let Some(ref pairs) = removed {
                    ui.broadcast_tabs.remove(&tab);
                    for (pane, _) in pairs {
                        ui.panes.remove(pane);
                        ui.session_bindings.remove(pane);
                        ui.searches.remove(pane);
                    }
                    ui.window.request_redraw();
                }
                removed
            })
            .flatten()
        else {
            self.close_floating(window_id);
            return;
        };
        for (_, session) in removed {
            self.sessions.close(session);
            self.last_notification.remove(&session);
        }
        self.sync_sizes(window_id);
        self.refresh_titles();
    }

    fn request_close_tab(&mut self, window_id: WinitWindowId, tab: TabId) {
        let Some((panes, single, running)) = self.windows.get(&window_id).and_then(|ui| {
            let tab_ref = ui.workspace.tab(tab)?;
            let panes = tab_ref.panes();
            let running = panes.iter().any(|pane| {
                self.sessions
                    .for_pane(*pane)
                    .map(|session| session.is_running())
                    .unwrap_or(false)
            });
            Some((panes, ui.workspace.tabs.len() == 1, running))
        }) else {
            return;
        };
        let confirm = self.config.config().terminal.confirm_on_close && running && !single;
        if confirm {
            self.with_window(window_id, |ui| {
                ui.overlay = Overlay::Confirm(ConfirmDialog {
                    message: format!("Close this tab and its {} pane(s)?", panes.len()),
                    action: PendingAction::CloseTab(tab),
                });
                ui.window.request_redraw();
            });
            return;
        }
        if single {
            self.with_window(window_id, |ui| {
                ui.set_status("closing the last tab keeps the window; use the quit shortcut");
            });
            return;
        }
        self.close_tab(window_id, tab);
    }

    fn close_tab(&mut self, window_id: WinitWindowId, tab: TabId) {
        let Some(panes) = self
            .with_window(window_id, |ui| {
                let panes = ui.workspace.tab(tab)?.panes();
                Some(if ui.workspace.close_tab(tab) {
                    Some(panes)
                } else {
                    None
                })
            })
            .flatten()
            .flatten()
        else {
            return;
        };
        let sessions: Vec<SessionId> = panes
            .iter()
            .filter_map(|pane| self.sessions.for_pane(*pane).map(|session| session.id))
            .collect();
        self.with_window(window_id, |ui| {
            ui.broadcast_tabs.remove(&tab);
            for pane in &panes {
                ui.panes.remove(pane);
                ui.session_bindings.remove(pane);
                ui.searches.remove(pane);
            }
            ui.window.request_redraw();
        });
        for session in sessions {
            self.sessions.close(session);
        }
        self.sync_sizes(window_id);
        self.persist_workspace();
        self.refresh_titles();
    }

    fn request_close_pane(&mut self, window_id: WinitWindowId, pane: PaneId) {
        let Some((single, tab_id, running)) = self.windows.get(&window_id).and_then(|ui| {
            let tab = ui.workspace.active_tab()?;
            let running = self
                .sessions
                .for_pane(pane)
                .map(|session| session.is_running())
                .unwrap_or(false);
            Some((tab.pane_count() == 1, tab.id, running))
        }) else {
            return;
        };
        let confirm = self.config.config().terminal.confirm_on_close && running;
        if confirm {
            let action = if single {
                PendingAction::CloseTab(tab_id)
            } else {
                PendingAction::ClosePane(pane)
            };
            self.with_window(window_id, |ui| {
                ui.overlay = Overlay::Confirm(ConfirmDialog {
                    message: if single {
                        "Close this tab and end its session?".to_owned()
                    } else {
                        "Close this pane and end its session?".to_owned()
                    },
                    action,
                });
                ui.window.request_redraw();
            });
            return;
        }
        if single {
            self.close_tab(window_id, tab_id);
        } else {
            self.close_pane(window_id, pane);
        }
    }

    fn close_pane(&mut self, window_id: WinitWindowId, pane: PaneId) {
        let closed = self
            .with_window(window_id, |ui| {
                let closed = ui
                    .workspace
                    .active_tab_mut()
                    .map(|tab| tab.close_pane(pane))
                    .unwrap_or(false);
                if closed {
                    ui.panes.remove(&pane);
                    ui.session_bindings.remove(&pane);
                    ui.searches.remove(&pane);
                    ui.window.request_redraw();
                }
                closed
            })
            .unwrap_or(false);
        if !closed {
            return;
        }
        if let Some(session) = self.sessions.for_pane(pane).map(|session| session.id) {
            self.sessions.close(session);
        }
        self.sync_sizes(window_id);
        self.persist_workspace();
    }

    /// Closes one window: its sessions end, the other windows keep running.
    ///
    /// The application exits only when the last window is gone, so a window-scoped
    /// action can never destroy another window's shells.
    fn request_close_window(&mut self, event_loop: &ActiveEventLoop, window_id: WinitWindowId) {
        let Some(ui) = self.windows.get(&window_id) else {
            return;
        };
        let running = ui.panes.values().any(|pane| {
            self.sessions
                .for_pane(pane.id)
                .map(|session| session.is_running())
                .unwrap_or(false)
        });
        let confirm = running && self.config.config().terminal.confirm_on_close;
        if confirm {
            self.with_window(window_id, |ui| {
                ui.overlay = Overlay::Confirm(ConfirmDialog {
                    message: "Close this window and end its sessions?".to_owned(),
                    action: PendingAction::CloseWindow(ui.id),
                });
                ui.window.request_redraw();
            });
            return;
        }
        self.close_window(event_loop, window_id);
    }

    /// Tears down exactly one window.
    fn close_window(&mut self, event_loop: &ActiveEventLoop, window_id: WinitWindowId) {
        let Some(ui) = self.windows.remove(&window_id) else {
            return;
        };
        let sessions: Vec<SessionId> = ui.session_bindings.values().copied().collect();
        for session in sessions {
            self.sessions.close(session);
            self.last_notification.remove(&session);
        }
        ui.window.set_visible(false);
        drop(ui);

        self.focused_windows.remove(&window_id);
        if self.focused == Some(window_id) {
            self.focused = self.windows.keys().next().copied();
        }
        if self.windows.is_empty() {
            self.finish(event_loop);
        } else {
            // Persist immediately so the closed window disappears from the layout.
            self.persist_workspace();
            self.refresh_titles();
        }
    }

    fn request_quit(&mut self, event_loop: &ActiveEventLoop, action: PendingAction) {
        let running = self.sessions.iter().any(|session| session.is_running());
        let confirm = running && self.config.config().terminal.confirm_on_close;
        if confirm {
            if let Some(window_id) = self.focused {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::Confirm(ConfirmDialog {
                        message: "Quit AstraTerm and end all sessions?".to_owned(),
                        action,
                    });
                    ui.window.request_redraw();
                });
            }
            return;
        }
        self.finish(event_loop);
    }

    fn finish(&mut self, event_loop: &ActiveEventLoop) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        self.persist_workspace();
        self.sessions.shutdown_all();
        event_loop.exit();
    }

    /// Copies the selection of the focused pane.
    ///
    /// This is the explicit copy (`ctrl+shift+c`) and it never waits: the write runs on
    /// the clipboard worker, which is what stopped an explicit copy from freezing the
    /// window when the clipboard stalled.
    fn copy_selection(&mut self, window_id: WinitWindowId) {
        let Some(text) = self.selection_text(window_id) else {
            return;
        };
        self.queue_copy(window_id, EXPLICIT_CLIPBOARD, text);
    }

    fn copy_last_output(&mut self, window_id: WinitWindowId) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let output = self
            .sessions
            .for_pane(pane)
            .and_then(|session| crate::prompt::extract_last_command_output(&session.engine));
        let Some(text) = output.filter(|s| !s.is_empty()) else {
            self.with_window(window_id, |ui| {
                ui.set_status("no command output recorded (requires OSC 133)");
            });
            return;
        };
        self.queue_copy(window_id, EXPLICIT_CLIPBOARD, text);
        self.with_window(window_id, |ui| ui.set_status("copied last command output"));
    }

    fn edit_scrollback(&mut self, window_id: WinitWindowId) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let text = self.sessions.for_pane(pane).and_then(|session| {
            crate::prompt::extract_last_command_output(&session.engine)
                .filter(|s| !s.is_empty())
                .or_else(|| Some(crate::prompt::extract_scrollback_text(&session.engine)))
        });
        let Some(content) = text.filter(|s| !s.is_empty()) else {
            self.with_window(window_id, |ui| ui.set_status("scrollback is empty"));
            return;
        };

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "astraterm-scrollback-{}-{stamp}.txt",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match file {
            Ok(mut handle) => {
                if let Err(error) = handle.write_all(content.as_bytes()) {
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("could not write scrollback file: {error}"));
                    });
                    return;
                }
            }
            Err(error) => {
                self.with_window(window_id, |ui| {
                    ui.set_status(format!("could not create scrollback file: {error}"));
                });
                return;
            }
        }

        // Hide the floating overlay if open so the new editor tab takes focus directly.
        self.with_window(window_id, |ui| {
            if let Some(floating) = ui.floating.as_mut() {
                floating.set_visible(false);
            }
        });

        let visual = std::env::var("VISUAL").ok();
        let editor = std::env::var("EDITOR").ok();
        let command =
            crate::prompt::resolve_editor_command(visual.as_deref(), editor.as_deref(), &path);
        if let Err(error) = self.open_tab_with_options(
            window_id,
            None,
            None,
            Some("scrollback".to_owned()),
            command,
        ) {
            tracing::error!(error = %error, "could not open scrollback in editor");
            self.with_window(window_id, |ui| {
                ui.set_status(format!("editor launch failed: {error}"));
            });
        }
    }

    /// The selection text of the focused pane, if there is one.
    fn selection_text(&self, window_id: WinitWindowId) -> Option<String> {
        let pane = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)?;
        self.sessions
            .for_pane(pane)
            .and_then(|s| s.selection_text())
    }

    /// Queues `text` for `selection` on the clipboard worker and reports it in the status
    /// bar.
    ///
    /// The call returns as soon as the text is queued; the write's own failure, if it
    /// comes at all, arrives later as [`UserEvent::ClipboardWriteFailed`].
    fn queue_copy(
        &mut self,
        window_id: WinitWindowId,
        selection: ClipboardSelection,
        text: String,
    ) {
        let proxy = self.proxy.clone();
        let queued = self
            .clipboard_writer
            .set_reported(selection, &text, move |result| {
                if let Err(message) = result {
                    let _ = proxy.send_event(UserEvent::ClipboardWriteFailed {
                        window: window_id,
                        message,
                    });
                }
            });
        let message = match queued {
            Ok(()) => format!("copied {} character(s)", text.chars().count()),
            // The platform distinguishes "no clipboard backend" from "the write ran and
            // failed", so the message says which one happened.
            Err(error) => error,
        };
        self.with_window(window_id, |ui| ui.set_status(message));
    }

    fn paste(&mut self, window_id: WinitWindowId, selection: ClipboardSelection) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        // Reading the selection waits for the owner to answer — and an image takes longer
        // than text — so it runs off the event loop; the payload comes back as an event.
        let clipboard = self.clipboard.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = clipboard.read(selection);
            let _ = proxy.send_event(UserEvent::PasteReady {
                window: window_id,
                pane,
                result,
            });
        });
    }

    /// Sends a clipboard payload that was read off the event loop.
    ///
    /// Text is pasted as text; an image was already written to a temporary file by the
    /// platform, so what reaches the PTY is that path, encoded exactly like typed text.
    fn finish_paste(
        &mut self,
        window_id: WinitWindowId,
        pane: PaneId,
        result: Result<ClipboardPaste, String>,
    ) {
        let payload = match result {
            Ok(payload) => payload,
            Err(message) => {
                self.with_window(window_id, |ui| ui.set_status(message));
                return;
            }
        };
        let targets: Vec<PaneId> = self
            .windows
            .get(&window_id)
            .map(|ui| {
                let targets = ui.input_target_panes();
                if targets.contains(&pane) {
                    targets
                } else {
                    vec![pane]
                }
            })
            .unwrap_or_else(|| vec![pane]);
        for target in targets {
            let Some(modes) = self
                .sessions
                .for_pane(target)
                .map(|session| session.engine.modes())
            else {
                continue;
            };
            let encoded = match &payload {
                ClipboardPaste::Text(text) => paste::encode_pasted_text(text, modes),
                ClipboardPaste::Image { path } => paste::encode_pasted_image(path, modes),
            };
            match encoded {
                Ok(bytes) => {
                    if let Some(session) = self.sessions.for_pane_mut(target) {
                        session.write(&bytes);
                    }
                }
                Err(error) => {
                    self.with_window(window_id, |ui| ui.set_status(error.message()));
                    break;
                }
            }
        }
    }

    fn change_font_size(&mut self, delta: f32) {
        let current = self
            .font_size_override
            .unwrap_or(self.config.config().font.size);
        let next = next_font_size(current, delta);
        self.font_size_override = Some(next);
        self.apply_config();
        self.persist_preferences();
    }

    fn open_settings(&mut self, window_id: WinitWindowId) {
        let Some((config, size, metrics)) = self.windows.get(&window_id).map(|ui| {
            (
                ui.config.clone(),
                Size::new(ui.size.width, ui.size.height),
                ui.metrics,
            )
        }) else {
            return;
        };
        let (themes, _errors) = available_themes(self.config.themes_dir());
        let mut panel = SettingsPanel::new(&config, themes, self.config.issues().to_vec());
        panel.set_paths(
            self.config.path().display().to_string(),
            self.config.themes_dir().display().to_string(),
        );
        // Each row occupies two lines (label + value) in the projection.
        let rows = (size.height as f32 / (metrics.height as f32 * 2.0)) as usize;
        panel.set_visible_rows(rows.saturating_sub(5).max(4));
        panel.set_color_list_visible_rows(colors_visible_rows(size, metrics));
        self.with_window(window_id, |ui| {
            ui.overlay = Overlay::Settings(Box::new(panel));
            ui.window.request_redraw();
        });
    }

    fn reload_config(&mut self) {
        let outcome = self.config.reload_if_changed();
        match &outcome {
            ReloadOutcome::Unchanged => {}
            ReloadOutcome::Reloaded(_) | ReloadOutcome::Reset(_) => {
                tracing::info!("configuration reloaded from disk");
                self.apply_config();
            }
            ReloadOutcome::Invalid(issues) => {
                let message = issues
                    .first()
                    .map(|issue| issue.describe())
                    .unwrap_or_default();
                tracing::warn!(%message, "external configuration edit is invalid; keeping the previous configuration");
            }
        }

        let Some(message) = reload_feedback(&outcome) else {
            return;
        };
        // An invalid edit keeps its previous behaviour: it is reported in the
        // window the user works in and never raises the desktop, because nothing
        // changed and the notice is a correction, not an interruption.
        if matches!(&outcome, ReloadOutcome::Invalid(_)) {
            self.show_feedback(self.focused, &message);
        } else {
            self.announce_feedback(self.focused, "AstraTerm", message);
        }
    }

    fn apply_config(&mut self) {
        let config = self.effective_config();
        self.apply_config_value(&config);
    }

    /// The live configuration with the zoom override applied.
    ///
    /// The override stays in memory: writing it into `config.toml` would retrigger
    /// the file watcher and re-apply the configuration on every zoom step.
    fn effective_config(&self) -> Config {
        let mut config = self.config.config().clone();
        if let Some(size) = self.font_size_override {
            config.font.size = size;
        }
        config
    }

    /// Persists the zoom level in the state directory, reporting but not failing.
    fn persist_preferences(&self) {
        let preferences = Preferences::with_font_size(self.font_size_override);
        if let Err(error) = preferences.save(&self.state_paths.preferences_file()) {
            tracing::warn!(error = %error, "could not persist the zoom level");
        }
    }

    fn apply_config_value(&mut self, config: &Config) {
        self.keymap = Keymap::build(&config.keys);
        let themes_dir = self.config.themes_dir();
        let font_size_override = self.font_size_override;
        for ui in self.windows.values_mut() {
            let (window_config, window_theme) = resolve_window_config_and_theme(
                config,
                themes_dir,
                ui.window_profile,
                font_size_override,
            );
            ui.apply_config(&window_config, window_theme);
        }
        self.sync_all_sizes();
        self.refresh_titles();
    }

    // --- Workspace persistence ----------------------------------------------

    fn persist_workspace(&self) {
        // An empty window list means the app never got a window (for example a GPU
        // failure at startup): writing it would destroy the user's saved layout.
        let Some(snapshot) = workspace_snapshot(&self.windows, self.active_workspace.as_deref())
        else {
            return;
        };
        let Ok(text) = toml::to_string_pretty(&snapshot) else {
            return;
        };
        if let Err(error) =
            astraterm_config::writer::write_atomic(&self.state_paths.workspace_file(), &text)
        {
            tracing::warn!(error = %error, "could not persist workspace metadata");
        }
    }

    fn save_workspace_by_name(&mut self, raw: &str) -> Result<String, String> {
        let name = workspaces::sanitize_workspace_name(raw)?;
        let snapshot = workspace_snapshot(&self.windows, None)
            .ok_or_else(|| "no open windows to save".to_owned())?;
        workspaces::save_named_workspace(&self.state_paths.workspaces_dir(), &name, &snapshot)?;
        self.active_workspace = Some(name.clone());
        for ui in self.windows.values_mut() {
            ui.active_workspace = Some(name.clone());
            ui.window.request_redraw();
        }
        self.persist_workspace();
        Ok(name)
    }

    fn delete_workspace_by_name(&mut self, raw: &str) -> Result<String, String> {
        let name = workspaces::sanitize_workspace_name(raw)?;
        workspaces::delete_named_workspace(&self.state_paths.workspaces_dir(), &name)?;
        if self.active_workspace.as_deref() == Some(name.as_str()) {
            self.active_workspace = None;
            for ui in self.windows.values_mut() {
                ui.active_workspace = None;
                ui.window.request_redraw();
            }
            self.persist_workspace();
        }
        Ok(name)
    }

    fn switch_workspace(
        &mut self,
        event_loop: &ActiveEventLoop,
        raw: &str,
    ) -> Result<String, String> {
        let name = workspaces::sanitize_workspace_name(raw)?;
        let snapshot = workspaces::load_named_workspace(&self.state_paths.workspaces_dir(), &name)?;
        if snapshot.windows.is_empty() {
            return Err(format!("workspace `{name}` contains no windows"));
        }

        if let Some(current) = self.active_workspace.clone()
            && current != name
            && let Some(current_snap) = workspace_snapshot(&self.windows, None)
            && let Err(error) = workspaces::save_named_workspace(
                &self.state_paths.workspaces_dir(),
                &current,
                &current_snap,
            )
        {
            tracing::warn!(workspace = %current, error = %error, "could not auto-save workspace before switch");
        }

        let Some(primary_id) = self.focused.or_else(|| self.windows.keys().next().copied()) else {
            return Err("no open window to restore workspace into".to_owned());
        };

        // Close secondary windows first so the primary window keeps the event loop alive.
        let extra_ids: Vec<WinitWindowId> = self
            .windows
            .keys()
            .copied()
            .filter(|id| *id != primary_id)
            .collect();
        for id in extra_ids {
            if let Some(ui) = self.windows.remove(&id) {
                let sessions: Vec<SessionId> = ui.session_bindings.values().copied().collect();
                for session in sessions {
                    self.sessions.close(session);
                    self.last_notification.remove(&session);
                    self.images.remove(&session);
                }
                self.focused_windows.remove(&id);
                ui.window.set_visible(false);
                drop(ui);
            }
        }

        let config = self.effective_config();
        let Some((metrics, grid, old_sessions)) = self.windows.get(&primary_id).map(|ui| {
            let metrics = ui.metrics;
            let grid = ui.grid_size(ui.terminal_rect());
            let old_sessions: Vec<SessionId> = ui.session_bindings.values().copied().collect();
            (metrics, grid, old_sessions)
        }) else {
            return Err("primary window vanished during workspace switch".to_owned());
        };
        for session in old_sessions {
            self.sessions.close(session);
            self.last_notification.remove(&session);
            self.images.remove(&session);
        }

        let (workspace, panes) =
            self.restored_window_workspace(&snapshot.windows[0], &config, metrics, grid);
        let mut bindings = BTreeMap::new();
        for pane in panes.keys().copied() {
            if let Some(session) = self.sessions.for_pane(pane) {
                bindings.insert(pane, session.id);
            }
        }
        self.with_window(primary_id, |ui| {
            ui.workspace = workspace;
            ui.panes = panes;
            ui.session_bindings = bindings;
            ui.searches.clear();
            ui.broadcast_tabs.clear();
            ui.floating = None;
            ui.overlay = Overlay::None;
            ui.active_workspace = Some(name.clone());
            ui.window.focus_window();
            ui.window.request_redraw();
        });
        self.sync_sizes(primary_id);

        for ws in &snapshot.windows[1..] {
            if let Err(error) = self.create_window_from_snapshot(event_loop, Some(ws)) {
                tracing::warn!(error = %error, "could not restore additional workspace window");
            }
        }

        self.active_workspace = Some(name.clone());
        for ui in self.windows.values_mut() {
            ui.active_workspace = Some(name.clone());
        }
        self.focused = Some(primary_id);
        self.persist_workspace();
        self.refresh_titles();
        self.with_window(primary_id, |ui| {
            ui.set_status(format!("workspace: {name}"));
        });
        Ok(name)
    }

    // --- Input ---------------------------------------------------------------

    fn handle_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: &winit::event::KeyEvent,
    ) {
        if event.state != ElementState::Pressed {
            // A release only has a meaning for an application that asked for event
            // types; panels never see it and keep their own key handling.
            self.handle_key_release(window_id, event);
            self.sync_ime_area(window_id);
            return;
        }
        let overlay = self.windows.get(&window_id).map(|ui| match ui.overlay {
            Overlay::None => 0u8,
            Overlay::Search(_) => 1,
            Overlay::Settings(_) => 2,
            Overlay::Confirm(_) => 3,
            Overlay::Rename(_) => 4,
            Overlay::Palette(_) => 5,
            Overlay::CopyMode(_) => 6,
            Overlay::Hints(_) => 7,
            Overlay::Shortcuts(_) => 8,
            Overlay::Workspaces(_) => 9,
        });
        match overlay {
            Some(2) => self.handle_settings_key(window_id, event),
            Some(3) => self.handle_confirm_key(event_loop, window_id, event),
            Some(1) => self.handle_search_key(window_id, event),
            Some(4) => self.handle_rename_key(window_id, event),
            Some(5) => self.handle_palette_key(event_loop, window_id, event),
            Some(6) => self.handle_copy_mode_key(window_id, event),
            Some(7) => self.handle_hints_key(window_id, event),
            Some(8) => self.handle_shortcuts_key(window_id, event),
            Some(9) => self.handle_workspaces_key(event_loop, window_id, event),
            _ => self.handle_terminal_key(event_loop, window_id, event),
        }
        // A key can move the cursor through the child's echo (which arrives as output),
        // through a shortcut that switched pane or tab, or through a scroll; the area
        // is re-derived here and sent only if the cell actually changed.
        self.sync_ime_area(window_id);
    }

    fn open_command_palette(&mut self, window_id: WinitWindowId) {
        let config = self.config.config().clone();
        let (themes, _) = available_themes(self.config.themes_dir());
        let mut items = Vec::new();

        // 1. Open tabs across all windows (mosaic + floating).
        let multi_window = self.windows.len() > 1;
        for (win_num, ui) in self.windows.values().enumerate() {
            let win_prefix = if multi_window {
                format!("W{} · ", win_num + 1)
            } else {
                String::new()
            };
            for (index, tab) in ui.workspace.tabs.iter().enumerate() {
                let pane = tab.zoomed.unwrap_or(tab.active_pane);
                let cwd = ui
                    .panes
                    .get(&pane)
                    .and_then(|meta| meta.cwd.as_ref())
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                let active_mark = if tab.id == ui.workspace.active_tab {
                    " (active)"
                } else {
                    ""
                };
                items.push(PaletteItem {
                    kind: PaletteKind::SwitchTab {
                        window: ui.id,
                        tab_index: index,
                        floating: false,
                    },
                    category: "Tab",
                    title: format!("{win_prefix}{}{active_mark}", ui.tab_label(tab)),
                    subtitle: cwd,
                    shortcut: if index < 9 && !multi_window {
                        format!("alt+{}", index + 1)
                    } else {
                        String::new()
                    },
                });
            }
            if let Some(floating) = &ui.floating {
                for (index, tab) in floating.workspace.tabs.iter().enumerate() {
                    let pane = tab.zoomed.unwrap_or(tab.active_pane);
                    let cwd = ui
                        .panes
                        .get(&pane)
                        .and_then(|meta| meta.cwd.as_ref())
                        .map(|path| path.display().to_string())
                        .unwrap_or_default();
                    items.push(PaletteItem {
                        kind: PaletteKind::SwitchTab {
                            window: ui.id,
                            tab_index: index,
                            floating: true,
                        },
                        category: "Float",
                        title: format!("{win_prefix}{}", ui.tab_label(tab)),
                        subtitle: cwd,
                        shortcut: String::new(),
                    });
                }
            }
        }

        // 2. Application actions with current chords.
        let mut chord_map = astraterm_config::keys::default_keybindings();
        for (name, chord) in &config.keys {
            chord_map.insert(name.clone(), chord.clone());
        }
        for action in ActionId::ALL {
            if action == ActionId::CommandPalette {
                continue;
            }
            let chord = chord_map
                .get(action.as_str())
                .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("none"))
                .cloned()
                .unwrap_or_default();
            items.push(PaletteItem {
                kind: PaletteKind::Action(action),
                category: "Action",
                title: action.label().to_owned(),
                subtitle: action.as_str().to_owned(),
                shortcut: chord,
            });
        }

        // 3. Configured launch profiles.
        for (index, profile) in config.profiles.iter().enumerate() {
            let profile_id = ProfileId::from_raw(index as u64 + 1);
            let target_desc = if !profile.command.is_empty() {
                profile.command.join(" ")
            } else if !profile.shell.is_empty() {
                profile.shell.clone()
            } else {
                "default shell".to_owned()
            };
            items.push(PaletteItem {
                kind: PaletteKind::LaunchProfileTab(profile_id),
                category: "Profile",
                title: format!("Open `{}` in tab", profile.name),
                subtitle: target_desc.clone(),
                shortcut: String::new(),
            });
            items.push(PaletteItem {
                kind: PaletteKind::LaunchProfileWindow(profile_id),
                category: "Profile",
                title: format!("Open `{}` in window", profile.name),
                subtitle: target_desc,
                shortcut: String::new(),
            });
        }

        // 4. Available themes.
        for theme in themes {
            let active = theme.name.eq_ignore_ascii_case(&config.appearance.theme);
            let kind_label = if theme.is_light() { "light" } else { "dark" };
            items.push(PaletteItem {
                kind: PaletteKind::SelectTheme(theme.name.clone()),
                category: "Theme",
                title: theme.name,
                subtitle: if active {
                    format!("{kind_label} · active")
                } else {
                    kind_label.to_owned()
                },
                shortcut: String::new(),
            });
        }

        // 5. Saved named workspaces.
        for ws in workspaces::list_workspaces(
            &self.state_paths.workspaces_dir(),
            self.active_workspace.as_deref(),
        ) {
            items.push(PaletteItem {
                kind: PaletteKind::SwitchWorkspace(ws.name.clone()),
                category: "Workspace",
                title: ws.name,
                subtitle: if ws.active {
                    format!("{}w · {}t · {}p · active", ws.windows, ws.tabs, ws.panes)
                } else {
                    format!("{}w · {}t · {}p", ws.windows, ws.tabs, ws.panes)
                },
                shortcut: String::new(),
            });
        }

        self.with_window(window_id, |ui| {
            ui.overlay = Overlay::Palette(PaletteOverlay::new(items));
            ui.window.request_redraw();
        });
    }

    fn handle_palette_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: &winit::event::KeyEvent,
    ) {
        use winit::keyboard::{Key, NamedKey as WK};
        enum PaletteKey {
            Close,
            Run,
            Move(i32),
            ClearQuery,
            Backspace,
            Char(char),
        }
        let alt_not_altgr = self.mods.alt_key()
            && !self.mods.control_key()
            && !keys::altgr_composition_of(event, self.mods);
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => PaletteKey::Close,
            Key::Named(WK::Enter) => PaletteKey::Run,
            Key::Named(WK::ArrowUp) => PaletteKey::Move(-1),
            Key::Named(WK::ArrowDown) => PaletteKey::Move(1),
            Key::Named(WK::PageUp) => PaletteKey::Move(-8),
            Key::Named(WK::PageDown) => PaletteKey::Move(8),
            Key::Named(WK::Backspace) => PaletteKey::Backspace,
            Key::Named(WK::Space) if !self.mods.control_key() && !alt_not_altgr => {
                PaletteKey::Char(' ')
            }
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if self.mods.control_key() {
                    match ch.to_ascii_lowercase() {
                        'p' | 'k' => PaletteKey::Move(-1),
                        'n' | 'j' => PaletteKey::Move(1),
                        'u' => PaletteKey::ClearQuery,
                        _ => return,
                    }
                } else if alt_not_altgr {
                    return;
                } else {
                    PaletteKey::Char(ch)
                }
            }
            _ => return,
        };

        let chosen = self
            .with_window(window_id, |ui| {
                let Overlay::Palette(palette) = &mut ui.overlay else {
                    return None;
                };
                let mut result = None;
                match key {
                    PaletteKey::Close => ui.overlay = Overlay::None,
                    PaletteKey::Run => {
                        result = palette.selected_item().map(|item| item.kind.clone());
                        ui.overlay = Overlay::None;
                    }
                    PaletteKey::Move(delta) => palette.move_selection(delta, PALETTE_VISIBLE_ROWS),
                    PaletteKey::ClearQuery => palette.clear_query(),
                    PaletteKey::Backspace => palette.pop(),
                    PaletteKey::Char(ch) => palette.push(ch),
                }
                ui.window.request_redraw();
                result
            })
            .flatten();

        if let Some(kind) = chosen {
            self.execute_palette_kind(event_loop, window_id, kind);
        }
    }

    fn execute_palette_kind(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        kind: PaletteKind,
    ) {
        match kind {
            PaletteKind::Action(action) => {
                if let Some(command) = keys::command_for(action) {
                    let command = self.substitute_context(window_id, action, command);
                    self.dispatch(event_loop, command);
                }
            }
            PaletteKind::SwitchTab {
                window,
                tab_index,
                floating,
            } => {
                let target_winit_id = self
                    .windows
                    .iter()
                    .find(|(_, ui)| ui.id == window)
                    .map(|(winit_id, _)| *winit_id);
                let Some(target) = target_winit_id else {
                    return;
                };
                self.with_window(target, |ui| {
                    if floating {
                        if let Some(float_state) = ui.floating.as_mut() {
                            float_state.set_visible(true);
                            float_state.select_index(tab_index);
                        }
                    } else {
                        if let Some(float_state) = ui.floating.as_mut() {
                            float_state.set_visible(false);
                        }
                        ui.workspace.select_index(tab_index);
                    }
                    ui.window.focus_window();
                });
                self.after_tab_change(target);
            }
            PaletteKind::LaunchProfileTab(profile) => {
                if let Err(error) = self.open_tab(window_id, Some(profile)) {
                    tracing::error!(error = %error, "could not launch profile tab");
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("profile launch failed: {error}"));
                    });
                }
            }
            PaletteKind::LaunchProfileWindow(profile) => {
                if let Err(error) = self.create_window_with_profile(event_loop, None, Some(profile))
                {
                    tracing::error!(error = %error, "could not launch profile window");
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("profile window failed: {error}"));
                    });
                }
            }
            PaletteKind::SelectTheme(name) => {
                if let Err(error) = self
                    .config
                    .update(|config| config.appearance.theme = name.clone())
                {
                    tracing::warn!(error = %error, "could not save selected theme");
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("could not apply theme: {error}"));
                    });
                    return;
                }
                self.apply_config();
                self.with_window(window_id, |ui| ui.set_status(format!("theme: {name}")));
            }
            PaletteKind::SwitchWorkspace(name) => {
                if let Err(error) = self.switch_workspace(event_loop, &name) {
                    tracing::warn!(workspace = %name, error = %error, "could not switch workspace");
                    self.with_window(window_id, |ui| ui.set_status(error));
                }
            }
        }
    }

    fn enter_copy_mode(&mut self, window_id: WinitWindowId) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let Some(state) = self
            .sessions
            .for_pane(pane)
            .map(|session| copy_mode::enter(pane, &session.engine))
        else {
            return;
        };
        self.with_window(window_id, |ui| {
            ui.overlay = Overlay::CopyMode(state);
            ui.window.request_redraw();
        });
    }

    fn handle_copy_mode_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => CopyKey::Escape,
            Key::Named(WK::Enter) => CopyKey::Enter,
            Key::Named(WK::Backspace) => CopyKey::Backspace,
            Key::Named(WK::ArrowLeft) => CopyKey::Left,
            Key::Named(WK::ArrowRight) => CopyKey::Right,
            Key::Named(WK::ArrowUp) => CopyKey::Up,
            Key::Named(WK::ArrowDown) => CopyKey::Down,
            Key::Named(WK::Home) => CopyKey::LineStart,
            Key::Named(WK::End) => CopyKey::LineEnd,
            Key::Named(WK::PageUp) => CopyKey::HalfPageUp,
            Key::Named(WK::PageDown) => CopyKey::HalfPageDown,
            Key::Named(WK::Space) => CopyKey::Char(' '),
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if self.mods.control_key() {
                    match ch.to_ascii_lowercase() {
                        'u' => CopyKey::HalfPageUp,
                        'd' => CopyKey::HalfPageDown,
                        'v' => CopyKey::ToggleBlock,
                        'c' => CopyKey::Escape,
                        _ => return,
                    }
                } else {
                    CopyKey::Char(ch)
                }
            }
            _ => return,
        };

        let Some(mut state) = self
            .windows
            .get(&window_id)
            .and_then(|ui| match &ui.overlay {
                Overlay::CopyMode(cm) => Some(cm.clone()),
                _ => None,
            })
        else {
            return;
        };

        let Some(session) = self.sessions.for_pane_mut(state.pane) else {
            self.with_window(window_id, |ui| {
                ui.overlay = Overlay::None;
                ui.window.request_redraw();
            });
            return;
        };
        let outcome = copy_mode::handle_key(&mut state, &mut session.engine, key);
        match outcome {
            CopyModeOutcome::Stay => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::CopyMode(state);
                    ui.window.request_redraw();
                });
            }
            CopyModeOutcome::CopyAndExit(text) => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::None;
                    ui.window.request_redraw();
                });
                if !text.is_empty() {
                    self.queue_copy(window_id, EXPLICIT_CLIPBOARD, text);
                }
            }
            CopyModeOutcome::Exit => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::None;
                    ui.window.request_redraw();
                });
            }
        }
    }

    fn open_quick_hints(&mut self, window_id: WinitWindowId) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let found = self
            .sessions
            .for_pane_mut(pane)
            .map(|session| {
                let snapshot = session.snapshot();
                hints::scan_snapshot(&snapshot)
            })
            .unwrap_or_default();
        if found.is_empty() {
            self.with_window(window_id, |ui| ui.set_status("no hints on screen"));
            return;
        }
        self.with_window(window_id, |ui| {
            ui.overlay = Overlay::Hints(HintsOverlay::new(pane, found));
            ui.window.request_redraw();
        });
    }

    fn handle_hints_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};
        let shift = self.mods.shift_key();
        let outcome = self
            .with_window(window_id, |ui| {
                let Overlay::Hints(hints) = &mut ui.overlay else {
                    return None;
                };
                let pane = hints.pane;
                let paste_mode = hints.paste_mode;
                let step = match &event.logical_key {
                    Key::Named(WK::Escape) => Some(HintStep::Cancelled),
                    Key::Named(WK::Tab) => Some(hints.toggle_mode()),
                    Key::Named(WK::Backspace) => {
                        hints.pop_char();
                        Some(HintStep::Pending)
                    }
                    Key::Character(text) => {
                        text.chars().next().map(|ch| hints.step_char(ch, shift))
                    }
                    _ => None,
                };
                if matches!(step, Some(HintStep::Cancelled | HintStep::Matched { .. })) {
                    ui.overlay = Overlay::None;
                }
                ui.window.request_redraw();
                step.map(|step| (pane, paste_mode, step))
            })
            .flatten();

        let Some((pane, paste_mode, HintStep::Matched { hint, force_paste })) = outcome else {
            return;
        };

        if paste_mode || force_paste {
            if let Some(modes) = self.sessions.for_pane(pane).map(|s| s.engine.modes())
                && let Ok(bytes) = paste::encode_pasted_text(&hint.text, modes)
                && let Some(session) = self.sessions.for_pane_mut(pane)
            {
                session.write(&bytes);
                let label = hint.kind.label();
                self.with_window(window_id, |ui| {
                    ui.set_status(format!("pasted {label}: {}", hint.text));
                });
            }
            return;
        }

        match hint.kind {
            HintKind::Osc8 | HintKind::Url => {
                let outcome = if let Some(path) = linux::parse_file_uri(&hint.text) {
                    linux::open_path(&path).map(|()| path.display().to_string())
                } else {
                    linux::open_url(&hint.text).map(|()| hint.text.clone())
                };
                match outcome {
                    Ok(display) => {
                        self.with_window(window_id, |ui| {
                            ui.set_status(format!("opened {display}"))
                        });
                    }
                    Err(error) => {
                        self.with_window(window_id, |ui| ui.set_status(error));
                    }
                }
            }
            HintKind::Path => {
                let recorded_cwd = self
                    .windows
                    .get(&window_id)
                    .and_then(|ui| ui.panes.get(&pane))
                    .and_then(|meta| meta.cwd.clone());
                let cwd = self.parent_live_cwd(Some(pane), recorded_cwd);
                if let Some(path) = linux::resolve_local_path(&hint.text, cwd.as_deref()) {
                    match linux::open_path(&path) {
                        Ok(()) => {
                            self.with_window(window_id, |ui| {
                                ui.set_status(format!("opened {}", path.display()))
                            });
                        }
                        Err(error) => {
                            self.with_window(window_id, |ui| ui.set_status(error));
                        }
                    }
                } else {
                    self.queue_copy(window_id, EXPLICIT_CLIPBOARD, hint.text);
                }
            }
            HintKind::Hash => {
                self.queue_copy(window_id, EXPLICIT_CLIPBOARD, hint.text);
            }
        }
    }

    fn open_workspaces_overlay(&mut self, window_id: WinitWindowId) {
        let items = workspaces::list_workspaces(
            &self.state_paths.workspaces_dir(),
            self.active_workspace.as_deref(),
        );
        let active = self.active_workspace.clone();
        self.with_window(window_id, |ui| {
            let mut overlay = WorkspacesOverlay::new(active, items);
            let line_height = (ui.metrics.height as f32 * 1.35).max(1.0) as u32;
            let card_height = (ui.size.height.saturating_sub(32)) as f32 * 0.72;
            let rows = ((card_height as u32).saturating_sub(line_height * 4 + 32)
                / line_height.max(1)) as usize;
            overlay.set_visible_rows(rows.clamp(4, 14));
            ui.overlay = Overlay::Workspaces(overlay);
            ui.window.request_redraw();
        });
    }

    fn handle_workspaces_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: &winit::event::KeyEvent,
    ) {
        use winit::keyboard::{Key, NamedKey as WK};

        let is_save_prompt = self.windows.get(&window_id).is_some_and(|ui| {
            matches!(
                ui.overlay,
                Overlay::Workspaces(WorkspacesOverlay {
                    mode: WorkspacesMode::SavePrompt { .. },
                    ..
                })
            )
        });

        if is_save_prompt {
            match &event.logical_key {
                Key::Named(WK::Escape) => {
                    self.with_window(window_id, |ui| {
                        if let Overlay::Workspaces(ws) = &mut ui.overlay {
                            ws.cancel_save_prompt();
                        }
                        ui.window.request_redraw();
                    });
                }
                Key::Named(WK::Enter) => {
                    let raw = self
                        .windows
                        .get(&window_id)
                        .and_then(|ui| match &ui.overlay {
                            Overlay::Workspaces(WorkspacesOverlay {
                                mode: WorkspacesMode::SavePrompt { buffer },
                                ..
                            }) => Some(buffer.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    let result = self.save_workspace_by_name(&raw);
                    let dir = self.state_paths.workspaces_dir();
                    let active = self.active_workspace.clone();
                    let items = workspaces::list_workspaces(&dir, active.as_deref());
                    self.with_window(window_id, |ui| {
                        if let Overlay::Workspaces(ws) = &mut ui.overlay {
                            ws.cancel_save_prompt();
                            ws.refresh(active, items);
                            match result {
                                Ok(name) => {
                                    ws.notice = Some((format!("saved workspace `{name}`"), false));
                                }
                                Err(err) => {
                                    ws.notice = Some((err, true));
                                }
                            }
                        }
                        ui.window.request_redraw();
                    });
                }
                Key::Named(WK::Backspace) => {
                    self.with_window(window_id, |ui| {
                        if let Overlay::Workspaces(WorkspacesOverlay {
                            mode: WorkspacesMode::SavePrompt { buffer },
                            ..
                        }) = &mut ui.overlay
                        {
                            buffer.pop();
                        }
                        ui.window.request_redraw();
                    });
                }
                Key::Character(text)
                    if self.mods.control_key() && text.eq_ignore_ascii_case("u") =>
                {
                    self.with_window(window_id, |ui| {
                        if let Overlay::Workspaces(WorkspacesOverlay {
                            mode: WorkspacesMode::SavePrompt { buffer },
                            ..
                        }) = &mut ui.overlay
                        {
                            buffer.clear();
                        }
                        ui.window.request_redraw();
                    });
                }
                Key::Character(text) if !self.mods.control_key() => {
                    if let Some(ch) = text.chars().next()
                        && !ch.is_control()
                    {
                        self.with_window(window_id, |ui| {
                            if let Overlay::Workspaces(WorkspacesOverlay {
                                mode: WorkspacesMode::SavePrompt { buffer },
                                ..
                            }) = &mut ui.overlay
                                && buffer.chars().count() < 64
                            {
                                buffer.push(ch);
                            }
                            ui.window.request_redraw();
                        });
                    }
                }
                _ => {}
            }
            return;
        }

        enum WsKey {
            Close,
            Switch,
            StartSave,
            Delete,
            Move(i32),
            ClearFilter,
            Backspace,
            Char(char),
        }

        let alt_not_altgr = self.mods.alt_key()
            && !self.mods.control_key()
            && !keys::altgr_composition_of(event, self.mods);
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => WsKey::Close,
            Key::Named(WK::Enter) => WsKey::Switch,
            Key::Named(WK::Delete) => WsKey::Delete,
            Key::Named(WK::ArrowUp) => WsKey::Move(-1),
            Key::Named(WK::ArrowDown) => WsKey::Move(1),
            Key::Named(WK::PageUp) => WsKey::Move(-8),
            Key::Named(WK::PageDown) => WsKey::Move(8),
            Key::Named(WK::Backspace) => WsKey::Backspace,
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if self.mods.control_key() {
                    match ch.to_ascii_lowercase() {
                        's' => WsKey::StartSave,
                        'd' => WsKey::Delete,
                        'p' | 'k' => WsKey::Move(-1),
                        'n' | 'j' => WsKey::Move(1),
                        'u' => WsKey::ClearFilter,
                        _ => return,
                    }
                } else if alt_not_altgr || ch.is_control() {
                    return;
                } else {
                    WsKey::Char(ch)
                }
            }
            _ => return,
        };

        enum PendingWsAction {
            None,
            Switch(String),
            Delete(String),
        }

        let action = self
            .with_window(window_id, |ui| {
                let Overlay::Workspaces(ws) = &mut ui.overlay else {
                    return PendingWsAction::None;
                };
                let mut pending = PendingWsAction::None;
                match key {
                    WsKey::Close => ui.overlay = Overlay::None,
                    WsKey::Switch => {
                        if let Some(selected) = ws.selected_workspace() {
                            pending = PendingWsAction::Switch(selected.name.clone());
                            ui.overlay = Overlay::None;
                        }
                    }
                    WsKey::StartSave => ws.start_save_prompt(),
                    WsKey::Delete => {
                        if let Some(selected) = ws.selected_workspace() {
                            pending = PendingWsAction::Delete(selected.name.clone());
                        }
                    }
                    WsKey::Move(delta) => ws.move_selection(delta),
                    WsKey::ClearFilter => ws.clear_filter(),
                    WsKey::Backspace => ws.pop_filter(),
                    WsKey::Char(ch) => ws.push_filter(ch),
                }
                ui.window.request_redraw();
                pending
            })
            .unwrap_or(PendingWsAction::None);

        match action {
            PendingWsAction::None => {}
            PendingWsAction::Switch(name) => {
                if let Err(error) = self.switch_workspace(event_loop, &name) {
                    self.with_window(window_id, |ui| ui.set_status(error));
                }
            }
            PendingWsAction::Delete(name) => {
                let result = self.delete_workspace_by_name(&name);
                let dir = self.state_paths.workspaces_dir();
                let active = self.active_workspace.clone();
                let items = workspaces::list_workspaces(&dir, active.as_deref());
                self.with_window(window_id, |ui| {
                    if let Overlay::Workspaces(ws) = &mut ui.overlay {
                        ws.refresh(active, items);
                        match result {
                            Ok(deleted) => {
                                ws.notice = Some((format!("deleted workspace `{deleted}`"), false));
                            }
                            Err(err) => ws.notice = Some((err, true)),
                        }
                    }
                    ui.window.request_redraw();
                });
            }
        }
    }

    fn open_keyboard_shortcuts(&mut self, window_id: WinitWindowId) {
        let keys_map = self.config.config().keys.clone();
        self.with_window(window_id, |ui| {
            let mut overlay = ShortcutsOverlay::new(&keys_map);
            let rows = crate::ui::shortcuts_visible_rows(ui.size, ui.metrics);
            overlay.set_visible_rows(rows);
            ui.overlay = Overlay::Shortcuts(overlay);
            ui.window.request_redraw();
        });
    }

    fn handle_shortcuts_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};

        let is_recording = self.windows.get(&window_id).is_some_and(|ui| {
            matches!(
                ui.overlay,
                Overlay::Shortcuts(ShortcutsOverlay {
                    mode: ShortcutsMode::Recording { .. },
                    ..
                })
            )
        });

        if is_recording {
            let no_mods = !self.mods.control_key()
                && !self.mods.alt_key()
                && !self.mods.shift_key()
                && !self.mods.super_key();
            if no_mods && matches!(event.logical_key, Key::Named(WK::Escape)) {
                self.with_window(window_id, |ui| {
                    if let Overlay::Shortcuts(shortcuts) = &mut ui.overlay {
                        shortcuts.cancel_recording();
                    }
                    ui.window.request_redraw();
                });
                return;
            }
            if no_mods && matches!(event.logical_key, Key::Named(WK::Backspace)) {
                let mutation = self
                    .with_window(window_id, |ui| {
                        let Overlay::Shortcuts(shortcuts) = &mut ui.overlay else {
                            return None;
                        };
                        let action = match shortcuts.mode {
                            ShortcutsMode::Recording { action, .. } => Some(action),
                            ShortcutsMode::Browse => None,
                        };
                        shortcuts.cancel_recording();
                        ui.window.request_redraw();
                        action.map(|action| ShortcutsMutation::Unbind { action })
                    })
                    .flatten();
                if let Some(mutation) = mutation {
                    self.apply_shortcuts_mutation(window_id, mutation);
                }
                return;
            }
            let Some(chord) = keys::chord_of(event, self.mods) else {
                return;
            };
            let mutation = self
                .with_window(window_id, |ui| {
                    let Overlay::Shortcuts(shortcuts) = &mut ui.overlay else {
                        return None;
                    };
                    let mutation = shortcuts.record_chord(chord);
                    ui.window.request_redraw();
                    mutation
                })
                .flatten();
            if let Some(mutation) = mutation {
                self.apply_shortcuts_mutation(window_id, mutation);
            }
            return;
        }

        enum BrowseKey {
            CloseOrClear,
            Record,
            Unbind,
            ResetAction,
            ResetAll,
            Move(i32),
            JumpTop,
            JumpBottom,
            ClearFilter,
            Backspace,
            Char(char),
        }

        let alt_not_altgr = self.mods.alt_key()
            && !self.mods.control_key()
            && !keys::altgr_composition_of(event, self.mods);
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => BrowseKey::CloseOrClear,
            Key::Named(WK::Enter) => BrowseKey::Record,
            Key::Named(WK::Delete) => BrowseKey::Unbind,
            Key::Named(WK::ArrowUp) => BrowseKey::Move(-1),
            Key::Named(WK::ArrowDown) => BrowseKey::Move(1),
            Key::Named(WK::PageUp) => BrowseKey::Move(-8),
            Key::Named(WK::PageDown) => BrowseKey::Move(8),
            Key::Named(WK::Home) => BrowseKey::JumpTop,
            Key::Named(WK::End) => BrowseKey::JumpBottom,
            Key::Named(WK::Backspace) => BrowseKey::Backspace,
            Key::Named(WK::Space) if !self.mods.control_key() && !alt_not_altgr => {
                BrowseKey::Char(' ')
            }
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if self.mods.control_key() {
                    match ch.to_ascii_lowercase() {
                        'r' if self.mods.shift_key() => BrowseKey::ResetAll,
                        'r' => BrowseKey::ResetAction,
                        'x' => BrowseKey::Unbind,
                        'u' => BrowseKey::ClearFilter,
                        'p' | 'k' => BrowseKey::Move(-1),
                        'n' | 'j' => BrowseKey::Move(1),
                        _ => return,
                    }
                } else if alt_not_altgr {
                    return;
                } else {
                    BrowseKey::Char(ch)
                }
            }
            _ => return,
        };

        let mutation = self
            .with_window(window_id, |ui| {
                let Overlay::Shortcuts(shortcuts) = &mut ui.overlay else {
                    return None;
                };
                let visible = shortcuts.visible_rows;
                let mut result = None;
                match key {
                    BrowseKey::CloseOrClear => {
                        if !shortcuts.query.is_empty() {
                            shortcuts.clear_filter();
                        } else {
                            ui.overlay = Overlay::None;
                        }
                    }
                    BrowseKey::Record => {
                        shortcuts.start_recording();
                    }
                    BrowseKey::Unbind => {
                        if let Some(row) = shortcuts.selected_row() {
                            result = Some(ShortcutsMutation::Unbind { action: row.action });
                        }
                    }
                    BrowseKey::ResetAction => {
                        if let Some(row) = shortcuts.selected_row() {
                            result = Some(ShortcutsMutation::ResetAction { action: row.action });
                        }
                    }
                    BrowseKey::ResetAll => {
                        result = Some(ShortcutsMutation::ResetAll);
                    }
                    BrowseKey::Move(delta) => shortcuts.move_selection(delta, visible),
                    BrowseKey::JumpTop => shortcuts.jump_top(),
                    BrowseKey::JumpBottom => shortcuts.jump_bottom(),
                    BrowseKey::ClearFilter => shortcuts.clear_filter(),
                    BrowseKey::Backspace => shortcuts.pop_filter(),
                    BrowseKey::Char(ch) => shortcuts.push_filter(ch),
                }
                ui.window.request_redraw();
                result
            })
            .flatten();

        if let Some(mutation) = mutation {
            self.apply_shortcuts_mutation(window_id, mutation);
        }
    }

    fn apply_shortcuts_mutation(&mut self, window_id: WinitWindowId, mutation: ShortcutsMutation) {
        let notice = match &mutation {
            ShortcutsMutation::SetBinding {
                action,
                chord,
                unbind_conflict,
            } => match unbind_conflict {
                Some(conflict) => format!(
                    "Saved `{}` -> {chord} (unbound `{}`)",
                    action.label(),
                    conflict.label()
                ),
                None => format!("Saved `{}` -> {chord}", action.label()),
            },
            ShortcutsMutation::Unbind { action } => {
                format!("Unbound `{}`", action.label())
            }
            ShortcutsMutation::ResetAction { action } => {
                format!("Reset `{}` to default", action.label())
            }
            ShortcutsMutation::ResetAll => "Reset all shortcuts to defaults".to_owned(),
        };

        let result = self.config.update(|config| match mutation {
            ShortcutsMutation::SetBinding {
                action,
                chord,
                unbind_conflict,
            } => {
                config.keys.insert(action.as_str().to_owned(), chord);
                if let Some(other) = unbind_conflict {
                    config.keys.remove(other.as_str());
                }
            }
            ShortcutsMutation::Unbind { action } => {
                config.keys.remove(action.as_str());
            }
            ShortcutsMutation::ResetAction { action } => {
                let defaults = astraterm_config::keys::default_keybindings();
                if let Some(chord) = defaults.get(action.as_str()) {
                    config
                        .keys
                        .insert(action.as_str().to_owned(), chord.clone());
                } else {
                    config.keys.remove(action.as_str());
                }
            }
            ShortcutsMutation::ResetAll => {
                config.keys = astraterm_config::keys::default_keybindings();
            }
        });

        match result {
            Ok(_) => {
                self.apply_config();
                let updated_keys = self.config.config().keys.clone();
                self.with_window(window_id, |ui| {
                    if let Overlay::Shortcuts(shortcuts) = &mut ui.overlay {
                        shortcuts.sync_keys(&updated_keys);
                        shortcuts.notice = Some((notice.clone(), false));
                    }
                    ui.window.request_redraw();
                });
                self.announce_feedback(Some(window_id), "AstraTerm", notice);
            }
            Err(error) => {
                let message = format!("Could not save shortcut: {error}");
                self.with_window(window_id, |ui| {
                    if let Overlay::Shortcuts(shortcuts) = &mut ui.overlay {
                        shortcuts.notice = Some((message, true));
                    }
                    ui.window.request_redraw();
                });
            }
        }
    }

    fn handle_settings_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};
        let shift = self.mods.shift_key();
        let ctrl = self.mods.control_key();
        let key = match &event.logical_key {
            Key::Named(WK::ArrowUp) => PanelKey::Up,
            Key::Named(WK::ArrowDown) => PanelKey::Down,
            Key::Named(WK::ArrowLeft) => {
                if shift {
                    PanelKey::ShiftLeft
                } else {
                    PanelKey::Left
                }
            }
            Key::Named(WK::ArrowRight) => {
                if shift {
                    PanelKey::ShiftRight
                } else {
                    PanelKey::Right
                }
            }
            Key::Named(WK::PageUp) => PanelKey::PageUp,
            Key::Named(WK::PageDown) => PanelKey::PageDown,
            Key::Named(WK::Home) => PanelKey::Home,
            Key::Named(WK::End) => PanelKey::End,
            Key::Named(WK::Enter) => PanelKey::Enter,
            Key::Named(WK::Escape) => PanelKey::Escape,
            Key::Named(WK::Tab) => {
                if shift {
                    PanelKey::ShiftTab
                } else {
                    PanelKey::Tab
                }
            }
            Key::Named(WK::Backspace) => PanelKey::Backspace,
            Key::Named(WK::Space) if !ctrl => PanelKey::Char(' '),
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if ctrl {
                    match ch.to_ascii_lowercase() {
                        's' => PanelKey::SaveShortcut,
                        'r' => PanelKey::ResetSection,
                        _ => return,
                    }
                } else {
                    PanelKey::Char(ch)
                }
            }
            _ => return,
        };

        let Some(action) = self
            .with_window(window_id, |ui| match &mut ui.overlay {
                Overlay::Settings(panel) => Some(panel.handle_key(key)),
                _ => None,
            })
            .flatten()
        else {
            return;
        };

        self.apply_settings_action(window_id, action);
    }

    fn apply_settings_action(&mut self, window_id: WinitWindowId, action: PanelAction) {
        match action {
            PanelAction::Consumed => {}
            PanelAction::Close => {
                self.with_window(window_id, |ui| ui.overlay = Overlay::None);
                // A previewed palette that was never saved must not survive the panel.
                self.apply_config();
            }
            PanelAction::Revert => {
                self.with_window(window_id, |ui| {
                    if let Overlay::Settings(panel) = &mut ui.overlay {
                        panel.revert();
                    }
                });
                // Undo any palette that was being previewed.
                self.apply_config();
            }
            PanelAction::PreviewPalette(palette) => {
                for ui in self.windows.values_mut() {
                    ui.theme.palette = palette.as_ref().clone();
                    ui.renderer.invalidate_text_cache();
                    ui.window.request_redraw();
                }
            }
            PanelAction::SaveTheme { name, palette } => {
                let dir = self.config.themes_dir().to_path_buf();
                match astraterm_config::save_theme(&dir, &name, *palette) {
                    Ok((stem, _)) => {
                        self.config.refresh_themes();
                        match self
                            .config
                            .update(|config| config.appearance.theme = stem.clone())
                        {
                            Ok(_) => {
                                self.apply_config();
                                let themes = self.config.themes().to_vec();
                                let issues = self.config.issues().to_vec();
                                let config = self.config.config().clone();
                                self.with_window(window_id, |ui| {
                                    if let Overlay::Settings(panel) = &mut ui.overlay {
                                        panel.set_themes(themes);
                                        panel.on_saved(&config, issues);
                                    }
                                });
                                self.announce_feedback(
                                    Some(window_id),
                                    "AstraTerm",
                                    save_feedback("theme", Ok(())),
                                );
                            }
                            Err(error) => {
                                let message = format!("theme saved but not selected: {error}");
                                self.panel_feedback(window_id, message);
                            }
                        }
                    }
                    Err(error) => {
                        let message = save_feedback("theme", Err(error.to_string()));
                        self.panel_feedback(window_id, message);
                    }
                }
            }
            PanelAction::CopyText(text) => {
                self.queue_copy(window_id, EXPLICIT_CLIPBOARD, text.clone());
                self.with_window(window_id, |ui| {
                    if let Overlay::Settings(panel) = &mut ui.overlay {
                        panel.set_message(format!("copied {text}"));
                    }
                    ui.set_status(format!("copied {text}"));
                });
            }
            PanelAction::Message(message) => {
                self.with_window(window_id, |ui| {
                    if let Overlay::Settings(panel) = &mut ui.overlay {
                        panel.set_message(message);
                    }
                });
            }
            PanelAction::Save(draft) => match self.config.replace(*draft) {
                Ok(_) => {
                    let config = self.config.config().clone();
                    let issues = self.config.issues().to_vec();
                    self.with_window(window_id, |ui| {
                        if let Overlay::Settings(panel) = &mut ui.overlay {
                            panel.on_saved(&config, issues);
                        }
                    });
                    self.apply_config();
                    self.announce_feedback(
                        Some(window_id),
                        "AstraTerm",
                        save_feedback("settings", Ok(())),
                    );
                }
                Err(SaveError::Invalid(issues)) => {
                    let detail = issues
                        .first()
                        .map(|issue| issue.describe())
                        .unwrap_or_default();
                    let message = save_feedback("settings", Err(detail));
                    self.with_window(window_id, |ui| {
                        if let Overlay::Settings(panel) = &mut ui.overlay {
                            panel.set_message(message.clone());
                            panel.set_issues(issues);
                        }
                    });
                    self.announce_feedback(Some(window_id), "AstraTerm", message);
                }
                Err(SaveError::ExternalChange) => {
                    let message =
                        save_feedback("settings", Err(SaveError::ExternalChange.to_string()));
                    self.panel_feedback(window_id, message);
                }
                Err(SaveError::Write(error)) => {
                    let message = save_feedback("settings", Err(error.to_string()));
                    self.panel_feedback(window_id, message);
                }
            },
        }
        self.with_window(window_id, |ui| ui.window.request_redraw());
    }

    fn handle_settings_click(&mut self, window_id: WinitWindowId, x: f64, y: f64) {
        let shift = self.mods.shift_key();
        let outcome = self
            .with_window(window_id, |ui| {
                let size = ui.size;
                let metrics = ui.metrics;
                let Overlay::Settings(panel) = &mut ui.overlay else {
                    return None;
                };
                if let Some(target_section) =
                    hit_test_settings_tab(size, metrics, panel.section, x, y)
                {
                    panel.select_section(target_section);
                    panel.set_color_list_visible_rows(colors_visible_rows(size, metrics));
                    return Some((PanelAction::Consumed, None));
                }
                if panel.section != Section::Colors {
                    return None;
                }

                let layout = ColorsLayout::build(size, metrics, panel);
                let hit = layout.hit_test(x, y)?;
                if panel.is_editing_theme_name()
                    && matches!(
                        hit,
                        ColorsHit::ThemePrev
                            | ColorsHit::ThemeNext
                            | ColorsHit::SaveTheme
                            | ColorsHit::ResetTheme
                    )
                {
                    return Some((PanelAction::Consumed, None));
                }

                let mut drag = None;
                let action = match hit {
                    ColorsHit::SectionTab(section) => {
                        panel.select_section(section);
                        PanelAction::Consumed
                    }
                    ColorsHit::ThemePrev => panel.step_theme(-1),
                    ColorsHit::ThemeNext => panel.step_theme(1),
                    ColorsHit::SaveTheme => {
                        panel.start_save_theme();
                        PanelAction::Consumed
                    }
                    ColorsHit::ResetTheme => panel.reset_all_colors(),
                    ColorsHit::Entry(entry) => {
                        panel.select_palette_entry(entry);
                        PanelAction::Consumed
                    }
                    ColorsHit::SvSquare => {
                        drag = Some(ColorDragTarget::SvSquare);
                        let (s, v) = layout.sv_at(x, y);
                        panel.set_current_color_sv(s, v)
                    }
                    ColorsHit::HexBox => {
                        panel.start_hex_edit();
                        PanelAction::Consumed
                    }
                    ColorsHit::CopyHex => {
                        PanelAction::CopyText(panel.palette_entry().get(panel.palette()).to_hex())
                    }
                    ColorsHit::RevertColor => panel.revert_current_color(),
                    ColorsHit::Model(model) => {
                        panel.set_color_model(model);
                        PanelAction::Consumed
                    }
                    ColorsHit::SliderDec(ch) => {
                        panel.set_active_slider(ch);
                        panel.step_channel(ch, if shift { -10 } else { -1 })
                    }
                    ColorsHit::SliderInc(ch) => {
                        panel.set_active_slider(ch);
                        panel.step_channel(ch, if shift { 10 } else { 1 })
                    }
                    ColorsHit::SliderTrack(ch) => {
                        drag = Some(ColorDragTarget::Channel(ch));
                        let frac = layout.slider_fraction_at(ch, x);
                        panel.set_channel_fraction(ch, frac)
                    }
                    ColorsHit::HueBar => {
                        drag = Some(ColorDragTarget::HueBar);
                        let hue = layout.hue_at(x);
                        panel.set_current_color_hue(hue)
                    }
                    ColorsHit::AnsiSwatch(slot) => {
                        let color = panel.palette().ansi[slot];
                        panel.set_current_color_rgb(color)
                    }
                };
                if let Some(target) = drag {
                    ui.drag = DragState::ColorPicker(target);
                }
                Some((action, drag))
            })
            .flatten();

        if let Some((action, _)) = outcome {
            self.apply_settings_action(window_id, action);
        }
    }

    fn apply_color_drag(
        &mut self,
        window_id: WinitWindowId,
        target: ColorDragTarget,
        x: f64,
        y: f64,
    ) {
        let action = self
            .with_window(window_id, |ui| {
                let size = ui.size;
                let metrics = ui.metrics;
                let Overlay::Settings(panel) = &mut ui.overlay else {
                    return None;
                };
                if panel.section != Section::Colors {
                    return None;
                }
                let layout = ColorsLayout::build(size, metrics, panel);
                let action = match target {
                    ColorDragTarget::SvSquare => {
                        let (s, v) = layout.sv_at(x, y);
                        panel.set_current_color_sv(s, v)
                    }
                    ColorDragTarget::HueBar => {
                        let hue = layout.hue_at(x);
                        panel.set_current_color_hue(hue)
                    }
                    ColorDragTarget::Channel(ch) => {
                        let frac = layout.slider_fraction_at(ch, x);
                        panel.set_channel_fraction(ch, frac)
                    }
                };
                Some(action)
            })
            .flatten();

        if let Some(action) = action {
            self.apply_settings_action(window_id, action);
        }
    }

    fn handle_confirm_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: &winit::event::KeyEvent,
    ) {
        use winit::keyboard::{Key, NamedKey as WK};
        let answer = match &event.logical_key {
            Key::Named(WK::Escape) => Some(false),
            Key::Named(WK::Enter) => Some(true),
            Key::Character(text) => {
                let ch = text.chars().next().unwrap_or(' ').to_ascii_lowercase();
                if ch == 'y' {
                    Some(true)
                } else if ch == 'n' {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(confirmed) = answer else { return };
        let action = self
            .with_window(window_id, |ui| {
                let action = match &ui.overlay {
                    Overlay::Confirm(dialog) => Some(dialog.action),
                    _ => None,
                };
                ui.overlay = Overlay::None;
                ui.window.request_redraw();
                action
            })
            .flatten();
        let Some(action) = action else { return };
        if !confirmed {
            return;
        }
        match action {
            PendingAction::ClosePane(pane) => self.close_pane(window_id, pane),
            PendingAction::CloseTab(tab) => self.close_tab(window_id, tab),
            PendingAction::CloseWindow(id) => {
                let target = self
                    .windows
                    .values()
                    .find(|ui| ui.id == id)
                    .map(|ui| ui.window.id());
                match target {
                    Some(winit_id) => self.close_window(event_loop, winit_id),
                    // The window disappeared while the prompt was open.
                    None => self.finish(event_loop),
                }
            }
            PendingAction::Quit => self.finish(event_loop),
        }
    }

    fn handle_rename_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};
        enum RenameKey {
            Char(char),
            Backspace,
            Commit,
            Cancel,
        }
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => RenameKey::Cancel,
            Key::Named(WK::Enter) => RenameKey::Commit,
            Key::Named(WK::Backspace) => RenameKey::Backspace,
            Key::Named(WK::Space) => RenameKey::Char(' '),
            Key::Character(text) => match text.chars().next() {
                Some(ch) => RenameKey::Char(ch),
                None => return,
            },
            _ => return,
        };

        let committed = self
            .with_window(window_id, |ui| {
                let Overlay::Rename(rename) = &mut ui.overlay else {
                    return None;
                };
                match key {
                    RenameKey::Cancel => {
                        ui.overlay = Overlay::None;
                        ui.window.request_redraw();
                        None
                    }
                    RenameKey::Backspace => {
                        rename.pop();
                        ui.window.request_redraw();
                        None
                    }
                    RenameKey::Char(ch) => {
                        rename.push(ch);
                        ui.window.request_redraw();
                        None
                    }
                    RenameKey::Commit => {
                        let tab = rename.tab;
                        let title = rename.committed_title();
                        ui.overlay = Overlay::None;
                        Some((tab, title))
                    }
                }
            })
            .flatten();
        if let Some((tab, title)) = committed {
            let is_mosaic = self
                .with_window(window_id, |ui| {
                    if let Some(target) = ui.tab_mut(tab) {
                        target.title = title;
                    }
                    ui.window.request_redraw();
                    ui.workspace.tab(tab).is_some()
                })
                .unwrap_or(false);
            if is_mosaic {
                self.persist_workspace();
            }
        }
    }

    fn handle_search_key(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        use winit::keyboard::{Key, NamedKey as WK};
        enum SearchKey {
            Char(char),
            Backspace,
            Next,
            Previous,
            ToggleCase,
            ToggleRegex,
            Close,
        }
        let alt_not_altgr = self.mods.alt_key()
            && !self.mods.control_key()
            && !keys::altgr_composition_of(event, self.mods);
        let key = match &event.logical_key {
            Key::Named(WK::Escape) => SearchKey::Close,
            Key::Named(WK::Enter) => {
                if self.mods.shift_key() {
                    SearchKey::Previous
                } else {
                    SearchKey::Next
                }
            }
            Key::Named(WK::Backspace) => SearchKey::Backspace,
            Key::Named(WK::ArrowDown) => SearchKey::Next,
            Key::Named(WK::ArrowUp) => SearchKey::Previous,
            Key::Named(WK::Space) if !self.mods.control_key() && !alt_not_altgr => {
                SearchKey::Char(' ')
            }
            Key::Character(text) => {
                let Some(ch) = text.chars().next() else {
                    return;
                };
                if self.mods.control_key() && ch.eq_ignore_ascii_case(&'g') {
                    if self.mods.shift_key() {
                        SearchKey::Previous
                    } else {
                        SearchKey::Next
                    }
                } else if alt_not_altgr && ch.eq_ignore_ascii_case(&'c') {
                    SearchKey::ToggleCase
                } else if alt_not_altgr && ch.eq_ignore_ascii_case(&'r') {
                    SearchKey::ToggleRegex
                } else if self.mods.control_key() || alt_not_altgr {
                    return;
                } else {
                    SearchKey::Char(ch)
                }
            }
            _ => return,
        };

        match key {
            SearchKey::Close => {
                self.with_window(window_id, |ui| {
                    ui.overlay = Overlay::None;
                    ui.window.request_redraw();
                });
            }
            SearchKey::Next => self.step_search(window_id, true),
            SearchKey::Previous => self.step_search(window_id, false),
            SearchKey::ToggleCase | SearchKey::ToggleRegex => {
                let query = self
                    .with_window(window_id, |ui| {
                        let Overlay::Search(search) = &mut ui.overlay else {
                            return None;
                        };
                        match key {
                            SearchKey::ToggleCase => search.case_sensitive = !search.case_sensitive,
                            SearchKey::ToggleRegex => search.regex = !search.regex,
                            _ => {}
                        }
                        search.current = 0;
                        Some(search.query.clone())
                    })
                    .flatten();
                if let Some(query) = query {
                    self.refresh_highlights(window_id, &query);
                }
            }
            SearchKey::Backspace | SearchKey::Char(_) => {
                let query = self
                    .with_window(window_id, |ui| {
                        let Overlay::Search(search) = &mut ui.overlay else {
                            return None;
                        };
                        match key {
                            SearchKey::Backspace => {
                                search.query.pop();
                            }
                            SearchKey::Char(ch) => search.query.push(ch),
                            _ => {}
                        }
                        search.current = 0;
                        Some(search.query.clone())
                    })
                    .flatten();
                let Some(query) = query else { return };
                self.refresh_highlights(window_id, &query);
            }
        }
    }

    fn refresh_highlights(&mut self, window_id: WinitWindowId, query: &str) {
        let (case_sensitive, regex) = self
            .windows
            .get(&window_id)
            .and_then(|ui| match &ui.overlay {
                Overlay::Search(search) => Some((search.case_sensitive, search.regex)),
                _ => None,
            })
            .unwrap_or((false, false));
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let result = self
            .sessions
            .for_pane_mut(pane)
            .map(|session| {
                let result = astraterm_terminal::search::find_all(
                    &session.engine,
                    query,
                    case_sensitive,
                    regex,
                );
                let mut current = 0usize;
                if let Ok(ref hits) = result
                    && !hits.is_empty()
                {
                    let rows = session.engine.size().1 as i32;
                    let offset = session.engine.display_offset() as i32;
                    let visible_bottom = rows - 1 - offset;
                    current = hits
                        .iter()
                        .rposition(|hit| hit.line <= visible_bottom)
                        .unwrap_or(hits.len() - 1);
                    let (top, _) = session.engine.line_range();
                    let max_offset = (-top).max(0);
                    let desired = (rows / 2 - hits[current].line).clamp(0, max_offset);
                    let delta = desired - offset;
                    if delta != 0 {
                        session.engine.scroll_display(delta);
                    }
                }
                (result, current)
            })
            .unwrap_or((Ok(Vec::new()), 0));
        let (hits, regex_error, current) = match result {
            (Ok(hits), current) => (hits, None, current),
            (Err(error), _) => (Vec::new(), Some(error), 0),
        };
        self.with_window(window_id, |ui| {
            if let Overlay::Search(search) = &mut ui.overlay {
                search.hits = hits;
                search.regex_error = regex_error;
                search.current = if search.hits.is_empty() {
                    0
                } else {
                    current.min(search.hits.len() - 1)
                };
                ui.searches.insert(pane, search.clone());
            }
            ui.window.request_redraw();
        });
    }

    fn handle_terminal_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: &winit::event::KeyEvent,
    ) {
        if !self.literal_next
            && let Some(chord) = keys::chord_of(event, self.mods)
            && let Some(action) = self.keymap.action_for(&chord)
            && let Some(command) = keys::command_for(action)
        {
            tracing::debug!(?chord, %action, "shortcut");
            let command = self.substitute_context(window_id, action, command);
            self.dispatch(event_loop, command);
            return;
        }
        self.literal_next = false;

        let targets = self.target_panes_with_modes(window_id);
        if targets.is_empty() {
            return;
        }
        let Some(press) = keys::key_press(event, self.mods) else {
            return;
        };
        let is_char_press = matches!(press.key, TermKey::Char(_));
        let mut wrote_any = false;
        for (pane, modes) in targets {
            // A held key is a repeat only for the Kitty protocol. Everywhere else a
            // repeat is just another press, exactly as xterm always behaved.
            let pane_press = if event.repeat && keys::forwards_release(modes) {
                press.with_event(KeyEventType::Repeat)
            } else {
                press
            };
            let bytes = encode_key(pane_press, modes);
            if bytes.is_empty() {
                continue;
            }
            if let Some(session) = self.sessions.for_pane_mut(pane) {
                session.write(&bytes);
                wrote_any = true;
            }
        }
        // Remembered so a platform that also commits this character through the
        // input method does not make the PTY insert it twice.
        if wrote_any
            && is_char_press
            && let Some(text) = event.text.as_ref()
        {
            let text = text.to_string();
            let now = Instant::now();
            self.with_window(window_id, |ui| ui.last_key_text = Some((text, now)));
        }
    }

    /// Delivers text the platform composed (dead keys, input methods) to the pane.
    ///
    /// The text is written as raw UTF-8: it never passes through the shortcut or
    /// key-encoding paths, so `|` from `AltGr+1` and `á` from a dead key reach the
    /// child process unchanged.
    fn handle_ime(&mut self, window_id: WinitWindowId, ime: Ime) {
        // S4: the composition in progress is window state that the next frame paints at
        // the cursor. A frame is owed whenever it changes, including when it disappears,
        // because the cells it covered have to be painted as they were again.
        self.with_window(window_id, |ui| {
            let next = crate::ime::apply_preedit(ui.preedit.take(), &ime);
            if ui.preedit != next {
                ui.preedit = next;
                ui.window.request_redraw();
            }
        });
        match ime {
            Ime::Commit(text) => {
                self.commit_composed_text(window_id, &text);
                self.sync_ime_area(window_id);
            }
            Ime::Preedit(text, _) => {
                tracing::trace!(preedit = %text, "ime preedit");
                // A preedit update re-anchors the candidate window at the caret, so the
                // platform is told again even though the cell did not move.
                self.resend_ime_area(window_id);
            }
            // A fresh input-method session starts with no caret at all.
            Ime::Enabled => self.resend_ime_area(window_id),
            Ime::Disabled => {}
        }
    }

    fn commit_composed_text(&mut self, window_id: WinitWindowId, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(ui) = self.windows.get(&window_id) else {
            return;
        };
        // Overlays (search, settings, rename, confirmation) read their own text
        // input from key events and never receive composed terminal text.
        if !matches!(ui.overlay, Overlay::None) {
            return;
        }
        let targets = ui.input_target_panes();
        if targets.is_empty() {
            return;
        }
        let last = ui
            .last_key_text
            .as_ref()
            .map(|(written, at)| (written.as_str(), *at));
        if keys::commit_repeats_key(text, last, Instant::now()) {
            return;
        }
        let bytes = text.as_bytes();
        for pane in targets {
            if let Some(session) = self.sessions.for_pane_mut(pane) {
                session.write(bytes);
            }
        }
    }

    /// Sends a key release to the focused PTY when the application asked for it.
    ///
    /// `REPORT_EVENT_TYPES` (Kitty flag 2) is the only mode that gives a release an
    /// encoding; without it `encode_key` returns nothing, so an xterm session sees
    /// exactly one event per key, as before.
    fn handle_key_release(&mut self, window_id: WinitWindowId, event: &winit::event::KeyEvent) {
        let Some(ui) = self.windows.get(&window_id) else {
            return;
        };
        if !matches!(ui.overlay, Overlay::None) {
            return;
        }
        let targets = self.target_panes_with_modes(window_id);
        if targets.is_empty() {
            return;
        }
        let Some(press) = keys::key_press(event, self.mods) else {
            return;
        };
        for (pane, modes) in targets {
            if !keys::forwards_release(modes) {
                continue;
            }
            let bytes = encode_key(press.with_event(KeyEventType::Release), modes);
            if bytes.is_empty() {
                continue;
            }
            if let Some(session) = self.sessions.for_pane_mut(pane) {
                session.write(&bytes);
            }
        }
    }

    fn target_panes_with_modes(&self, window_id: WinitWindowId) -> Vec<(PaneId, ModeFlags)> {
        let Some(ui) = self.windows.get(&window_id) else {
            return Vec::new();
        };
        ui.input_target_panes()
            .into_iter()
            .filter_map(|pane| {
                self.sessions
                    .for_pane(pane)
                    .map(|session| (pane, session.engine.modes()))
            })
            .collect()
    }

    /// Replaces placeholder identifiers in a mapped command with the focused pane or
    /// active tab, so [`keys::command_for`] stays a pure mapping.
    fn substitute_context(
        &self,
        window_id: WinitWindowId,
        _action: ActionId,
        command: AppCommand,
    ) -> AppCommand {
        let Some(ui) = self.windows.get(&window_id) else {
            return command;
        };
        let pane = ui.focused_pane().unwrap_or(keys::PaneIdPlaceholder::VALUE);
        let tab = ui.driven_tab_id();
        match command {
            AppCommand::SplitPane { axis, .. } => AppCommand::SplitPane { pane, axis },
            AppCommand::ClosePane { .. } => AppCommand::ClosePane { pane },
            AppCommand::CloseTab { .. } => AppCommand::CloseTab { tab },
            AppCommand::RenameTab { .. } => AppCommand::RenameTab {
                tab,
                title: String::new(),
            },
            other => other,
        }
    }

    // --- Pointer -------------------------------------------------------------

    fn handle_mouse_input(
        &mut self,
        window_id: WinitWindowId,
        state: ElementState,
        button: MouseButton,
    ) {
        // The held button is tracked before every early return below: the release that
        // ends a gesture has to clear it even when the event itself goes to the UI or to
        // a `Shift` selection, or a stale button would make the next motion look like a
        // drag the application never started (S12).
        match state {
            ElementState::Pressed => {
                self.mouse_held = Some(input_button(button));
                // A new gesture reports its first cell even when that cell is the one the
                // previous motion already announced.
                self.mouse_cell.forget();
            }
            ElementState::Released => self.mouse_held = None,
        }
        let Some((x, y)) = self.cursor else { return };
        let Some(ui) = self.windows.get(&window_id) else {
            return;
        };
        if matches!(ui.overlay, Overlay::Settings(_)) {
            if button == MouseButton::Left {
                match state {
                    ElementState::Pressed => self.handle_settings_click(window_id, x, y),
                    ElementState::Released => {
                        self.with_window(window_id, |ui| {
                            if matches!(ui.drag, DragState::ColorPicker(_)) {
                                ui.drag = DragState::None;
                            }
                        });
                    }
                }
            }
            return;
        }
        if matches!(
            ui.overlay,
            Overlay::Confirm(_)
                | Overlay::Settings(_)
                | Overlay::Palette(_)
                | Overlay::CopyMode(_)
                | Overlay::Hints(_)
                | Overlay::Shortcuts(_)
                | Overlay::Workspaces(_)
        ) {
            return;
        }
        if state == ElementState::Pressed && button == MouseButton::Left {
            if let Some(index) = ui.floating_tab_at(x, y) {
                self.with_window(window_id, |ui| {
                    if let Some(floating) = ui.floating.as_mut() {
                        floating.select_index(index);
                    }
                });
                self.after_tab_change(window_id);
                return;
            }
            if let Some(index) = ui.tab_at(x, y) {
                self.with_window(window_id, |ui| ui.workspace.select_index(index));
                self.after_tab_change(window_id);
                return;
            }
        }

        // The pointer resolves the pane under the cursor through `click_pane`, so a
        // click inside the floating terminal also makes that pane the float's active
        // pane: the keys and the next split then follow the pane the user picked
        // instead of whichever pane a split or a close left focused (S7).
        let Some((pane, column, row)) = self.windows.get_mut(&window_id).and_then(|ui| {
            let pane = ui.click_pane(x, y)?;
            let (column, row) = ui.cell_at(pane, x, y)?;
            Some((pane, column, row))
        }) else {
            return;
        };
        // A click can move the focus to another pane, mosaic or floating, and the
        // candidate window follows the cursor of the pane that owns the keyboard.
        self.sync_ime_area(window_id);
        self.sync_search_to_focus(window_id);
        let Some(modes) = self
            .sessions
            .for_pane(pane)
            .map(|session| session.engine.modes())
        else {
            return;
        };

        // The application asked for mouse input: forward it instead of selecting.
        if modes.mouse_reporting() && !self.mods.shift_key() {
            let kind = if state == ElementState::Pressed {
                MouseKind::Press
            } else {
                MouseKind::Release
            };
            let button = input_button(button);
            let event = MouseEvent {
                kind,
                button,
                column,
                row,
                ctrl: self.mods.control_key(),
                alt: self.mods.alt_key(),
                shift: self.mods.shift_key(),
            };
            let bytes = encode_mouse(event, modes);
            if !bytes.is_empty()
                && let Some(session) = self.sessions.for_pane_mut(pane)
            {
                session.write(&bytes);
            }
            return;
        }

        if state == ElementState::Pressed {
            // A middle click pastes the primary selection, the pairing of the X11/Wayland
            // selection with copy-on-select. Placed after the mouse-reporting branch, so a
            // program that asked for mouse input still receives the middle press itself.
            if button == MouseButton::Middle {
                self.paste(window_id, MIDDLE_CLICK_PASTE_SELECTION);
                return;
            }
            if button != MouseButton::Left {
                return;
            }
            if let Some(drag) = self.divider_at(window_id, x, y) {
                self.with_window(window_id, |ui| ui.drag = drag);
                return;
            }
            if self.mods.control_key() && self.try_open_url(window_id, pane, column, row) {
                return;
            }
            self.begin_selection(window_id, pane, column, row);
        } else {
            let selecting = self
                .windows
                .get(&window_id)
                .map(|ui| matches!(ui.drag, DragState::Selection { .. }))
                .unwrap_or(false);
            self.with_window(window_id, |ui| ui.drag = DragState::None);
            // The release ends the gesture, so this is the moment a selection exists to
            // copy: the motions that grew it never reach the clipboard.
            if selecting {
                let config = self.config.config();
                let enabled = config.terminal.copy_on_select;
                // The gesture follows the configured target; the explicit copy above never
                // does. Copying the target out of the config ends the borrow of `self`
                // before the queue below.
                let target = gesture_target(config.terminal.copy_on_select_target);
                // S9: with the setting off no text is built at all — a rectangle over a
                // full screen is hundreds of kilobytes that the next step would drop.
                let text = crate::copy_on_select::selection_for_gesture(enabled, || {
                    self.selection_text(window_id)
                });
                if let Some(text) = self.copy_on_select.completed(enabled, target, text) {
                    self.queue_copy(window_id, target, text);
                }
            }
        }
    }

    /// Divider drag under the pointer, if any.
    ///
    /// The floating terminal is drawn over the mosaic, so a point inside its box
    /// resolves against its own dividers and never against one that lies behind it
    /// (S7).
    fn divider_at(&self, window_id: WinitWindowId, x: f64, y: f64) -> Option<DragState> {
        let ui = self.windows.get(&window_id)?;
        let tolerance = (ui.layout.divider.max(2) as f64) + 2.0;
        if let Some(rect) = ui.floating_rect()
            && rect.contains(x, y)
        {
            return divider_drag_at(&ui.floating_dividers(), rect, tolerance, x, y);
        }
        let tab = ui.workspace.active_tab()?;
        let rect = ui.terminal_rect();
        divider_drag_at(&tab.dividers(rect, ui.layout), rect, tolerance, x, y)
    }

    fn begin_selection(&mut self, window_id: WinitWindowId, pane: PaneId, column: u16, row: u16) {
        let now = Instant::now();
        let previous = self.windows.get(&window_id).and_then(|ui| ui.last_click);
        let count = match previous {
            Some(click)
                if now.duration_since(click.at) < Duration::from_millis(400)
                    && click.column == column
                    && click.row == row =>
            {
                (click.count + 1).min(3)
            }
            _ => 1,
        };
        // S2: a rectangle instead of a range while Alt is held, the modifier the mouse
        // section of the manual documents. It is read where every other mouse modifier
        // already is, and the drag that follows extends whatever kind this press made.
        let block = self.mods.alt_key();
        let delimiters = self.config.config().terminal.word_delimiters.clone();
        // A double click selects the word under the pointer, resolved here against the
        // configured delimiters: the engine's own set is fixed and cannot read the
        // configuration. The row is the visible one the click landed on, and a stale
        // column resolves to no word at all.
        let word = if count == 2 && !block {
            self.sessions.for_pane_mut(pane).and_then(|session| {
                let snapshot = session.snapshot();
                let cells = &snapshot.lines.get(row as usize)?.cells;
                crate::word::word_range(cells, column, &delimiters)
            })
        } else {
            None
        };
        if let Some(session) = self.sessions.for_pane_mut(pane) {
            match (block, word) {
                (true, _) => session.engine.update_selection(
                    column,
                    row,
                    astraterm_terminal::SelectionKind::Block,
                    astraterm_terminal::Side::Left,
                ),
                // A word is a plain selection over exactly the columns the delimiters
                // leave, which is why the semantic kind is not used here.
                (false, Some((start, end))) => {
                    session.engine.update_selection(
                        start,
                        row,
                        astraterm_terminal::SelectionKind::Simple,
                        astraterm_terminal::Side::Left,
                    );
                    session.engine.update_selection(
                        end,
                        row,
                        astraterm_terminal::SelectionKind::SimpleOrExisting,
                        astraterm_terminal::Side::Right,
                    );
                }
                (false, None) => {
                    let kind = match count {
                        3 => astraterm_terminal::SelectionKind::Lines,
                        _ => astraterm_terminal::SelectionKind::Simple,
                    };
                    session.engine.update_selection(
                        column,
                        row,
                        kind,
                        astraterm_terminal::Side::Left,
                    );
                }
            }
        }
        self.with_window(window_id, |ui| {
            ui.drag = DragState::Selection { pane };
            ui.last_click = Some(ClickInfo {
                at: now,
                column,
                row,
                count,
            });
            ui.window.request_redraw();
        });
    }

    fn try_open_url(
        &mut self,
        window_id: WinitWindowId,
        pane: PaneId,
        column: u16,
        row: u16,
    ) -> bool {
        let Some((open_enabled, recorded_cwd)) = self.windows.get(&window_id).map(|ui| {
            let cwd = ui.panes.get(&pane).and_then(|meta| meta.cwd.clone());
            (ui.config.terminal.open_urls_on_click, cwd)
        }) else {
            return false;
        };
        if !open_enabled {
            return false;
        }
        let cwd = self.parent_live_cwd(Some(pane), recorded_cwd);
        let opened = self.sessions.for_pane_mut(pane).and_then(|session| {
            let snapshot = session.snapshot();
            let line = snapshot.lines.get(row as usize)?;
            open_clicked_target(
                snapshot.cell(column, row),
                line,
                column as usize,
                cwd.as_deref(),
                linux::open_url,
                linux::open_path,
            )
        });
        let Some(opened) = opened else { return false };
        let message = match opened.result {
            Ok(()) => format!("opened {}", opened.display),
            Err(error) => error,
        };
        self.with_window(window_id, |ui| ui.set_status(message));
        true
    }

    fn handle_cursor_moved(&mut self, window_id: WinitWindowId, x: f64, y: f64) {
        self.cursor = Some((x, y));
        let Some(drag) = self.windows.get(&window_id).map(|ui| ui.drag.clone()) else {
            return;
        };
        match drag {
            DragState::Selection { pane } => {
                // Motion only grows the selection. The clipboard write belongs to the
                // release that completes the gesture (`CopyOnSelect`), so a drag that
                // moves the pointer fifty times queues nothing.
                let cell = self
                    .windows
                    .get(&window_id)
                    .and_then(|ui| ui.cell_at(pane, x, y));
                if let Some((column, row)) = cell
                    && let Some(session) = self.sessions.for_pane_mut(pane)
                {
                    session.engine.update_selection(
                        column,
                        row,
                        astraterm_terminal::SelectionKind::SimpleOrExisting,
                        astraterm_terminal::Side::Right,
                    );
                }
                self.with_window(window_id, |ui| ui.window.request_redraw());
            }
            DragState::Divider {
                split,
                axis,
                start,
                extent,
                applied,
            } => {
                let current = match axis {
                    SplitAxis::Vertical => x,
                    SplitAxis::Horizontal => y,
                };
                let total = ((current - start) / extent) as f32;
                let delta = total - applied;
                if delta.abs() > 0.002 {
                    self.with_window(window_id, |ui| {
                        // A split identifier is unique in the process, so the tree that
                        // owns the divider is unambiguous: a float drag resizes only the
                        // float's panes, a mosaic drag only the mosaic's (S7).
                        ui.adjust_split_ratio(split.0, delta);
                        ui.drag = DragState::Divider {
                            split,
                            axis,
                            start,
                            extent,
                            applied: total,
                        };
                        ui.window.request_redraw();
                    });
                    self.sync_sizes(window_id);
                }
            }
            DragState::ColorPicker(target) => {
                self.apply_color_drag(window_id, target, x, y);
            }
            DragState::None => {}
        }

        // S12: the application hears about the cell the pointer entered, with the button
        // the drag is holding. The local drag states above only run when the application
        // did not ask for the mouse, so this never competes with a selection.
        self.report_motion(window_id, x, y);
    }

    /// Forwards the cell under the pointer to the application when it asked for motion
    /// (S12).
    ///
    /// Reads the same modes the press does, and `Shift` keeps the pointer for the
    /// selection exactly as it does there (S12.4). The pane is resolved without focusing
    /// it: moving the pointer across a split must not change which pane the keys reach.
    fn report_motion(&mut self, window_id: WinitWindowId, x: f64, y: f64) {
        let Some((pane, column, row)) = self.windows.get(&window_id).and_then(|ui| {
            // An open dialog owns the pointer, the same way the press handler lets it.
            if matches!(ui.overlay, Overlay::Confirm(_) | Overlay::Settings(_)) {
                return None;
            }
            let pane = ui.pane_at(x, y)?;
            let (column, row) = ui.cell_at(pane, x, y)?;
            Some((pane, column, row))
        }) else {
            return;
        };
        let Some(modes) = self
            .sessions
            .for_pane(pane)
            .map(|session| session.engine.modes())
        else {
            return;
        };
        if !motion_report(modes, self.mouse_held, self.mods.shift_key()) {
            return;
        }
        let event = MouseEvent {
            kind: MouseKind::Motion,
            button: self.mouse_held.unwrap_or(input::MouseButton::None),
            column,
            row,
            ctrl: self.mods.control_key(),
            alt: self.mods.alt_key(),
            shift: self.mods.shift_key(),
        };
        let bytes = encode_mouse(event, modes);
        if bytes.is_empty() {
            return;
        }
        // S12.3: one event per cell. The encoder runs first, so a cell whose event would
        // have been empty is not remembered as sent.
        if !self.mouse_cell.changed((pane, column, row)) {
            return;
        }
        if let Some(session) = self.sessions.for_pane_mut(pane) {
            session.write(&bytes);
        }
    }

    fn handle_wheel(&mut self, window_id: WinitWindowId, delta: MouseScrollDelta) {
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, lines) => lines,
            MouseScrollDelta::PixelDelta(position) => position.y as f32 / 20.0,
        };
        if lines == 0.0 {
            return;
        }
        if let Some(ui) = self.windows.get_mut(&window_id)
            && let Overlay::Settings(panel) = &mut ui.overlay
        {
            if panel.section == Section::Colors {
                let step = if lines > 0.0 { -2 } else { 2 };
                panel.scroll_color_list(step);
                ui.window.request_redraw();
            }
            return;
        }
        let Some(ui) = self.windows.get(&window_id) else {
            return;
        };
        let pane = self
            .cursor
            .and_then(|(x, y)| ui.pane_at(x, y))
            .or_else(|| ui.focused_pane());
        let Some(pane) = pane else { return };
        let Some(modes) = self
            .sessions
            .for_pane(pane)
            .map(|session| session.engine.modes())
        else {
            return;
        };
        if modes.mouse_reporting() {
            let Some((x, y)) = self.cursor else { return };
            let Some((column, row)) = ui.cell_at(pane, x, y) else {
                return;
            };
            let button: u8 = if lines > 0.0 { 64 } else { 65 };
            let mut bytes = Vec::new();
            if modes.sgr_mouse {
                bytes.extend_from_slice(
                    format!("\x1b[<{};{};{}M", button, column + 1, row + 1).as_bytes(),
                );
            } else {
                let column = (column + 1).min(223) as u8;
                let row = (row + 1).min(223) as u8;
                bytes.extend_from_slice(&[0x1b, b'[', b'M', 32 + button, 32 + column, 32 + row]);
            }
            if let Some(session) = self.sessions.for_pane_mut(pane) {
                session.write(&bytes);
            }
        } else if let Some(session) = self.sessions.for_pane_mut(pane) {
            let steps = lines.round() as i32;
            session.engine.scroll_display(steps * 3);
        }
        self.with_window(window_id, |ui| ui.window.request_redraw());
        // Scrolling the viewport moves or hides the cursor row the candidate window
        // follows.
        self.sync_ime_area(window_id);
    }

    /// Reports focus in/out when the application asked for focus reporting (1004).
    fn report_focus(&mut self, window_id: WinitWindowId, focused: bool) {
        let Some(pane) = self
            .windows
            .get(&window_id)
            .and_then(WindowUi::focused_pane)
        else {
            return;
        };
        let wants = self
            .sessions
            .for_pane(pane)
            .map(|session| session.engine.modes().focus_reporting)
            .unwrap_or(false);
        if !wants {
            return;
        }
        let bytes: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        if let Some(session) = self.sessions.for_pane_mut(pane) {
            session.write(bytes);
        }
    }
}

/// Applies the platform window identity (`app_id` on Wayland, `WM_CLASS` on X11).
pub(crate) struct PlatformName;

impl PlatformName {
    pub(crate) fn apply(
        attributes: winit::window::WindowAttributes,
    ) -> winit::window::WindowAttributes {
        #[cfg(any(
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            // Both backends read the same field: Wayland uses `general` as `app_id`,
            // X11 uses the pair as `WM_CLASS`. The value matches the installed desktop
            // file, so the compositor can associate the window with its icon.
            use winit::platform::wayland::WindowAttributesExtWayland;
            return WindowAttributesExtWayland::with_name(attributes, "astraterm", "astraterm");
        }
        #[allow(unreachable_code)]
        attributes
    }
}

/// Window icon decoded from the logo committed in `assets/icons`.
///
/// The PNG is embedded in the binary so the icon works from any installation
/// directory; a decode failure is not fatal and simply leaves the window with the
/// compositor-provided icon.
pub(crate) fn window_icon() -> Option<winit::window::Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/astraterm.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    let data = match info.color_type {
        png::ColorType::Rgba => buffer[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buffer[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 0xff])
            .collect(),
        _ => return None,
    };
    winit::window::Icon::from_rgba(data, info.width, info.height).ok()
}

const OSC52_MAX_BYTES: usize = 1024 * 1024;

fn allow_osc52_clipboard_store(mode: Osc52Mode, text: &str) -> bool {
    mode == Osc52Mode::WriteOnly && text.len() <= OSC52_MAX_BYTES
}

fn profile_id_by_name(config: &Config, name: &str) -> Option<ProfileId> {
    config
        .profiles
        .iter()
        .position(|p| p.name == name)
        .map(|index| ProfileId::from_raw(index as u64 + 1))
}

fn first_node_profile(node: &astraterm_workspace::snapshot::NodeSnapshot) -> Option<&str> {
    match node {
        astraterm_workspace::snapshot::NodeSnapshot::Pane(meta) => meta.profile.as_deref(),
        astraterm_workspace::snapshot::NodeSnapshot::Split { first, second, .. } => {
            first_node_profile(first).or_else(|| first_node_profile(second))
        }
    }
}

fn snapshot_primary_profile(snapshot: &WindowSnapshot, config: &Config) -> Option<ProfileId> {
    let tab = snapshot
        .tabs
        .get(snapshot.active_tab)
        .or_else(|| snapshot.tabs.first())?;
    let name = first_node_profile(&tab.layout)?;
    profile_id_by_name(config, name)
}

fn resolve_window_config_and_theme(
    base_config: &Config,
    themes_dir: &std::path::Path,
    profile_id: Option<ProfileId>,
    font_size_override: Option<f32>,
) -> (Config, Theme) {
    let mut window_config = base_config.clone();
    if let Some(profile) = profile_id.and_then(|id| {
        base_config
            .profiles
            .get(id.raw().saturating_sub(1) as usize)
    }) {
        if let Some(theme_name) = profile
            .theme
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            window_config.appearance.theme = theme_name.to_owned();
        }
        if font_size_override.is_none()
            && let Some(size) = profile.font_size
            && size.is_finite()
            && size > 0.0
        {
            window_config.font.size = size;
        }
    }
    let theme =
        astraterm_config::themes::resolve_theme(&window_config.appearance.theme, themes_dir);
    (window_config, theme)
}

/// Saved physical window dimensions when valid and `remember_geometry` is enabled, else `None`.
fn restored_window_size(snapshot: Option<&WindowSnapshot>, config: &Config) -> Option<(u32, u32)> {
    if !config.window.remember_geometry {
        return None;
    }
    let ws = snapshot?;
    (ws.width >= 200 && ws.height >= 200).then_some((ws.width, ws.height))
}

/// Builds the persisted workspace, or `None` when there is nothing to persist.
///
/// Writing an empty snapshot would replace a saved layout with nothing, which is
/// exactly what a failed window creation must never do.
fn workspace_snapshot(
    windows: &BTreeMap<WinitWindowId, WindowUi>,
    active_workspace: Option<&str>,
) -> Option<WorkspaceSnapshot> {
    if windows.is_empty() {
        return None;
    }
    let windows = windows
        .values()
        .map(|ui| {
            let mut snapshot = snapshot_window(&ui.workspace, &ui.panes);
            snapshot.width = ui.size.width;
            snapshot.height = ui.size.height;
            snapshot
        })
        .collect();
    Some(WorkspaceSnapshot {
        version: astraterm_workspace::snapshot::SNAPSHOT_VERSION,
        active_workspace: active_workspace.map(str::to_owned),
        windows,
    })
}

impl Application {
    fn handle_ipc_request(
        &mut self,
        event_loop: &ActiveEventLoop,
        request: IpcRequest,
    ) -> IpcResponse {
        match request {
            IpcRequest::NewTab {
                cwd,
                profile,
                title,
                command,
            } => {
                let Some(window_id) = self.focused.or_else(|| self.windows.keys().next().copied())
                else {
                    return IpcResponse::err("no active window");
                };
                let profile_id = if let Some(name) = &profile {
                    let found = self
                        .config
                        .config()
                        .profiles
                        .iter()
                        .position(|p| p.name == *name)
                        .map(|index| ProfileId::from_raw(index as u64 + 1));
                    if found.is_none() {
                        return IpcResponse::err(format!("unknown profile `{name}`"));
                    }
                    found
                } else {
                    None
                };
                match self.open_tab_with_options(window_id, profile_id, cwd, title, command) {
                    Ok(()) => IpcResponse::ok("opened tab"),
                    Err(error) => IpcResponse::err(format!("could not open tab: {error}")),
                }
            }
            IpcRequest::Split {
                vertical,
                cwd,
                command,
            } => {
                let Some(window_id) = self.focused.or_else(|| self.windows.keys().next().copied())
                else {
                    return IpcResponse::err("no active window");
                };
                let Some(pane) = self
                    .windows
                    .get(&window_id)
                    .and_then(|ui| ui.mosaic_pane().or_else(|| ui.focused_pane()))
                else {
                    return IpcResponse::err("no focused pane to split");
                };
                let axis = if vertical {
                    SplitAxis::Vertical
                } else {
                    SplitAxis::Horizontal
                };
                match self.split_pane_with_options(window_id, pane, axis, cwd, command) {
                    Ok(()) => IpcResponse::ok("split pane"),
                    Err(error) => IpcResponse::err(format!("could not split pane: {error}")),
                }
            }
            IpcRequest::NewWindow { profile } => {
                let profile_id = if let Some(name) = &profile {
                    let found = self
                        .config
                        .config()
                        .profiles
                        .iter()
                        .position(|p| p.name == *name)
                        .map(|index| ProfileId::from_raw(index as u64 + 1));
                    if found.is_none() {
                        return IpcResponse::err(format!("unknown profile `{name}`"));
                    }
                    found
                } else {
                    None
                };
                match self.create_window_with_profile(event_loop, None, profile_id) {
                    Ok(()) => IpcResponse::ok("opened window"),
                    Err(error) => IpcResponse::err(format!("could not open window: {error}")),
                }
            }
            IpcRequest::SendText { text, enter } => {
                let Some(window_id) = self.focused.or_else(|| self.windows.keys().next().copied())
                else {
                    return IpcResponse::err("no active window");
                };
                let targets: Vec<PaneId> = self
                    .windows
                    .get(&window_id)
                    .map(WindowUi::input_target_panes)
                    .unwrap_or_default();
                if targets.is_empty() {
                    return IpcResponse::err("no focused pane");
                }
                let mut sent = 0usize;
                for target in targets {
                    let Some(modes) = self
                        .sessions
                        .for_pane(target)
                        .map(|session| session.engine.modes())
                    else {
                        continue;
                    };
                    let mut bytes = match paste::encode_pasted_text(&text, modes) {
                        Ok(bytes) => bytes,
                        Err(error) => return IpcResponse::err(error.message()),
                    };
                    if enter {
                        bytes.push(b'\r');
                    }
                    if let Some(session) = self.sessions.for_pane_mut(target) {
                        session.write(&bytes);
                        sent += 1;
                    }
                }
                if sent == 0 {
                    IpcResponse::err("no live session for focused pane")
                } else {
                    IpcResponse::ok(format!("sent to {sent} pane(s)"))
                }
            }
            IpcRequest::SetTheme { name } => {
                let (themes, _) = available_themes(self.config.themes_dir());
                let Some(matched) = themes
                    .into_iter()
                    .find(|theme| theme.name.eq_ignore_ascii_case(&name))
                else {
                    return IpcResponse::err(format!("unknown theme `{name}`"));
                };
                if let Err(error) = self
                    .config
                    .update(|config| config.appearance.theme = matched.name.clone())
                {
                    return IpcResponse::err(format!("could not save theme: {error}"));
                }
                self.apply_config();
                if let Some(window_id) = self.focused {
                    self.with_window(window_id, |ui| {
                        ui.set_status(format!("theme: {}", matched.name));
                    });
                }
                IpcResponse::ok(format!("theme: {}", matched.name))
            }
            IpcRequest::ToggleFloating => {
                let Some(window_id) = self.focused.or_else(|| self.windows.keys().next().copied())
                else {
                    return IpcResponse::err("no active window");
                };
                self.toggle_floating(window_id);
                IpcResponse::ok("toggled floating terminal")
            }
            IpcRequest::RenameTab { title } => {
                let Some(window_id) = self.focused.or_else(|| self.windows.keys().next().copied())
                else {
                    return IpcResponse::err("no active window");
                };
                let tab = self.windows.get(&window_id).map(WindowUi::driven_tab_id);
                let Some(tab) = tab else {
                    return IpcResponse::err("no active tab");
                };
                let is_mosaic = self
                    .with_window(window_id, |ui| {
                        if let Some(target) = ui.tab_mut(tab) {
                            target.title = title.clone();
                        }
                        ui.window.request_redraw();
                        ui.workspace.tab(tab).is_some()
                    })
                    .unwrap_or(false);
                if is_mosaic {
                    self.persist_workspace();
                }
                self.refresh_titles();
                IpcResponse::ok("renamed tab")
            }
            IpcRequest::ReloadConfig => {
                self.reload_config();
                IpcResponse::ok("reloaded configuration")
            }
            IpcRequest::WorkspaceSave { name } => match self.save_workspace_by_name(&name) {
                Ok(saved) => IpcResponse::ok(format!("saved workspace `{saved}`")),
                Err(error) => IpcResponse::err(error),
            },
            IpcRequest::WorkspaceSwitch { name } => {
                match self.switch_workspace(event_loop, &name) {
                    Ok(switched) => IpcResponse::ok(format!("switched to workspace `{switched}`")),
                    Err(error) => IpcResponse::err(error),
                }
            }
            IpcRequest::WorkspaceList => {
                let items = workspaces::list_workspaces(
                    &self.state_paths.workspaces_dir(),
                    self.active_workspace.as_deref(),
                );
                if items.is_empty() {
                    return IpcResponse::ok("no saved workspaces");
                }
                let lines: Vec<String> = items
                    .into_iter()
                    .map(|ws| {
                        let mark = if ws.active { "* " } else { "  " };
                        format!(
                            "{mark}{} ({}w, {}t, {}p)",
                            ws.name, ws.windows, ws.tabs, ws.panes
                        )
                    })
                    .collect();
                IpcResponse::ok(lines.join("\n"))
            }
            IpcRequest::WorkspaceDelete { name } => match self.delete_workspace_by_name(&name) {
                Ok(deleted) => IpcResponse::ok(format!("deleted workspace `{deleted}`")),
                Err(error) => IpcResponse::err(error),
            },
            IpcRequest::Status => {
                let windows = self.windows.len();
                let tabs: usize = self
                    .windows
                    .values()
                    .map(|ui| ui.workspace.tabs.len())
                    .sum();
                let panes: usize = self.windows.values().map(|ui| ui.panes.len()).sum();
                let active_ws = self.active_workspace.as_deref().unwrap_or("default");
                let theme = &self.config.config().appearance.theme;
                IpcResponse::ok(format!(
                    "windows={windows} tabs={tabs} panes={panes} workspace={active_ws} theme={theme}"
                ))
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for Application {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.started {
            return;
        }
        self.started = true;

        // Wire the PTY wake path: output from any thread wakes the event loop.
        let proxy = self.proxy.clone();
        self.sessions.set_waker(Arc::new(move || {
            let _ = proxy.send_event(UserEvent::Wake);
        }));

        let restore = !self.cli.new_window;
        let config = self.effective_config();
        let snapshot = if restore {
            self.load_workspace_snapshot(&config)
        } else {
            None
        };
        if let Some(snapshot) = snapshot {
            self.active_workspace = snapshot.active_workspace.as_deref().and_then(|name| {
                workspaces::load_named_workspace(&self.state_paths.workspaces_dir(), name)
                    .ok()
                    .map(|_| name.to_owned())
            });
            let mut opened = 0usize;
            for ws in &snapshot.windows {
                match self.create_window_from_snapshot(event_loop, Some(ws)) {
                    Ok(()) => opened += 1,
                    Err(error) => {
                        tracing::error!(error = %error, "could not restore a window");
                    }
                }
            }
            if opened == 0 {
                event_loop.exit();
            }
            return;
        }
        if let Err(error) = self.create_window_from_snapshot(event_loop, None) {
            tracing::error!(error = %error, "could not create the window; the GPU backend may be unavailable");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => self.pump(),
            // Debounce: editors write in bursts, so the reload waits for quiet.
            UserEvent::ConfigChanged => {
                self.watcher_deadline = Some(Instant::now() + Duration::from_millis(250));
            }
            UserEvent::PasteReady {
                window,
                pane,
                result,
            } => self.finish_paste(window, pane, result),
            UserEvent::ClipboardWriteFailed { window, message } => {
                self.with_window(window, |ui| ui.set_status(message));
            }
            UserEvent::Ipc { request, reply } => {
                let response = self.handle_ipc_request(event_loop, request);
                let _ = reply.send(response);
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => self.request_close_window(event_loop, window_id),
            WindowEvent::Resized(size) => {
                self.with_window(window_id, |ui| ui.resize(size));
                self.sync_sizes(window_id);
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let scale = self
                    .windows
                    .get(&window_id)
                    .map(|ui| ui.window.scale_factor() as f32);
                if let Some(scale) = scale {
                    self.with_window(window_id, |ui| {
                        let font = ui.config.font.clone();
                        ui.renderer.set_scale(scale, &font);
                        ui.metrics = ui.renderer.cell_metrics();
                        ui.scale = scale;
                        ui.window.request_redraw();
                    });
                }
                self.sync_sizes(window_id);
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    self.focused_windows.insert(window_id);
                    self.focused = Some(window_id);
                    self.with_window(window_id, |ui| {
                        ui.cursor_phase = true;
                        // The user is looking at this window now, so no attention
                        // hint is owed. Wayland treats `None` as a no-op; X11 clears
                        // the urgency flag with it.
                        ui.window.request_user_attention(None);
                        ui.window.request_redraw();
                    });
                    self.report_focus(window_id, true);
                    // The input method starts a new session with no caret, so the area
                    // is sent again even though the cursor did not move.
                    self.resend_ime_area(window_id);
                } else {
                    self.focused_windows.remove(&window_id);
                    // A release delivered to whatever took the focus never reaches this
                    // window, so the button it was holding is no longer something a
                    // motion event may claim (S12).
                    self.mouse_held = None;
                    self.report_focus(window_id, false);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.mods = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_key(event_loop, window_id, &event)
            }
            WindowEvent::Ime(ime) => self.handle_ime(window_id, ime),
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_cursor_moved(window_id, position.x, position.y);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(window_id, state, button);
            }
            WindowEvent::MouseWheel { delta, .. } => self.handle_wheel(window_id, delta),
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                // The pointer is out of the window, so the cell it left is not something
                // the application can still be considered to be hovering (S12.3).
                self.mouse_cell.forget();
            }
            WindowEvent::RedrawRequested => {
                // S10: the idle budget is a gap between frames, so a frame records when
                // it started rather than when it finished.
                self.last_draw = Some(Instant::now());
                let system = self.system.snapshot();
                let frame = match self.windows.get_mut(&window_id) {
                    Some(ui) => ui.compose(&mut self.sessions, &system, &self.images),
                    None => return,
                };
                if let Some(ui) = self.windows.get_mut(&window_id)
                    && let Err(error) = ui.renderer.render(&frame.scene, frame.overlay.as_ref())
                {
                    // A redraw requested from inside the redraw handler would spin the
                    // event loop on a persistent failure; the next real event retries.
                    tracing::warn!(error = %error, "frame was not drawn");
                }
            }
            WindowEvent::Occluded(occluded) => {
                if !occluded && let Some(ui) = self.windows.get(&window_id) {
                    ui.window.request_redraw();
                }
            }
            WindowEvent::Destroyed => {
                // The compositor destroyed the window without a close request, so its
                // sessions must not be left running without a UI.
                let sessions: Vec<SessionId> = self
                    .windows
                    .get(&window_id)
                    .map(|ui| ui.session_bindings.values().copied().collect())
                    .unwrap_or_default();
                for session in sessions {
                    self.sessions.close(session);
                }
                self.windows.remove(&window_id);
                if self.focused == Some(window_id) {
                    self.focused = self.windows.keys().next().copied();
                }
                if self.windows.is_empty() {
                    self.finish(event_loop);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(deadline) = self.watcher_deadline
            && Instant::now() >= deadline
        {
            self.watcher_deadline = None;
            self.reload_config();
        }

        let now = Instant::now();
        // S10: `[performance] max_fps_when_idle` paces the *idle* work below. A frame
        // that output, a keystroke or a resize asked for was requested by its own code
        // path and is drawn as soon as the loop gets to it; nothing here can delay it.
        let max_fps = self.config.config().performance.max_fps_when_idle;
        let mut waits: Vec<Duration> = Vec::new();

        // A bell flash is painted from state, so expiring it owes one frame: without
        // that the border would stay lit until something else happened.
        if let Some(wait) = self.expire_bell_flash(now) {
            waits.push(wait);
        }

        // System readings for the status bar: one sample per second, and only while
        // the bar is visible. With the bar hidden there is no timer for them at all.
        let status_visible = self
            .windows
            .values()
            .any(|ui| ui.config.appearance.show_status_bar);
        let mut idle_work = self.idle_pending;
        if status_visible {
            let due = self.system_deadline.unwrap_or(now);
            if now >= due {
                if self.system.sample(Duration::from_millis(900)) {
                    idle_work = true;
                }
                let next = now + Duration::from_secs(1);
                self.system_deadline = Some(next);
                waits.push(next.saturating_duration_since(now));
            } else {
                waits.push(due.saturating_duration_since(now));
            }
        } else {
            self.system_deadline = None;
        }

        // Idle work draws at most `max_fps_when_idle` frames per second. A deferred
        // frame stays owed, so the work is drawn at the allowed moment instead of being
        // lost, and the wait below is what wakes the loop for it.
        if idle_work {
            match crate::idle::idle_frame(now, self.last_draw, max_fps, false) {
                crate::idle::IdleFrame::Draw => {
                    self.idle_pending = false;
                    for ui in self.windows.values() {
                        ui.window.request_redraw();
                    }
                }
                crate::idle::IdleFrame::Wait(wait) => {
                    self.idle_pending = true;
                    waits.push(wait);
                }
            }
        } else {
            self.idle_pending = false;
        }

        // Cursor blink is the only other periodic timer, and only while blinking is on.
        // Its period is stretched to the idle interval rather than its toggles being
        // dropped: two toggles drawn in one frame leave the cursor looking frozen
        // instead of slower.
        let blink = self
            .focused
            .and_then(|id| self.windows.get(&id))
            .map(|ui| ui.should_blink())
            .unwrap_or(false);
        if blink {
            let period = crate::idle::blink_period(crate::ui::CURSOR_BLINK_PERIOD, max_fps);
            let (toggle, next) = crate::ui::blink_due_with(now, self.blink_deadline, period);
            self.blink_deadline = Some(next);
            if toggle
                && let Some(window_id) = self.focused
                && let Some(ui) = self.windows.get_mut(&window_id)
            {
                ui.toggle_cursor_phase();
            }
            waits.push(next.saturating_duration_since(now));
        }

        if self.watcher_deadline.is_some() {
            waits.push(Duration::from_millis(100));
        }

        // Flush any deferred `/proc/<pid>/cwd` check that fell inside the throttle
        // window during a rapid typing/output burst so tab titles catch up while idle.
        let mut cwd_updates: Vec<(PaneId, Option<PathBuf>)> = Vec::new();
        for session in self.sessions.iter_mut() {
            if let Some(wait) = session.cwd_refresh_wait(now) {
                if wait.is_zero() {
                    if session.refresh_cwd_now() {
                        cwd_updates.push((session.pane, session.cwd.clone()));
                    }
                } else {
                    waits.push(wait);
                }
            }
        }
        for (pane, cwd) in cwd_updates {
            self.sync_pane_cwd(pane, cwd);
        }

        event_loop.set_control_flow(match waits.into_iter().min() {
            Some(wait) => winit::event_loop::ControlFlow::wait_duration(wait),
            // Nothing is scheduled: sleep until an event arrives.
            None => winit::event_loop::ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.persist_workspace();
        self.sessions.shutdown_all();
    }
}

#[cfg(test)]
mod bell_tests {
    use astraterm_config::schema::BellMode;

    use super::{BellAction, bell_action};

    #[test]
    fn each_configured_bell_does_exactly_one_thing() {
        assert_eq!(bell_action(BellMode::None, true), BellAction::Nothing);
        assert_eq!(
            bell_action(BellMode::None, false),
            BellAction::Nothing,
            "none drops the status message and the flash as well as the sound"
        );
        assert_eq!(
            bell_action(BellMode::Visual, true),
            BellAction::Flash,
            "visual is the status message plus the border flash, even when a speaker exists"
        );
        assert_eq!(bell_action(BellMode::Visual, false), BellAction::Flash);
        assert_eq!(bell_action(BellMode::Audible, true), BellAction::Ring);
    }

    #[test]
    fn an_audible_bell_with_no_speaker_is_answered_on_screen() {
        assert_eq!(
            bell_action(BellMode::Audible, false),
            BellAction::Flash,
            "degrading is the only outcome that is not a silent bell"
        );
    }
}

#[cfg(test)]
mod notification_gate_tests {
    use std::time::{Duration, Instant};

    use super::{NOTIFICATION_MIN_INTERVAL, notification_due};

    #[test]
    fn a_flood_of_notifications_is_coalesced_per_session() {
        let now = Instant::now();
        assert!(notification_due(None, now), "the first one always passes");
        assert!(
            !notification_due(Some(&now), now),
            "a second sequence in the same instant is dropped"
        );
        assert!(!notification_due(
            Some(&(now - Duration::from_millis(1))),
            now
        ));
        assert!(notification_due(
            Some(&(now - NOTIFICATION_MIN_INTERVAL)),
            now
        ));
    }
}

#[cfg(test)]
mod feedback_tests {
    use std::time::Instant;

    use astraterm_config::ConfigIssue;
    use astraterm_config::service::ReloadOutcome;

    use super::{FEEDBACK_MIN_INTERVAL, feedback_due, reload_feedback, save_feedback};

    #[test]
    fn a_successful_save_names_what_was_written() {
        assert_eq!(save_feedback("settings", Ok(())), "settings saved");
        assert_eq!(save_feedback("theme", Ok(())), "theme saved");
    }

    #[test]
    fn a_failed_save_keeps_the_real_error() {
        assert_eq!(
            save_feedback("settings", Err("permission denied".to_owned())),
            "could not save settings: permission denied"
        );
    }

    #[test]
    fn a_valid_reload_says_so_and_an_unchanged_file_stays_silent() {
        assert_eq!(
            reload_feedback(&ReloadOutcome::Reloaded(Box::default())),
            Some("config reloaded".to_owned())
        );
        assert_eq!(
            reload_feedback(&ReloadOutcome::Reset(Box::default())),
            Some("config reloaded".to_owned())
        );
        assert_eq!(reload_feedback(&ReloadOutcome::Unchanged), None);
    }

    #[test]
    fn an_invalid_reload_keeps_the_parse_error() {
        let issue = ConfigIssue::error("terminal.font_size", "must be between 6 and 72");
        assert_eq!(
            reload_feedback(&ReloadOutcome::Invalid(vec![issue])),
            Some("config error: error: terminal.font_size: must be between 6 and 72".to_owned())
        );
        assert_eq!(
            reload_feedback(&ReloadOutcome::Invalid(Vec::new())),
            Some("config error".to_owned()),
            "an invalid file without issues still reports the failure"
        );
    }

    #[test]
    fn an_identical_notice_in_a_burst_is_shown_once() {
        let now = Instant::now();
        assert!(feedback_due(None, "config reloaded", now));
        assert!(!feedback_due(
            Some(&("config reloaded".to_owned(), now)),
            "config reloaded",
            now
        ));
        assert!(
            feedback_due(
                Some(&("settings saved".to_owned(), now)),
                "config reloaded",
                now
            ),
            "a different notice is never coalesced"
        );
        assert!(feedback_due(
            Some(&("config reloaded".to_owned(), now)),
            "config reloaded",
            now + FEEDBACK_MIN_INTERVAL
        ));
    }
}

#[cfg(test)]
mod parent_directory_tests {
    use std::path::PathBuf;

    use super::parent_directory;

    #[test]
    fn the_live_directory_wins_over_the_one_recorded_at_creation() {
        // `Pane::cwd` is a creation-time snapshot; a shell that ran `cd` only shows
        // up in `Session::cwd`. A child pane must inherit the live value (S1, S3).
        assert_eq!(
            parent_directory(
                Some(PathBuf::from("/started/here")),
                Some(PathBuf::from("/moved/here"))
            ),
            Some(PathBuf::from("/moved/here"))
        );
    }

    #[test]
    fn a_pane_without_a_live_session_falls_back_to_the_recorded_directory() {
        assert_eq!(
            parent_directory(Some(PathBuf::from("/started/here")), None),
            Some(PathBuf::from("/started/here"))
        );
    }

    #[test]
    fn a_window_with_no_parent_pane_leaves_the_choice_to_the_policy() {
        assert_eq!(parent_directory(None, None), None);
    }
}

#[cfg(test)]
mod new_tab_parent_tests {
    use std::path::PathBuf;

    use astraterm_core::{PaneId, SessionId, WindowId};
    use astraterm_workspace::{Tab, WindowState};

    use super::parent_directory;
    use crate::ui::{Floating, keyboard_pane, tab_parent};

    #[test]
    fn a_new_tab_opens_where_the_active_tab_is_while_the_float_has_the_focus() {
        let mosaic = PaneId::from_raw(3);
        let mut workspace = WindowState::new(WindowId::from_raw(1), Tab::new("mosaic", mosaic));
        // A second tab exists, so "the active tab" is a real choice and not just the
        // only tab there is.
        workspace.add_tab(Tab::new("other", PaneId::from_raw(5)));
        assert!(workspace.select_index(0));

        let mut floating = Floating::new(PaneId::from_raw(7), SessionId::from_raw(21));
        floating.set_visible(true);

        // Premise of the bug: the visible float owns the keyboard, so a parent taken
        // from the focus would name the floating pane.
        assert_eq!(
            keyboard_pane(Some(&floating), tab_parent(&workspace)),
            Some(PaneId::from_raw(7))
        );

        // A new tab is opened from the active tab instead (T4, S6).
        let parent = tab_parent(&workspace);
        assert_eq!(parent, Some(mosaic));

        let live = |pane: PaneId| -> Option<PathBuf> {
            match pane {
                pane if pane == mosaic => Some(PathBuf::from("/work/mosaic")),
                pane if pane == floating.active_pane() => Some(PathBuf::from("/work/float")),
                _ => None,
            }
        };
        let inherited = parent_directory(None, parent.and_then(live));
        assert_eq!(
            inherited,
            Some(PathBuf::from("/work/mosaic")),
            "the tab starts in the active tab's directory"
        );
        assert_ne!(
            inherited,
            live(floating.active_pane()),
            "the floating pane's directory must not leak into a mosaic tab"
        );
        // The regression this pins: taking the parent from the pane that owns the keys
        // — what the tab path did before — resolves to the floating pane and inherits
        // the wrong directory.
        assert_eq!(
            parent_directory(None, keyboard_pane(Some(&floating), parent).and_then(live)),
            Some(PathBuf::from("/work/float"))
        );
    }
}

#[cfg(test)]
mod persistence_tests {
    use std::collections::BTreeMap;

    use astraterm_config::schema::{Config, Osc52Mode, Profile};
    use astraterm_core::ProfileId;
    use astraterm_workspace::snapshot::WindowSnapshot;

    use super::{
        OSC52_MAX_BYTES, allow_osc52_clipboard_store, resolve_window_config_and_theme,
        restored_window_size, workspace_snapshot,
    };

    #[test]
    fn an_empty_window_list_is_never_persisted() {
        let windows = BTreeMap::new();
        assert!(
            workspace_snapshot(&windows, None).is_none(),
            "a failed startup must not overwrite the saved layout"
        );
    }

    #[test]
    fn restored_window_size_uses_valid_saved_dimensions_and_rejects_tiny_ones() {
        let mut config = Config::default();
        let valid = WindowSnapshot {
            width: 1440,
            height: 900,
            ..Default::default()
        };
        assert_eq!(
            restored_window_size(Some(&valid), &config),
            Some((1440, 900))
        );

        config.window.remember_geometry = false;
        assert_eq!(
            restored_window_size(Some(&valid), &config),
            None,
            "remember_geometry = false must ignore saved window dimensions"
        );
        config.window.remember_geometry = true;

        let zero = WindowSnapshot::default();
        assert_eq!(restored_window_size(Some(&zero), &config), None);

        let tiny = WindowSnapshot {
            width: 100,
            height: 100,
            ..Default::default()
        };
        assert_eq!(restored_window_size(Some(&tiny), &config), None);
        assert_eq!(restored_window_size(None, &config), None);
    }

    #[test]
    fn window_config_applies_profile_theme_and_font_size_unless_zoomed() {
        let mut config = Config::default();
        let mut profile = Profile::new("work");
        profile.theme = Some("midnight".to_owned());
        profile.font_size = Some(15.5);
        config.profiles.push(profile);
        let profile_id = ProfileId::from_raw(1);
        let themes_dir = std::path::Path::new("/nonexistent-themes-dir");

        let (resolved, theme) =
            resolve_window_config_and_theme(&config, themes_dir, Some(profile_id), None);
        assert_eq!(resolved.appearance.theme, "midnight");
        assert_eq!(theme.name, "midnight");
        assert_eq!(resolved.font.size, 15.5);

        let mut zoomed = config.clone();
        zoomed.font.size = 18.0;
        let (zoomed_cfg, zoomed_theme) =
            resolve_window_config_and_theme(&zoomed, themes_dir, Some(profile_id), Some(18.0));
        assert_eq!(zoomed_cfg.font.size, 18.0);
        assert_eq!(zoomed_theme.name, "midnight");
    }

    #[test]
    fn osc52_clipboard_store_respects_mode_and_size_cap() {
        assert!(!allow_osc52_clipboard_store(Osc52Mode::Disabled, "hello"));
        assert!(allow_osc52_clipboard_store(Osc52Mode::WriteOnly, "hello"));
        let max = "a".repeat(OSC52_MAX_BYTES);
        let too_big = "a".repeat(OSC52_MAX_BYTES + 1);
        assert!(allow_osc52_clipboard_store(Osc52Mode::WriteOnly, &max));
        assert!(!allow_osc52_clipboard_store(Osc52Mode::WriteOnly, &too_big));
    }
}

#[cfg(test)]
mod clipboard_target_tests {
    use std::sync::{Arc, Mutex, MutexGuard, mpsc};
    use std::time::Duration;

    use astraterm_config::schema::CopyOnSelectTarget;

    use super::{
        ClipboardSelection, ClipboardWriter, EXPLICIT_CLIPBOARD, MIDDLE_CLICK_PASTE_SELECTION,
    };
    use crate::copy_on_select::gesture_target;

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// A writer whose worker records the selection each queued write named, through the
    /// platform's injectable runner.
    type Recorded = Arc<Mutex<Vec<(ClipboardSelection, String)>>>;

    fn recording_writer() -> (
        ClipboardWriter,
        Recorded,
        mpsc::Receiver<ClipboardSelection>,
    ) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (signal, signalled) = mpsc::channel();
        let recorded = Arc::clone(&seen);
        let writer = ClipboardWriter::start(Arc::new(move |selection, text: &str| {
            lock(&recorded).push((selection, text.to_owned()));
            let _ = signal.send(selection);
            Ok(())
        }));
        (writer, seen, signalled)
    }

    fn receive(worker: &mpsc::Receiver<ClipboardSelection>, what: &str) -> ClipboardSelection {
        worker
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("the worker never ran {what}: {error}"))
    }

    #[test]
    fn the_explicit_copy_uses_the_clipboard_while_the_gesture_follows_the_setting() {
        // The two call sites are the whole difference: `copy_selection` names the
        // clipboard and the gesture names `gesture_target`, so the write path itself never
        // has to know which one asked.
        for target in CopyOnSelectTarget::ALL {
            let (writer, seen, worker) = recording_writer();

            assert!(
                writer.set(EXPLICIT_CLIPBOARD, "same text").is_ok(),
                "the explicit copy is queued"
            );
            assert_eq!(
                receive(&worker, "the explicit copy"),
                ClipboardSelection::Clipboard,
                "`ctrl+shift+c` writes the regular clipboard for {target:?}"
            );

            let gesture = gesture_target(target);
            assert!(writer.set(gesture, "same text").is_ok());
            assert_eq!(
                receive(&worker, "the gesture"),
                gesture,
                "the gesture writes the configured selection for {target:?}"
            );

            // Both writes ran, with the same text: the target is not something the worker
            // dedupes.
            assert_eq!(lock(&seen).len(), 2);
        }
    }

    #[test]
    fn a_middle_click_pastes_the_primary_selection() {
        // B7: middle-click paste reads the primary selection, which is where a gesture
        // configured for `primary` wrote.
        assert_eq!(MIDDLE_CLICK_PASTE_SELECTION, ClipboardSelection::Primary);
        assert_eq!(EXPLICIT_CLIPBOARD, ClipboardSelection::Clipboard);
        assert_ne!(EXPLICIT_CLIPBOARD, MIDDLE_CLICK_PASTE_SELECTION);
    }
}

#[cfg(test)]
mod motion_report_tests {
    use astraterm_core::PaneId;
    use astraterm_terminal::input;
    use astraterm_terminal::snapshot::ModeFlags;

    use super::{MotionCell, motion_report};

    /// The modes a program sets with `CSI ? 1003 h`.
    fn any_motion() -> ModeFlags {
        ModeFlags {
            mouse_motion: true,
            sgr_mouse: true,
            ..ModeFlags::default()
        }
    }

    /// The modes a program sets with `CSI ? 1002 h`.
    fn drag() -> ModeFlags {
        ModeFlags {
            mouse_drag: true,
            sgr_mouse: true,
            ..ModeFlags::default()
        }
    }

    /// The modes a program sets with `CSI ? 1000 h`.
    fn click_only() -> ModeFlags {
        ModeFlags {
            mouse_click: true,
            sgr_mouse: true,
            ..ModeFlags::default()
        }
    }

    #[test]
    fn motion_is_reported_when_the_application_asks_for_any_motion() {
        assert!(
            motion_report(any_motion(), None, false),
            "`?1003` asks for the pointer with no button down as well"
        );
        assert!(
            motion_report(any_motion(), Some(input::MouseButton::Left), false),
            "and while a button is held"
        );
    }

    #[test]
    fn motion_is_not_reported_in_click_only_mode() {
        assert!(!motion_report(click_only(), None, false));
        assert!(
            !motion_report(click_only(), Some(input::MouseButton::Left), false),
            "`?1000` wants clicks, and a drag is not one"
        );
    }

    #[test]
    fn motion_is_reported_while_dragging_in_drag_mode() {
        assert!(
            motion_report(drag(), Some(input::MouseButton::Left), false),
            "`?1002` reports the drag the pressed button turned into"
        );
        assert!(
            !motion_report(drag(), None, false),
            "with no button down there is no drag to report"
        );
    }

    #[test]
    fn shift_keeps_the_mouse_for_selection() {
        assert!(!motion_report(any_motion(), None, true));
        assert!(
            !motion_report(any_motion(), Some(input::MouseButton::Left), true),
            "the escape works for the drag exactly as it does for the press"
        );
        assert!(!motion_report(drag(), Some(input::MouseButton::Left), true));
    }

    #[test]
    fn the_same_cell_is_reported_once() {
        let pane = PaneId::from_raw(1);
        let mut cell = MotionCell::default();
        assert!(cell.changed((pane, 3, 4)), "the first motion is delivered");
        assert!(
            !cell.changed((pane, 3, 4)),
            "a second pixel inside the same cell is dropped"
        );
        assert!(!cell.changed((pane, 3, 4)));
        assert!(cell.changed((pane, 4, 4)), "the next cell is delivered");
        assert!(
            cell.changed((pane, 3, 4)),
            "coming back is a new cell for the application"
        );
        assert!(
            cell.changed((PaneId::from_raw(2), 3, 4)),
            "the same cell of another pane belongs to another program"
        );
        cell.forget();
        assert!(
            cell.changed((PaneId::from_raw(2), 3, 4)),
            "a press forgets the cell, so the first motion of the gesture is always sent"
        );
    }
}

#[cfg(test)]
mod image_probe_reply_order_tests {
    use astraterm_core::{CellMetrics, SessionId};
    use astraterm_terminal::{EngineOptions, TerminalEngine, TerminalEvent};

    use crate::ui::SessionImages;

    /// Simulates the exact reply ordering `App::pump` produces for a capability-probe
    /// read: `intake_images` (kitty `a=q` replies) runs before `report.replies` (VT
    /// parser `DA1`/`DSR`/`CPR` replies).
    fn collect_pump_replies(probe: &[u8], images_enabled: bool) -> Vec<Vec<u8>> {
        let mut engine = TerminalEngine::new(EngineOptions::default());
        let mut images = SessionImages::new(SessionId::from_raw(1), engine.line_range().0);
        engine.process(probe);

        let vt_replies: Vec<Vec<u8>> = engine
            .drain_events()
            .into_iter()
            .filter_map(|event| match event {
                TerminalEvent::PtyReply(bytes) => Some(bytes),
                _ => None,
            })
            .collect();

        images.intake(&mut engine, CellMetrics::default(), images_enabled);
        let mut out = images.take_replies();
        out.extend(vt_replies);
        out
    }

    #[test]
    fn kitty_query_reply_precedes_trailing_da1_and_cpr_sentinel() {
        // Exact capability probe sequence sent by `ratatui-image` (`fist`).
        let probe = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c\x1b[16t\x1b[5n\x1b[6n";
        let replies = collect_pump_replies(probe, true);
        let stream: Vec<u8> = replies.concat();

        let ok_pos = stream
            .windows(b"\x1b_Gi=31;OK\x1b\\".len())
            .position(|w| w == b"\x1b_Gi=31;OK\x1b\\")
            .expect("kitty OK reply must be emitted");
        let da1_pos = stream
            .windows(b"\x1b[?6c".len())
            .position(|w| w == b"\x1b[?6c")
            .expect("DA1 reply must be emitted");
        let dsr_pos = stream
            .windows(b"\x1b[0n".len())
            .position(|w| w == b"\x1b[0n")
            .expect("DSR reply must be emitted");
        let cpr_pos = stream
            .windows(b"\x1b[1;1R".len())
            .position(|w| w == b"\x1b[1;1R")
            .expect("CPR reply must be emitted");

        assert!(
            ok_pos < da1_pos && ok_pos < dsr_pos && ok_pos < cpr_pos,
            "kitty OK reply must precede DA1/DSR/CPR sentinel replies; stream={:?}",
            String::from_utf8_lossy(&stream)
        );
    }

    #[test]
    fn probe_with_images_disabled_emits_only_vt_replies() {
        let probe = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c\x1b[16t\x1b[5n\x1b[6n";
        let stream: Vec<u8> = collect_pump_replies(probe, false).concat();
        assert!(
            !stream.windows(4).any(|w| w == b"\x1b_Gi"),
            "disabled images must not answer kitty queries"
        );
        assert!(stream.windows(5).any(|w| w == b"\x1b[?6c"));
        assert!(stream.windows(4).any(|w| w == b"\x1b[0n"));
        assert!(stream.windows(6).any(|w| w == b"\x1b[1;1R"));
    }
}
