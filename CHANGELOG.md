# Changelog

All notable changes to AstraTerm are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.9.0] - 2026-12-15

### Added

- **Opt-in write-only `OSC 52` clipboard support.** `[terminal] osc52` supports
  `"disabled"` (default) and `"write-only"` (`Osc52::OnlyCopy`, 1 MiB payload
  cap queued on the background clipboard worker, exposed in Settings under
  *Terminal → Clipboard OSC 52*); `OSC 52` clipboard reads remain permanently
  refused.
- **Persistent active workspace name.** `WorkspaceSnapshot` records
  `active_workspace` in `workspace.toml`, persists immediately on named
  workspace save/delete, and restores the active workspace indicator on startup
  when that saved workspace file still exists.

### Changed

- **Wired `window.remember_geometry` and per-profile window appearance.**
  `restored_window_size` now respects `window.remember_geometry`, and
  `profiles[].theme` and `profiles[].font_size` apply on window creation,
  workspace restore, and live config reloads while keeping manual interactive
  zoom (`font_size_override`) on top.
- **Cargo manifest & toolchain hygiene.** Set `repository` to the GitHub remote,
  updated `rust-version = "1.95"` with workspace inheritance across all 10
  member crates, removed unused crate dependencies (`log`, `tracing`,
  `astraterm-core`), moved test-only `toml` under `[dev-dependencies]` in
  `crates/workspace`, and updated documentation to match runtime behaviour.

### Fixed

- **Stale scrollback temporary file cleanup & clippy cleanliness.** Dead-process
  `astraterm-scrollback-<pid>-<stamp>.txt` temporary files are pruned during
  application startup, and `cargo clippy --workspace --all-targets -- -D warnings`
  passes with zero warnings.

## [1.8.0] - 2026-12-15

### Added

- **Full 29-field theme editor and native interactive colour picker.** `Colours & themes`
  in the Settings panel (`Ctrl+,`) now renders a two-column native `wgpu` interface
  listing all 29 palette fields grouped under *Core & Chrome (13)*, *ANSI Normal (0–7)*,
  and *ANSI Bright (8–15)* beside a live 2D saturation/brightness square, *Current* vs.
  *Original* comparison card, editable HEX bar with *Copy* and single-field *Revert*,
  switchable `RGB` / `HSV` / `HSL` gradient sliders (`<` / `>`, drag, or `Shift`+arrow),
  a horizontal Hue spectrum bar, and a clickable 16-tile ANSI quick-swatch strip,
  with live preview over the open terminal, clickable section tabs across all settings
  pages, mouse wheel scrolling, and *Save custom theme* (`Ctrl+S`) / *Reset theme* (`Ctrl+R`).
- **`Rgb` HSV and HSL colour conversions.** `crates/config/src/palette.rs` adds
  `to_hsv`, `from_hsv`, `to_hsl`, and `from_hsl` while preserving the chosen Hue across
  pure black, white, and neutral grays in the picker.

### Fixed

- **Opening local files and filesystem paths on `Ctrl+Click` and Quick Hints.** Clicking
  a link or selecting a hint now resolves both web URLs and existing local targets —
  including local `file://` URIs (`OSC 8` or plain text), absolute/`~/...` paths, and
  relative tokens or `:line[:col]` / `#L...` paths anchored against the pane's live `/proc`
  working directory — launching them via single-argument `xdg-open` without a shell
  while continuing to refuse remote `file://` hosts and unsafe `OSC 8` schemes.

## [1.7.0] - 2026-12-15

### Added

- **A command palette over everything actionable.** `Ctrl+Shift+P` opens a fuzzy
  palette listing application actions, the tabs of every open window, saved
  profiles, themes and named workspaces; typing filters by subsequence,
  `p`/`k`/`n`/`j` move, `Ctrl+U` clears, and Enter runs the selection. Switching
  theme applies live and persists, a profile opens either as a tab or as a
  window, and switching workspace goes through the same auto-saving path as the
  workspaces overlay.
- **A floating keyboard shortcuts editor.** `Ctrl+Alt+K` lists every action
  grouped by category with a plain-language description and its current chord,
  and lets a chord be recorded for one action, an action be unbound, or the
  defaults be restored — applied to the running keymap and written to
  `config.toml` at once, with conflicts reported before a chord is accepted.
  Binding storage supports removal at last: an action missing from `[keys]` is
  serialized as `none`, and `Keymap` reads `none` or an empty value as an
  explicit unbind instead of an invalid chord, so an unbind survives a
  save/reload cycle.
