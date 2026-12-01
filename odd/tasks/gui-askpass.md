# Feature: GUI askpass window

AstraTerm gains a hidden `--askpass <prompt>` mode: the same binary shows one small
window asking for a password or passphrase and prints the answer to stdout, so `sudo`,
`ssh`, `ssh-add` and `git` can ask the user without a terminal echo. Sessions spawned by
AstraTerm inherit the askpass environment, gated by `[askpass] enabled` in config.toml.

## Specs

S1 — The helper is reached through `astraterm-askpass`, a tiny symlink to the same
binary that the installer puts next to it: the askpass protocols exec the helper with the
prompt as `argv[1]` (`ssh` runs `/path/astraterm-askpass "Password:"`), so the entry point
is what tells the process it is a helper — dispatching on `argv[0]` before the CLI is
parsed. `astraterm --askpass <prompt>` stays as the same mode behind an explicit flag, for
tests and manual use. A missing prompt is a usage error on stderr with a non-zero exit,
never an empty prompt. It reads no configuration and starts no session. On Enter it writes
the entered secret to stdout followed by a newline (`\n`), and exits `0`.

S2 — The window shows, inside one window and nothing else: the fixed title `AstraTerm`,
the `prompt` string exactly as received in argv, the requesting program derived from
`/proc/<ppid>/cmdline` (first argument only, bounded to 256 bytes, control characters
removed, non-UTF-8 replaced — it is untrusted text and is never executed or logged), a
masked input field that renders one `•` per character, and a footer with `enter confirm` /
`esc cancel`.

S3 — Cancelling is terminal and silent on stdout: `Esc`, closing the window, and a
terminating signal all exit non-zero and print nothing to stdout.

S4 — The secret never reaches argv, the environment, any log line, the clipboard, the
configuration or a file, and survives in memory only until the write: the input buffer is
zeroed (`zeroize`) before exit and no copy of it is formatted into a `String` for display —
the field renders one bullet per character instead. Input is never echoed in clear text,
never autocompleted and never pre-filled from history.

S5 — `[askpass]` in `config.toml`, following the existing `#[serde(default)]` table pattern:

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Set the askpass variables on every session AstraTerm spawns |
| `ssh_require` | `"force" \| "prefer" \| "never"` | `"force"` | Value exported as `SSH_ASKPASS_REQUIRE`; `force` makes the window appear even when the command has a terminal |
| `sudo` | bool | `true` | Export `SUDO_ASKPASS` (used by `sudo -A`) |
| `git` | bool | `true` | Export `GIT_ASKPASS` |

S6 — With `enabled = true`, every child session AstraTerm spawns inherits
`SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE` and — per S5 — `SUDO_ASKPASS` and `GIT_ASKPASS`,
each pointing at the `astraterm-askpass` entry point next to the running binary, and only
when that entry point exists: a binary that was never installed exports nothing, so a
`cargo run` session keeps exactly the prompts it had before. With `enabled = false`, none
of the four is exported. A profile's own `env` still wins, because it is merged last.

S7 — Without a usable display (neither `WAYLAND_DISPLAY` nor `DISPLAY`), the helper
prints nothing to stdout, writes one line to stderr explaining why, and exits non-zero.
A session AstraTerm spawns exports **none** of the four variables when that session has
no display, so a headless session keeps exactly the prompts it had before this feature.
In a session that does have a display, `ssh_require = "force"` makes the helper
mandatory: if it cannot run (its window cannot be created, for example), OpenSSH fails
that prompt instead of asking in the terminal. That is the price of the window appearing
even when the command owns a terminal, and it is why `"prefer"` exists — it restores
OpenSSH's own terminal fallback when the helper fails.

S8 — Documentation follows the behaviour: `docs/CONFIGURATION.md` gains the `[askpass]`
section in the option reference, `docs/SECURITY.md` gains its threat-model row and its
guarantee, `docs/INSTALL.md` and `README.md` record that `sudo` needs `-A` to use the
window, the `--help` text mentions the hidden mode's purpose, and `CHANGELOG.md` has the
entry.

