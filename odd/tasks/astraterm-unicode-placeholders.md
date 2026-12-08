# Unicode placeholders (kitty `U=1`)

Feature: render the kitty graphics placeholder grid so a client can lay an image out
as ordinary cells — what snacks.nvim, neovim, emacs and tmux use — and stop hanging
when that text arrives.
Branch `feat/unicode-placeholders` (stacked on `feat/terminal-identity`).

## Specs

**S1.** The user reported, verbatim: "cuando trato de ver la preview de la imagen en
el snack con neovim la terminal se freezea y falla". With `SNACKS_KITTY=true`,
snacks declares `placeholders = true` (`lua/snacks/image/terminal.lua:12`) and emits
the placeholder grid; with `SNACKS_WEZTERM=true` it does not, and the terminal no
longer freezes. The user authorised: "Arreglar el cuelgue de placeholders".

**S2.** No stream of text may hang the terminal. The placeholder glyph
`U+10EEEE` followed by combining diacritics is text like any other: it must render
or be dropped, bounded in time and memory, never block the UI thread.

**S3.** The user authorised: "Implementar placeholders Unicode". A placement carrying
`U=1` maps the image onto the cells that carry `U+10EEEE`, with the cell's row and
column encoded in the following diacritics (0x0305 onward), the image id encoded in
the cell's foreground colour, and each placeholder cell showing its slice of the
image.

**S4.** A `U=1` placement on a stream we cannot map (image id unknown, diacritics out
of range, no placeholder cells) draws nothing, draws the cells as ordinary text, and
is counted as dropped. It never corrupts the grid.

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S1, S2 | reproduce the hang with a byte harness, then fix | — |
| T2 | S3 | design: renderer support for per-cell image slices | — |
| T3 | S3 | worker, decode + placement mapping | — |
| T4 | S4 | worker, refusal paths | — |

## Log

**L1** (verbatim, user): "Arreglar el cuelgue de placeholders" and "Implementar
placeholders Unicode".

**L2** (evidence): `odd/tasks/astraterm-backlog.md:446` already records Unicode
placeholders as missing and names neovim, emacs and tmux as the clients that need
them. `lua/snacks/image/placement.lua:242` and `:551` build the grid; `:452` is the
fallback used when `placeholders = false`.

**L3** (known limit): `crates/terminal` counts cells, and a placement currently owns
a rectangle. Slices per cell may need the renderer to sample the image by cell,
which is the design question T2 must answer before T3 exists.
