# Security

A terminal is a program launcher. It starts shells and arbitrary commands with
the privileges of the user who runs it. AstraTerm does not sandbox them and does
not claim to; the security work is about not adding new attack surface on top of
that, and about treating everything that arrives from a program as untrusted
input.

## Threat model

| Input | Trust | Why |
|---|---|---|
| The user's keyboard, mouse and explicit commands | trusted | They act with the user's intent |
| Terminal output and escape sequences | **untrusted** | Any program, file or remote host can emit them |
| OSC 52 clipboard requests | **untrusted** | A remote process could read or overwrite the user's clipboard |
| Image payloads (kitty graphics, iTerm2 `OSC 1337;File=`, sixel) | **untrusted** | Any program, file or remote host can emit them; decoded pixels are the largest allocation a program can ask for |
| OSC 0/2 titles, bells, colour queries | untrusted | Titles and bells are displayed/reported; colour queries are answered with theme colours only; nothing from them is executed |
| Status bar readings (`/proc/stat`, `/proc/meminfo`) | trusted, kernel-provided | Read locally, parsed with bounds, never logged; no process names or command lines are read |
| The askpass prompt text (`argv` of `astraterm-askpass <prompt>`) | **untrusted** | Any process can invoke the helper with any prompt, including control or bidirectional characters; it is rendered verbatim and unbounded, exactly as received, and never executed or logged |
| The requesting program image (`/proc/<ppid>/cmdline`) | **untrusted** | Only the head of the file is read (512 bytes) and only its first argument is displayed, capped at 256 bytes with control characters removed |
| The secret typed into the askpass window | trusted input, in memory only | It never leaves the process except on stdout to the program that asked; no copy is stored, logged, echoed or put on the clipboard |
| Clipboard contents pasted by the user | untrusted | Pasted text may contain control characters; it is sent as input, not evaluated by AstraTerm |
| Configuration file (`config.toml`, theme files) | trusted, user-owned | It selects shell, argument vectors and environment; anyone who can write it can run code as the user |
| SSH sessions | untrusted output, user-authorised command | The remote side runs commands with the user's account on that host |
| Dependencies (`wgpu`, `winit`, `alacritty_terminal`, …) | reviewed, not audited here | They may contain `unsafe`; see the audit workflow |

Non-goals: protecting the user from a command they deliberately run, sandboxing
child processes, privilege separation, or defending against a compromised
compositor/GPU driver.

## Implemented guarantees

Each guarantee is tied to the code that enforces it.

### No `sh -c` for configuration, CLI or profile commands

AstraTerm builds a program plus an argument vector and gives it to the PTY:
`PtySpec { program, args, .. }` (`crates/pty/src/lib.rs`) and
`session_spec` / `resolve_shell` (`crates/session/src/lifecycle.rs`). The CLI
keeps `--command` as a vector (`crates/app/src/cli.rs`, `trailing_var_arg`), and
the application copies `command[0]` to the program and the rest to arguments
(`crates/app/src/app.rs`). A profile's `command` vector is used verbatim.

The only `-c` handling in the product is a validation **warning** when a profile
uses `shell = "sh"` with `args = ["-c"]`, recommending `command` instead
(`crates/config/src/validation.rs`). Tests use `-c` to run fixtures; that is not
product code.

`startup_command` is not executed by AstraTerm: it is written to the PTY as
keystrokes with a trailing carriage return, so the interactive shell interprets
it exactly as if the user had typed it (`SessionManager::create`).

### No secrets are stored

The schema (`crates/config/src/schema.rs`) has no password, token or private-key
fields. Profiles contain a name, a shell/command vector, a working directory,
environment variables, a startup command and a label. SSH credentials stay with
OpenSSH and its agent.

Two fields are free-form user text and could contain a secret if the user puts
one there: `profiles[].env` and `profiles[].startup_command`. That is the user's
choice in a user-owned file; AstraTerm never writes terminal content, clipboard
content or environment variables into the configuration or the state directory.
Workspace metadata stores only tab layout, working directory and profile name
(`PaneMeta` in `crates/workspace/src/snapshot.rs`; its `label` field is present
but always serialized as `None`).

