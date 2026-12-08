# Unicode placeholders (kitty `U=1`)

Feature: render the kitty placeholder grid, so a client can lay an image out as ordinary
cells — what snacks.nvim, neovim, emacs and tmux use — and stop hanging when that text
arrives.
Branch `feat/unicode-placeholders`, from `main` at `28d4b14`.

## Protocol, as verified against kitty's documentation (2026-12-08)

Source: `https://sw.kovidgoyal.net/kitty/graphics-protocol/`, section "Unicode
placeholders" (added in 0.28.0). The diacritic table is vendored at
`odd/reference/kitty-rowcolumn-diacritics.txt` (297 entries, index = position in the
file).

- A **virtual placement** is created with `a=p, U=1, i=<image id>, c=<cols>, r=<rows>`
  (and optionally `p=`). It has **no anchor and draws nothing**: it is the prototype the
  placeholder cells refer to.
- The image is displayed by cells that contain `U+10EEEE`, whose **foreground colour** is
  the image id (the low 24 bits in truecolour; 256-colour mode limits it to 8 bits) and
  whose **underline colour** is the placement id (optional; when absent or zero the
  terminal may pick any virtual placement of that image). The cell's background is the
  image's background.
- After the placeholder character come up to three **diacritics**: row, column, and the
  most significant byte of the image id, each encoding a number by its index in the
  vendored table (index 0 = `U+0305`, 1 = `U+030D`, 2 = `U+030E`, …).
- Missing trailing diacritics are inherited from the cell to the left, under three
  conditions spelled out in the protocol (same foreground and underline colours, and the
  expected row/column continuation). Left-to-right application means a client may send
  only the row diacritic of the first column.
- Virtual placements are deleted only by `d=i`, `I`, `r`, `R`, `n`, `N`. `d=a`, `d=c`,
  `d=p`, `d=q`, `d=x`, `d=y`, `d=z` and their capitals never affect them. The images
  drawn over placeholders are not placements and cannot be manipulated with graphics
  commands.

## Specs

**S5.** `a=p` with `U=1` is accepted and creates a virtual placement: it draws nothing by
itself, it carries the image id, the requested `c`/`r` box and the optional `p=`.

**S6.** A cell whose character is `U+10EEEE` displays the corresponding slice of the image
named by its foreground colour, in the placement named by its underline colour, at the
row and column encoded by its diacritics, with the left-to-right inheritance rules
applied. Unknown image, unknown placement or a diacritic index outside the table draws
nothing for that cell.

**S7.** Placeholder cells are not drawn as text. The glyph and its diacritics are a grid
description, not content: shaping them is what hangs the renderer today and what paints
garbage on screen.

**S8.** A placeholder cell whose image is larger than the `c`×`r` box shows the slice the
box implies; a cell outside the box draws nothing.

**S9.** Deletion follows the protocol: virtual placements die with `d=i`, `I`, `r`, `R`,
`n`, `N`, and survive every other selector, including `d=a`.

**S10.** Nothing existing changes: `U=0`, a real placement, `t=d`/`t=f`/`t=t`, the
delete selectors already implemented and the dropped counter keep their meaning.

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S5, S9, S10 | worker: diacritics table, parse `U=1`, virtual placement model, deletion semantics, tests (no drawing yet) | T1 landed, uncommitted |
| T2 | S6, S7, S8 | worker: cell scan in the composer, per-cell slices, suppress the glyph | — |
| T3 | S6 | worker: bounds and refusal paths, end-to-end stream test | — |
| T4 | all | verify on screen with `SNACKS_KITTY=true`, inline markdown and the file explorer | — |

## Log

**L1** (verbatim, user): "cuando trato de ver la preview de la imagen en el snack con
neovim la terminal se freezea y falla" and "Implementar placeholders Unicode".

**L2** (evidence): `image_decode.rs:1290-1295` refuses `U=1` today. `snacks.nvim` sends
`U=1` on the first placement of a session and, with `placeholders = true`, positions
images through the `U+10EEEE` grid (`lua/snacks/image/placement.lua:242`, `:551`).

**L3** (why this is the fix and not a workaround): with placeholders the image lives in
cells the host application moves as text, so there is no anchored placement to go stale —
the ghost over the neighbouring pane cannot exist, and the client never has to delete a
placement whose id it sent wrong.

**L4** (slices): T1 lands with no visual change on purpose (`U=1` stops being refused and
draws nothing); T2 is what makes an image appear. Both are reviewable on their own.

**L5** (evidence, T1): `U=1` is parsed on `a=p` — `i=` required, `c=`/`r=` on the
usual automatic defaults, `p=` optional — and reported as a virtual placement that
`ImageStore` keeps apart from the anchored placements, so `SessionImages::items`,
and with it everything that draws, cannot see it. `d=i`/`d=I` removes it (and its
`d=i` with a `p=` form narrows that to the one pair), `d=a` leaves it standing, and
every unimplemented selector stays `Unsupported`. Tests:
`a_unicode_placeholder_placement_is_reported_without_pixels`,
`a_virtual_placement_without_a_placement_id_or_a_box_is_accepted`,
`a_virtual_placement_without_an_image_id_is_malformed`,
`only_zero_and_one_are_unicode_placeholder_values`,
`a_virtual_placement_is_recorded_where_no_drawing_reaches_it`,
`only_an_image_delete_removes_a_virtual_placement`,
`a_unicode_placeholder_stream_draws_nothing_and_leaves_the_grid_intact`,
`a_virtual_placement_survives_delete_all_and_dies_with_the_image`;
`cargo test -p astraterm-terminal -p astraterm` is green.

**L6** (evidence, T2): the composer scans the visible rows of a pane and, for every
cell carrying `U+10EEEE`, reads the image id from its foreground, the row, column and
most significant id byte from its diacritics, and inherits missing trailing diacritics
from the cell to the left. It then looks up the first virtual placement of that image
and queues one item per cell: the cell's own rectangle, and that cell's fraction of the
`c=`x`r=` box as texture coordinates. The bound comes from the grid the pane shows — the
scan visits each visible cell once and a cell contributes at most one item — so a frame
queues at most `rows × cols` placeholder items per pane and the vector grows only for
cells that resolve. `paint.rs` skips the placeholder cell in the row walk, so neither
the glyph nor its diacritics reach the shaper. Tests:
`a_placeholder_grid_draws_one_slice_per_cell`,
`a_placeholder_grid_larger_than_its_box_draws_only_the_cells_inside`,
`a_placeholder_naming_an_unknown_image_draws_nothing`,
`a_placeholder_run_inherits_its_neighbours_diacritics`,
`a_placeholder_cell_and_its_diacritics_are_not_text`; observed RED for all five before
the change (the S7 pin against the old row walk: the placeholder glyph and its three
diacritics reached the shaper as one segment), and
`cargo test -p astraterm-terminal -p astraterm-renderer -p astraterm` is green.

**L7** (review of `0f6cc64`, two CRITICAL findings, one bounded correction): the per-cell
resolution scanned every virtual placement, so a client could make the compose cost
O(cells × placements) per frame; it is now an index built once per pass, and the sentence
in the changelog says that instead of promising a bound the code did not have. The other
finding was a real drop: a row whose first cell carries only the row diacritic — the
encoding kitty's own example uses — resolved to nothing, because a missing column
diacritic demanded a left neighbour. A row starts a new run, so its first cell is column
0. Both pinned, both observed red before the fix.