- **Scrollback search across the whole buffer, with regular expressions.**
  Search walks the buffer in buffer coordinates instead of visible rows, so a
  match above line zero is found and centred like any other, `Alt+C` toggles case
  sensitivity and `Alt+R` toggles regex through `regex-automata`, and an invalid
  pattern is reported rather than silently matching nothing. Columns and lengths
  are character counts, so a match after a multi-byte glyph still highlights its
  own cells, and each pane remembers its own query, so switching splits or tabs
  returns to that pane's search.
- **Vi-style keyboard copy mode.** `Ctrl+Shift+Space` enters copy mode over the
  buffer: `hjkl` move, `w`/`b`/`e` jump by word, `gg`/`G` reach the oldest line
  and the bottom, `v`/`V`/`Ctrl+V` select character, line or block spans, `/` and
  `?` search, and `y` yanks to the clipboard and leaves. The engine gained
  `set_buffer_selection`, which turns inclusive buffer coordinates into a
  selection directly, so a selection spans scrollback rows the pointer never
  touched.
- **Quick hints.** `Ctrl+Shift+H` overlays keyboard badges on visible URLs,
  `OSC 8` hyperlinks, file paths and git hashes; typing the badge opens, copies
  or pastes the target, and `Tab` toggles between the copy/open and paste modes.
- **Multiplexer pane controls and per-tab input broadcast.** `Ctrl+Shift+J`/`K`
  swap the focused pane with its neighbour in layout order, `Ctrl+Shift+M`
  promotes a pane to its own tab (detaching it from its split or from the float),
  `Ctrl+Shift+Alt+F` moves a pane between the mosaic and the float, and
  `Ctrl+Shift+B` mirrors keys and pastes to every pane of the active tab, marked
  `[B]` in the tab strip, `BROADCAST` in the status bar and amber on the pane
  headers.
- **A floating terminal that holds tabs.** The float keeps multiple tabs, each
  with its own split tree and dividers, paints its own tab strip when more than
  one tab is open, and receives the tab shortcuts — next, previous, select, move
  and close — while it is visible. A floating split inherits the focused floating
  pane's live directory like its mosaic counterpart.
- **Named workspaces.** `Ctrl+Alt+W` saves, lists, switches to and deletes named
  multi-window layouts under `$XDG_STATE_HOME/astraterm/workspaces/<name>.toml`.
  Names are sanitised before they reach a path, switching auto-saves the layout
  being left, and the loaded workspace is named `ws:<name>` in the status bar.
- **Remote control over a Unix domain socket.** `astraterm msg` drives a running
  instance over `$ASTRATERM_SOCKET` or `$XDG_RUNTIME_DIR/astraterm/ipc.sock`:
  `new-tab`, `split`, `new-window`, `send-text`, `set-theme`, `toggle-floating`,
  `rename-tab`, `reload-config`, `workspace save|switch|list|delete` and
  `status`. `send-text` reaches the focused pane or every pane of a broadcasting
  tab, each request is answered on the event loop with a five second deadline, and
  a refused request prints its reason on stderr and exits non-zero.
- **Command duration, output copy and editor export from `OSC 133`.** The engine
  stamps when the active command started and remembers the last command's
  wall-clock duration, and the status bar shows the elapsed time and the final
  duration. `Ctrl+Shift+Y` copies the last command's output to the clipboard;
  `Ctrl+Shift+O` writes that output — or the whole scrollback when no command
  output is recorded — to a `0o600` file in the temp directory and opens it in a
  new tab with `$VISUAL`, `$EDITOR` or `nvim`.
- **Every saved window comes back, in its own directory.** `workspace.toml`
  holds a list of windows rather than one, each with its saved size and, per
  pane, the directory that pane was in, so restoring rebuilds every window and
  starts each shell where it was.
- **A combined transmit-and-place placeholder is accepted.** `a=T` with `U=1`
  — the form `ratatui-image` sends, including chunked `m=1` transfers whose
  closing chunk omits `i=` — registers its pixels and records the virtual
  placement in one command, while `U=1` without an image id is malformed and
  `a=t`/`a=q`/`a=d` with `U=1` stay refused.

