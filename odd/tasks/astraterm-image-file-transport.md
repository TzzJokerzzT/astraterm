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

## Tasks

| ID | Spec | Route | Commit |
|---|---|---|---|
| T1 | S2, S3 | inline, this policy | — |
| T2 | S1, S4, P1-P6 | worker, decode + tests | — |
| T3 | S1, P5 | worker, accounting in `ui.rs` | — |
| T4 | S1 | end-to-end probe with snacks semantics | — |

## Log

**L1** (verbatim, user): "Soportar transporte por archivo (t=f)".

**L2** (evidence): `crates/terminal/src/image_decode.rs:938-942` — only `t=d` is
read; the comment already names `t=f`, `t=t` and `t=s` as deliberately refused.
`lua/snacks/image/image.lua:142-153` — local sessions send `t=f` + base64 path,
remote sessions (SSH detected) send `t=d` + pixel chunks.

**L3** (open design question): the media type is advisory (`f=`); the policy has to
decide whether the terminal trusts it or sniffs the bytes it read.
