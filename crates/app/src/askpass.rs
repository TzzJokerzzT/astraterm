//! The askpass window: one small floating card that reads a secret and prints it to
//! stdout.
//!
//! `astraterm-askpass` is the helper `ssh`, `ssh-add`, `sudo -A` and `git` run through
//! `SSH_ASKPASS`, `SUDO_ASKPASS` and `GIT_ASKPASS`: a symlink to the same binary that
//! the installer puts next to it, because those protocols exec the helper with the
//! prompt as `argv[1]` and clap would reject that as an unexpected positional. The
//! entry point therefore decides the mode from `argv[0]`, before the CLI is parsed;
//! `astraterm --askpass <prompt>` is the same mode behind an explicit flag, for tests
//! and manual use. It is deliberately
//! outside [`crate::app::Application`]: it reads no configuration, starts no session
//! and creates exactly one window (S1, S2).
//!
//! The window is a card of this application rather than a second shell (S11): no
//! decorations, no resize grip, no taskbar entry, always above the caller, centred on
//! the monitor it opens on, and painted with the floating terminal's own visual
//! language — the rounded theme background and the accent border from [`crate::ui`],
//! the accent title and the muted footer the dialogs use. The corners are cut by a
//! translucent window surface, so nothing behind the card shows through its body.
//!
//! The contract with the caller is the whole output: Enter writes the typed secret
//! followed by `\n` to stdout; `Esc`, a closed window and a terminating signal write
//! nothing at all (S1, S3). The secret lives in a [`MaskedInput`] buffer that is
//! zeroized before the process exits and is never copied into a `String`, the
//! environment, argv, a log line, the clipboard or a file — the field draws one
//! bullet per character instead (S2, S4).

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Instant;

use astraterm_config::palette::Palette;
use astraterm_config::schema::FontConfig;
use astraterm_core::{CellMetrics, Rect, Size};
use astraterm_renderer::paint::rgba;
use astraterm_renderer::{Renderer, RendererOptions, Scene, TextItem};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{ImePurpose, Window, WindowAttributes, WindowLevel};
use zeroize::{Zeroize, Zeroizing};

use crate::app::{PlatformName, window_icon};
use crate::keys::commit_repeats_key;
use crate::ui;

/// Title of the window, fixed: it identifies the helper, not the request.
pub const TITLE: &str = "AstraTerm";

/// Keys the window accepts, spelled the way the confirm dialog spells its own.
pub const FOOTER: &str = "enter confirm   esc cancel";

/// The askpass entry point: a symlink to this binary, created by the installer next to
/// it, and the only name the askpass protocols can run (S1).
pub const ENTRY_POINT: &str = "astraterm-askpass";

/// The one line written to stderr when the entry point is run without its prompt (S1).
pub const MISSING_PROMPT: &str = "astraterm-askpass: usage: astraterm-askpass PROMPT";

/// What the argument vector says this process was started as (S1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// An ordinary AstraTerm invocation: the CLI decides what happens.
    Terminal,
    /// The askpass entry point, exec'd with the prompt as `argv[1]`.
    Prompt(String),
    /// The askpass entry point with no prompt: a usage error, never an empty prompt.
    NoPrompt,
}

/// Decides the askpass entry point from `argv`, before the CLI is parsed (S1).
///
/// The askpass protocols exec the helper with the prompt as `argv[1]`: `ssh` runs
/// `/path/astraterm-askpass "Password:"`. So `argv[0]` — never a flag — is what
/// identifies a helper, and a pure function over the argument vector is what makes the
/// decision testable without spawning anything.
pub fn entry_point<I, S>(argv: I) -> Entry
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut argv = argv.into_iter().map(Into::into);
    let Some(program) = argv.next() else {
        return Entry::Terminal;
    };
    if !is_entry_point(&program) {
        return Entry::Terminal;
    }
    match argv.next() {
        // The prompt is the caller's text, shown exactly as received. Invalid UTF-8
        // becomes `U+FFFD` instead of losing the whole request.
        Some(prompt) => Entry::Prompt(prompt.to_string_lossy().into_owned()),
        None => Entry::NoPrompt,
    }
}

/// Whether `program` is the entry point, by its file stem: a relative name found
/// through `PATH`, an absolute path and a symlink elsewhere all count.
fn is_entry_point(program: &OsStr) -> bool {
    std::path::Path::new(program)
        .file_stem()
        .is_some_and(|stem| stem == OsStr::new(ENTRY_POINT))
}

/// One bullet per typed character: the only thing the secret is ever rendered as.
const BULLET: char = '•';

/// Caret after the bullets, so an empty field still shows it has the focus.
const CARET: char = '▏';

/// Upper bound on the derived requesting program, in bytes (S2).
const MAX_REQUESTER_BYTES: usize = 256;

/// Bytes read from the parent's command line. The window shows one argument, so the
/// rest of an argv — which may hold a flag, a path or a secret — is never copied into
/// this process in the first place.
const CMDLINE_HEAD_BYTES: usize = 512;

/// Upper bound on the secret, in bytes, reserved once when the field is created.
///
/// The capacity is reserved up front and never grown: a `Vec` that grows reallocates,
/// which would leave the secret's prefix behind in freed heap that zeroizing the live
/// buffer can never reach. A character that does not fit whole is refused (S4).
const MAX_SECRET_BYTES: usize = 4096;

/// Inner size of the window, in logical pixels.
const WINDOW_WIDTH: f64 = 460.0;
const WINDOW_HEIGHT: f64 = 190.0;

/// Padding of the text inside the card, in device pixels.
const PADDING: i32 = 16;

/// How the askpass window presents itself: a floating card, not a second terminal
/// (S11).
///
/// Kept as data, apart from the `winit` call that consumes it, so the decisions nobody
/// can check in a screenshot — no decorations, no resize grip, no taskbar entry, always
/// on top — are pinned by a test instead of by a compositor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardWindow {
    /// A title bar and a frame drawn by the compositor: never (S11).
    pub decorations: bool,
    /// A resize grip and a resize edge: never, the card's layout is fixed (S11).
    pub resizable: bool,
    /// A surface with an alpha channel, so the corners can be cut clean (S11).
    pub transparent: bool,
    /// Claim the keyboard as soon as it is mapped, so a caller like `ssh` is not left
    /// waiting on a click.
    pub active: bool,
    /// Stay above the terminal that asked, and above anything else (S11).
    pub always_on_top: bool,
    /// Be listed by the task bar: never, this is a card of the program that asked it
    /// (S11).
    pub taskbar_entry: bool,
}