### Fixed

- **A kitty probe is answered before the VT parser's replies.** `a=q` queries are
  drained and replied to before `DA1`, `DSR` and `CPR`, so a client that writes
  the query and `CSI c` in one write reads both answers in the order it expects.
- **A `cd` right after an output burst is inherited.** The `/proc` working
  directory throttle dropped from half a second to 200 ms, and an output burst
  that lands inside the window arms one trailing check instead of dropping the
  change, so a new tab, a split, the floating terminal and the tab label all see
  the directory the user is actually in. An explicit `working_directory` still
  outranks the live directory.

## [1.6.0] - 2026-12-08

### Added

- **A Unicode placeholder placement is accepted instead of refused.** Kitty's
  `a=p,U=1` now records a virtual placement — the prototype the `U+10EEEE` cells of
  an image refer to, kept with its image id, the requested `c=`/`r=` box and the
  optional `p=` — and draws nothing by itself, so `snacks.nvim` with
  `placeholders = true` no longer sends a sequence this terminal rejects and the grid
  it comes with is untouched. The record lives beside the anchored placements instead
  of among them, so nothing that draws can see it; `d=i` (and its `d=i` with a `p=`
  form) removes it, and `d=a` leaves it standing, as the protocol defines.
- **Unicode placeholder grids are drawn, and never shaped as text.** The `U+10EEEE`
  cells a kitty client lays an image out with now show it: each cell's foreground is
  the image id, its diacritics give the row, the column and the id's most significant
  byte, and missing trailing diacritics are inherited from the cell to the left as the
  protocol describes. Every cell queues its own slice of the image, a cell outside the
  placement's `c=`x`r=` box or naming an unknown image draws nothing, and the
  placeholder character and its diacritics are no longer handed to the shaper — which
  is what froze the renderer when `snacks.nvim` sent such a grid — so the cell paints
  only its background. One cell is one item and the image id to placement lookup is
  built once per frame, so the work per frame is bounded by the cells the pane shows
  plus one pass over the recorded virtual placements.