S9 — Tests pin every observable effect: the prompt/secret protocol (secret plus `\n` and
exit `0`; cancel prints nothing and exits non-zero), the sanitising and bounding of the
derived requesting program, the no-display path (stdout empty, exit non-zero), and the
session environment both with `[askpass] enabled = true` (all four variables present and
pointing at the binary) and with `false` (none present). Rejected or cancelled input leaves
no file and no session environment behind.

S10 — After the feature is verified working, the version is raised with
`Luego de probar funcionalidad subamos la versión`: workspace version `1.3.0` → `1.4.0`
(a new user-facing capability is a minor bump), with the `CHANGELOG.md` section retitled
from `[Unreleased]` to `[1.4.0] - <date>`.

S11 — The window is a **floating card**, not another terminal window. It has no
decorations and no title bar, is not resizable, takes no taskbar entry, stays above other
windows, and is centred on the monitor it opens on. It is drawn with the floating
terminal's own visual language (`ctrl+shift+grave`): theme background with rounded
corners, the accent border and the same footer treatment, so it reads as a card of this
application rather than as a second shell. Rounded corners come from a transparent
window surface while the card itself stays opaque, so nothing behind it shows through.
This supersedes the fixed decorations of S2 and leaves the protocol of S1 untouched: the
card is still its own process, so it works with no AstraTerm instance running.

## Tasks

| ID | Specs | Route | Surface | Commit |
|---|---|---|---|---|
| T1 | S5, S6, S9 (env half) | gentle-ai-worker | `crates/config/**`, `crates/session/**`, `docs/CONFIGURATION.md` | `feat(config): an askpass table and the session environment it exports` |
| T2 | S1, S2, S3, S4, S7, S9 (window half) | gentle-ai-worker | `crates/app/**` | `feat(app): an askpass window behind a hidden --askpass mode` |
| T3 | S8, S9 | parent | `docs/SECURITY.md`, `docs/INSTALL.md`, `README.md`, `CHANGELOG.md`, integration tests | `docs(askpass): ...` |
| T4 | S10 | parent | `Cargo.toml`, `CHANGELOG.md` | `build: release 1.4.0` |

## Log

L1 — «Hay una feature que quiero implementar y es que cuando un comando, o un agente
necesite que escriba una contraseña me aparezca una ventana que me solicite para colocarla.
Creo que eso nos serviria cuando necesites que coloque la clave ssh pueda yo colocar la
contraseña entre otras cosa. Luego de probar funcionalidad subamos la versión»

L2 — Decisión de alcance (pregunta al humano): «sudo + ssh + git» — se cablean
`SUDO_ASKPASS`, `SSH_ASKPASS` y `GIT_ASKPASS`.

L3 — Decisión de activación: «Automático + interruptor» — encendido por defecto en las
sesiones que abre AstraTerm, con `[askpass] enabled = false` para apagarlo.

L4 — Mapa del código (explorador): no hay egui; el panel de ajustes es un overlay dentro de
la ventana existente (`crates/app/src/ui.rs`), el único constructor de ventanas es
`create_window` (`crates/app/src/app.rs:362`), el entorno de las sesiones se arma en
`crates/session/src/lifecycle.rs:187-198`, y solo existe un binario
(`packaging/linux/install.sh:23`). El modo `--askpass` corta en `main.rs` antes del event
loop, así que no necesita empaquetado nuevo.

L5 — Motivación concreta medida en esta sesión: un `git commit` falló con
`ssh_askpass: exec(/usr/lib/ssh/ssh-askpass): No such file or directory` y
`Load key "/home/.../id_ed25519_signing": incorrect passphrase supplied`. Esa es la ruta
que esta feature cierra.