/// The one presentation the helper ever asks for (S11).
pub const CARD_WINDOW: CardWindow = CardWindow {
    decorations: false,
    resizable: false,
    transparent: true,
    active: true,
    always_on_top: true,
    taskbar_entry: false,
};

impl CardWindow {
    /// Whether the window manager is asked to keep the card out of the task bar (S11).
    ///
    /// X11 has exactly one property for this, and it is the window type, so this is what
    /// decides between `Dialog` (a panel does not list it) and `Normal` (it does).
    fn unlisted(self) -> bool {
        !self.taskbar_entry
    }

    /// The window attributes this description asks for.
    pub fn attributes(self) -> WindowAttributes {
        let attributes = PlatformName::apply(Window::default_attributes())
            .with_title(TITLE)
            .with_inner_size(LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT))
            .with_resizable(self.resizable)
            .with_transparent(self.transparent)
            .with_decorations(self.decorations)
            .with_active(self.active)
            .with_window_level(if self.always_on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        card_window_type(attributes, self)
    }
}

/// Declares the card's window type to the X11 window manager (S11).
///
/// X11 decides whether a window is listed in the task bar from its window type: the
/// panels skip a `Dialog` and list a `Normal` window. Wayland has no equivalent
/// property — a compositor derives the listing from the app id — so there the card is
/// undecorated and always on top, and nothing it can say would keep it out of a
/// taskbar.
#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
))]
fn card_window_type(attributes: WindowAttributes, card: CardWindow) -> WindowAttributes {
    use winit::platform::x11::{WindowAttributesExtX11, WindowType};
    if !card.unlisted() {
        return attributes;
    }
    attributes.with_x11_window_type(vec![WindowType::Dialog])
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
)))]
fn card_window_type(attributes: WindowAttributes, _card: CardWindow) -> WindowAttributes {
    attributes
}

/// Where an `outer`-sized window goes so it is centred on a monitor (S11).
///
/// Pure integer geometry so the placement is testable without a monitor: the card sits
/// in the middle of the monitor's own rectangle, in that monitor's coordinates, which is
/// what puts it on the right screen when the monitors are not at the origin. A card
/// larger than the monitor is pinned to the monitor's origin instead of starting off
/// screen, so its title and its footer stay reachable.
pub fn centred_position(
    monitor: PhysicalPosition<i32>,
    monitor_size: PhysicalSize<u32>,
    outer: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let x = monitor.x as i64 + (monitor_size.width as i64 - outer.width as i64) / 2;
    let y = monitor.y as i64 + (monitor_size.height as i64 - outer.height as i64) / 2;
    PhysicalPosition::new(
        x.max(monitor.x as i64) as i32,
        y.max(monitor.y as i64) as i32,
    )
}

/// Places `window` in the middle of the monitor it opens on (S11).
fn centre_on_monitor(event_loop: &ActiveEventLoop, window: &Window) {
    // The monitor this card opens on, not the primary one: on a multi-monitor desktop a
    // prompt placed on the primary monitor can sit outside the user's view while `ssh`
    // waits, which reads as a hang.
    let Some(monitor) = window
        .current_monitor()
        .or_else(|| event_loop.primary_monitor())
        .or_else(|| event_loop.available_monitors().next())
    else {
        // No monitor to measure: the compositor places the card, which is what a Wayland
        // compositor does with `set_outer_position` anyway.
        return;
    };
    // The compositor may not have reported a real outer size before the first frame,
    // so the size this card is composed for is the fallback: it has no decorations, so
    // the outer size is the inner size.
    let requested = window.outer_size();
    let outer = if requested.width == 0 || requested.height == 0 {
        LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT).to_physical(window.scale_factor())
    } else {
        requested
    };
    window.set_outer_position(centred_position(monitor.position(), monitor.size(), outer));
}

/// The one line written to stderr when no compositor can host the window (S7).
pub const NO_DISPLAY: &str =
    "astraterm: cannot ask for a password: neither WAYLAND_DISPLAY nor DISPLAY is set";

/// Exit code of every path that must not be mistaken for a password.
const FAILURE: i32 = 1;

/// Stable text identifiers, disjoint from the ones `ui` uses for its overlays.
const ID_TITLE: u64 = 1_220_000;
const ID_REQUESTER: u64 = 1_220_001;
const ID_PROMPT: u64 = 1_220_002;
const ID_MASK: u64 = 1_220_003;
const ID_FOOTER: u64 = 1_220_004;

/// What the window returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Enter: the secret was accepted and is the process's only output.
    Confirmed,
    /// `Esc`, a close request or a window that never appeared: nothing is written.
    Cancelled,
}

/// The typed secret, and the only copy of it in the process.
///
/// The buffer is zeroized as it is dropped and explicitly before the process exits, so
/// the bytes survive only until the write (S4). Nothing here renders or formats the
/// secret: [`MaskedInput::bullets`] is built from the character count.
pub struct MaskedInput {
    secret: Zeroizing<Vec<u8>>,
}

impl Default for MaskedInput {
    fn default() -> Self {
        Self {
            // Reserved once, here, and never grown afterwards (S4): the field refuses a
            // character that would make the buffer reallocate and leave a copy of the
            // secret's prefix in freed heap.
            secret: Zeroizing::new(Vec::with_capacity(MAX_SECRET_BYTES)),
        }
    }
}