### The askpass window holds the secret for exactly one write

`astraterm-askpass` is the same binary under its askpass entry-point name: a symlink the
installer puts next to it, because the `SSH_ASKPASS`/`SUDO_ASKPASS`/`GIT_ASKPASS`
protocols exec the helper with the prompt as `argv[1]`, and `argv[0]` is what decides the
mode before the CLI is parsed (`crates/app/src/askpass.rs`; `astraterm --askpass
<prompt>` is the same mode behind an explicit flag, for tests and manual use). It is the
one place where AstraTerm touches a secret, and what it guarantees is narrow on purpose:

- The field is a `Zeroizing<Vec<u8>>` reserved once at 4096 bytes, so it never
  reallocates: no copy of an earlier prefix is left behind in freed heap. It is
  zeroed on every exit the helper takes itself — cancel, a window or event-loop
  failure, a failed write and the successful one — and the redacting `Debug`
  prints only a character count. A removed character is wiped as it is removed,
  before the field's length shrinks, so a mistyped and corrected secret does not
  wait for that exit to disappear. A signal that kills the process (`SIGTERM`,
  `SIGINT`) skips that cleanup; no in-process code can prevent it.
- Text an input method commits reaches the field through a `Zeroizing<String>`:
  the composed secret the platform hands over is wiped when the branch ends,
  instead of being freed with the password inside its allocation. Its in-progress
  composition (`Ime::Preedit`) is never displayed either, and it is wiped the same
  way instead of being dropped as a plain `String`.
- A `Ctrl` or `Super` chord and a genuine `Alt` press insert nothing, so a
  habitual `Ctrl+A` cannot silently corrupt a secret the user cannot see. AltGr
  composition still types its character, because a Spanish layout needs `@` and
  `~` and the compositor reports the third level as `Alt`.
- The field stops accepting characters at its bound instead of growing without
  limit, and the bullet count comes from characters, never from bytes.
- The secret is written to stdout once, followed by `\n`, and to nothing else: no
  configuration key, no state file, no clipboard, no environment, no argv, no log
  line. The helper installs no logger at all — `main` returns into it before
  `tracing` is initialised, so a `warn!` inside the window cannot reach a file.
- The field renders one `•` per character; the count comes from the characters,
  never from the bytes, and the bytes are never formatted into a `String` for
  display. The window sets the input-method purpose to `Password` so the platform
  does not learn the value.
- `Esc`, a window close, a terminating signal or a missing display all exit
  non-zero with an empty stdout, so a caller can never mistake a cancel for a
  password.
