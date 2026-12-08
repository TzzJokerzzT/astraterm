# Image file transport (`t=f`, `t=t`)

Feature: accept the kitty graphics *file* transports so a client that names a path
gets an image, without turning the terminal into a file reader.
Branch `feat/image-file-transport` (stacked on `feat/terminal-identity`).

## Specs

**S1.** The user reported, verbatim: "Ya probe SNACKS_WEZTERM pero la previsualización
no se ve". Diagnosis: `snacks.nvim` sends local images with `t=f` and the base64 of
the *path* (`lua/snacks/image/image.lua:144-151`), while `image_decode.rs:941-942`
rejects every transport that is not `t=d`. The user authorised: "Soportar
transporte por archivo (t=f)".

**S2.** The transport is accepted only under an explicit policy, because the bytes
name something on the filesystem that a program, not the user, chose. The policy
must state, at minimum: absolute paths only, regular files only, a size cap, a
media-type/extension allowlist, and no writes of any kind.

**S3.** `t=t` (a temporary file the client created) is accepted with the same
policy; `t=s` (shared memory) stays refused, because reading another process's
shared segment is a different risk than reading a path.

**S4.** A refused transport never draws and never crashes: it is counted in
`ScanOutput::dropped` and the stream continues.

## Policy P (authorised by the user, 2026-12-08)

The user accepted changing the written promise in `docs/SECURITY.md` and asked for
`t=f` and `t=t` under this policy. Every rule is a refusal path, not a warning.

**P1 Path.** The payload is the base64 of the path. Decode it, reject NUL bytes, reject
more than 4096 bytes, reject anything that is not an absolute path, reject any `..`
component. Open with `O_NOFOLLOW | O_RDONLY | O_CLOEXEC | O_NONBLOCK` so a symlink is
refused, then `fstat` the descriptor: only `S_IFREG` is accepted, so FIFOs, devices,
directories and sockets are refused without being read. `O_NONBLOCK` is part of the flag
set because a FIFO opened read-only without it blocks until a writer appears, which
would hang the UI thread; the type check still refuses it, and the flag only makes the
refusal immediate. Approved by the parent on 2026-12-08 with `Cargo.lock` added to the
worker's allowed surfaces, since the `libc` edge implies it.

**P1a Last component only.** `O_NOFOLLOW` is the kernel's flag and it governs the final
component. Intermediate directories are followed, because refusing them would break
setups where the temp dir itself is a link, and the file that is read is still the one
the program named after the policy checks. This is the kernel's own semantics, stated
here so nobody later reads P1 as a whole-path no-symlink guarantee.

**P2 Size.** `st_size` above [`MAX_IMAGE_BYTES`] is refused before reading, and the read
itself is bounded to `MAX_IMAGE_BYTES + 1` so a file that grows between `fstat` and
`read` is still refused. Nothing is ever written; the only filesystem mutation is the
`t=t` unlink in P4.

**P3 Type.** The `f=` media type is **advisory and ignored**: the bytes are sniffed and
the sniffed format must be one the decoder already accepts. A declared PNG that is not
one is refused, and a declared anything that sniffs as an accepted format is accepted.

**P4 `t=t` unlink.** After a successful read of a `t=t` payload, unlink the path only
when it resolves inside `std::env::temp_dir()` or `$XDG_RUNTIME_DIR`; ignore the result.
Outside those roots nothing is deleted. This follows the kitty spec's requirement that
the terminal remove the client's temporary file, without letting a payload delete an
arbitrary path.

**P5 Accounting.** Every refusal in P1-P3 increments the dropped counter. A decoder
error on any transport (including `t=d`) also increments it, closing the gap at
`crates/app/src/ui.rs:2801-2804` where decode errors were silently skipped.

**P6 `t=s`.** Still refused, unchanged, and still documented as refused: reading
another process's shared segment is a different exposure from reading a path the
program could already read.

**P7 Deadline.** The filesystem work of a file transport runs on a detached worker thread,
and the caller waits no longer than `FILE_TRANSPORT_DEADLINE` (100 ms). If the bytes are not
back by then, the transfer is refused as `DecodeError::Refused("file transport read did not
finish in time")`, counted, and the caller continues with the next message. At most 2
file-transport reads may be in flight at once, **process-wide**, because the resource is:
every session's messages are decoded on the same UI thread. A third is refused immediately
with its own static reason, before a worker exists. The path checks of P1 stay in the caller,
so a cheap refusal never spawns a thread.

**P7a The place travels with the worker.** The guard is moved into the worker closure and
released when that closure ends — after an answer, after a refusal, and by unwinding if it
panics. The caller deliberately does **not** release it on timeout: releasing there would
spawn a fresh worker on every deadline, and a program naming paths on a hung mount would
accumulate stuck threads for ever, which is the one thing the cap exists to prevent. So at
most two workers can ever be stuck, and a stuck mount disables file transports until it
answers. That is the correct degradation: the alternative is a process that answers every
later path by leaking another thread into a kernel that never returns.