impl MaskedInput {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one typed character, refusing one that does not fit the bound.
    ///
    /// Control characters are refused: a password has none, and Enter, `Esc` and the
    /// window manager keys are handled before this point. A character that would push
    /// the byte length past [`MAX_SECRET_BYTES`] is refused whole rather than truncated,
    /// so no byte of it is lost and the buffer never reallocates.
    pub fn push_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        let mut buffer = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buffer);
        if self.secret.len() + encoded.len() > MAX_SECRET_BYTES {
            return false;
        }
        self.secret.extend_from_slice(encoded.as_bytes());
        true
    }

    /// Removes the last character whole, wiping its bytes as it goes.
    ///
    /// The bytes are zeroized *before* the length shrinks: `truncate` only moves the
    /// length back and leaves them readable in the allocation, so a mistyped and
    /// corrected character would outlive the keystroke that deleted it (S4).
    pub fn backspace(&mut self) -> bool {
        // The last byte that is not a continuation byte opens the last character, so
        // cutting from there removes it whole: never half a code point.
        let Some(start) = self.secret.iter().rposition(|byte| !is_continuation(*byte)) else {
            return false;
        };
        self.secret[start..].zeroize();
        self.secret.truncate(start);
        true
    }

    /// Number of characters typed, counted from the bytes without reading them back as
    /// text: a UTF-8 sequence starts on every byte that is not a continuation byte.
    pub fn char_count(&self) -> usize {
        self.secret
            .iter()
            .filter(|byte| !is_continuation(**byte))
            .count()
    }

    /// The masked field's visible text: one bullet per character (S2, S4).
    ///
    /// Built from the character count, never from the bytes: no copy of the secret is
    /// ever turned into a `String` for display.
    pub fn bullets(&self) -> String {
        BULLET.to_string().repeat(self.char_count())
    }

    /// Writes the secret and the newline the askpass protocol expects (S1).
    pub fn write_secret(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(self.secret.as_slice())?;
        out.write_all(b"\n")?;
        out.flush()
    }

    /// Overwrites the buffer with zeroes.
    pub fn zeroize(&mut self) {
        self.secret.zeroize();
    }

    /// The whole allocation, the bytes past the length included.
    ///
    /// Test only: no safe `Vec` API reads that region, and it is what proves a removed
    /// character was wiped before the length shrank.
    #[cfg(test)]
    fn allocation(&self) -> &[u8] {
        // SAFETY: `secret` never reallocates (its capacity is reserved once and a
        // character that does not fit is refused whole), so `capacity()` bytes from
        // `as_ptr()` are inside one live allocation for the length of this borrow.
        unsafe { std::slice::from_raw_parts(self.secret.as_ptr(), self.secret.capacity()) }
    }
}

impl std::fmt::Debug for MaskedInput {
    /// Redacted on purpose: a `{:?}` of this value must never print the secret (S4).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MaskedInput({} chars)", self.char_count())
    }
}

/// Whether the byte continues a UTF-8 sequence.
fn is_continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

/// Whether a display the window can be created on is available (S7).
///
/// An empty value is not a display: a compositor that exports nothing usable must fall
/// through to the caller's own prompt instead of a window that cannot be created.
pub fn has_display(wayland: Option<&OsStr>, x11: Option<&OsStr>) -> bool {
    is_set(wayland) || is_set(x11)
}

fn is_set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// The requesting program, derived from the raw bytes of `/proc/<pid>/cmdline` (S2).
///
/// Only the first NUL-separated argument is used, at most [`MAX_REQUESTER_BYTES`] of
/// it: the rest of the vector is the command line of the process that asked, which is
/// not the window's business. Control characters are dropped so nothing in the file can
/// drive the terminal or the compositor, and invalid UTF-8 becomes `U+FFFD`. The result
/// is untrusted text: it is displayed and never executed or logged.
pub fn requester_from_cmdline(bytes: &[u8]) -> Option<String> {
    let first = bytes.split(|byte| *byte == 0).next().unwrap_or(&[]);
    let bounded = &first[..first.len().min(MAX_REQUESTER_BYTES)];
    let text: String = String::from_utf8_lossy(bounded)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The requesting program of process `pid`, read from `/proc/<pid>/cmdline`.
///
/// A missing or unreadable entry is not an error: the window then shows the prompt
/// without a requester and the password still works.
pub fn requester(pid: u32) -> Option<String> {
    let file = std::fs::File::open(format!("/proc/{pid}/cmdline")).ok()?;
    let head = read_head(file, CMDLINE_HEAD_BYTES).ok()?;
    requester_from_cmdline(&head)
}

/// Reads at most `limit` bytes from a stream.
fn read_head(mut reader: impl std::io::Read, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut head = Vec::new();
    reader.by_ref().take(limit as u64).read_to_end(&mut head)?;
    Ok(head)
}

/// The requesting program of this process's parent, which is the program that wants the
/// password.
pub fn requester_of_parent() -> Option<String> {
    requester(std::os::unix::process::parent_id())
}

/// Composes the whole card: title, requester, prompt exactly as received, masked field
/// and footer, inside one rounded, accent-bordered card (S2, S11).
///
/// A free function over plain values so the layout is testable without a GPU, a
/// compositor or a font. `bullets` is the masked field's text, so this function never
/// sees the secret.
pub fn compose(
    prompt: &str,
    requester: Option<&str>,
    bullets: &str,
    size: Size,
    metrics: CellMetrics,
    palette: &Palette,
) -> Scene {
    let width = size.width.max(1);
    let height = size.height.max(1);
    let full = Rect::new(0, 0, width, height);
    let line = metrics.height as i32 + 6;

    // The surface is translucent, so the clear paints no colour at all: every pixel
    // outside the card's rounded corners is transparent, instead of a rectangle of
    // theme background standing in for the corners (S11).
    let mut scene = Scene::with_clear(palette.background, 0.0);
    ui::push_card(&mut scene, full, palette);

    // Everything else sits inside the border, inset by the card's own padding.
    let inset = ui::CARD_BORDER as i32 + PADDING;
    let left = inset as f32;
    let content = full.shrunk(ui::CARD_BORDER + PADDING as u32);

    scene.push_text(TextItem::plain(
        ID_TITLE,
        (left, left),
        TITLE,
        rgba(palette.accent, 1.0),
        content,
    ));

    let mut y = inset + line;
    if let Some(requester) = requester {
        scene.push_text(TextItem::plain(
            ID_REQUESTER,
            (left, y as f32),
            format!("requested by {requester}"),
            rgba(palette.tab_inactive_foreground, 1.0),
            content,
        ));
        y += line;
    }

    scene.push_text(TextItem::plain(
        ID_PROMPT,
        (left, y as f32),
        prompt,
        rgba(palette.foreground, 1.0),
        content,
    ));
    y += line;

    scene.push_text(TextItem::plain(
        ID_MASK,
        (left, y as f32),
        format!("{bullets}{CARET}"),
        rgba(palette.foreground, 1.0),
        content,
    ));

    // The footer keeps the application's own treatment: the key hints in the muted
    // chrome colour, under the one-pixel rule the chrome bands use, pinned to the bottom
    // edge the way the status bar and the dialogs pin their own.
    let footer_y = (height as i32 - inset - line).max(y + line);
    let rule_y = footer_y - 6;
    if rule_y > y {
        scene.push_quad(
            Rect::new(
                ui::CARD_BORDER as i32,
                rule_y,
                width.saturating_sub(2 * ui::CARD_BORDER),
                1,
            ),
            palette.pane_border,
            1.0,
        );
    }
    scene.push_text(TextItem::plain(
        ID_FOOTER,
        (left, footer_y as f32),
        FOOTER,
        rgba(palette.tab_inactive_foreground, 1.0),
        content,
    ));

    scene
}

/// The text a key press may insert into the field, or `None` when it must not.
///
/// A modifier chord is a shortcut, not a character: `Ctrl+A`, `Ctrl+V` and `Alt+a`
/// still carry the letter in `KeyEvent::text`, and appending it to a field that draws
/// one bullet per character would corrupt the secret with a keystroke the user cannot
/// see (S4). Shift is not a chord here — it is how an upper-case letter is typed — so
/// `Shift+a` keeps its `A`, and an unmodified key keeps its text.
pub fn insertable_text(modifiers: ModifiersState, altgr: bool, text: Option<&str>) -> Option<&str> {
    // AltGr types a character (the third level of the layout) but compositors can
    // report it as the Alt modifier, so `alt` alone cannot tell `AltGr+2`, which
    // types `@` on a Spanish layout, from `Alt+2`, which is a Meta chord.
    // `keys::altgr_composition_of` makes that distinction from the press itself.
    if modifiers.control_key() || (modifiers.alt_key() && !altgr) || modifiers.super_key() {
        return None;
    }
    text
}

/// Pushes a committed `String` into `input`, then wipes the platform's copy (S4).
///
/// The field asks for [`ImePurpose::Password`], so a composed secret is a realistic
/// path, and the `String` the platform hands over holds it in its own allocation.
fn push_committed(input: &mut MaskedInput, committed: &mut Zeroizing<String>) -> bool {
    let mut changed = false;
    for ch in committed.chars() {
        changed |= input.push_char(ch);
    }
    committed.zeroize();
    changed
}

/// Wipes the input method's in-progress composition (S4).
///
/// A preedit holds the characters being composed — typing a passphrase through an IME
/// is exactly that — and the masked field never draws it, so handing that `String` to
/// `Zeroizing` and wiping it is the only thing to do with it: dropping it as a plain
/// `String` would free the allocation with the secret still inside.
fn wipe_preedit(preedit: &mut Zeroizing<String>) {
    preedit.zeroize();
}

/// Runs the helper: one window, one secret, one exit code.
///
/// Returns `Ok(())` only on Enter, when the secret has been written and zeroized. Every
/// other path exits non-zero here, after zeroizing, so `main` never mistakes a cancel or
/// a missing display for an answer.
pub fn run(prompt: &str) -> anyhow::Result<()> {
    // Built before anything can exit, so every `std::process::exit` below has a field to
    // zeroize: `exit` skips `Drop`, so nothing else would. The theme and font are the
    // application's built-in defaults: the helper reads no configuration (S1), so it
    // cannot be slowed down or broken by a user's config file.
    let mut helper = Askpass::new(prompt, requester_of_parent(), Palette::midnight());

    if !has_display(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("DISPLAY").as_deref(),
    ) {
        eprintln!("{NO_DISPLAY}");
        helper.zeroize();
        std::process::exit(FAILURE);
    }

    let event_loop = match EventLoop::new() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("astraterm: could not open the askpass window: {error}");
            helper.zeroize();
            std::process::exit(FAILURE);
        }
    };

    if let Err(error) = event_loop.run_app(&mut helper) {
        eprintln!("astraterm: the askpass window failed: {error}");
        helper.zeroize();
        std::process::exit(FAILURE);
    }

    if helper.outcome != Some(Outcome::Confirmed) {
        helper.zeroize();
        std::process::exit(FAILURE);
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let written = helper.input.write_secret(&mut out);
    helper.zeroize();
    written?;
    Ok(())
}