- Any process can invoke the helper with any prompt text, which is the protocol's
  own weakness, not something this window can fix: the prompt is rendered verbatim
  and unbounded (it arrives in `argv`, like any program's text), it is treated as
  untrusted display text and never executed or logged, and the window always
  identifies itself as the askpass helper so a user can refuse. Only the requesting
  program line is bounded and stripped of control characters, and only the head of
  its `/proc` command line is read, so the rest of the caller's `argv` never enters
  this process. The window needs `WAYLAND_DISPLAY` or `DISPLAY`; without one
  it refuses rather than falling back to anything.
- `SSH_ASKPASS_REQUIRE` is exported as configured, `force` by default, and `force`
  is mandatory for OpenSSH: a helper that cannot run makes that prompt fail instead
  of being asked in the terminal. `"prefer"` restores OpenSSH's own terminal
  fallback; `"never"` keeps the helper out of it. That trade is deliberate — it is
  what makes the window appear even when the command owns a terminal.
- A session with no usable display exports **none** of the four variables, so
  `ssh_require` cannot turn a headless session's prompt into a failed one: it keeps
  exactly the prompts it had before this feature. It also exports none of them when
  the `astraterm-askpass` entry point is not next to the binary — a `cargo run`, an
  uninstalled tarball — because those protocols exec whatever path they are given,
  and a path that cannot run the helper turns every prompt into a failure.

### `$TERM` is never silently custom

The default is `xterm-256color` with `COLORTERM=truecolor`
(`EngineOptions`/`session_spec`, and the PTY builder's fallback env). Values
outside `WIDELY_AVAILABLE_TERMS` in `crates/config/src/validation.rs` are
reported as warnings, so a user can intentionally use a locally installed custom
terminfo entry, but the application never invents or advertises one on its own.

### OSC 52 is disabled by default (opt-in write-only)

`EngineOptions::allow_osc52` defaults to `false`, `[terminal] osc52` defaults to
`"disabled"`, and new sessions only receive `Osc52::OnlyCopy` when
`terminal.osc52 = "write-only"` (`crates/session/src/lifecycle.rs`). The
compatibility test `osc52_is_disabled_by_default` feeds an OSC 52 write and
asserts no `ClipboardStore` event appears. Clipboard reads (`OSC 52 ; ?`) are
never enabled or answered regardless of configuration. When `"write-only"` is
active, `Application::pump` (`crates/app/src/app.rs`) still verifies
`terminal.osc52 == Osc52Mode::WriteOnly` and enforces a 1 MiB (`1_048_576`-byte)
payload cap before enqueueing to the background clipboard worker.

### Terminal images are opt-in, bounded and never fetched

Image protocols are the one place where a program asks the terminal to allocate a
large buffer and to put pixels on the screen. The bytes that arrive are exactly as
untrusted as any other terminal output, so the whole path is gated and bounded.

- **Opt-in.** `terminal.images` (`crates/config/src/schema.rs`) defaults to
  `false`; the test `images_are_off_by_default` pins it. With the option off,
  `SessionImages::intake` (`crates/app/src/ui.rs`) still drains the sequences the
  session captured — they never accumulate — and drops them **without decoding a
  single byte**. Nothing from a program can reach a decoder while the option is
  off.
- **Capture is bounded** (`crates/terminal/src/image.rs`). One payload is capped
  at `MAX_IMAGE_BYTES` (8 MiB) and an unterminated sequence is abandoned at
  `MAX_PENDING_BYTES` (8 MiB + 8 KiB), so a malformed sequence cannot swallow the
  text that follows it. Cancelled, unterminated and oversized sequences are
  counted and dropped; foreign APC/OSC/DCS sequences are passed through byte for
  byte. Only the image and notification introducers are ever buffered.
- **Declared sizes are checked before allocation**
  (`crates/terminal/src/image_decode.rs`, `DecodeLimits::default()`): a payload is
  limited to 8 MiB, a decoded image to 4096 pixels on either axis and to
  2048x2048 pixels (16 MiB of RGBA). The width and height are validated *before*
  the pixel buffer is sized, so a PNG header that claims 60000x60000 reserves
  nothing. Base64 is strict: an invalid alphabet, length or padding is refused,
  never guessed.
- **Unsupported features are refused, not half-drawn.** A kitty format other than
  PNG or raw RGB/RGBA, a kitty action other than the transfer, placement, query and
  delete ones this slice implements (the animation and frame-source actions), a
  kitty header key the decoder does not know, the shared-memory transport (`t=s`), a
  Unicode placeholder (`U=1`) on actions other than `a=p`/`a=T`, an iTerm2 `inline=0`
  download, and a sixel colour
  space other than RGB or HLS all return `DecodeError::Unsupported`. Chunked kitty
  transfers (`m=1`) and sixel HLS are supported, under the bounds above. A known key
  with a value that does not parse (`c=wide`, `z=near`) is `Malformed`, with the key
  in the reason, rather than ignored. A refusal draws nothing: it is an image that
  did not appear, never a panic and never a partial grid, and it is counted with the
  images the session dropped rather than shown to the user.
- **A file transport reads a path only under an explicit policy.** The kitty `t=f`
  and `t=t` transports do not carry pixels: the payload is the base64 of a path that
  the *program*, not the user, chose — the form `snacks.nvim` uses for a local image.
  That path is read only when every one of these holds: it decodes as strict base64,
  contains no NUL, is at most 4096 bytes, is absolute, and has no `..` component. It
  is then opened with `O_NOFOLLOW | O_RDONLY | O_CLOEXEC | O_NONBLOCK` and the
  *descriptor* is `fstat`ed, so a symlink is refused instead of followed — in the
  final component only, because `O_NOFOLLOW` is the kernel's flag and an intermediate
  directory that is a symlink is still followed, while the file that is read stays
  the one the program named after these checks. A FIFO, a device, a directory or a
  socket is refused by its type without being read; `O_NONBLOCK` is what keeps a FIFO
  with no writer from blocking the caller before the
  type check refuses it. The size `fstat` reports is capped at `MAX_IMAGE_BYTES`, and
  the read itself stops one byte past that cap, so a file that grows between the two
  checks is refused as well. The declared media type (`f=`) is advisory and ignored:
  the bytes are sniffed, and only a format the decoder already accepts — PNG — is
  decoded, so a payload that declares a PNG and is not one is refused. The kitty
  query (`a=q`) decodes the payload it asks about, so an `a=q` that carries `t=f` or
  `t=t` runs the same read: a program can use it as an existence-and-decodability
  oracle for any absolute path it can already name, and `a=q` with `t=t` unlinks the
  client's temporary file without drawing anything. Both follow from the policy above
  — the query answers exactly what it was asked — and are stated here so this is a
  known property rather than a hole. A file
  transport never chunks: a payload that claims `m=1` is refused rather than
  concatenated. That filesystem work — the open, the type check, both size checks, the
  read and the `t=t` unlink — runs on a detached worker thread, and the caller waits at
  most 100 ms for it: a path whose filesystem never answers, such as a network or FUSE
  mount that has hung, is refused as a dropped image instead of stalling the terminal,
  so input and rendering keep going. `O_NONBLOCK` does not make a regular file's `open`
  or `read` non-blocking, and the size cap bounds bytes rather than time, which is why
  the deadline exists at all. At most two file-transport reads are in flight at once
  across the whole process, because the resource is the process's: every session's
  messages are decoded on the same UI thread. A third is refused immediately with its
  own reason, before any thread is started, and the path checks stay in the caller, so
  a cheap refusal costs no thread. The place a read holds travels with the worker that
  owns it and is returned when that worker ends — after an answer, after a refusal, or
  while unwinding from a panic. A timeout does not give it back: releasing it there
  would start a fresh worker on every deadline, and a program naming paths on a hung
  mount would accumulate stuck threads for as long as the mount hangs. So a hung mount
  refuses later file transports until it answers.
- **Nothing is fetched; one file per `t=t` may be removed.** There is no network path
  on the image path: iTerm2's `inline=0` ("save the file instead of showing it") is
  refused, and no URL from a payload is ever opened. AstraTerm never downloads an
  image that a program names. The only filesystem mutation anywhere on this path is
  the kitty specification's requirement that the terminal remove a `t=t` client's
  temporary file after reading it, and that removal happens only when the path
  resolves inside `std::env::temp_dir()` or `$XDG_RUNTIME_DIR`; outside those two
  roots nothing is deleted, and the result is ignored either way. `t=s` stays refused,
  because reading another process's shared segment is a different exposure from
  reading a path the program could already read.
- **Memory is bounded twice.** The anchoring store
  (`ImageStore`, `crates/terminal/src/image.rs`) holds at most 64 MiB of decoded
  pixels per session and at most 256 registered images, evicting the oldest image
  first; a single image larger than the whole budget is refused. The count is not
  redundant: the byte budget cannot bound how many registrations there are,
  because the structure that holds a 1x1 image costs far more than its four
  pixels, so without it a program could register millions of tiny images inside a
  budget that claims to bound memory. The GPU side has its own 64 MiB texture budget with
  least-recently-used eviction (`crates/renderer/src/texture.rs`).
- **Lifecycle.** The store is cleared when the alternate screen is entered or
  left (the anchors name lines of the other grid), anchors that named discarded
  scrollback lines are dropped, and a closed session's decoded pixels are released
  with it (`Application::intake_images`). A resize never re-anchors; anchors the new
  grid cannot show are discarded.
- **Not logged.** The image path logs nothing: no payload, no decoded pixel,
  no protocol header. In a terminal, logging an image's bytes would be logging
  terminal content.

No `unsafe` is involved: the decoders are safe Rust over slices, and the only
allocation sizes derive from the checked dimensions above.

### Desktop notifications come from untrusted output

`OSC 9` and `OSC 777;notify;` let the running program ask for a desktop
notification, so the title and body are attacker-controlled in exactly the same
way as any other terminal output — including when the shell is a remote host over
SSH. Three rules keep that safe (`crates/platform/src/notifications.rs`,
`Application::handle_notification` in `crates/app/src/app.rs`):

- **The text is sanitized, not rendered.** Control characters (newlines, `ESC`,
  `NUL`) are removed, whitespace is collapsed, the title is cut to 120 characters
  and the body to 1024, counted in characters so a multibyte character is never
  split. A program cannot use a notification to smuggle escape sequences into the
  status bar or a terminal that logs the notification through `notify-send`.
- **Nothing is executed.** The helper is `notify-send` with an argument vector
  (`--app-name=AstraTerm`, title, body); no `sh -c`, no shell string, no
  program or path taken from the payload. The test
  `the_helper_is_invoked_with_an_argument_vector` pins the argv shape.
- **The user is not interrupted while looking.** `[notifications] on` defaults to
  `unfocused`: a notification is delivered only while the window showing that
  session lacks focus, and the policy also gates the compositor attention hint.
  `never` suppresses both and leaves only the status-bar message. A missing
  `notify-send` degrades silently with a single `warn`, never a dialog or a retry
  loop.

Notifications are not logged: the body is untrusted terminal content and logging
it would be logging what the program printed. A notification whose body is empty
after sanitizing is dropped rather than sent.

### URL and local path opening is restricted and gesture-driven

`crates/platform/src/linux.rs`:

- `is_safe_url` accepts only `http://`, `https://`, `mailto:` and `ftp://`,
  requires a non-empty remainder, and bounds the length to 9–4096 bytes;
- `parse_file_uri` accepts only `file://` URIs targeting an empty host,
  `localhost`, or the local hostname;
- `resolve_local_path` resolves `file://` URIs and local filesystem paths (with
  optional `:line[:col]` or `#L...` suffixes stripped against the pane's live
  working directory) only when the resulting target exists on disk;
- `open_url` and `open_path` run `xdg-open` with one argument,
  `stdin`/`stdout`/`stderr` set to `null`, and return an error for anything else.

The application only invokes them from an explicit Ctrl+click on a cell (when
`terminal.open_urls_on_click = true`, via `Application::handle_mouse_input` →
`try_open_url` → `ui::open_clicked_target`) or from Quick Hints. An `OSC 8`
hyperlink accepts web schemes or local `file://` URIs whose target exists; a
hyperlinked cell whose scheme is refused opens nothing with no fallback to the
visible text. There is no automatic link/path opening and no shell involvement.

### Scrollback and queues are bounded

- `terminal.scrollback_lines` is validated to 100–1,000,000
  (`crates/config/src/validation.rs`) and passed as `scrolling_history`.
- PTY output queue: 64 chunks (`OUTPUT_QUEUE`), read size 32 KiB
  (`READ_CHUNK`), blocking send as backpressure.
- PTY input queue: 1,024 messages (`INPUT_QUEUE`).
- One pump pass parses at most `PUMP_BUDGET_BYTES = 256 KiB` or
  `PUMP_BUDGET_CHUNKS = 512` chunks per session.
- At most 64 sessions by default (`SessionManager::new` sets `max_sessions = 64`);
  beyond that `SessionError::TooManySessions` is returned.

Backpressure is preferred over dropping: the reader blocks instead of discarding
output. Input can still be refused when its queue is full; `Session::write`
counts that in `input_drops` rather than pretending it was delivered.

### No logging of terminal content, clipboard or environment

`tracing` is initialised in `crates/app/src/main.rs` (`RUST_LOG` wins; `--debug`
enables debug logs for the application crates). All call sites were reviewed:

- startup and shutdown, config load/save/watch failures, workspace
  persistence failures, GPU/window creation failures, session spawn/recreate
  failures, invalid `workspace.toml`;
- config validation messages (`issue.describe()`), which can contain configured
  values such as a shell path or profile name;
- at debug level: shortcuts (chord and action), split requests, frame retry
  errors.

No call site logs PTY bytes, terminal snapshots, clipboard contents, pasted text,
environment variables or SSH data. The clipboard service passes the payload to the
`arboard` library, which talks to the compositor directly; it spawns no helper and
never prints the content. The askpass helper (`crates/app/src/askpass.rs`) runs
before `tracing` is initialised, installs no subscriber of its own and never
formats the secret it holds.

### Child processes are terminated on shutdown

- `PtyHandle::request_shutdown` (`crates/pty/src/lib.rs`) asks the writer thread to
  close the PTY master. Closing it is a *polite* close, not a guarantee: the reader
  thread holds a duplicate of the descriptor and a child may ignore SIGHUP.
- `PtyHandle::kill_hard` escalates with `SIGKILL` sent to the child's **process
  group** (`libc::kill(-pid, SIGKILL)`; the child is a session leader, so its
  process group id equals its pid). That also terminates grandchildren a shell may
  have spawned, which is what prevents orphans. It is the only `unsafe` block in
  shipping code, is a few lines long, and cannot violate memory safety. The one
  other is `#[cfg(test)]`-only: `MaskedInput::allocation` in
  `crates/app/src/askpass.rs` reads the reserved tail of the secret buffer, which no
  safe `Vec` API exposes, so the tests can prove a removed character was wiped.
- The hard kill is **guarded by the child's identity**: `PtyHandle` records the
  kernel start time from `/proc/<pid>/stat` at spawn, and refuses to signal when
  the pid is gone, is a zombie, or now belongs to a different process. Without that
  guard a reaped pid could be recycled and an unrelated process group killed.
- `PtyHandle::shutdown` is bounded: polite close, one `KILL_GRACE = 400 ms` wait,
  hard kill, short reap. `PtyHandle::drop` performs the same escalation so a dropped
  handle cannot leak a child.
- `SessionManager::shutdown_all` requests a polite close for every session, waits a
  **single shared** 400 ms grace period (not one per session), hard-kills whatever
  is still alive, and reaps the exit statuses. It is called by
  `Application::finish` (quit / last window closed), by
  `ApplicationHandler::exiting`, and from `SessionManager`'s `Drop`.
- `SessionManager::close` removes a session and shuts it down with the same bounded
  path; closing a pane, tab or window goes through it.

A grandchild that deliberately calls `setsid` to leave the terminal's process group
is outside what any terminal can reclaim, exactly as with any other terminal
emulator.

## SSH posture

- AstraTerm uses the **system OpenSSH client**; there is no embedded SSH
  implementation, no key parsing, no host-key policy of its own and no credential
  store. Host-key verification, `known_hosts`, agent and key selection are
  entirely OpenSSH's. The only secret AstraTerm itself handles is a passphrase or
  password the user types into the askpass window, and it holds it for exactly one
  write: see [The askpass window holds the secret for exactly one write](#the-askpass-window-holds-the-secret-for-exactly-one-write).
- Sessions export `SSH_ASKPASS` and `SSH_ASKPASS_REQUIRE` (default `force`) so a
  passphrase question becomes that window instead of a terminal prompt. It is
  OpenSSH that decides when to ask; AstraTerm only supplies the path of the
  `astraterm-askpass` entry point the installer created, and `[askpass] enabled =
  false` removes all four variables. A session with no display, or one whose binary
  has no entry point beside it, exports none of them either.
- A profile runs SSH as an argument vector:

  ```toml
  [[profiles]]
  name = "production"
  command = ["ssh", "production"]
  label = "prod"
  ```

  `ssh` is resolved through `PATH` like any child process; `production` is the
  host alias from the user's `~/.ssh/config`. AstraTerm never adds `-o`
  `StrictHostKeyChecking=...` or any other SSH option.
- `profiles[].env` is passed to the child, so `SSH_AUTH_SOCK` can be supplied if
  the session does not inherit it. That is configuration, not credential storage:
  the socket path is not a key.
- The remote `$TERM` is whatever the configured `terminal.term` is, usually
  `xterm-256color`; a warning is emitted for entries remote hosts may lack.

## Unsafe code policy

The workspace contains exactly **two** `unsafe` sites, both with `// SAFETY:`
comments:

- `crates/pty/src/lib.rs` (`PtyHandle::kill_hard`): two `libc::kill(2)` calls that
  escalate to `SIGKILL` when a child ignores the polite close, guarded by the child's
  `/proc` start time so a recycled pid is never signalled.
- `crates/platform/src/system.rs` (`format_clock`): `localtime_r` + `strftime` on a
  stack buffer, so the status-bar clock honours the user's timezone and locale
  instead of reimplementing `TZif` parsing. The format string is length-capped and
  NUL-checked before it reaches C.

There are no `unsafe fn`, `unsafe impl` or `unsafe trait` declarations. New
`unsafe` code must be justified in review, kept minimal, and documented with a
`// SAFETY:` comment.

Dependencies may use `unsafe` internally (wgpu, winit, alacritty_terminal,
portable-pty, crossbeam-channel). That code is outside this workspace's policy
and is covered by the dependency review below, not by an FFI boundary of our own.

## Dependencies and audit workflow

Direct dependencies are deliberately few and each one replaces a large amount of
security-sensitive code that would otherwise be ours: `winit` (windowing),
`wgpu` + `glyphon` + `cosmic-text` (GPU and text), `alacritty_terminal` (VT
parser, grid, scrollback, selection), `portable-pty` (PTY and process spawning),
`serde`/`toml`/`serde_ignored` (configuration), `notify` (file watching),
`crossbeam-channel` (bounded queues), `clap` (CLI), `tracing` (logging),
`thiserror`/`anyhow` (errors), `bytemuck`/`pollster` (GPU plumbing).

Workflow:

- **Audit.** `cargo audit` is *not* run in CI: the repository has no CI
  configuration. Run it manually after dependency updates:

  ```sh
  cargo install cargo-audit   # once
  cargo audit
  ```

  `Cargo.lock` is part of the repository, so audits and builds are reproducible.
- **Version updates.** Prefer `cargo update -p <crate>` with a passing test run;
  do not bump major versions casually, especially in the wgpu/winit/glyphon stack
  where API changes are large.
- **License review.** The workspace declares `license = "MIT"`. Dependency
  licenses are reviewed by hand when a dependency is added or updated; no
  automated license checker is configured.
- **Adding a dependency.** Justify it against an existing dependency, check its
  maintenance status and license, and keep it behind the crate that needs it
  (`crates/*/Cargo.toml`), not in the root unless it is shared.

## Files and permissions

| Path | Content | Notes |
|---|---|---|
| `~/.config/astraterm/config.toml` | the whole configuration, including shell/command vectors | User-owned. Written atomically (temp file + `fsync` + rename). No explicit mode is set, so it inherits the user's umask; it is not expected to contain secrets |
| `~/.config/astraterm/themes/*.toml` | theme palettes | Read-only input; parsed as TOML, no code execution |
| `~/.local/state/astraterm/workspace.toml` | tab layout, cwd, profile names (the `label` field is written as `None`) | User-owned; lets a same-user process learn directories, nothing more |
| `/etc/astraterm/config.toml` | packaged defaults and documentation | Installed by the distribution package as a backup file, **never read by the application**; only `--config` or the per-user file can supply configuration |

AstraTerm installs no setuid binary, requests no capabilities and runs no daemon.
`install.sh` writes only under `$XDG_BIN_HOME` / `$XDG_DATA_HOME` and never
touches existing configuration. The PKGBUILD installs the binary, desktop entry,
icon and `/etc` documentation file.

Configuration is trusted precisely because it is user-owned: an attacker who can
write it can already run programs as the user, so the atomic writer and conflict
detection in `ConfigService` are about preventing accidental corruption and lost
edits, not about a privilege boundary.

## Reporting a vulnerability

Report security issues privately to the maintainers at
`maintainers@astraterm.invalid` (placeholder — replace this address with a real
maintainer contact before publishing). Include the AstraTerm version
(`astraterm --version`), the distribution, the session type (Wayland/X11), and a
reproduction. Please do not open a public issue for a vulnerability before a fix
is available.
