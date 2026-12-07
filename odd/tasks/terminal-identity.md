# AstraTerm terminal identity

Feature: make clients that ask who runs them get an answer, so image viewers stop
refusing the kitty graphics protocol the terminal already implements.
Branch `feat/terminal-identity`. Base `096ace1`.

## Specs

**S1.** The user reported, with a screenshot of snacks.nvim's image viewer over a
file explorer, the text `terminal does not support the kitty graphics protocol`
and `See :checkhealth snacks for more info.`, and stated: "deberia poder ver la
imagenes ya que astraterm tiene kitty image protocol implementado".

**S2.** The authorized plan is T1 + T2, in the user's words "Implementemos el plan
recomendado":
T1 — the terminal answers the XTVERSION query `CSI > q` with
`DCS >|AstraTerm(<version>) ST` from the scanner in front of the VT parser,
because `alacritty_terminal` 0.26 implements only DA1/DA2.
T2 — the child PTY environment carries `TERM_PROGRAM=AstraTerm` and
`TERM_PROGRAM_VERSION`.

**S3.** Excluded by the same decision: no upstream entry for snacks is added, and
the opt-in "kitty compatibility identity" switch (T3 of the proposal) is **not**
implemented. It needs an explicit decision of its own.

**S4.** From native review finding R1-001 (candidate-caused, deterministic,
CRITICAL): the XTVERSION answer must not hide bytes from the VT parser. For the
bytes `ESC [ ESC [ > q X` the parser must receive what it received before the
change, and `X` must be printed — the query is answered **without** being removed
from the passthrough.

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S1, S2 | inline, scanner + `PtyReply` | `5ef842f` |
| T2 | S2 | inline, session env | `5ef842f` |
| T3 | S4 | worker, bounded correction | amends `5ef842f` |

## Log

**L1** (verbatim, user): "Estoy usando neovim para ver archivos esto usando el
plugin snack. Pero cuando me coloco en una imagen para visualizar el preview tengo
este mensaje. /tmp/astraterm-paste-29116-0-1796664880332722389.png y deberia poder
ver la imagenes ya que astraterm tiene kitty image protocol implementado"

**L2** (verbatim, user): "Cual seria lo mejor opción hacer la implementación en
astraterm o crear un plugin parecido a snack que sea compatible con astraterm"

**L3** (verbatim, user): "Implementemos el plan recomendado"

**L4** (evidence): `snacks.nvim` `lua/snacks/image/terminal.lua` detects a terminal
only through `DCS >| name version ST` and a closed list (`kitty`, `ghostty`,
`wezterm`), with a 1 s timeout and a `SNACKS_<NAME>` env override; the module's
`image.env` config is not read. `alacritty_terminal-0.26.0/src/term/mod.rs:1257`
answers `CSI ? 6 c` and `CSI > 0;v;1 c` only, so `CSI > q` went unanswered.

**L5** (evidence): `cargo test --workspace` green at `2477074` (10m52s);
`cargo test -p astraterm-terminal -p astraterm-session` green (140 + 38 lib
tests); clippy reports only pre-existing manifest warnings.

**L6** (native review): three lenses (risk, resilience, reliability) plus one
refuter. The refuter corroborated R1-001: the CSI hold swallows the second
`ESC [ > q` after flushing a pending `ESC [`, leaving the parser mid-CSI so the
next byte becomes its final byte. Correction plan accepted for 40 diff lines.

**L7** (bounded correction, T3): the worker answered the query without removing it
from the passthrough (`crates/terminal/src/image.rs`, `step_csi`), which makes the
passthrough byte-identical for every input again. RED: 137 passed, 5 failed on the
S4 cases. GREEN: 142 lib tests plus 29/12/7/15 integration, 0 failed, rustfmt
clean on both files. The diff came out at 48 insertions and 21 deletions, over the
40-line estimate: the overrun is the two new regression tests and the corrected
docs, not the source change, which is two code lines.

**L8** (native review closed): validator approved the correction and
`review.acknowledge-approved` burned the authority (`gentle-ai.review-acknowledged/v1`).
Non-blocking advisory findings, to treat as separate later work:
R4-001 (`crates/terminal/src/engine.rs:348-353`, WARNING) — the scanner reply is
queued after parser replies of the same chunk, so a client matching replies
positionally can mis-associate them.
R4-002 (`crates/terminal/src/image.rs:357-376`, WARNING) — claims the query's
leading ESC is still dropped for an incomplete CSI followed by `CSI > q`; after T3
the query is fully passed through, so the claim appears to describe the corrected
state and needs its own reproduction before any action.
Delivery stays with the user: no push, no PR.