/// The window and its one field.
struct Askpass {
    prompt: String,
    requester: Option<String>,
    input: MaskedInput,
    palette: Palette,
    metrics: CellMetrics,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    outcome: Option<Outcome>,
    /// Text the last key press wrote, so an input-method commit that repeats it is not
    /// inserted twice. Zeroized like the field itself and never displayed.
    last_key_text: Option<(Zeroizing<String>, Instant)>,
    /// Modifier state of the last press, which decides whether its text is a character
    /// or a shortcut.
    mods: ModifiersState,
    started: bool,
}

impl Askpass {
    fn new(prompt: &str, requester: Option<String>, palette: Palette) -> Self {
        Self {
            prompt: prompt.to_owned(),
            requester,
            input: MaskedInput::new(),
            palette,
            metrics: CellMetrics::default(),
            window: None,
            renderer: None,
            outcome: None,
            last_key_text: None,
            mods: ModifiersState::empty(),
            started: false,
        }
    }

    /// Zeroizes every copy of the secret this helper holds, on every path out of the
    /// process.
    ///
    /// One method instead of two calls, because `std::process::exit` skips `Drop`: a
    /// path that forgot one of the two would leave the field, or the last keystroke's
    /// text, readable in the process image it hands to the kernel (S3, S4).
    fn zeroize(&mut self) {
        self.input.zeroize();
        if let Some((text, _)) = self.last_key_text.as_mut() {
            text.zeroize();
        }
        self.last_key_text = None;
    }

    /// Removes one character, and the last keystroke's text with it (S4).
    ///
    /// The text kept for IME de-duplication names a character the user just deleted, so
    /// it is dropped here rather than at exit: `None` drops the `Zeroizing<String>`, which
    /// wipes it. Returns whether the field changed.
    fn on_backspace(&mut self) -> bool {
        let changed = self.input.backspace();
        if changed {
            self.last_key_text = None;
        }
        changed
    }

    /// Creates the only window this process has.
    fn open(&mut self, event_loop: &ActiveEventLoop) -> anyhow::Result<()> {
        let window = Arc::new(event_loop.create_window(CARD_WINDOW.attributes())?);
        // The card lands in the middle of the monitor it opens on, from that monitor's
        // own geometry: a guessed screen size would put it on the wrong screen as soon
        // as there is more than one (S11).
        centre_on_monitor(event_loop, &window);
        // Ask for the keyboard instead of waiting for a click: a caller like `ssh`
        // has its own timeout, and a prompt nobody is typing into looks like a hang.
        // Wayland may still route the first click to focus; a compositor that does
        // not grant activation without a token cannot be forced from here.
        window.focus_window();
        window.set_window_icon(window_icon());
        // Composed input reaches the field as text. The password purpose tells the
        // platform not to feed this field to the input method's learning (S4).
        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Password);