## Rejected alternatives

**An `fstatfs` allowlist.** Reading only filesystems of known-local types cannot replace
P7: `open` itself blocks on a hung mount, before any descriptor exists to `fstatfs`, so the
check would never get a chance to refuse.

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S2, S3 | inline, this policy | — |
| T2 | S1, S4, P1-P6 | worker, decode + tests | — |
| T3 | S1, P5 | worker, accounting in `ui.rs` | — |
| T4 | S1 | end-to-end probe with snacks semantics | — |
| T5 | P7 | worker, deadline + in-flight cap in `image_decode.rs` | — |
| T6 | P1a, P3, P5, S3.4 | inline, documentation accuracy (L5) | — |

## Log

**L1** (verbatim, user): "Soportar transporte por archivo (t=f)".

**L2** (evidence): `crates/terminal/src/image_decode.rs:938-942` — only `t=d` is
read; the comment already names `t=f`, `t=t` and `t=s` as deliberately refused.
`lua/snacks/image/image.lua:142-153` — local sessions send `t=f` + base64 path,
remote sessions (SSH detected) send `t=d` + pixel chunks.

**L3** (open design question): the media type is advisory (`f=`); the policy has to
decide whether the terminal trusts it or sniffs the bytes it read.

**L4** (review R4-001): `read_transport_file` ran the `open`, the `fstat` and the read
inline on the UI thread (`crates/app/src/ui.rs:2801-2814`). `O_NONBLOCK` does not make a
regular file's `open` or `read` non-blocking, and the 8 MiB cap bounds bytes rather than
time, so a `t=f`/`t=t` path on an unresponsive network or FUSE mount stalled the event
loop: no input, no rendering. P7 is the answer.

**L5** (reference R5-001, documentation): an independent verifier probed the policy
against `1abd2c3` plus the uncommitted P7 work, found no bypass, and found four
places where the prose and two comments disagree with the code. (1) The missing P1a
caveat: `docs/SECURITY.md` said "so a symlink is refused instead of followed" and
`docs/TERMINAL_COMPATIBILITY.md` "opened without following a symlink", while
`O_NOFOLLOW` governs the final component only. (2) A chunked file transport was
grouped with the `Unsupported` refusals, but
`crates/terminal/src/image_decode.rs:535` returns
`Malformed("chunked kitty file transport")`. (3) "Any other format, `Unsupported`"
read as if it covered the file transports, where `f=` is advisory (P3): `f=999` with
real PNG bytes decodes, so the row now scopes that refusal to `t=d`. (4) The two
`dropped` comments in `crates/app/src/ui.rs` still described the counter as anchors
plus placements after P5 added decode errors. T6 makes exactly those four
corrections; the same pass states the `a=q` oracle in `docs/SECURITY.md`, since an
`a=q` carrying `t=f`/`t=t` runs the same read and `a=q` with `t=t` unlinks the
client's temporary file without drawing anything.

**L6** (native review closed, 2026-12-08): validator approved the trimmed correction
and `review.acknowledge-approved` burned the authority. The vendor refused the first,
full correction because it was 512 changed lines against a frozen budget of 200; the
trim kept the whole implementation and three of six P7 tests, and this commit restores
the trimmed-out half. Non-blocking findings the review left, all recorded here so they
are not lost:

R1-001 (CRITICAL, **refuted**): `t=t` could delete an arbitrary file under the temp
roots. The refuter showed the policy only unlinks the path it just read.

R3-001 (CRITICAL, **refuted**): `canonicalize` then `remove_file` could be raced to
delete a file that was not read.

R1-002 (WARNING, open): the path is opened before its type is checked, so a payload
can open a device node and trigger open-time side effects before `fstat` refuses it.
The fix is an `O_PATH` probe, `fstat`, then a reopen for reading; it is a code change
of its own.

R1-003 (WARNING, documented): `a=q` with `t=f`/`t=t` is an existence-and-decodability
oracle. Within P1-P4; `docs/SECURITY.md` now says so.

R3-002, R3-003 (WARNING, fixed by this commit): the docs overstated `O_NOFOLLOW` and
named the wrong error class for a chunked file transport. Both are the D1/D2 items of
the documentation pass restored here.

**L7** (T8, four review advisories closed): `docs/SECURITY.md` and `CHANGELOG.md` now
say the cap is process-wide and that the place travels with the worker (a timeout does
not give it back), the kitty row names `a_hung_reader_keeps_its_place_after_the_deadline`
instead of a test that no longer exists, and the accounting test gates its reader on an
`mpsc` channel instead of sleeping 300 ms, so it is deterministic (20 consecutive runs,
42 green each time). R1-002 stays open: the path is still opened before its type is
checked, so a device node can be opened once before `fstat` refuses it.
