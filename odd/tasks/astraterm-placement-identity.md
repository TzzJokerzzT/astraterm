# Kitty placement identity (`p=`)

Feature: give a placement an identity, so a client that re-places an image moves it
instead of stacking another copy, and a client that deletes one placement keeps the
pixels it will place again.
Branch `fix/kitty-placement-identity`, stacked on `feat/image-file-transport`.

## Specs

**S1.** The user reported, verbatim: "Luego de la implementación se pueden ver la
imagenes pero mira como se ven /tmp/astraterm-paste-525180-0-1796714111953100168.png y
si paso a otra imagen y vuelvo a la misma no se vuelve a mostrar en el snack de
neovim". In that screenshot the same image is drawn twice: correctly inside the focused
pane, and as a larger copy on top of the neighbouring pane.

**S2.** A placement is identified by the pair `(i=, p=)`. A second `a=p` carrying the
same pair **moves** that placement; it does not add another one. A placement without
`p=` keeps today's behaviour, where the terminal owns its identity.

**S3.** `a=d` with `d=i` and a `p=` removes only that placement of that image: the
pixels stay registered, so a later `a=p` with the same `i=` still draws. Without `p=`,
`d=i` still removes the image and its placements, as it does today.

**S4.** Nothing existing changes: `a=d` with `d=a`, the `d=i` without `p=`, eviction,
scrollback trimming, alternate-screen clearing and the resize pruning all keep their
current behaviour, and the dropped counter keeps counting what it counts now.

## What the client does, and why this is the right fix

`snacks.nvim` gives every placement an id and, when it hides one, sends
`a=d, d=i, i=<image>, p=<placement>` — the spec's "delete this one placement". Only when
its placement table is empty does it send `a=d, d=i, i=<image>` to drop the image. It
also marks the image as already sent (`image.lua:141 assert(not self.sent)`), so a later
re-place does **not** re-transmit pixels; it expects them to still be there.

AstraTerm today parses `p=` on a placement and throws it away
(`ui.rs:2176-2199` builds no placement id), appends every `a=p`
(`image.rs:972 self.images[index].placements.push(placement)`), and refuses the
placement-only delete selectors (`image_decode.rs:1265`). Hence the ghost and the image
that never comes back.

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S2 | worker: carry `p=` into `ImagePlacement`, replace on match | — |
| T2 | S3 | worker: `p=` in the delete selector | — |
| T3 | S1, S4 | worker: tests for move-not-stack, keep-pixels-on-placement-delete, and the unchanged paths | — |
| T4 | S3, S4 | worker: the placement delete requires an explicit `d=i`, and two-placement tests for the move and the delete | — |

## Log

**L1** (verbatim, user): "Luego de la implementación se pueden ver la imagenes pero mira
como se ven /tmp/astraterm-paste-525180-0-1796714111953100168.png y si paso a otra imagen
y vuelvo a la misma no se vuelve a mostrar en el snack de neovim".

**L2** (evidence, explorer map): `image.rs:731 pub anchor_line: i32`, `:785 StoredImage`
with `:800 placements: Vec<ImagePlacement>`; no placement id field. `ui.rs:1494` draws
every placement of every image of the session with no focus or window filter.
`ui.rs:2281-2287` clips to the pane grid only, so an anchor inside the grid draws over
whatever TUI window occupies those rows. `ui.rs:2967-2968` `d=a` clears pixels and
placements; `ui.rs:2977` `d=i` removes the registration, its placements and its bytes.

**L3** (evidence, client): `~/.local/share/nvim/lazy/snacks.nvim/lua/snacks/image/image.lua:185-208`
— `M:place` assigns `placement.id`, hides with `a=d, d=i, i=…, p=…`, and only drops the
image itself when no placement remains; `:141` asserts an image is sent at most once.

**L4** (note for T1): a placement id is per image, not global, so the key is the pair.
The composer builds the placement from the kitty hints (`ui.rs:2176-2199`); the delete
selector lives in `image_decode.rs:204-211` and its parser at `:1230-1270`.

**L5** (implemented, T1-T3): `ImagePlacement::placement_id: Option<u32>` carries kitty's
`p=`, threaded from `PlacementHints` by `placement_from_hints`; `ImageStore::place` replaces
in place the placement that names the same `p=` and pushes otherwise, so a sender that omits
it sees no change; the new `ImageStore::remove_placement` behind
`DeleteSelector::Placement { image_id, placement_id }` makes `a=d, d=i, i=…, p=…` drop one
placement and leave the image registered with its bytes, while `d=i` without `p=` and `d=a`
keep their meaning and every other selector stays `Unsupported`. Tests:
`re_placing_one_identity_moves_it_instead_of_stacking_another` and
`placements_with_different_identities_and_placements_without_one_coexist`
(`crates/terminal/src/image.rs`); `a_delete_of_one_placement_keeps_the_image_and_its_pixels`,
`a_delete_of_the_image_without_a_placement_id_still_releases_its_bytes` and
`a_delete_of_every_image_still_clears_identities_placements_and_bytes`
(`crates/app/src/ui.rs`). RED was observed on the first and the third before the two
behaviours landed. `cargo test -p astraterm-terminal -p astraterm`: 493 passed, 0 failed
(app bin 264, terminal lib 164, terminal integration 2 + 29 + 12 + 7 + 15 + 0). The
`ImagePlacement` literal in `crates/terminal/tests/image_scanner.rs:285` needed the new
field initializer and nothing else.

**L6** (implemented, T4): review findings R3-001 and R3-002 on `2f8d5df`. Only an
explicit `d=i` with a `p=` now narrows a delete to one placement, so `a=d,i=<id>,p=<p>`
keeps its baseline meaning of deleting the image with its bytes. RED before the change:
the new `a=d,i=5,p=3` row of `a_delete_without_a_selector_deletes_the_named_image_only`
(`image_decode.rs`, which pins `d=i`/`d=I` with a `p=` beside it) and the new no-`d=`
block of `a_delete_of_the_image_without_a_placement_id_still_releases_its_bytes`
(`ui.rs`). With
two placements of one image, `moving_or_removing_one_identity_leaves_its_sibling_where_it_was`
(`image.rs`) and `a_move_or_a_delete_of_one_identity_leaves_the_sibling_placement_alone`
(`ui.rs`) prove the move and the delete touch one identity and keep the bytes; both were
already green on `2f8d5df`. `docs/TERMINAL_COMPATIBILITY.md` already said the placement
delete is `d=i` with a `p=`, so it needed no edit. `cargo test -p astraterm-terminal -p
astraterm`: 497 passed, 0 failed.