        let renderer = Renderer::new(
            window.clone(),
            event_loop.owned_display_handle(),
            RendererOptions {
                font: FontConfig::default(),
                scale: window.scale_factor() as f32,
                // The surface carries the card's cut corners: without it the compositor
                // fills them with the clear colour and the card is a rectangle again
                // (S11).
                transparent: CARD_WINDOW.transparent,
                low_power: false,
            },
        )?;
        self.metrics = renderer.cell_metrics();
        self.renderer = Some(renderer);
        self.window = Some(window.clone());
        window.request_redraw();
        Ok(())
    }

    fn draw(&mut self) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let scene = compose(
            &self.prompt,
            self.requester.as_deref(),
            &self.input.bullets(),
            renderer.size(),
            self.metrics,
            &self.palette,
        );
        if let Err(error) = renderer.render(&scene, None) {
            // No logger is installed in this mode, so this can never reach a log file
            // and no line of it can carry the secret. The next real event retries.
            tracing::warn!(error = %error, "askpass frame was not drawn");
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        match event.logical_key {
            Key::Named(NamedKey::Enter) => {
                self.outcome = Some(Outcome::Confirmed);
                event_loop.exit();
            }
            Key::Named(NamedKey::Escape) => {
                self.outcome = Some(Outcome::Cancelled);
                event_loop.exit();
            }
            Key::Named(NamedKey::Backspace) => {
                if self.on_backspace() {
                    self.request_redraw();
                }
            }
            _ => {
                // A modifier chord is a shortcut, not a character: its text is dropped
                // here so `Ctrl+A`, `Ctrl+V` and `Alt+a` never reach the field (S4).
                // AltGr composition is the exception, or a Spanish layout could not
                // type `@` or `~` into a password.
                let altgr = crate::keys::altgr_composition_of(event, self.mods);
                let Some(text) = insertable_text(self.mods, altgr, event.text.as_deref()) else {
                    return;
                };
                let mut changed = false;
                for ch in text.chars() {
                    changed |= self.input.push_char(ch);
                }
                // Remembered so a platform that also commits this text through the
                // input method does not make the field hold it twice.
                self.last_key_text = Some((Zeroizing::new(text.to_owned()), Instant::now()));
                if changed {
                    self.request_redraw();
                }
            }
        }
    }
}