L6 — Cortes de entrega. La implementación completa pasa de 400 líneas autoradas, así que
se entrega en tres commits revisables en la rama `feat/gui-askpass`: (1) esta
 especificación, (2) `crates/config` + `crates/session` + `docs/CONFIGURATION.md`, (3)
`crates/app` + empaquetado de dependencias + la documentación de la feature. La rama se
creó desde `main` porque ODD no commitea unidades de trabajo sobre la rama por defecto.

L7 — Corrección tras la auditoría independiente: los modificadores `Ctrl`/`Alt`/`Super`
insertaban texto en un campo enmascarado, el campo no tenía límite, dos rutas salían sin
zeroizar y faltaba el pin del código de salida. Corregido, con la excepción de AltGr
(que el compositor reporta como `Alt`) para no romper `@` y `~` en un teclado español.

L8 — «Antes de continuar con lo que estabas haciendo. Necesito que hagas un cambio en la
feature. Cuando solicita la cable abre otra ventana de terminal, quiero que sea mas una
ventana flotante o una terminal flotante. Para eso. Luego de eso puedes continuar con lo
que estabas haciendo» — requisito nuevo sobre la presentación del pedido de la clave:
reabre S2 y añade S11. Decisión del humano: «Flotante con el estilo del terminal
flotante».

L9 — Revisión nativa `review-04a8fed523ba983d` (tier high, lenses risk y reliability) sobre
el candidato congelado: dos revisores más refuter, con cuatro hallazgos CRITICAL, todos
introducidos por este cambio y todos ciertos:
R1-ASKPASS-BACKSPACE-ZEROIZE y R3-001 (el mismo defecto visto por dos lenses) — `backspace`
no limpia los bytes que retira y la reserva fija deja el carácter borrado en la capacidad
libre; R3-002 — el `String` del commit IME se libera sin borrar; R1-ASKPASS-FORCE-FALLBACK —
`ssh_require = "force"` hacía que un fallo del helper abortara el prompt en vez de caer al
terminal, contradiciendo S7. Corrección: se limpia antes de truncar, el commit IME pasa por
`Zeroizing`, una sesión sin display no exporta ninguna variable (S7 reescrito con lo que
`force` realmente implica), y la documentación deja de prometer un fallback que `force` no da.

L10 — Deuda declarada por el recorte: los cuatro tests de sesión restaurados leen
`WAYLAND_DISPLAY`/`DISPLAY` del propio proceso, así que en un runner sin display fallarían;
recuperar esa independencia necesita el fixture que el presupuesto de corrección no admite.

L11 — Los tres hallazgos informativos baratos del validador, cerrados a petición del humano
(«Haz el arreglo»): `requester` lee solo los primeros 512 bytes de
`/proc/<ppid>/cmdline` (`read_head`, con test) para que el resto del argv del llamador no
entre nunca en este proceso; `WindowEvent::Destroyed` cuenta como cancelación para que un
compositor que destruya la superficie no deje al helper esperando un bucle que no termina;
y `docs/SECURITY.md` separa el prompt —que se muestra literal y sin límite— del programa
solicitante, que sí va acotado a 256 bytes y sin caracteres de control. Se deja abierto
R3-006 (pin a nivel de proceso del par Enter/Esc), que necesita un compositor.

L12 — Segunda revisión (`review-272f79443fa586c4`) sobre los arreglos anteriores: encuentra
un BLOCKER que invalida mi prueba de humo. Los protocolos askpass ejecutan el helper con el
prompt como `argv[1]`; apuntar `SSH_ASKPASS` al binario desnudo hacía que `ssh` ejecutara
`astraterm "Password:"`, que clap rechaza, así que la ventana nunca aparecía por el camino
real. Diseño adoptado: un enlace `astraterm-askpass` junto al binario (lo crea
`install.sh` y el PKGBUILD), despacho por `argv[0]` antes de parsear el CLI, y las
variables solo se exportan cuando ese enlace existe. Además `Ime::Preedit` no se limpiaba:
an IME podía dejar el secreto en heap liberado.
