# AstraTerm

AstraTerm is a native terminal emulator for Linux, written in Rust. It runs a
real PTY, emulates the terminal with a mature VT core, and draws its own window
with wgpu — no Electron, no webview, no browser engine. Tabs and split panes are
implemented by the application itself, so **tmux is not a runtime dependency**.

This is an entirely personal project. I wrote it because I wanted a terminal for
myself — one that behaves the way I work — and it is not a product: no roadmap
obligations, no support promises, no release schedule owed to anyone. It is
shared in case someone else finds it useful, and it stays shaped by what I need
from it.

Visual identity: dark, minimal, productivity-first. The default theme is
`midnight`; a light theme (`dawn`) is available as an option.

**Status:** [docs/STATUS.md](docs/STATUS.md) — the current version, the
crate-by-crate state and the measured numbers.

## Features

AstraTerm is a standalone graphical terminal emulator with a native Rust
multiplexer (not an Electron/webview wrapper, and not a tmux wrapper), sharing one
typed TOML configuration model with a live graphical settings panel.

### Multiplexing, floating terminal & workspaces

- **Native tabs and nested splits**: tabs can sit at the top, bottom, hidden, or
  on the right as a Warp-style vertical strip with configurable width; split panes
  support interactive dividers, equalization, zoom, pane swapping
  (`Ctrl+Shift+J`/`K`), promoting a pane to its own tab (`Ctrl+Shift+M`), and
  per-tab Broadcast Input (`Ctrl+Shift+B` with `[B]` / `BROADCAST` / amber
  headers).
- **Multi-tab floating terminal**: `Ctrl+Shift+Grave` toggles an overlay terminal
  with its own tab strip, per-tab split trees, live-CWD inheritance, and pane
  transfer between mosaic and float (`Ctrl+Shift+Alt+F`). Hiding it keeps running
  shells alive and shows `float hidden` in the status bar.
- **Live directory inheritance & dynamic tab titles**: new tabs, splits, and the
  floating terminal inherit the active pane's current `/proc` working directory,
  and tab titles follow that live directory name until manually renamed.
- **Session restore & named workspaces**: `workspace.toml` automatically restores
  multi-window layouts and each pane's working directory; Named Workspaces
  (`Ctrl+Alt+W`) let you save, switch, list, and delete layouts under
  `$XDG_STATE_HOME/astraterm/workspaces/` with auto-save on switch, Command Palette
  switching, and a `ws:<name>` status indicator.

### Productivity overlays & navigation

- **Command Palette (`Ctrl+Shift+P`)**: fuzzy launcher across all 62 actions, open
  mosaic and floating tabs in every window, launch profiles, themes, and saved
  named workspaces.
- **Interactive Keyboard Shortcuts Editor (`Ctrl+Alt+K`)**: floating reference
  showing plain-language descriptions for every action with live chord recording,
  unbinding, and reset-to-defaults saved atomically to `config.toml`.
- **Per-pane full-scrollback search (`Ctrl+Shift+F`)**: remembers each pane's own
  search state independently across splits and tabs, with live case-sensitivity
  (`Alt+C`) and regular-expression (`Alt+R`) toggles.
- **Vi-style Copy Mode (`Ctrl+Shift+Space`)**: keyboard-only buffer navigation and
  selection (`hjkl`, `w`/`b`/`e`, `gg`/`G`, `v`/`V`/`Ctrl+V`, `/`/`?`, `y`).
- **Quick Hints (`Ctrl+Shift+H`)**: home-row keyboard badges over visible URLs,
  `OSC 8` hyperlinks, file paths, and git hashes (`Tab` toggles open/copy vs
  prompt paste).

### Shell integration (`OSC 133`) & remote control

- **Prompt & command tooling**: prompt jumping (`Ctrl+Shift+Up`/`Down`), live
  running and finished command durations in the status bar (`running <dur>` /
  `exit <code> (<dur>)`), direct clipboard copy of the last command's output
  (`Ctrl+Shift+Y`), and exporting the last output or full scrollback to
  `$VISUAL`/`$EDITOR` in a new tab (`Ctrl+Shift+O`).