impl ApplicationHandler for Askpass {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.started {
            return;
        }
        self.started = true;
        if let Err(error) = self.open(event_loop) {
            // No window means no way to ask, which is a cancel: nothing on stdout.
            eprintln!("astraterm: could not open the askpass window: {error}");
            self.outcome = Some(Outcome::Cancelled);
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.outcome = Some(Outcome::Cancelled);
                event_loop.exit();
            }
            // A compositor can destroy the surface without ever sending a close
            // request. Without this arm the helper would wait on an event loop that
            // can never finish, holding the caller's prompt forever.
            WindowEvent::Destroyed => {
                self.outcome = Some(Outcome::Cancelled);
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size);
                    self.metrics = renderer.cell_metrics();
                }
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let (Some(renderer), Some(window)) =
                    (self.renderer.as_mut(), self.window.as_ref())
                {
                    renderer.set_scale(window.scale_factor() as f32, &FontConfig::default());
                    self.metrics = renderer.cell_metrics();
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => self.mods = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.key(event_loop, &event);
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                // The platform's `String` is a secret of its own: `Zeroizing` wipes it
                // when this branch ends, including the early return below (S4).
                let mut committed = Zeroizing::new(text);
                let last = self
                    .last_key_text
                    .as_ref()
                    .map(|(written, at)| (written.as_str(), *at));
                if commit_repeats_key(committed.as_str(), last, Instant::now()) {
                    return;
                }
                if push_committed(&mut self.input, &mut committed) {
                    self.request_redraw();
                }
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => {
                // The composition is never drawn — the field stays masked — but it is
                // still the secret being typed, so it is taken through `Zeroizing` and
                // wiped instead of falling through to the catch-all below (S4).
                let mut preedit = Zeroizing::new(text);
                wipe_preedit(&mut preedit);
            }
            WindowEvent::Focused(true) => self.request_redraw(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> Palette {
        Palette::midnight()
    }

    fn size() -> Size {
        Size::new(WINDOW_WIDTH as u32, WINDOW_HEIGHT as u32)
    }

    /// Every text run of a scene, joined per item.
    fn texts(scene: &Scene) -> Vec<String> {
        scene
            .texts
            .iter()
            .map(|item| item.spans.iter().map(|span| span.text.as_str()).collect())
            .collect()
    }

    fn typed(chars: &str) -> MaskedInput {
        let mut input = MaskedInput::new();
        for ch in chars.chars() {
            input.push_char(ch);
        }
        input
    }

    #[test]
    fn the_window_asks_for_a_floating_card() {
        let attributes = CARD_WINDOW.attributes();
        assert!(
            !attributes.decorations,
            "no title bar and no compositor frame (S11)"
        );
        assert!(!attributes.resizable, "the card's layout is fixed (S11)");
        assert!(
            attributes.transparent,
            "the corners come from a translucent surface (S11)"
        );
        assert!(
            attributes.active,
            "the card claims the keyboard without a click"
        );
        assert_eq!(
            attributes.window_level,
            WindowLevel::AlwaysOnTop,
            "the card stays above the terminal that asked (S11)"
        );
        assert!(
            CARD_WINDOW.unlisted(),
            "the card asks the window manager not to list it in a task bar (S11)"
        );
    }

    #[test]
    fn the_card_is_rounded_and_bordered_in_the_accent() {
        let palette = palette();
        let scene = compose(
            "Password:",
            Some("ssh"),
            &"•".repeat(2),
            size(),
            CellMetrics::default(),
            &palette,
        );
        let width = WINDOW_WIDTH;
        let height = WINDOW_HEIGHT;
        let accent = rgba(palette.accent, 1.0);
        let background = rgba(palette.background, 1.0);

        assert!(
            scene
                .quads
                .iter()
                .any(|quad| quad.color == accent && quad.rect.y == 0 && quad.rect.width > 0),
            "the accent border runs along the top edge: {:?}",
            scene.quads
        );
        assert!(
            scene
                .quads
                .iter()
                .any(|quad| quad.color == accent && quad.rect.contains(0.5, height / 2.0)),
            "the accent border runs down the side edges: {:?}",
            scene.quads
        );
        assert!(
            scene
                .quads
                .iter()
                .any(|quad| quad.color == background
                    && quad.rect.contains(width / 2.0, height / 2.0)),
            "the card itself is the theme background, and opaque"
        );

        // Outside the rounded corners nothing is painted, and the surface itself clears
        // to nothing: those pixels are what the compositor blends the desktop through.
        assert_eq!(
            scene.clear[3], 0.0,
            "the window clears transparent instead of painting a rectangle"
        );
        for (x, y) in [
            (0.5, 0.5),
            (width - 0.5, 0.5),
            (0.5, height - 0.5),
            (width - 0.5, height - 0.5),
        ] {
            assert!(
                scene.quads.iter().all(|quad| !quad.rect.contains(x, y)),
                "the corner at {x},{y} is cut, so it stays transparent"
            );
        }
        // ...while the middle of each edge is painted, so only the corners are cut.
        for (x, y) in [
            (width / 2.0, 0.5),
            (width / 2.0, height - 0.5),
            (0.5, height / 2.0),
            (width - 0.5, height / 2.0),
        ] {
            assert!(
                scene.quads.iter().any(|quad| quad.rect.contains(x, y)),
                "the edge at {x},{y} is part of the card"
            );
        }
    }

    #[test]
    fn the_footer_keeps_the_application_treatment() {
        let palette = palette();
        let scene = compose(
            "Passphrase:",
            None,
            "",
            size(),
            CellMetrics::default(),
            &palette,
        );
        assert!(
            texts(&scene).iter().any(|text| text == FOOTER),
            "the footer names both keys: {:?}",
            texts(&scene)
        );
        let footer = scene
            .texts
            .iter()
            .find(|item| item.id == ID_FOOTER)
            .expect("the footer is its own item");
        assert_eq!(
            footer.spans[0].color,
            rgba(palette.tab_inactive_foreground, 1.0),
            "the hints use the muted chrome colour, like every other footer"
        );
        assert!(
            scene
                .quads
                .iter()
                .any(|quad| quad.color == rgba(palette.pane_border, 1.0) && quad.rect.height == 1),
            "a one-pixel rule separates the footer, as the chrome bands do"
        );
        assert!(
            footer.position.1 > (WINDOW_HEIGHT as f32) / 2.0,
            "the footer is pinned to the bottom half of the card"
        );
    }

    #[test]
    fn the_card_keeps_the_order_of_its_content() {
        // S2's order survives the new presentation: title, requester, prompt, masked
        // field, footer.
        let scene = compose(
            "Password:",
            Some("ssh-add"),
            "•",
            size(),
            CellMetrics::default(),
            &palette(),
        );
        let ids: Vec<u64> = scene.texts.iter().map(|item| item.id).collect();
        assert_eq!(
            ids,
            vec![ID_TITLE, ID_REQUESTER, ID_PROMPT, ID_MASK, ID_FOOTER]
        );
    }

    #[test]
    fn no_scene_text_carries_a_character_of_the_secret() {
        // A secret whose characters appear in none of the window's own labels, so a
        // single leaked character is unambiguous (S4). The labels are asserted below, so
        // this fixture cannot quietly stop proving anything when a label changes.
        const SECRET: &str = "gjvkz";
        let prompt = "Password:";
        let requester = "ssh";
        for label in [TITLE, FOOTER, prompt, requester, "requested by"] {
            for ch in SECRET.chars() {
                assert!(
                    !label.contains(ch),
                    "the fixture secret shares {ch:?} with the label {label:?}"
                );
            }
        }

        let mut input = MaskedInput::new();
        for ch in SECRET.chars() {
            assert!(input.push_char(ch));
        }
        let scene = compose(
            prompt,
            Some(requester),
            &input.bullets(),
            size(),
            CellMetrics::default(),
            &palette(),
        );
        for text in texts(&scene) {
            for ch in SECRET.chars() {
                assert!(
                    !text.contains(ch),
                    "a scene text item carries {ch:?} from the secret: {text:?}"
                );
            }
        }
        // The only trace of the secret is its bullet count.
        let field = scene
            .texts
            .iter()
            .find(|item| item.id == ID_MASK)
            .expect("the masked field is its own item");
        assert_eq!(
            field.spans[0].text,
            format!("{}{CARET}", "•".repeat(SECRET.chars().count()))
        );
    }

    #[test]
    fn the_card_is_centred_on_the_monitor_it_opens_on() {
        let monitor = PhysicalPosition::new(0, 0);
        let monitor_size = PhysicalSize::new(1920, 1080);
        let outer = PhysicalSize::new(WINDOW_WIDTH as u32, WINDOW_HEIGHT as u32);
        assert_eq!(
            centred_position(monitor, monitor_size, outer),
            PhysicalPosition::new(730, 445),
            "the card sits in the middle of the monitor"
        );

        // A monitor to the left of the primary one keeps the card in its own coordinates.
        assert_eq!(
            centred_position(PhysicalPosition::new(-1920, 0), monitor_size, outer),
            PhysicalPosition::new(-1190, 445)
        );

        // A card larger than the monitor starts at its origin instead of off screen.
        assert_eq!(
            centred_position(monitor, PhysicalSize::new(300, 100), outer),
            monitor
        );
    }

    #[test]
    fn window_shows_title_requester_prompt_mask_and_footer() {
        let scene = compose(
            "Password:",
            Some("ssh"),
            &"•".repeat(3),
            size(),
            CellMetrics::default(),
            &palette(),
        );
        let texts = texts(&scene);
        assert_eq!(
            texts.iter().filter(|text| *text == TITLE).count(),
            1,
            "the fixed title appears exactly once: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "Password:"),
            "the prompt is its own line: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.ends_with("ssh")),
            "the requesting program is shown: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.starts_with(&"•".repeat(3))),
            "the field renders one bullet per character: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == FOOTER),
            "the footer names both keys: {texts:?}"
        );
    }

    #[test]
    fn the_prompt_is_shown_exactly_as_received() {
        // Spacing, quotes and a trailing colon all survive: the caller's wording is
        // part of the protocol (S2).
        let prompt = "Password for 'user@host':  ";
        let scene = compose(prompt, None, "", size(), CellMetrics::default(), &palette());
        assert!(
            texts(&scene).iter().any(|text| text == prompt),
            "the prompt must not be trimmed, rewritten or wrapped"
        );
    }

    #[test]
    fn no_requester_means_no_requester_line() {
        let scene = compose(
            "Passphrase:",
            None,
            "",
            size(),
            CellMetrics::default(),
            &palette(),
        );
        assert!(
            !texts(&scene)
                .iter()
                .any(|text| text.starts_with("requested by")),
            "an unreadable /proc entry leaves the line out instead of showing an empty one"
        );
    }

    #[test]
    fn every_typed_character_becomes_one_bullet() {
        let input = typed("abc");
        assert_eq!(input.char_count(), 3);
        assert_eq!(input.bullets(), "•••");

        // A multi-byte character is one character, not one byte.
        let input = typed("añ🦀");
        assert_eq!(input.char_count(), 3);
        assert_eq!(input.bullets().chars().count(), 3);
    }

    #[test]
    fn modifier_chords_never_type_text() {
        let plain = ModifiersState::empty();
        assert_eq!(
            insertable_text(plain, false, Some("a")),
            Some("a"),
            "a bare key types its text"
        );
        assert_eq!(
            insertable_text(ModifiersState::SHIFT, false, Some("A")),
            Some("A"),
            "Shift still types the upper-case letter"
        );
        for (modifiers, name) in [
            (ModifiersState::CONTROL, "Ctrl"),
            (ModifiersState::ALT, "Alt"),
            (ModifiersState::SUPER, "Super"),
        ] {
            assert_eq!(
                insertable_text(modifiers, false, Some("a")),
                None,
                "{name}+a is a shortcut, not a character"
            );
        }
        assert_eq!(
            insertable_text(
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                false,
                Some("A")
            ),
            None,
            "a chord with extra modifiers is still a shortcut"
        );
        assert_eq!(
            insertable_text(plain, false, None),
            None,
            "no text stays no text"
        );
        // On a Spanish layout the third level arrives with the Alt modifier: AltGr+4
        // types `~` and AltGr+2 types `@`. Blocking it would make those characters
        // impossible to type into a password, so composition has to pass through.
        for (text, name) in [("@", "AltGr+2"), ("~", "AltGr+4"), ("#", "AltGr+3")] {
            assert_eq!(
                insertable_text(ModifiersState::ALT, true, Some(text)),
                Some(text),
                "{name} types its character even though the compositor reports Alt"
            );
        }
        assert_eq!(
            insertable_text(ModifiersState::ALT, false, Some("a")),
            None,
            "a genuine Alt press stays a shortcut"
        );
    }

    #[test]
    fn the_secret_buffer_is_reserved_once_and_never_grows() {
        let mut input = MaskedInput::new();
        assert_eq!(
            input.secret.capacity(),
            MAX_SECRET_BYTES,
            "the buffer is reserved at construction so it can never reallocate"
        );
        for _ in 0..MAX_SECRET_BYTES {
            assert!(input.push_char('x'), "the whole bound is usable");
        }
        assert_eq!(
            input.secret.capacity(),
            MAX_SECRET_BYTES,
            "filling the bound never reallocates"
        );
        assert!(!input.push_char('x'), "one past the bound is refused");
        assert_eq!(
            input.secret.capacity(),
            MAX_SECRET_BYTES,
            "a refused character never reallocates"
        );
    }

    #[test]
    fn a_character_past_the_bound_is_refused_whole() {
        let mut input = MaskedInput::new();
        for _ in 0..MAX_SECRET_BYTES {
            assert!(input.push_char('x'), "the field accepts its whole bound");
        }
        assert!(
            !input.push_char('x'),
            "a character past the bound is refused"
        );
        assert_eq!(input.char_count(), MAX_SECRET_BYTES);
        assert_eq!(input.secret.len(), MAX_SECRET_BYTES);
        assert_eq!(input.bullets().chars().count(), MAX_SECRET_BYTES);

        // A multi-byte character that does not fit whole is refused instead of split
        // into a sequence whose bytes are half of the secret.
        let mut input = MaskedInput::new();
        for _ in 0..(MAX_SECRET_BYTES - 1) {
            assert!(input.push_char('x'));
        }
        assert!(
            !input.push_char('é'),
            "a character past the bound is refused, never truncated"
        );
        assert_eq!(input.secret.len(), MAX_SECRET_BYTES - 1);
    }

    #[test]
    fn a_backspace_drops_the_last_keystroke_too() {
        // S4: the text kept for IME de-duplication names the character the user just
        // deleted, so it must not outlive the removal.
        let mut helper = Askpass::new("Password:", None, palette());
        helper.input.push_char('a');
        helper.last_key_text = Some((Zeroizing::new("a".to_owned()), Instant::now()));

        assert!(helper.on_backspace(), "the field loses the character");
        assert_eq!(helper.input.char_count(), 0, "nothing is left in the field");
        assert!(
            helper.last_key_text.is_none(),
            "and the kept keystroke does not outlive it"
        );
    }

    #[test]
    fn backspace_removes_one_whole_character() {
        let mut input = typed("añ🦀");
        assert!(input.backspace());
        assert_eq!(input.char_count(), 2);
        assert!(input.backspace());
        assert_eq!(input.bullets(), "•");
        assert!(input.backspace());
        assert_eq!(input.char_count(), 0);
        assert!(!input.backspace(), "an empty field stays empty");
        assert_eq!(input.bullets(), "");
    }

    #[test]
    fn a_backspaced_character_is_wiped_before_the_length_shrinks() {
        // S4: `truncate` only moves the length back, so a character removed that way
        // stays readable in the reserved tail; the wipe has to come first.
        let mut input = MaskedInput::new();
        for _ in 0..(MAX_SECRET_BYTES - 2) {
            assert!(input.push_char('a'), "the field fills up to its bound");
        }
        assert!(input.push_char('ñ'), "a two-byte character finishes it");
        assert!(input.backspace(), "the last character is removed");
        assert_eq!(
            input.secret.len(),
            MAX_SECRET_BYTES - 2,
            "and removed whole"
        );
        assert_eq!(input.allocation().len(), MAX_SECRET_BYTES);
        for byte in "ñ".bytes() {
            assert!(
                !input.allocation().contains(&byte),
                "byte {byte:#04x} of the removed character is still in the buffer"
            );
        }
    }

    #[test]
    fn the_entry_point_takes_the_prompt_from_argv() {
        // S1: the askpass protocols exec the helper with the prompt as `argv[1]` —
        // `ssh` runs `/path/astraterm-askpass "Password:"` — so `argv[0]` decides the
        // mode and the prompt is never parsed as an unexpected positional.
        assert_eq!(
            entry_point(["/home/u/.local/bin/astraterm-askpass", "Password: "]),
            Entry::Prompt("Password: ".to_owned())
        );
        assert_eq!(
            entry_point(["astraterm-askpass", "Passphrase for 'key':"]),
            Entry::Prompt("Passphrase for 'key':".to_owned()),
            "an entry point found through PATH counts too"
        );
        // The flag form stays, and a plain terminal invocation is never the helper.
        assert_eq!(
            entry_point(["/usr/bin/astraterm", "--askpass", "Password:"]),
            Entry::Terminal
        );
        assert_eq!(entry_point(["/usr/bin/astraterm"]), Entry::Terminal);
    }

    #[test]
    fn the_entry_point_without_its_prompt_is_a_usage_error() {
        // S1: never a window asking for nothing.
        assert_eq!(entry_point(["astraterm-askpass"]), Entry::NoPrompt);
        assert_eq!(entry_point([] as [&str; 0]), Entry::Terminal);
    }

    #[test]
    fn an_ime_preedit_is_wiped_instead_of_dropped() {
        // S4: a preedit is the composition of the very secret being typed and the
        // masked field never draws it, so it must not survive in freed heap.
        let mut preedit = Zeroizing::new(String::from("sëcret"));
        wipe_preedit(&mut preedit);
        assert!(preedit.is_empty(), "the platform's preedit copy is wiped");
    }

    #[test]
    fn a_committed_secret_is_wiped_after_it_reaches_the_field() {
        // S4: the `String` an input method hands over is a secret in its own allocation.
        let mut input = MaskedInput::new();
        let mut committed = Zeroizing::new(String::from("sëcret"));
        assert!(push_committed(&mut input, &mut committed));
        assert_eq!(input.char_count(), 6, "the composed text reaches the field");
        assert!(committed.is_empty(), "and the platform's copy is wiped");
    }

    #[test]
    fn control_characters_never_reach_the_buffer() {
        let mut input = MaskedInput::new();
        assert!(!input.push_char('\n'));
        assert!(!input.push_char('\r'));
        assert!(!input.push_char('\u{1b}'));
        assert!(!input.push_char('\u{7f}'));
        assert_eq!(input.char_count(), 0);
        assert!(input.push_char('a'));
        assert_eq!(input.bullets(), "•");
    }

    #[test]
    fn enter_writes_the_secret_and_a_newline_and_nothing_else() {
        let input = typed("correct horse");
        let mut out = Vec::new();
        input.write_secret(&mut out).expect("writing to a buffer");
        assert_eq!(out, b"correct horse\n");
    }

    #[test]
    fn the_buffer_is_zeroized() {
        let mut input = typed("hunter2");
        input.zeroize();
        assert_eq!(
            input.char_count(),
            0,
            "no byte of the secret survives the write"
        );
        assert_eq!(input.char_count(), 0);
        // Dropping the value is the other exit path; `Zeroizing` zeroizes there too.
        assert_eq!(input.bullets(), "");
    }

    #[test]
    fn a_display_needs_one_usable_variable() {
        let wayland = OsStr::new("wayland-0");
        let x11 = OsStr::new(":0");
        let empty = OsStr::new("");
        assert!(has_display(Some(wayland), None));
        assert!(has_display(None, Some(x11)));
        assert!(has_display(Some(wayland), Some(x11)));
        assert!(!has_display(None, None));
        assert!(
            !has_display(Some(empty), Some(empty)),
            "an empty value is not a display"
        );
    }

    #[test]
    fn the_requester_is_the_first_argument() {
        assert_eq!(
            requester_from_cmdline(b"ssh\x00user@host\x00-p\x0022\x00").as_deref(),
            Some("ssh")
        );
        assert_eq!(
            requester_from_cmdline(b"/usr/bin/ssh-add\x00").as_deref(),
            Some("/usr/bin/ssh-add")
        );
    }

    #[test]
    fn an_empty_command_line_has_no_requester() {
        assert_eq!(requester_from_cmdline(b""), None);
        assert_eq!(requester_from_cmdline(b"\x00host\x00"), None);
        assert_eq!(requester_from_cmdline(b"\x00"), None);
    }

    #[test]
    fn the_requester_is_bounded_to_256_bytes() {
        let long = vec![b'a'; 4096];
        let derived = requester_from_cmdline(&long).expect("a long argument still names a program");
        assert_eq!(derived.len(), MAX_REQUESTER_BYTES);
    }

    #[test]
    fn control_characters_are_stripped_from_the_requester() {
        // A program name cannot switch colours, ring the bell or start a new line.
        assert_eq!(
            requester_from_cmdline(b"/bin/\x1b[31mred\x07\x00").as_deref(),
            Some("/bin/[31mred")
        );
        assert_eq!(
            requester_from_cmdline(b"git\ncommit\x00").as_deref(),
            Some("gitcommit")
        );
    }

    #[test]
    fn invalid_utf8_in_the_requester_is_replaced() {
        let derived = requester_from_cmdline(b"/bin/\xffbad\x00").expect("text is always produced");
        assert_eq!(derived, "/bin/\u{fffd}bad");
    }

    #[test]
    fn a_truncated_multibyte_requester_is_still_text() {
        // 255 ASCII bytes then the first byte of a two-byte character: the bound cuts
        // the sequence, and the replacement character is what is left.
        let mut cmdline = vec![b'a'; MAX_REQUESTER_BYTES - 1];
        cmdline.extend_from_slice("é".as_bytes());
        let derived = requester_from_cmdline(&cmdline).expect("a bounded program name");
        assert_eq!(
            derived,
            format!("{}\u{fffd}", "a".repeat(MAX_REQUESTER_BYTES - 1))
        );
    }

    #[test]
    fn the_command_line_is_read_only_up_to_the_bound() {
        // A parent with a long argv must not have the rest of it copied into this
        // helper: `requester` reads only the head of the file, so an argument after
        // the first can never enter this process at all.
        let long = vec![b'a'; 4096];
        let head =
            read_head(std::io::Cursor::new(long), CMDLINE_HEAD_BYTES).expect("a cursor reads");
        assert_eq!(
            head.len(),
            CMDLINE_HEAD_BYTES,
            "the read stops at the bound"
        );

        let argv = b"ssh\0--flag\0a-secret-in-a-later-argument\0";
        let bounded = read_head(std::io::Cursor::new(argv.to_vec()), CMDLINE_HEAD_BYTES)
            .expect("a cursor reads");
        assert_eq!(requester_from_cmdline(&bounded).as_deref(), Some("ssh"));
    }

    #[test]
    fn a_missing_proc_entry_is_tolerated() {
        // `/proc/<pid>` for a pid that cannot exist: the window just shows no requester.
        assert_eq!(requester(u32::MAX), None);
    }
}