- **Images can name a file, under a policy.** The kitty graphics protocol's file
  transports (`t=f`, and `t=t` for a client's temporary file) are accepted now: the
  payload is the base64 of a path instead of pixels, which is what `snacks.nvim`
  sends for a local image and what used to be dropped as unsupported. The path is read
  only when it is absolute, at most 4096 bytes, free of `..` components and opens as a
  regular file with `O_NOFOLLOW` — so a symlink, a FIFO, a device or a directory is
  refused without being read — and the size is capped at 8 MiB before the read. The
  declared media type is ignored and the bytes are sniffed, so a file that is not a
  format the decoder accepts is refused. Nothing is downloaded and nothing is written;
  the only deletion is a `t=t` temporary file that resolves inside the temp directory
  or `$XDG_RUNTIME_DIR`, and the shared-memory transport (`t=s`) stays refused. All of
  that filesystem work runs on a worker thread the caller waits at most 100 ms for, so a
  path whose filesystem never answers is a refused image instead of a stalled terminal,
  and at most two file-transport reads are in flight across the whole process.
- **Programs can find out who runs them.** The terminal now answers the XTVERSION
  query (`CSI > q`, and the `CSI > Ps q` form some clients send) with
  `DCS >| AstraTerm(<version>) ST`, and the child environment carries
  `TERM_PROGRAM=AstraTerm` and `TERM_PROGRAM_VERSION`. The reply is built by the
  scanner in front of the VT parser — `alacritty_terminal` only answers the
  primary and secondary device attributes — and the query is also passed on to
  that parser unchanged, which ignores it. Clients ask this before trusting a
  capability, image viewers first of all: `snacks.nvim` gave up on images here
  without it.

### Fixed

- **A placement has an identity, so re-placing an image moves it and hiding one copy
  keeps the pixels.** Kitty keys a placement on the pair `i=`/`p=`, and this terminal
  read `p=` and then threw it away: every `a=p` appended another placement, so a client
  that re-placed an image to reposition it — `snacks.nvim` does it on every focus change
  — left the picture drawn twice, the second copy over the neighbouring pane. A repeated
  `(i=, p=)` now **moves** the placement it names, and `a=d` with `d=i` and a `p=` now
  removes that one placement and keeps the image's bytes registered, so the `a=p` that
  follows draws again without the client re-transmitting anything — that client marks an
  image as already sent, so before this the picture never came back. Nothing else moved:
  a placement with no `p=` behaves as it always did, `d=i` without one still releases the
  image and its bytes, `d=a` still clears everything, and the dropped-anchor counter still
  counts the anchors a delete stopped drawing.
- **A virtual placement supersedes the anchors its image already had.** A client that
  declares an image virtual (`a=p,U=1`) is saying its Unicode placeholder cells draw it,
  but an anchor of the same image stayed registered, so the picture was drawn twice at
  two scales — the anchor and the cell grid over one another. Recording the virtual
  placement now forgets the anchors of that image that are already there, keeping its
  pixels, its registration and its virtual placements, and leaving every other image's
  placements where they were — an anchor that arrives afterwards is not superseded, so
  the order the client declares them in decides.
- **A placeholder cell whose high byte is not a byte draws nothing.** The third
  diacritic carries the most significant byte of the image id, and the vendored table has
  297 entries, so a cell can name index 296 — a valid diacritic that is not a byte.
  Shifted into the top byte of a `u32` it wrapped into a different image id, and that cell
  drew another image's pixels instead of nothing, the one place a malformed cell could
  show the wrong picture. A cell whose high byte is past 255 now resolves to no image. No
  client that sends a 24-bit id reaches it; the byte stream does.

## [1.5.0] - 2026-12-03

### Added

- **The kitty graphics protocol is complete enough for real clients.** A program can now
  transmit an image without drawing it (`a=t`) and place it later with `a=p`, ask the
  terminal whether it even speaks the protocol (`a=q`, answered over the PTY with `OK` or
  `EINVAL` and honouring the `q=` silence levels) and delete what it drew (`a=d`, with
  `d=a`/`d=i` in either case). A placement honours `c`/`r` as a **cell box the image is
  scaled into**, keeping the aspect ratio and letterboxing when both are given, picks its
  source rectangle with `x`/`y`/`w`/`h`, shifts inside the anchor cell with `X`/`Y`, and
  chooses a layer with `z`: below the text as always for absent or `0`, above it for
  `z > 0`. One image can be drawn by as many placements as the program asks for, and they
  cost the image's pixels once.
- **Mouse motion is forwarded to programs that ask for it.** With any-event tracking
  (`CSI ? 1003 h`) or drag tracking (`?1002h`) enabled, moving the pointer now reaches the
  program with the button being held, deduplicated per cell so a drag cannot flood the
  PTY. `Shift` still keeps the mouse for selection. This is what lets a program draw
  something draggable — an interactive pet, a widget in a TUI — and receive the drag.

### Changed

- **Each image is anchored where its program asked, not where the read ended.** The
  terminal feeds the parser in the stretches between captured sequences and samples the
  cursor at each one, which is the same mechanism `OSC 133` marks already used. A program
  that saves the cursor, moves it, draws and restores (the shape every client uses to
  draw in a chosen cell) now gets its image on that cell. A synchronized-output block
  (`CSI ? 2026 h`) is closed around the sample, because the core defers the grid while it
  is open and the cursor would otherwise read as the block's start.
- **Chunked kitty transfers are read the way the protocol specifies.** Only the first
  chunk names the image; the rest carry `m` and optionally `q`, and a terminator with no
  id closes the transfer in flight. Requiring the id on every chunk — which this
  repository's own fixtures used to do — refused every transfer a real client sends.

### Fixed

- **Re-transmitting an `i=` already received replaces that image's pixels** instead of
  anchoring a second copy, and an `i=` the registry does not hold is never replaced.
- **A registry bound for the number of images.** The byte budget alone could not bound the
  registry: the structure holding a 1x1 image costs far more than its four pixels, so
  millions of tiny images fit "inside 64 MiB". There is now also a cap of 256 images, and
  images that are registered but not drawn are evicted first.
- **A replacement that grew the oldest image could take the terminal down** with an
  underflow in the index arithmetic. It now evicts as any other insert and counts what it
  dropped.
- **Stale claims about image support** in `docs/TERMINAL_COMPATIBILITY.md`,
  `docs/SECURITY.md` and this file's own history: chunked transfers, sixel HLS palettes
  and the placement keys were documented as refused long after they worked.

## [1.4.0] - 2026-12-01

### Added

- **A window for password and passphrase prompts.** `ssh`, `ssh-add`, `sudo -A` and
  `git` ask through the `SSH_ASKPASS`/`SUDO_ASKPASS`/`GIT_ASKPASS` protocol, which
  AstraTerm answers with an `astraterm-askpass` entry point next to the binary: one
  floating masked card asks for the secret, writes it to the program that asked and
  zeroizes the buffer. The card has no decorations, stays above other windows, and is
  centred on the monitor it opens on. Every session AstraTerm spawns inherits the four
  variables, and only when that entry point resolves to the same binary and the session
  has a display; the new `[askpass]` table in `config.toml` turns it off or narrows it
  per program. `sudo` needs `-A` to use it, as it always did for any askpass helper.
  Without `WAYLAND_DISPLAY` or `DISPLAY` the helper refuses and `ssh`/`sudo` keep
  their own prompt.

### Changed

- **`scripts/setup.sh` installs the terminal by default.** One run now builds and
  then installs for the current user through `packaging/linux/install.sh`: the
  binary in `$XDG_BIN_HOME` (`~/.local/bin`), the desktop entry in
  `$XDG_DATA_HOME/applications` and the icon at every shipped size in
  `$XDG_DATA_HOME/icons/hicolor`, followed by the desktop and icon cache refresh
  the installer already did. The point is that the script leaves an AstraTerm
  ready from the `PATH` and from the application menu instead of a binary buried
  in `target/release`. `--no-install` restores the old behavior and `--install`
  is still accepted as a no-op. With `--no-build` and no earlier build there is
  nothing to install, and the script says so instead of letting the installer
  fail on a missing file.
- **`scripts/setup.sh` offers to install the Rust toolchain instead of giving up.**
  When `cargo` is not on `PATH` the script now asks whether to install it with
  `rustup`, which is the only download it makes besides an accepted
  `git fetch --tags`. It honours `--dry-run` (prints the offer and the pipeline,
  executes neither) and `--yes` (accepts without prompting), answers no when
  stdin is not a terminal, and still exits with code `3` when the installation is
  declined or fails. After a successful install it prepends `~/.cargo/bin` to
  `PATH`, so the version check and the build in the same run see the new
  toolchain. An existing but older toolchain is unchanged: still
  `rustup update stable` and exit code `3`.
- **The font step in `scripts/setup.sh` is interactive.** When `JetBrainsMono Nerd
  Font` is not visible to fontconfig the script offers the distribution's font
  package; declining it makes the script detect a family the machine already has
  — another installed Nerd Font first, then whatever fontconfig answers for
  `monospace` — and offer to create `~/.config/astraterm/config.toml` with
  `[font] family` set to it. An existing configuration is never modified: the
  script prints the lines to add instead.
- `scripts/tests/version-check.sh` now covers the font step with a stubbed
  `fc-list`/`fc-match` and an `XDG_CONFIG_HOME` pointing into the fixture, so the
  cases are decided by the fixture and never by the fonts of the machine that runs
  them.

### Fixed

- **`scripts/setup.sh` no longer fights the distribution over the Nerd Font.** The
  font package sat in the dependency list, so `pacman -S --needed
  ttf-jetbrains-mono-nerd` ran even on a machine that already had the family.
  `--needed` compares package names, not what an installed package provides, and
  Omarchy ships `ttf-jetbrains-mono-nerd-basic`, which provides
  `ttf-jetbrains-mono-nerd` while conflicting with it — so a fresh Omarchy install
  was offered the removal of the font the distribution installs. The package is
  now offered only when fontconfig cannot see the family and `pacman -T` shows no
  installed package already provides it.

## [1.3.0] - 2026-11-26

Minor release: the remaining backlog that has functional value, plus the idle budget
that never did anything.

### Added

- **Shell integration (`OSC 133`).** The engine records the prompt and command marks a
  shell emits, and the status bar shows whether a command is running and the exit code
  of the last one. Two new bindings jump between prompts: `ctrl+shift+up` and
  `ctrl+shift+down`, both remappable in `[keys]`.
- **Click granularity and rectangular selection.** Double click selects a word using
  `terminal.word_delimiters`, triple click the line, and Alt+drag selects a rectangle
  whose copy keeps the rectangle's padding.
- **The IME composition is drawn** at the cursor and cleared on commit, instead of being
  invisible until it is committed.
- **`[terminal] bell`** chooses `"visual"` (the default: the status message and a border
  flash), `"none"`, or `"audible"`, which rings through a worker thread and degrades to
  the visual path when no sound backend exists.

### Changed

- `performance.max_fps_when_idle` is finally read: it caps redraws while nothing happens,
  `0` meaning no cap, and it can never delay a frame caused by output, input or a resize.
- `word_delimiters` and `max_fps_when_idle` are no longer listed as accepted-but-unapplied.

### Performance

- **Only the damaged rows are repainted.** The renderer composes into a retained canvas,
  repaints the bands that changed and blits them into the frame; an unchanged frame draws
  and presents nothing. Measured on a 480x135-cell screen: one changed line redraws 1.6 %
  of the characters (2 of 135 bands), damage tracking costs 87 us against 2.2 ms of scene
  composition.
- `RowCache` evicts its oldest rows instead of clearing itself, with a bound that fits a 4K
  screen; `RowCache` and the cluster cache no longer collapse on large screens.
- An `OSC 8` destination is stored once per run instead of being cloned into every cell.
- With `copy_on_select` disabled no selection text is built at all.

### Fixed

- Ligatures that span several cells no longer shift the rest of the row: each piece lands
  on its columns while the substitution still shapes as one glyph.
- Sixel `HLS` palettes are decoded with the same fidelity as RGB and grayscale, and a
  malformed palette is refused instead of failing the whole image.
- Text before a sequence introducer that straddled a read boundary was lost; the scanner
  now carries it across reads.

## [1.2.3] - 2026-11-26

### Added

- `[terminal] copy_on_select_target` chooses where the selection gesture writes:
  `"clipboard"` (the default) or `"primary"`. The explicit copy always writes the
  regular clipboard.
- Middle-click pastes the primary selection, through the same threaded read as the
  normal paste, so it never blocks the window; an empty selection shows the usual
  message.

### Changed

- The cursor shape belongs to the program. A `DECSCUSR` request from an editor is
  now painted as asked, and `[appearance] cursor` is only the default for programs
  that never ask. Before this the terminal's setting hid the editor's cursor
  entirely, so a beam in insert mode and a block in normal mode never appeared. The
  override path was removed rather than disabled, and the change reaches panes
  created after it.

### Performance

- The PTY reader no longer copies every read: the buffer is handed over and
  recycled, so a steady session copies nothing and allocates almost never (1.00 ->
  0.0004 allocations per chunk, measured over 190 MB). Bytes, order, chunk
  boundaries, backpressure and the drop accounting are unchanged.

### Fixed

- Turning `copy_on_select` off releases the remembered selection instead of keeping
  it for the rest of the session.

## [1.2.2] - 2026-11-26

### Added

- Ctrl+click opens an OSC 8 hyperlink: the destination travels in `CellSnapshot`,
  so a click opens what the program linked rather than the text under the cursor.
  A refused scheme opens nothing — there is no fallback to the visible text — and a
  cell without a hyperlink keeps the previous behaviour of opening a detected URL.

### Changed

- The clipboard backend is `arboard` instead of a spawned helper: no `wl-copy`,
  `wl-paste`, `xclip` or `xsel` process is created, so copy and paste can no longer
  block the UI thread waiting on a child. `wl-clipboard` is no longer a runtime
  dependency.
- Pasting when the clipboard holds an image writes the PNG to a temporary file and
  inserts its path, so any program can open it. The payload is validated against a
  16 MiB and 16 megapixel limit, and the file is created exclusively with a name
  built only from numbers, so a shared temp directory is safe.

### Performance

- The row walk no longer allocates per cell or looks up an advance for a plain
  one-column ASCII cell, and the cluster cache evicts its oldest entry instead of
  wiping itself at the bound, which now covers a 4K screen. Measured per frame on a
  200x50 pane: dense CJK 55.6 ms -> 0.87 ms, plain ASCII 0.95 ms -> 0.28 ms, emoji
  0.60 ms -> 0.25 ms. Scene digests over five content scenarios are identical
  before and after, so anchoring and glyph placement did not change.

## [1.2.1] - 2026-11-26

### Added

- The input method's candidate window is positioned at the terminal cursor: the
  painted cursor cell, in physical pixels, recomputed from the events that can
  move it — output, keys, tab or pane switches, resize, scale and font changes,
  scrolling, clicks, showing or hiding the floating terminal, and the window
  regaining focus — and sent only when it changes. A hidden cursor sends a
  zero-size area at the pane's inner corner, which is how an input method is told
  there is no caret.
- The image and notification scanner is now property-tested: byte-exact
  passthrough with arbitrary chunk boundaries, and no panic or unbounded growth on
  arbitrary, truncated and interleaved input.

### Fixed

- An unterminated sequence that hit the pending-byte bound swallowed the rest of
  the current read instead of resyncing at the bound, so whether the text after an
  abandoned sequence reached the parser depended on where the read was cut. The
  bytes past the bound are text again, which is what already happened for every
  later chunk. Found by the new property tests.
- `astraterm --version` no longer has a test that hard-codes the version: it now
  compares the binary against the workspace version, so a bump cannot leave the
  suite red.

## [1.2.0] - 2026-11-26

### Added

- The floating terminal inherits the directory of the pane it is opened from, and a
  new tab inherits the active tab's live directory: both follow the pane's real
  directory, refreshed from `/proc`, so a `cd` in the parent is inherited. An
  explicit `working_directory` path still wins, and the policy applies after the
  parent's directory.
- Splits created while the floating terminal has the keyboard land inside the
  floating terminal, which now holds its own layout with per-pane scene ids, sizes,
  hit testing, dividers and focus. Clicking a floating pane focuses it, the focus
  keys traverse the float and stop at its edges, and hiding then showing it restores
  the pane that was active. The mosaic, its reflow and its persistence never see it.
- `[font] integer_cell_width` stretches the font so the cell advance is a whole
  pixel, which shrinks the dark seam between the steps of a gradient drawn with
  block glyphs from 12 units to 3-4. Costs a few columns.
- `[font] hinting`, off by default, rasterises glyphs unhinted. Hinted one-pixel
  dither landed on uneven boundaries and hinted thin ink lost covered pixels, which
  is what made `▓▒░` look like a coarse hatch and the `·` filler look sparse.
- `[font] solid_shades`, off by default, paints `░▒▓` as one flat blend of the
  foreground over the background at 25/50/75 %, emulating foot's
  `box-drawing-solid-shades` and suppressing the font's own dither.

### Fixed

- Glyph colours are no longer converted to linear light on a plain UNORM surface,
  which had been drawing every glyph darker than the theme asked: a 256-colour 238
  filler dot measured 22 instead of 68, and block-glyph gradients collapsed from
  118 to 46. Text and backgrounds now share one colour space and match foot.
- Wide and fallback glyphs are anchored to the grid, so a prompt or a status line
  drawn with powerline and nerd glyphs no longer drifts after an emoji or a CJK
  glyph. Anchoring is decided by the measured advance, not by a list of codepoints,
  so a fallback script such as devanagari is covered too.
- `CellSnapshot` carries the zero-width continuations of a cell, so `❤️`, `1️⃣` and
  `👨‍👩‍👧` reach the shaper whole instead of losing their selectors and joiners, and
  clusters the snapshot preserves are no longer split between items.
- A session starts with the winsize derived from the real window rectangle and a
  refused winsize is retried, instead of beginning at a hardcoded 80x24.
- A wide cell with no following spacer no longer swallows the cell after it, and a
  hidden region indicator no longer absorbs the visible one or lends it its style.
- `docs/CONFIGURATION.md` documents every key with its type, default, accepted
  values and effect, and four schema comments that contradicted the implementation
  were corrected.

## [1.1.5] - 2026-11-26

### Fixed

- A kitty image sent as a single chunk that spells out `m=0` is decoded again.
  It was refused as a malformed final chunk, which the previous decoder accepted.
- A chunk that continues a transfer no longer evicts a sibling. With four
  transfers in flight, a valid continuation used to drop another image.
- The compatibility table names the tests that exist, and the feature document no
  longer lists the resize work as pending.

## [1.1.4] - 2026-11-26

### Fixed

- Images no longer disappear when the window is resized. Only anchors whose line
  has left the buffer are dropped, and those are counted; an image that merely
  scrolled out of view survives and comes back. The anchor can still end up a line
  or more off after a reflow, because `alacritty_terminal` renumbers lines and
  exposes no old-to-new map: the guarantee is that the image does not vanish.

## [1.1.3] - 2026-11-26

### Fixed

- Copying no longer asks to install `wl-clipboard` when it is installed. The
  helper inherited a `TMPDIR` pointing at a directory that had gone away, so
  `wl-copy` died with `mkdtemp: No such file or directory` and the terminal
  blamed the installation. A `TMPDIR` that is not a directory is now dropped for
  the helper, which falls back to `/tmp`, and a failure quotes the helper's own
  message instead of a generic one. Paste reports the same distinction.

## [1.1.2] - 2026-11-26

### Changed

- `setup.sh --version` now explains instead of only refusing. When the checkout
  is not at the requested tag the error names the distance (`4 commits after
  v1.0.0`, `2 before`, or diverged) and prints both remedies: check out the tag,
  or build it in a temporary worktree. The script still never moves your tree.
- The clean-tree requirement is documented, and it is now checked **after**
  confirming the tag, so a modified file at another commit is no longer reported
  as if the tag were checked out. A declined `git fetch --tags` says so instead
  of claiming the fetch failed.

### Added

- `scripts/tests/version-check.sh`: eleven repeatable checks over throwaway git
  repositories covering every `--version` outcome, including the skip when the
  flag is absent.

## [1.1.1] - 2026-11-26

### Fixed

- A malformed OSC (for example `ESC ] 9 BEL`, a notification introducer without
  its `;`) no longer stops the scanner from recognising images and
  notifications. The terminator was being swallowed along with the rejected
  prefix, so the scanner waited for another one and every sequence in between
  was missed. Applies to both BEL and ST terminated sequences.

## [1.1.0] - 2026-11-26

### Added

- Kitty graphics sent in chunks (`m=1`) are reassembled and drawn. Clients that
  split an image across several escape sequences (`kitten icat`, `yazi`, `chafa`
  in kitty mode) now work instead of being refused.
- In-flight transfers are bounded: a per-transfer and aggregate byte budget, at
  most four live transfers, and the oldest one dropped when the budget runs out.
  A final chunk without a transfer, or a chunk without an image id, is an error
  rather than a silently truncated image.

## [1.0.0] - 2026-11-23

First public version: a native terminal emulator for Linux whose window, tabs
and splits are implemented in Rust on top of wgpu, with no Electron, webview or
tmux in the stack.

### Added

- Native terminal with real PTY sessions, scrollback and search.
- Tabs and recursive split panes managed by the application, plus a floating
  terminal that can be hidden and brought back.
- Themes, including the built-in `midnight` and `dawn` palettes and a
  keyboard-driven theme editor with live preview.
- Native settings panel that edits the same typed configuration model as the
  TOML file, with atomic saves and live reload of external edits.
- Kitty keyboard protocol support, so applications that ask for it receive
  unambiguous key events.
- Optional ligatures and optional inline images (kitty graphics protocol,
  iTerm2 `OSC 1337;File=`, sixel), both off by default and bounded in memory.
- Desktop notifications from the application through `OSC 9` and `OSC 777`.
- Clipboard integration: copy/paste of selections and bracketed paste, with
  application-driven clipboard access through `OSC 52` disabled by default.
- Save and reload notifications for the configuration.
- Command-line interface (`--working-directory`, `--profile`, `--command`,
  `--title`, `--config`, `--new-window`, `--debug`) and `--version`.
- Packaging: Arch `PKGBUILD`, a freedesktop desktop entry with a committed icon
  set in six sizes, and a rootless `packaging/linux/install.sh` /
  `uninstall.sh` pair for a per-user install.
- `scripts/setup.sh`, an idempotent bootstrap that installs the system
  dependencies for the detected distribution, checks the Rust toolchain and the
  default Nerd Font without downloading anything, builds with
  `cargo build --release --locked` and optionally installs the result.
  Documented in [`docs/INSTALL.md`](docs/INSTALL.md).

### Changed

- The project is versioned `1.0.0`; `astraterm --version` reports the version of
  the workspace package.

[Unreleased]: https://example.invalid/astraterm/compare/1.0.0...HEAD
[1.0.0]: https://example.invalid/astraterm/releases/tag/1.0.0