- **Unix socket IPC (`astraterm msg`)**: remote-control CLI over
  `$ASTRATERM_SOCKET` or `$XDG_RUNTIME_DIR/astraterm/ipc.sock` for opening tabs,
  splits, or windows, sending text, switching themes/workspaces, and querying
  status.

### Rendering, protocols & desktop integration

- **Translucent wgpu rendering**: `[window] opacity` (0.1–1.0) applies live while
  text stays crisp (compositor blur steps are in
  [docs/CONFIGURATION.md](docs/CONFIGURATION.md#blur-behind-the-window)), with
  retained-canvas damaged-row repaints, grid-anchored glyphs, opt-in ligatures
  (`font.ligatures`), and typography controls (`integer_cell_width`, `hinting`,
  `solid_shades`).
- **Status bar & interactive 29-field colour picker**: session/workspace metadata
  on the left and `/proc`-sampled CPU, RAM, and clock on the right; `Ctrl+,` opens
  the native settings panel with a `Colours & themes` editor listing all 29 theme
  fields (`Core & Chrome` + ANSI `0–15`) alongside a live 2D SV picker,
  `RGB`/`HSV`/`HSL` sliders, Hue bar, HEX edit/copy/revert, Current vs. Original
  comparison, and 16 quick ANSI swatches saving custom themes to
  `~/.config/astraterm/themes/`.
- **Modern terminal & desktop protocols**: kitty keyboard protocol (on by
  default), `XTVERSION` (`CSI > q`), opt-in inline images (kitty graphics with
  `t=f`/`t=t` file transports and `U=1` Unicode placeholders, iTerm2 `OSC 1337`,
  sixel with HLS), `OSC 9`/`OSC 777` desktop notifications with window attention
  hint, native `arboard` clipboard (text + image paste as temp path), and masked
  floating `askpass` cards for `ssh`/`sudo -A`/`git`.

Every option is documented with what it does and when to change it in
[docs/CONFIGURATION.md](docs/CONFIGURATION.md#option-reference).

## Requirements

What the **build** needs:

- Rust **1.85+** (the workspace uses edition 2024).
- A C toolchain and `pkg-config`, for crates with C dependencies.
- Development headers for Wayland, `libxkbcommon`, fontconfig, FreeType and X11
  (the winit backend loads `libX11`).

What running the binary needs:

- Linux with Wayland or X11.
- GPU drivers for wgpu (Vulkan or OpenGL), and the Vulkan loader when Vulkan is
  the backend. Mesa covers most systems.
- A font: the default family is `JetBrainsMono Nerd Font`. `scripts/setup.sh`
  checks it with fontconfig, offers the package when it is missing and, if you
  decline, writes the family your machine already has; without it AstraTerm
  falls back to `JetBrains Mono`, `Symbols Nerd Font`, `Noto Color Emoji`,
  `DejaVu Sans Mono` and finally `monospace`.
- Optionally `notify-send` (libnotify) for desktop notifications: the save and
  reload notices, and `OSC 9`/`OSC 777` requests from applications. Without it a
  single warning is logged and the terminal still shows notifications in the
  status bar.

The clipboard needs nothing at runtime. It is linked into the binary through the
`arboard` crate, which reaches the compositor over the Wayland data-control
protocol and falls back to X11, so no `wl-copy`, `wl-paste`, `xclip` or `xsel`
process is spawned and **`wl-clipboard` is no longer a dependency**. The Rust
crates behind this are `arboard` and `png`, plus `proptest` for the tests only.

System packages:

```sh
# Arch Linux
sudo pacman -S --needed base-devel wayland libxkbcommon fontconfig freetype2 mesa \
    vulkan-icd-loader libx11 libnotify git
# plus a Nerd Font, which the bootstrap script offers only when fontconfig cannot
# see one: sudo pacman -S ttf-jetbrains-mono-nerd
# Debian / Ubuntu
sudo apt install build-essential pkg-config git libwayland-dev libxkbcommon-dev \
    libfontconfig1-dev libfreetype6-dev mesa-vulkan-drivers libgl1-mesa-dri libvulkan1 \
    libx11-dev libnotify-bin
```

The bootstrap script installs the same set for the detected distribution, asks
fontconfig for the default family instead of assuming it, and only then offers
the font package — which is what keeps distributions that ship the family
through another package (Omarchy's `ttf-jetbrains-mono-nerd-basic` provides it
and conflicts with it) out of a `pacman` conflict. Declining that offer makes the
script detect a family the machine already has and create
`~/.config/astraterm/config.toml` with it. Nothing is downloaded from the
network apart from the `rustup` installer, which is fetched only when you accept
the toolchain offer that appears when `cargo` is missing, and the binary is built
from the tree:

```sh
./scripts/setup.sh               # asks before installing packages, builds, installs
./scripts/setup.sh --no-install  # … builds only, leaving target/release/astraterm
```

[docs/INSTALL.md](docs/INSTALL.md) documents the requirements per distribution,
every flag of the script, and what it deliberately does not do.

## Build

```sh
git clone <repository> astraterm
cd astraterm
cargo build --release --locked
```

The binary lands in `target/release/astraterm`.

Quality gates used by the project:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo build --release
```

## Run

```sh
./target/release/astraterm
```

The first run writes a documented default `config.toml`, then opens a shell in
`[terminal] working_directory` — `$HOME` by default — and draws its window.

The command line takes `--working-directory <DIR>`, `--profile <NAME>`,
`--command <ARGV>…` (an argument vector, never a shell string), `--title <TEXT>`,
`--config <PATH>`, `--new-window`, `--debug`, `--version`, and the
`astraterm msg <subcommand>` remote-control client.

Installing it on `PATH` for the current user is covered by
[packaging](#packaging).

## Configuration

The configuration file is TOML, following the XDG Base Directory specification:

```text
${XDG_CONFIG_HOME:-~/.config}/astraterm/config.toml
```

A complete default file ships with the distribution packages as
`/etc/astraterm/config.toml`; copy it to your own path to customise. The
defaults are also compiled into the binary, so a missing or partial file is
always valid: missing keys keep their default value, and unknown keys are
reported as warnings instead of failing the load.

Guarantees of the configuration service (`crates/config/src/service.rs`):

- one typed model behind both the TOML interface and the native settings panel;
- values are validated before they are applied or persisted;
- saves are atomic (temporary file + rename), so a crash cannot truncate the file;
- an external edit is detected and reloaded; a save never silently overwrites
  newer changes made by another program;
- a broken edit keeps the last-known-good configuration active.

Sections: `[window]`, `[terminal]`, `[font]`, `[appearance]`, `[workspace]`,
`[performance]`, `[notifications]`, `[keys]` and `[[profiles]]`. Every key, its
type, default, accepted values, whether it applies live or needs a new session,
and the keys that are accepted but not applied are documented in
[docs/CONFIGURATION.md](docs/CONFIGURATION.md), which is the full reference.

The keys a reader most often wants first:

- `[terminal] bell` — what a program's bell does: `"visual"` (the default: a
  status message and a border flash), `"none"`, or `"audible"`, which rings the
  speaker and falls back to the visual answer when no sound backend exists.
- `[terminal] copy_on_select_target` — whether the selection gesture writes
  `"clipboard"` (the default) or `"primary"`. The explicit copy always writes the
  regular clipboard.
- `[terminal] word_delimiters` — the characters that end a word for double-click
  selection; whitespace and control characters always end one.
- `[font] integer_cell_width` — snaps the cell advance to a whole pixel, which
  narrows the dark seams inside a gradient drawn with block glyphs, at the cost of
  a few columns.
- `[font] hinting` — off by default so thin ink keeps its weight and `░▒▓` keep
  the font's dither instead of turning into a hatch.
- `[font] solid_shades` — paints `░▒▓` as one flat blend per cell (25/50/75 %)
  instead of drawing the font's dither, the way foot does.
- `[performance] max_fps_when_idle` — upper bound on idle redraws per second
  (cursor blink, status-bar readings); `0` means no cap, and a redraw caused by
  output, input or a resize is never delayed by it.

The typography keys decide how text looks, so their units matter: `[font] size`
is in **logical pixels**, not points.

Themes live under `${XDG_CONFIG_HOME:-~/.config}/astraterm/themes/*.toml`.
Exports of the two built-in themes are in [`assets/themes`](assets/themes)
(`midnight.toml`, `dawn.toml`); copy one there to use it as a starting point.
Select a theme with `[appearance] theme = "midnight"`.

## Keyboard shortcuts

All **62 actions** are inspectable and editable live from inside AstraTerm via the
Keyboard Shortcuts overlay (`Ctrl+Alt+K`), or configured in the `[keys]` table of
`config.toml` (`default_keybindings()` in `crates/config/src/keys.rs`).

### Windows & tabs

| Action | Default shortcut | `[keys]` name |
|---|---|---|
| New window | `Ctrl+Shift+N` | `new-window` |
| New tab | `Ctrl+Shift+T` | `new-tab` |
| Close tab | `Ctrl+Shift+Alt+W` | `close-tab` |
| Rename tab | `Ctrl+Shift+R` | `rename-tab` |
| Next tab | `Ctrl+PageDown` | `next-tab` |
| Previous tab | `Ctrl+PageUp` | `previous-tab` |
| Move tab left / right | `Ctrl+Shift+Alt+Left` / `Ctrl+Shift+Alt+Right` | `move-tab-left` / `move-tab-right` |
| Go to tab 1–9 | `Alt+1` … `Alt+9` | `tab-1` … `tab-9` |

### Splits, panes & floating terminal

| Action | Default shortcut | `[keys]` name |
|---|---|---|
| Split horizontally (stacked) | `Ctrl+Shift+D` | `new-split-horizontal` |
| Split vertically (side-by-side) | `Ctrl+Shift+E` | `new-split-vertical` |
| Close pane | `Ctrl+Shift+W` | `close-pane` |
| Focus pane left/right/up/down | `Alt+Left` / `Alt+Right` / `Alt+Up` / `Alt+Down` | `focus-left` / `focus-right` / `focus-up` / `focus-down` |
| Resize pane left/right/up/down | `Ctrl+Alt+Left` / `Ctrl+Alt+Right` / `Ctrl+Alt+Up` / `Ctrl+Alt+Down` | `resize-left` / `resize-right` / `resize-up` / `resize-down` |
| Equalize splits | `Ctrl+Shift+0` | `equalize-splits` |
| Zoom pane | `Ctrl+Shift+Z` | `toggle-zoom` |
| Swap pane next / previous | `Ctrl+Shift+J` / `Ctrl+Shift+K` | `swap-pane-next` / `swap-pane-previous` |
| Move pane to new tab | `Ctrl+Shift+M` | `move-pane-to-new-tab` |
| Toggle floating terminal | `Ctrl+Shift+Grave` | `toggle-floating` |
| Move pane between mosaic and float | `Ctrl+Shift+Alt+F` | `toggle-pane-floating` |
| Toggle broadcast input | `Ctrl+Shift+B` | `toggle-broadcast` |

### Search, copy mode & clipboard

| Action | Default shortcut | `[keys]` name |
|---|---|---|
| Search scrollback | `Ctrl+Shift+F` | `search` |
| Next match | `Ctrl+G` | `search-next` |
| Previous match | `Ctrl+Shift+G` | `search-previous` |
| Copy mode (vi keyboard selection) | `Ctrl+Shift+Space` | `copy-mode` |
| Quick hints (URLs, paths, hashes) | `Ctrl+Shift+H` | `quick-hints` |
| Copy selection | `Ctrl+Shift+C` | `copy` |
| Paste | `Ctrl+Shift+V` | `paste` |
| Scroll page up / down | `Shift+PageUp` / `Shift+PageDown` | `scroll-page-up` / `scroll-page-down` |
| Scroll to top / bottom | `Ctrl+Shift+Home` / `Ctrl+Shift+End` | `scroll-to-top` / `scroll-to-bottom` |

### Shell integration (`OSC 133`) & editor

| Action | Default shortcut | `[keys]` name |
|---|---|---|
| Previous prompt / next prompt | `Ctrl+Shift+Up` / `Ctrl+Shift+Down` | `jump-to-previous-prompt` / `jump-to-next-prompt` |
| Copy last command output | `Ctrl+Shift+Y` | `copy-last-output` |
| Open last output / scrollback in `$EDITOR` | `Ctrl+Shift+O` | `edit-scrollback` |

### Overlays, workspaces & application

| Action | Default shortcut | `[keys]` name |
|---|---|---|
| Command palette | `Ctrl+Shift+P` | `command-palette` |
| Named workspaces manager | `Ctrl+Alt+W` | `workspaces` |
| Keyboard shortcuts reference & editor | `Ctrl+Alt+K` | `keyboard-shortcuts` |
| Open settings & theme editor | `Ctrl+,` | `open-settings` |
| Reload configuration | `Ctrl+Shift+,` | `reload-config` |
| Toggle status bar | `Ctrl+Shift+S` | `toggle-status-bar` |
| Increase font size | `Ctrl+=` or `Ctrl++` | `increase-font-size` |
| Decrease font size | `Ctrl+-` | `decrease-font-size` |
| Reset font size | `Ctrl+0` | `reset-font-size` |
| Send next key literally | `Ctrl+Shift+Enter` | `send-literal-next` |
| Quit | `Ctrl+Shift+Q` | `quit` |

### In-overlay controls

| Overlay | Key bindings |
|---|---|
| Search (`Ctrl+Shift+F`) | `Alt+C` toggles case sensitivity, `Alt+R` toggles regex, `Enter`/`Shift+Enter` steps matches, `Esc` closes |
| Copy mode (`Ctrl+Shift+Space`) | `hjkl`, `w`/`b`/`e`, `gg`/`G` move; `v`/`V`/`Ctrl+V` select; `/`/`?` search; `y` copies |
| Quick hints (`Ctrl+Shift+H`) | Type badge keys to trigger target; `Tab` toggles open/copy vs paste into prompt |
| Workspaces (`Ctrl+Alt+W`) | `Enter` switches, `Ctrl+S` saves current layout, `Del`/`Ctrl+D` deletes, typing filters |
| Shortcuts (`Ctrl+Alt+K`) | `Enter` records new chord, `Del` unbinds, `Ctrl+R` resets one, `Ctrl+Shift+R` resets all |

The mouse is part of the same model. Double click selects the word under the
pointer (`[terminal] word_delimiters`), triple click selects the line, `Alt`+drag
selects a rectangle whose copy keeps its padding, and a middle click pastes the
primary selection. `Ctrl`+click opens web links or existing local files and paths
(including `file://` `OSC 8` links and `:line[:col]` paths resolved against the
pane's live directory) when `[terminal] open_urls_on_click` is enabled (it is
by default). Previous and next prompt jumps work where the shell emits `OSC 133`
marks.

Chord syntax in `[keys]`: lower-case tokens joined by `+`, for example
`ctrl+shift+t`, `alt+left`, `ctrl+pageup`, `ctrl+comma`, `ctrl+minus`,
`shift+pageup`. Named keys include `escape`, `enter`, `tab`, `backspace`,
`delete`, `insert`, `home`, `end`, `pageup`, `pagedown`, `left`, `right`, `up`,
`down`, `f1`–`f24`, plus `space`, `comma`, `period`, `minus`, `plus`, `equal`,
`slash`, `backslash`, `semicolon`, `quote`, `bracketleft`, `bracketright`,
`backtick` (or `grave`). Alternate chords are separated by `|`
(`increase-font-size = "ctrl+=|ctrl+plus"`); an empty value or `none` unbinds an
action.

## Remote control (`astraterm msg`)

A running AstraTerm instance listens on `$ASTRATERM_SOCKET` (defaulting to
`$XDG_RUNTIME_DIR/astraterm/ipc.sock`) with user-private permissions so scripts
and external tools can automate layouts and themes:

```sh
astraterm msg status
astraterm msg new-tab --cwd ~/Projects --title api
astraterm msg split --direction vertical --command nvim
astraterm msg send-text "cargo test" --enter
astraterm msg set-theme midnight
astraterm msg workspace save backend
astraterm msg workspace switch frontend
```

## Packaging

Files in this repository:

| Path | Purpose |
|---|---|
| `packaging/desktop/astraterm.desktop` | freedesktop desktop entry (`Exec=astraterm %U`, `Icon=astraterm`, `StartupWMClass=astraterm`) |
| `packaging/linux/PKGBUILD` | Arch Linux package: builds with `cargo build --release --locked`, installs the binary, desktop entry, icon and `/etc/astraterm/config.toml` |
| `packaging/linux/install.sh` | POSIX `sh` installer for a portable build into the user's XDG directories (no root) |
| `scripts/setup.sh` | idempotent bootstrap: system dependencies, toolchain, an interactive font step, release build, optional install — see [docs/INSTALL.md](docs/INSTALL.md) |
| `packaging/linux/uninstall.sh` | removes exactly the files `install.sh` created |
| `packaging/linux/config.toml` | the system-wide default configuration installed to `/etc/astraterm/config.toml` |
| `assets/icons/logo.png` | the AstraTerm logo; every icon size is generated from it |
| `assets/icons/astraterm.png`, `assets/icons/hicolor/*` | committed icon set (32–512 px, transparent) used by the installer, the package and the window icon |
| `assets/themes/midnight.toml`, `assets/themes/dawn.toml` | exports of the built-in themes |

Portable install for the current user, after `cargo build --release --locked`:

```sh
sh packaging/linux/install.sh
```

It installs:

- the binary to `${XDG_BIN_HOME:-~/.local/bin}/astraterm`,
- the desktop entry to `${XDG_DATA_HOME:-~/.local/share}/applications/astraterm.desktop`,
- the icon in every size it ships (32, 48, 64, 128, 256, 512) to
  `${XDG_DATA_HOME:-~/.local/share}/icons/hicolor/<size>/apps/astraterm.png`,
  and refreshes the desktop and icon caches.

After that, **AstraTerm appears in the Omarchy application menu (and every
freedesktop launcher) as “AstraTerm”, with its logo as the icon**. Launching from
the menu and launching the binary behave the same; the window sets the matching
`app_id`/`WM_CLASS` so the compositor groups it with the entry.

It refuses to run when the release binary is missing, never needs root, and
never touches your configuration. Remove it again with:

```sh
sh packaging/linux/uninstall.sh
```

To build a tagged release instead of the working tree, `scripts/setup.sh`
verifies the tag and leaves your checkout alone:

```sh
./scripts/setup.sh --version v1.3.0
```

It refuses unless `HEAD` is exactly that tag and the working tree is clean, never
runs `git checkout`/`git switch`, and prints the two remedies when the checkout is
elsewhere (see [docs/INSTALL.md](docs/INSTALL.md#installing-a-specific-release---version)).

Building an Arch package from a release tarball:

```sh
cd packaging/linux
makepkg -si
```

The `pkgver` in the `PKGBUILD` has to be bumped with each release; it still reads
`1.1.5`, so bump it before packaging 1.3.0. The file ships
`sha256sums=('SKIP')`; **fill in the real release tarball checksums before
publishing** (see the comment at the top of the file).

## Security posture

- **The clipboard is linked in, not spawned.** Copy and paste go through the
  `arboard` library over the Wayland data-control protocol, with an X11 fallback;
  no helper process is created, so nothing can block the UI thread waiting on a
  child and there is no `TMPDIR` for a helper to inherit.
- **A pasted image becomes a file path.** The clipboard image is validated
  against a 16 MiB and 16-megapixel limit, written exclusively into a temporary
  directory with a name built only from numbers, and its **path** is inserted into
  the session — never graphics-protocol bytes.
- **OSC 52 is off, and there is no way to turn it on.** Applications cannot read
  the clipboard and their writes never arrive: the engine is created with
  `Osc52::Disabled` and no configuration key changes that. This is a deliberate
  gap rather than a finished design — the application side would write such a
  request straight to the clipboard without asking, so the protection today is
  the disabled engine, not a confirmation prompt.
- **Links open only on an explicit `Ctrl`+click**, and only when
  `[terminal] open_urls_on_click` is on. The destination is the cell's `OSC 8`
  hyperlink when it carries one, screened by the platform allow-list, which
  accepts absolute `http://`, `https://`, `mailto:` and `ftp://` URLs; the visible
  text counts only when it starts with `http://` or `https://`. **A refused scheme
  opens nothing** — there is no fallback to the text under the pointer — and the
  opener runs `xdg-open` with one argument and no shell.
- **Images are opt-in and bounded.** `terminal.images` is off by default; with it
  off, captured sequences are dropped without decoding a byte. With it on, a
  payload is capped at 8 MiB, a decoded image at 4096 pixels per axis and
  2048×2048 pixels (16 MiB of RGBA), the declared size is checked before the
  pixel buffer is sized, and the per-session store holds at most 64 MiB and 256
  registered images. Kitty `t=f`/`t=t` file transports only open regular files
  under the strict policy in [docs/SECURITY.md](docs/SECURITY.md) (`O_NOFOLLOW`,
  100 ms read timeout, at most two concurrent reads, no symlinks/FIFOs/devices,
  and nothing is fetched from the network).
- **Private IPC socket and scrollback exports.** The `astraterm msg` Unix domain
  socket creates its parent directory with `0o700` and socket with `0o600` (with
  64 KiB framed payloads), and `edit-scrollback` exports temporary files with
  `0o600` permissions.
- **SSH goes through the system OpenSSH client.** AstraTerm starts `ssh` with an
  argument vector, never a shell string, never disables host-key checking and
  **never stores SSH passwords or private keys** in its configuration. SSH
  profiles reference host aliases or explicit command vectors.
- **No shell string execution.** Commands are always launched with an argument
  vector; `sh -c` is never used to interpret a command.
- **No secret logging.** Terminal output, clipboard contents and configuration
  values are not written to logs. The one secret AstraTerm handles — a passphrase
  typed into the askpass window — lives in a zeroizing buffer, is written once to
  the program that asked and never reaches a log, the clipboard, the environment or
  a file; see [docs/SECURITY.md](docs/SECURITY.md).
- **Bounded resources.** PTY output queues, input queues, scrollback, image
  payloads and the session count are bounded, so a noisy process cannot exhaust
  memory or starve other panes.
- **Minimal `unsafe`.** Two places in the shipping code: the `SIGKILL` escalation
  that stops a child which ignores the polite close (`crates/pty/src/lib.rs`) and
  the `localtime_r` + `strftime` call that formats the status-bar clock in the
  user's timezone (`crates/platform/src/system.rs`). A counting global allocator
  in `crates/renderer/src/test_alloc.rs` exists only for the tests. See
  [docs/SECURITY.md](docs/SECURITY.md).

## Known limitations

- **Base-character copy and search normalization**: Copy and scrollback search
  operate on each cell's base character: copied emojis keep their base glyph but
  lose variation selectors and ZWJ sequences (which the renderer still shapes and
  draws).
- **Shell integration (`OSC 133`) scope**: `copy-last-output` (`Ctrl+Shift+Y`),
  prompt jumping, and command execution duration require the shell to emit
  `OSC 133` marks (`edit-scrollback` falls back to the full buffer when marks
  are absent). Marks clear on terminal resize, are not recorded on the alternate
  screen, and are dropped when a single parser piece scrolls more than 64 lines.
- **No process persistence daemon on restore**: `workspace.toml` and named
  workspaces (`Ctrl+Alt+W`) save and restore window/tab/split layouts and each
  pane's working directory with fresh shells rather than re-attaching live
  running processes; the floating terminal intentionally stays outside saved
  layouts.
- **Opt-in features**: Ligatures (`font.ligatures`) and inline images
  (`terminal.images`) default to off because image payloads are untrusted input.
- **Image protocol gaps**: Kitty graphics supports `a=T`/`a=t`/`a=p`/`a=q`/`a=d`,
  chunked transfers (`m=1`), placement geometry (`c`/`r`/`x`/`y`/`w`/`h`/`X`/`Y`/`z`/`p`),
  `t=f`/`t=t` file transports (under [docs/SECURITY.md](docs/SECURITY.md)), and
  `U=1` Unicode placeholders (`U+10EEEE`), alongside iTerm2 `OSC 1337;File=` and
  sixel (RGB and HLS palettes). Animation, shared-memory transport (`t=s`), zlib
  compression, indexed-colour formats, and delete selectors other than `a` and
  `i` are refused rather than approximated.
- **Clipboard (`OSC 52`) remains disabled**: Applications cannot read or write the
  system clipboard via `OSC 52` (`Osc52::Disabled` has no toggle).
- **Desktop notifications & bell fallbacks**: Desktop notifications require
  `notify-send` (falling back to the status bar alone when absent); `[terminal]
  bell = "audible"` degrades to the visual status/border flash when no audio
  backend exists.
- **Compositor-dependent blur**: Window background transparency works via
  `[window] opacity`, whereas background blur depends on external compositor rules
  (for example Hyprland `blur` rules).
- **Packaging & system config templates**: `/etc/astraterm/config.toml` is
  installed as a reference template only (AstraTerm reads only the per-user XDG
  config file). Changing `assets/icons/logo.png` requires regenerating PNG icons via
  `sh assets/icons/generate-icons.sh`.
- **Accepted but unconsumed config keys**: `window.remember_geometry` is kept for
  config compatibility (saved window dimensions in `workspace.toml` are always
  restored when valid), while `appearance.style`, `appearance.show_window_controls`,
  `appearance.background_blur`, `appearance.accent_color`, `font.fallbacks`,
  `performance.gpu_acceleration`, and per-profile `theme`/`font_size` are
  parsed/validated without changing runtime behaviour (see
  [docs/CONFIGURATION.md](docs/CONFIGURATION.md)).

## License

MIT (see the `license` field in `Cargo.toml`).

Copyright © Alexis Buelvas, author and copyright holder.

### Third-party components

AstraTerm is built on other people's work. Grouped by what they do, with the
licence each crate declares in its own `Cargo.toml` (versions as resolved by
`cargo metadata` in this tree); the full text of every licence ships with the
crate that declares it:

- **Rendering and window** — `wgpu` 30.0.2 (MIT OR Apache-2.0), `glyphon` 0.12.0
  (MIT OR Apache-2.0 OR Zlib), `cosmic-text` 0.19.0 (MIT OR Apache-2.0),
  `winit` 0.30.13 (Apache-2.0), `pollster` 0.4.0 (Apache-2.0/MIT), `bytemuck`
  1.25.2 (Zlib OR Apache-2.0 OR MIT).
- **Terminal core** — `alacritty_terminal` 0.26.0 (Apache-2.0),
  `portable-pty` 0.9.0 (MIT), `png` 0.18.1 (MIT OR Apache-2.0).
- **Configuration and plumbing** — `serde` 1.0.229 (MIT OR Apache-2.0),
  `serde_ignored` 0.1.14 (MIT OR Apache-2.0), `toml` 1.2.2+spec-1.1.0
  (MIT OR Apache-2.0), `notify` 9.0.0 (CC0-1.0), `thiserror` 2.0.21
  (MIT OR Apache-2.0), `anyhow` 1.0.105 (MIT OR Apache-2.0),
  `crossbeam-channel` 0.5.17 (MIT OR Apache-2.0), `tracing` 0.1.44 (MIT),
  `tracing-subscriber` 0.3.23 (MIT), `clap` 4.6.9 (MIT OR Apache-2.0).
- **Platform and system** — `arboard` 3.7.0 (MIT OR Apache-2.0), `libc` 0.2.191
  (MIT OR Apache-2.0).
- **Tooling and tests only** — `proptest` 1.12.0 (MIT OR Apache-2.0),
  `tempfile` 3.27.0 (MIT OR Apache-2.0).
