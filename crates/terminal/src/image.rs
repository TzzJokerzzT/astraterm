//! Sequence capture in front of the VT parser: an incremental scanner for kitty
//! graphics, iTerm2 `OSC 1337;File=`, sixel and the two notification OSCs, plus
//! the pure anchoring model for decoded images.
//!
//! Besides images, the scanner extracts terminal-level sequences the core drops:
//! `OSC 9` and `OSC 777;notify;` ask for a desktop notification, and
//! `alacritty_terminal` dispatches unknown OSC bodies to `unhandled`, which only
//! logs at debug level, with no hook for the embedder. Consuming them here is the
//! only way to see them. The module name still says "image" and is now too narrow:
//! renaming it is known debt, deliberately not paid in the same change as the
//! behaviour.
//!
//! `alacritty_terminal` 0.26 parses no image protocol at all, so a kitty
//! graphics APC, an iTerm2 `File=` payload or a sixel DCS currently reaches the
//! grid as literal junk. This module sits in front of the VT parser
//! ([`crate::engine::TerminalEngine::process`]), pulls those three sequences out
//! of the byte stream and hands everything else through untouched. Nothing here
//! draws anything (S5.1): the scanner produces raw payloads, and [`ImageStore`]
//! is the anchoring model the renderer slice will consume.
//!
//! Two rules drive the design:
//!
//! * **Passthrough is byte-identical** when the stream carries no image
//!   sequence, including when the stream is split across arbitrary chunk
//!   boundaries. PTY reads arrive in 32 KiB blocks (`crates/pty/src/lib.rs`), so
//!   one sequence routinely spans two or three chunks; the scanner remembers the
//!   sequence it is inside and nothing else.
//! * **Nothing is unbounded.** Image bytes come from untrusted processes (S5.2),
//!   so a single payload is capped at [`MAX_IMAGE_BYTES`] and an unterminated
//!   sequence is abandoned once it reaches [`MAX_PENDING_BYTES`], which is what
//!   keeps a malformed sequence from swallowing the text that follows it (S5.3).
//!
//! Those five are buffered in full. The `XTVERSION` query (`CSI > q`) is the one
//! other sequence the scanner answers, because the VT parser cannot: it is held
//! for the few bytes it takes to recognise it, replied to over the PTY and passed
//! on unchanged.
//! Every other escape sequence — any other CSI, any other OSC, any other APC or
//! DCS — is streamed through byte for byte as it arrives, so a `CSI ? u` or an
//! `OSC 8` hyperlink costs no allocation.

/// Largest image payload the scanner will hand to a decoder.
///
/// S5.2: image bytes come from untrusted processes, so a payload that claims
/// more than this is rejected instead of decoded.
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Largest number of bytes the scanner will hold for one unterminated sequence.
///
/// This is [`MAX_IMAGE_BYTES`] plus a small header allowance (the DCS parameters
/// and the APC/OSC introducer). Once a sequence reaches it the scanner abandons
/// it, counts it in [`ScanOutput::dropped`] and returns to the ground state, so
/// the text that follows is not swallowed.
pub const MAX_PENDING_BYTES: usize = MAX_IMAGE_BYTES + 8 * 1024;

/// Largest DCS header (parameters plus intermediates) the scanner buffers before
/// deciding that a DCS is not a sixel image. Real headers are a handful of bytes.
const MAX_HEADER_BYTES: usize = 64;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

const APC_INTRO: u8 = b'_';
const OSC_INTRO: u8 = b']';
const DCS_INTRO: u8 = b'P';
const CSI_INTRO: u8 = b'[';

/// `>` opens the XTVERSION parameter: the only CSI this scanner answers.
const XTVERSION_PARAM: u8 = b'>';
/// `q` closes it, so `CSI > q` asks for the terminal's name and version.
const XTVERSION_FINAL: u8 = b'q';
/// Longest parameter run held before the CSI is handed back to the VT parser.
const MAX_XTVERSION_PARAMS: usize = 8;
/// Version queries answered per call. A program cannot need more, and the bound
/// keeps a flood from growing the reply list without end.
const MAX_XTVERSION_REPLIES: usize = 8;

/// kitty graphics is the only APC body this scanner owns.
const KITTY_APC_BODY: u8 = b'G';

/// OSC bodies this scanner owns, identified by their introducer prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OscKind {
    /// `1337;File=` — iTerm2 inline image.
    Iterm2,
    /// `9;` — an OSC 9 notification, body only.
    Notify9,
    /// `777;notify;` — an rxvt-style notification, `title;body`.
    Notify777,
}

/// The OSC introducers the scanner buffers. No prefix is a prefix of another, so
/// `9;` can never shadow `1337;File=` or `777;notify;`.
const OSC_INTROS: [(&[u8], OscKind); 3] = [
    (b"1337;File=", OscKind::Iterm2),
    (b"9;", OscKind::Notify9),
    (b"777;notify;", OscKind::Notify777),
];

/// A DCS with the final byte `q` (and no intermediate) is sixel.
const SIXEL_FINAL: u8 = b'q';
/// `ESC \` closes an APC, a DCS and an OSC.
const ST_FINAL: u8 = b'\\';

/// The image protocol a captured sequence belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageProtocol {
    /// kitty graphics: `ESC _ G <payload> ESC \`.
    Kitty,
    /// iTerm2 inline image: `ESC ] 1337;File=<payload>` ended by BEL or `ESC \`.
    Iterm2,
    /// sixel: `ESC P <params> q <payload> ESC \`.
    Sixel,
}

impl ImageProtocol {
    /// Stable name, used by diagnostics and by the decoders in the next slice.
    pub fn name(self) -> &'static str {
        match self {
            ImageProtocol::Kitty => "kitty",
            ImageProtocol::Iterm2 => "iterm2",
            ImageProtocol::Sixel => "sixel",
        }
    }
}

/// One image sequence captured from the byte stream.
///
/// `payload` is the protocol body without its introducer and without the
/// terminator: what follows `G` for kitty, what follows `File=` for iTerm2, and
/// the sixel data that follows `q`. It is raw and untrusted; the decoders are a
/// later slice.
///
/// `offset` is the displacement of the sequence inside the passthrough the scanner
/// has produced since it was created — text of earlier calls included, so the
/// value says where the program drew in the stream and not where the read happened
/// to start (S11.2). It is therefore the same however the stream is cut into
/// chunks. The engine feeds the parser up to that point, samples the cursor there
/// and only then consumes the sequence (S11.3). A sequence's own bytes are never
/// copied to the passthrough, so the count of passthrough bytes produced before it
/// is exactly its displacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageMessage {
    pub protocol: ImageProtocol,
    pub payload: Vec<u8>,
    /// Bytes of `passthrough` produced by this scanner before the sequence.
    pub offset: usize,
}

impl ImageMessage {
    /// Payload length in bytes.
    pub fn bytes(&self) -> usize {
        self.payload.len()
    }

    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }
}

/// One notification sequence captured from the byte stream.
///
/// Both parts are raw and untrusted: the scanner only strips the introducer and
/// splits the title from the body. The application sanitizes the text before it
/// reaches the status bar or the notification daemon. OSC 9 carries a body only,
/// so `title` is `None` there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalNotification {
    pub title: Option<String>,
    pub body: String,
}

/// Result of one [`ImageScanner::scan`] call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanOutput {
    /// Bytes the caller must still hand to the VT parser, in order.
    pub passthrough: Vec<u8>,
    /// Image sequences completed during this call, in stream order.
    pub messages: Vec<ImageMessage>,
    /// Notification sequences completed during this call, in stream order.
    pub notifications: Vec<TerminalNotification>,
    /// Bytes owed to the program over the PTY, in stream order. The `XTVERSION`
    /// query is answered here; the query itself still reaches the parser unchanged.
    pub replies: Vec<Vec<u8>>,
    /// Sequences discarded during this call: over [`MAX_IMAGE_BYTES`],
    /// unterminated past [`MAX_PENDING_BYTES`], empty, or cancelled with
    /// `CAN`/`SUB`. Foreign sequences are never counted here, and a notification
    /// whose body is empty is ignored without being counted.
    pub dropped: usize,
}

/// The answer to `CSI > q`, in the `DCS >| name(version) ST` form xterm and kitty
/// use, so a client that already parses either of them reads this one too.
fn xtversion_reply() -> Vec<u8> {
    format!(
        "\x1bP>|{}({})\x1b\\",
        crate::PROGRAM_NAME,
        env!("CARGO_PKG_VERSION")
    )
    .into_bytes()
}

/// State of the incremental scan, persisted between calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// Between sequences; only `ESC` is interesting.
    #[default]
    Ground,
    /// Consumed `ESC`; the next byte decides whether a sequence we own starts.
    Escape,
    /// Consumed `ESC [`; holding the bytes while the CSI is still a candidate
    /// XTVERSION query.
    Csi,
    /// Consumed `ESC _`; the next byte decides between kitty and a foreign APC.
    Apc,
    /// Consumed `ESC ]`; buffering the `1337;File=` candidate.
    Osc,
    /// Consumed `ESC P`; buffering the DCS header looking for a sixel `q`.
    DcsHeader,
    /// A sequence we do not own, streamed through verbatim until its terminator.
    /// `osc` sequences also end on BEL.
    Foreign { osc: bool },
    /// Consumed `ESC _ G`; collecting a kitty payload.
    Kitty,
    /// Consumed `ESC ] 1337;File=`; collecting an iTerm2 payload.
    Iterm2,
    /// Consumed an OSC introducer this scanner owns; collecting its body.
    Notification(OscKind),
    /// Consumed the sixel `q`; collecting sixel data.
    Sixel,
}

/// Incremental sequence scanner for the image and notification protocols.
///
/// Feed the bytes in whatever pieces they arrive and keep the scanner alive for
/// the lifetime of the stream; it remembers partial sequences across calls.
#[derive(Clone, Debug, Default)]
pub struct ImageScanner {
    state: State,
    /// Payload of the image sequence being collected, bounded by
    /// [`MAX_PENDING_BYTES`].
    payload: Vec<u8>,
    /// Bounded small buffer: the `1337;File=` candidate prefix or the DCS header.
    /// Flushed into the passthrough as soon as the sequence is not an image.
    scratch: Vec<u8>,
    /// The current DCS header carried an intermediate byte, which rules out
    /// sixel (`$q` is DECRQSS, not an image).
    saw_intermediate: bool,
    /// The previous byte was `ESC` inside a sequence, so the next one may close it
    /// with `ESC \`. Kept across calls because a chunk can end right there.
    esc_pending: bool,
    /// Discards accumulated during the current call.
    dropped: usize,
    /// Bytes of `passthrough` this scanner has produced since it was created, which
    /// is the base every [`ImageMessage::offset`] is measured against. Kept here so
    /// the displacement is a property of the stream and not of the chunking: a
    /// sequence that completes in the second call still reports the bytes the first
    /// one flushed before it.
    emitted: usize,
}

impl ImageScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans one chunk, returning everything the VT parser still has to see plus
    /// the image sequences captured in it.
    pub fn scan(&mut self, bytes: &[u8]) -> ScanOutput {
        let mut out = ScanOutput::default();
        self.dropped = 0;
        let mut pos = 0;
        while pos < bytes.len() {
            pos = match self.state {
                State::Ground => self.step_ground(bytes, pos, &mut out),
                State::Escape => self.step_escape(bytes, pos, &mut out),
                State::Csi => self.step_csi(bytes, pos, &mut out),
                State::Apc => self.step_apc(bytes, pos, &mut out),
                State::Osc => self.step_osc(bytes, pos, &mut out),
                State::DcsHeader => self.step_dcs_header(bytes, pos, &mut out),
                State::Foreign { osc } => self.step_foreign(bytes, pos, osc, &mut out),
                State::Kitty | State::Iterm2 | State::Sixel | State::Notification(_) => {
                    self.step_payload(bytes, pos, &mut out)
                }
            };
        }
        out.dropped = self.dropped;
        self.emitted += out.passthrough.len();
        out
    }

    /// Bytes currently held for an unterminated sequence, for tests and
    /// diagnostics. Never exceeds [`MAX_PENDING_BYTES`] plus the bounded scratch
    /// buffers.
    pub fn pending_bytes(&self) -> usize {
        self.payload.len() + self.scratch.len()
    }

    // --- State handlers ------------------------------------------------------

    fn step_ground(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        match bytes[pos..].iter().position(|&b| b == ESC) {
            Some(offset) => {
                out.passthrough.extend_from_slice(&bytes[pos..pos + offset]);
                self.state = State::Escape;
                pos + offset + 1
            }
            None => {
                out.passthrough.extend_from_slice(&bytes[pos..]);
                bytes.len()
            }
        }
    }

    /// The `ESC` has been consumed but not emitted: it may open a sequence we own.
    fn step_escape(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        let byte = bytes[pos];
        match byte {
            APC_INTRO => self.state = State::Apc,
            OSC_INTRO => {
                self.scratch.clear();
                self.state = State::Osc;
            }
            DCS_INTRO => {
                self.scratch.clear();
                self.saw_intermediate = false;
                self.state = State::DcsHeader;
            }
            CSI_INTRO => {
                self.scratch.clear();
                self.scratch.extend_from_slice(&[ESC, CSI_INTRO]);
                self.state = State::Csi;
            }
            // `ESC ESC`: the first one is a printed escape, the second may still
            // open a sequence we own.
            ESC => out.passthrough.push(ESC),
            _ => {
                out.passthrough.extend_from_slice(&[ESC, byte]);
                self.state = State::Ground;
            }
        }
        pos + 1
    }

    /// The `ESC [` has been consumed but not emitted: it may open the XTVERSION
    /// query, which is the one CSI this scanner answers.
    ///
    /// The bytes held so far are only ever *delayed*. Anything that turns out not to
    /// be the query is handed to the parser in stream order and unmodified, and the
    /// byte that ruled it out is read again from the ground state, so a foreign CSI
    /// arrives exactly as the program wrote it.
    fn step_csi(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        let byte = bytes[pos];
        // `ESC [ >` is what makes a `q` here the version query; without it `CSI q`
        // is a foreign sequence (DECSCUSR and friends).
        if byte == XTVERSION_FINAL && self.scratch.len() > 2 {
            // Answer the query without hiding it: the parser receives these exact
            // bytes and ignores them, so a pending `ESC [` stays abortable.
            out.passthrough.append(&mut self.scratch);
            out.passthrough.push(byte);
            if out.replies.len() < MAX_XTVERSION_REPLIES {
                out.replies.push(xtversion_reply());
            }
            self.scratch.clear();
            self.state = State::Ground;
            return pos + 1;
        }
        let candidate = if self.scratch.len() == 2 {
            byte == XTVERSION_PARAM
        } else {
            byte.is_ascii_digit() && self.scratch.len() <= 2 + MAX_XTVERSION_PARAMS
        };
        if candidate {
            self.scratch.push(byte);
            return pos + 1;
        }
        out.passthrough.append(&mut self.scratch);
        self.state = State::Ground;
        pos
    }

    fn step_apc(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        if bytes[pos] == KITTY_APC_BODY {
            self.begin_payload(State::Kitty);
            pos + 1
        } else {
            // A foreign APC: emit what we held back and stream the rest.
            out.passthrough.extend_from_slice(&[ESC, APC_INTRO]);
            self.state = State::Foreign { osc: false };
            pos
        }
    }

    fn step_osc(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        self.scratch.push(bytes[pos]);
        if let Some((_, kind)) = OSC_INTROS
            .iter()
            .find(|(prefix, _)| *prefix == self.scratch.as_slice())
        {
            let state = match kind {
                OscKind::Iterm2 => State::Iterm2,
                kind => State::Notification(*kind),
            };
            self.begin_payload(state);
        } else if !OSC_INTROS
            .iter()
            .any(|(prefix, _)| prefix.starts_with(&self.scratch))
        {
            // Neither an inline image nor a notification: flush the `ESC ]` and
            // the candidate prefix and stream the rest through verbatim.
            out.passthrough.extend_from_slice(&[ESC, OSC_INTRO]);
            out.passthrough.append(&mut self.scratch);
            // The byte that ruled the prefix out may have been the terminator
            // itself: `ESC ] 9 BEL` is a foreign OSC that is already over, and
            // `ESC ] 9 ESC \` opens its own ST. Waiting for another terminator
            // would hide every sequence that follows.
            self.state = match bytes[pos] {
                BEL | CAN | SUB => State::Ground,
                ESC => {
                    self.esc_pending = true;
                    State::Foreign { osc: true }
                }
                _ => State::Foreign { osc: true },
            };
        }
        pos + 1
    }

    fn step_dcs_header(&mut self, bytes: &[u8], pos: usize, out: &mut ScanOutput) -> usize {
        let byte = bytes[pos];
        match byte {
            // Parameter (0x30..=0x3f) and intermediate (0x20..=0x2f) bytes keep
            // the header going.
            0x20..=0x3f => {
                if byte <= 0x2f {
                    self.saw_intermediate = true;
                }
                self.scratch.push(byte);
                if self.scratch.len() > MAX_HEADER_BYTES {
                    self.flush_foreign_dcs(out);
                }
                pos + 1
            }
            // The final byte decides: only a bare `q` is sixel.
            SIXEL_FINAL if !self.saw_intermediate => {
                self.begin_payload(State::Sixel);
                pos + 1
            }
            0x40..=0x7e => {
                self.flush_foreign_dcs(out);
                out.passthrough.push(byte);
                self.state = State::Ground;
                pos + 1
            }
            // Anything else is a malformed DCS: pass the bytes on and resync.
            _ => {
                out.passthrough.extend_from_slice(&[ESC, DCS_INTRO]);
                out.passthrough.append(&mut self.scratch);
                out.passthrough.push(byte);
                self.state = State::Ground;
                pos + 1
            }
        }
    }

    fn step_foreign(&mut self, bytes: &[u8], pos: usize, osc: bool, out: &mut ScanOutput) -> usize {
        let mut index = pos;
        while index < bytes.len() {
            let byte = bytes[index];
            index += 1;
            out.passthrough.push(byte);

            if self.esc_pending {
                self.esc_pending = byte == ESC;
                if byte == ST_FINAL {
                    self.state = State::Ground;
                    return index;
                }
                continue;
            }
            match byte {
                ESC => self.esc_pending = true,
                CAN | SUB => {
                    self.state = State::Ground;
                    return index;
                }
                BEL if osc => {
                    self.state = State::Ground;
                    return index;
                }
                _ => {}
            }
        }
        index
    }

    fn step_payload(&mut self, bytes: &[u8], mut pos: usize, out: &mut ScanOutput) -> usize {
        let bel_terminates = matches!(self.state, State::Iterm2 | State::Notification(_));
        while pos < bytes.len() {
            // Copy the run of plain payload bytes in one go; only the delimiters
            // need byte-wise attention.
            if !self.esc_pending {
                let stop = next_delimiter(&bytes[pos..], bel_terminates);
                if stop > 0 {
                    let accepted = self.append_payload(&bytes[pos..pos + stop]);
                    if accepted < stop {
                        // Abandoned at the hold bound. The bytes that did not fit
                        // are not payload any more: they are re-scanned from the
                        // ground state, so the text after an unterminated
                        // sequence still comes out (S5.3). Swallowing them until
                        // the next chunk would make the visible output depend on
                        // where the reads happened to be cut.
                        return pos + accepted;
                    }
                    pos += stop;
                }
                if pos >= bytes.len() {
                    return pos;
                }
            }

            let byte = bytes[pos];
            pos += 1;
            if self.esc_pending {
                self.esc_pending = false;
                if byte == ST_FINAL {
                    self.finish_payload(out);
                    return pos;
                }
                // A stray `ESC` inside the payload is data, and does not end the
                // sequence, so nothing after it is swallowed.
                if self.append_payload(&[ESC]) == 0 {
                    // Abandoned here: `ESC` is dropped with the payload and the
                    // byte after it is re-scanned as ground, never swallowed.
                    return pos - 1;
                }
                if byte == ESC {
                    self.esc_pending = true;
                    continue;
                }
            } else if byte == ESC {
                self.esc_pending = true;
                continue;
            } else if bel_terminates && byte == BEL {
                self.finish_payload(out);
                return pos;
            } else if byte == CAN || byte == SUB {
                self.abort_payload();
                return pos;
            }
            if self.append_payload(&[byte]) == 0 {
                // Same as above: the byte that overflowed the hold bound is
                // re-scanned instead of being dropped with the sequence.
                return pos - 1;
            }
        }
        pos
    }

    // --- Sequence bookkeeping ------------------------------------------------

    fn begin_payload(&mut self, state: State) {
        self.payload.clear();
        self.scratch.clear();
        self.esc_pending = false;
        self.state = state;
    }

    /// Emits `ESC P` plus the buffered header and streams the rest of the DCS
    /// through, because it is not a sixel image.
    fn flush_foreign_dcs(&mut self, out: &mut ScanOutput) {
        out.passthrough.extend_from_slice(&[ESC, DCS_INTRO]);
        out.passthrough.append(&mut self.scratch);
        self.state = State::Foreign { osc: false };
    }

    /// Adds payload bytes, accepting only as many as fit under the hold bound.
    ///
    /// Returns how many bytes were accepted. A short count means the sequence
    /// reached [`MAX_PENDING_BYTES`]: it is abandoned and counted, and the caller
    /// must rescan the rejected bytes from the ground state, so the text that
    /// follows an unterminated sequence still reaches the parser (S5.3).
    fn append_payload(&mut self, bytes: &[u8]) -> usize {
        let room = MAX_PENDING_BYTES.saturating_sub(self.payload.len());
        let accepted = room.min(bytes.len());
        self.payload.extend_from_slice(&bytes[..accepted]);
        if accepted < bytes.len() {
            self.abort_payload();
        }
        accepted
    }

    fn abort_payload(&mut self) {
        self.dropped += 1;
        self.payload = Vec::new();
        self.esc_pending = false;
        self.state = State::Ground;
    }

    fn finish_payload(&mut self, out: &mut ScanOutput) {
        let protocol = match self.state {
            State::Kitty => Some(ImageProtocol::Kitty),
            State::Iterm2 => Some(ImageProtocol::Iterm2),
            State::Sixel => Some(ImageProtocol::Sixel),
            _ => None,
        };
        let notification = match self.state {
            State::Notification(kind) => Some(kind),
            _ => None,
        };
        let payload = std::mem::take(&mut self.payload);
        self.esc_pending = false;
        self.state = State::Ground;
        if let Some(kind) = notification {
            if payload.len() > MAX_IMAGE_BYTES {
                self.dropped += 1;
                return;
            }
            if let Some(notification) = notification_from(kind, &payload) {
                out.notifications.push(notification);
            }
            return;
        }
        let Some(protocol) = protocol else {
            return;
        };
        // A body over the accepted maximum, or an empty one, is malformed: it is
        // discarded and counted rather than handed to a decoder (S5.3).
        if payload.is_empty() || payload.len() > MAX_IMAGE_BYTES {
            self.dropped += 1;
            return;
        }
        out.messages.push(ImageMessage {
            protocol,
            payload,
            // Text already handed to the parser in earlier calls plus the text this
            // call flushed before the sequence (S11.2).
            offset: self.emitted + out.passthrough.len(),
        });
    }
}

/// Splits a captured notification body into its title and text.
///
/// The payload is lossily decoded so a mangled UTF-8 run cannot drop the whole
/// notification; the application sanitizes the text before use. A body that is
/// empty once trimmed carries nothing to say, so it is ignored rather than
/// reported: `OSC 9;` alone is not a notification.
fn notification_from(kind: OscKind, payload: &[u8]) -> Option<TerminalNotification> {
    let text = String::from_utf8_lossy(payload);
    let (title, body) = match kind {
        OscKind::Notify9 => {
            let body = text.as_ref();
            if is_progress_report(body) {
                return None;
            }
            (None, body)
        }
        OscKind::Notify777 => {
            let (title, body) = text.split_once(';')?;
            (Some(title), body)
        }
        OscKind::Iterm2 => return None,
    };
    let body = body.trim().to_owned();
    if body.is_empty() {
        return None;
    }
    let title = title
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());
    Some(TerminalNotification { title, body })
}

/// Whether an `OSC 9` body is a progress report rather than a message.
///
/// ConEmu and Windows Terminal report progress as `OSC 9 ; 4 ; state ; percent`,
/// sharing the introducer with notifications but carrying no message. Treating it
/// as one would raise a desktop notification on every progress tick.
fn is_progress_report(body: &str) -> bool {
    let mut fields = body.split(';');
    let (Some("4"), Some(state), Some(percent), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    state.parse::<u8>().is_ok() && (percent.is_empty() || percent.parse::<u32>().is_ok())
}

/// Offset of the first byte that needs byte-wise handling inside a payload.
fn next_delimiter(bytes: &[u8], bel_terminates: bool) -> usize {
    bytes
        .iter()
        .position(|&byte| {
            byte == ESC || byte == CAN || byte == SUB || (bel_terminates && byte == BEL)
        })
        .unwrap_or(bytes.len())
}

// --- Anchoring model ---------------------------------------------------------

/// The part of an image a placement draws, in image pixels (S9.5).
///
/// Kitty spells it with lowercase `x`, `y`, `w` and `h`, which name a rectangle of
/// the decoded picture and not an offset in the grid: that is what capital `X`/`Y`
/// are for, and the two used to be swapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceRect {
    /// First column of the image the placement shows.
    pub x: u32,
    /// First row of the image the placement shows.
    pub y: u32,
    /// `w=`: pixels of the image to show, `None` for the rest of the row.
    pub width: Option<u32>,
    /// `h=`: pixels of the image to show, `None` for the rest of the column.
    pub height: Option<u32>,
}

/// Where a decoded image sits in the buffer.
///
/// Pure data: the renderer slice turns `anchor_line` plus the column grid into
/// texture coordinates. `anchor_line` is a buffer line, so it survives scrolling;
/// `remove_before` and `retain_anchored` are how the store follows the grid life
/// cycle. The bytes it costs belong to the image ([`StoredImage::bytes`]), never to
/// the placement that draws it (S3.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImagePlacement {
    pub protocol: ImageProtocol,
    /// Buffer line the image is anchored to (the cursor line when it arrived).
    pub anchor_line: i32,
    /// Column of the anchor, in cells.
    pub column: u16,
    /// Width of the cell box the image is drawn in, in cells.
    ///
    /// Kitty's `c=` when the sender named one, otherwise the width the pixels imply
    /// (`ceil(px / cell)`), which is the only case that existed before `c=` (S4.1).
    /// When only `r=` was named, this follows the image's aspect ratio instead
    /// (S9.4).
    pub cols: u16,
    /// Height of the cell box the image is drawn in, in cells.
    ///
    /// Kitty's `r=` when the sender named one, otherwise deduced from the image's
    /// aspect ratio when only `c=` was named, or the height the pixels imply when the
    /// sender named neither (S4.1, S9.4).
    pub rows: u16,
    /// Which part of the decoded image the placement shows, from kitty's lowercase
    /// `x=`, `y=`, `w=` and `h=` (S9.5).
    ///
    /// The texture coordinates come from here and from nothing else; the cell box
    /// only decides where the result lands.
    pub source: SourceRect,
    /// Pixel offset of the drawing inside the anchor cell, from kitty's capital `X=`
    /// and `Y=`.
    ///
    /// It moves the drawn rectangle and never the source window, so it slides the
    /// picture inside its cell instead of starting it further into the image (S9.5).
    /// Zero for every placement that names neither.
    pub origin: (u32, u32),
    /// Whether the sender named a cell box with `c=`/`r=`.
    ///
    /// A named box is a scale target: the image is fitted into it and centred, which
    /// is what the protocol asks for (S9.4). The automatic box is not: it is the size
    /// the placement always had, and it stretches the image to whole cells exactly as
    /// it did before `c=`/`r=` were read, which is the compatibility guarantee of
    /// S9.7.
    pub scaled: bool,
    /// Layer of the placement, from kitty's `z=`.
    ///
    /// `0` (and the `z` no sender sent) is the layer under the text, which is where
    /// every image was drawn before `z` existed; a positive value lifts the image
    /// over the glyphs and a negative one keeps it under them, further back the more
    /// negative it is (S4.5).
    pub z: i32,
    /// Identity of the placement among the ones drawing its image, from kitty's
    /// `p=` (S2).
    ///
    /// Kitty keys a placement on the pair `(i=, p=)`: the image id names which
    /// pixels, this names which of its placements, so a sender that places the same
    /// pair again is asking for that placement to move rather than for a second copy
    /// of the picture. `None` is the sender that never named one, and then the
    /// terminal owns the identity — every placement it is sent is its own, which is
    /// the behaviour that existed before `p=` was read (S4).
    pub placement_id: Option<u32>,
}

/// A kitty `U=1` placement: the prototype a run of Unicode placeholder cells
/// refers to (S5).
///
/// It has no anchor and draws nothing, which is why it is a type of its own and not
/// an [`ImagePlacement`]: everything that draws iterates the anchored placements, so
/// a record kept here cannot reach a drawing pass, and a stream of `U=1` sequences
/// leaves the screen alone by construction rather than through a branch every
/// drawing loop would have to remember.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualPlacement {
    /// `i=`: the image whose placeholder cells refer to this placement.
    pub image_id: u32,
    /// `p=`: which of that image's virtual placements the cells' underline colour
    /// selects, `None` when the sender named none.
    pub placement_id: Option<u32>,
    /// `c=`: the cell box width the sender asked for, `None` when absent or `0`.
    pub columns: Option<u32>,
    /// `r=`: the cell box height the sender asked for, `None` when absent or `0`.
    pub rows: Option<u32>,
}

/// One image registered with the store: its identity, the decoded bytes it
/// accounts for, and every placement that draws it.
///
/// `bytes` is counted once per image (S3.7) and `placements` is in arrival order
/// (S3.10). `placements` may be empty: an image a sender transmitted with `a=t` is
/// registered but draws nowhere until an `a=p` places it, and it stays registered
/// until a delete or the budget removes it (S9.1, S9.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredImage {
    /// Registration order key: unique per registration and never reused.
    ///
    /// The caller that holds the pixels pairs them with the registry by this key, so
    /// it survives an eviction that removed an entry in the middle rather than at the
    /// front — which is what preferring unplaced images for eviction can do (S9.3).
    pub serial: u64,
    /// The kitty `i=` the image arrived under, or `None` when the protocol gave it
    /// no identity (iTerm2 and sixel). It is the key a later `a=p` placement, an
    /// `a=T` replacement or an `a=d` deletion names.
    pub image_id: Option<u32>,
    /// Decoded bytes this image accounts for against the store budget.
    pub bytes: usize,
    /// Every placement that draws it, oldest first. Empty for an image that was
    /// registered without being drawn.
    pub placements: Vec<ImagePlacement>,
}

/// Largest number of images one [`ImageStore`] registers at once.
///
/// The byte budget alone cannot bound the registry: the struct that holds a 1x1
/// image costs far more than the four bytes of its pixels, so a program that sent
/// tiny images could register millions of them inside a budget that claims to
/// bound memory. A count is the only thing that binds the count (S3.5).
///
/// 256 images is far past what any real program places at once and still leaves
/// the 64 MiB budget as the bound that bites first for normal-size images.
pub const MAX_IMAGES: usize = 256;

/// Largest number of virtual placements one [`ImageStore`] records at once.
///
/// A virtual placement costs a few bytes rather than a picture, but it still comes
/// from the program, so the count is bounded the way the registry is and the oldest
/// goes first. No client needs more than one per image in practice.
pub const MAX_VIRTUAL_PLACEMENTS: usize = 256;

/// Registered images with a byte budget and oldest-first eviction.
///
/// Decoded images are the largest untrusted allocation in the process (S5.2), so
/// the store keeps a hard budget: images are evicted until a new one fits. An image
/// larger than the whole budget never fits, so it is refused instead of flushing
/// everything else. An image that draws nothing is evicted first (S9.3), because it
/// is the one worth least to the person looking at the screen; when every image is
/// drawn, the oldest goes first, as it always did.
#[derive(Clone, Debug)]
pub struct ImageStore {
    /// Registered images, oldest first. `placements` may be empty for an image that
    /// was transmitted without being drawn (S9.2).
    images: Vec<StoredImage>,
    bytes: usize,
    budget: usize,
    /// Virtual placements (`U=1`), oldest first. Kept apart from
    /// [`StoredImage::placements`] because they have no anchor and draw nothing
    /// (S5).
    virtual_placements: Vec<VirtualPlacement>,
    /// Next registration key, handed out by [`ImageStore::insert`] and
    /// [`ImageStore::store`] and never reused.
    next_serial: u64,
}

impl ImageStore {
    pub fn new(budget: usize) -> Self {
        Self {
            images: Vec::new(),
            bytes: 0,
            budget,
            virtual_placements: Vec::new(),
            next_serial: 0,
        }
    }

    /// Byte budget for the images held.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Bytes currently accounted for.
    pub fn total_bytes(&self) -> usize {
        self.bytes
    }

    /// Number of registered images, not of placements.
    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Registered images, oldest first.
    pub fn images(&self) -> &[StoredImage] {
        &self.images
    }

    /// Registers an image with its first placement, making room for it.
    ///
    /// `bytes` is the cost of the image, counted once however many placements it
    /// ends up with (S3.7). Returns `false` when the image alone exceeds the
    /// budget; the store is then left untouched.
    pub fn insert(
        &mut self,
        image_id: Option<u32>,
        bytes: usize,
        placement: ImagePlacement,
    ) -> bool {
        if bytes > self.budget {
            return false;
        }
        self.push(image_id, bytes, vec![placement]);
        true
    }

    /// Registers an image without a placement, for a kitty `a=t` transfer (S9.1).
    ///
    /// The image draws nowhere yet: an `a=p` that names its `i=` adds the placement,
    /// and until then it costs budget but no anchor. It is kept until a delete or the
    /// budget removes it; the rules that follow the grid cannot lose it, because it
    /// has no anchor to lose (S9.2). `bytes` is the cost of the image, counted once
    /// however many placements it ends up with (S3.7).
    ///
    /// Returns `false` when the image alone exceeds the budget; the store is then
    /// left untouched. An `image_id` the registry already holds is a data update and
    /// keeps its placements, exactly like [`ImageStore::replace`].
    pub fn store(&mut self, image_id: Option<u32>, bytes: usize) -> bool {
        if let Some(id) = image_id
            && self.position(id).is_some()
        {
            return self.replace(id, bytes);
        }
        if bytes > self.budget {
            return false;
        }
        self.push(image_id, bytes, Vec::new());
        true
    }

    /// Appends one registration and makes room for it.
    fn push(&mut self, image_id: Option<u32>, bytes: usize, placements: Vec<ImagePlacement>) {
        let serial = self.next_serial;
        self.next_serial += 1;
        self.images.push(StoredImage {
            serial,
            image_id,
            bytes,
            placements,
        });
        self.bytes += bytes;
        self.evict();
    }

    /// Drops images until the registry is inside both bounds.
    ///
    /// S9.3: an image that draws nothing is evicted before any image that does. It is
    /// the one the user cannot see, so it is worth less than the oldest picture on
    /// screen; among equals the oldest goes first, which is the rule that existed
    /// before unplaced images did.
    fn evict(&mut self) {
        while self.bytes > self.budget || self.images.len() > MAX_IMAGES {
            let victim = self
                .images
                .iter()
                .position(|image| image.placements.is_empty())
                .unwrap_or(0);
            let evicted = self.images.remove(victim);
            self.bytes -= evicted.bytes;
            // S5: a virtual placement is only the prototype of the placeholder
            // cells that would read the evicted pixels, so it goes with them. A
            // record left behind would advertise a grid nothing can draw, and an
            // image that later reuses the id would inherit it.
            if let Some(image_id) = evicted.image_id {
                self.forget_virtual_placements(image_id);
            }
        }
    }

    /// Changes the bytes of the image `image_id` names, for an `a=T` that
    /// retransmits it (S3.3).
    ///
    /// The placements do not move. When the new size makes the total exceed the
    /// budget, images are evicted exactly as on [`ImageStore::insert`].
    /// Returns `false` when no image carries that id, or when the bytes alone
    /// exceed the budget; the store is then left untouched.
    pub fn replace(&mut self, image_id: u32, bytes: usize) -> bool {
        if bytes > self.budget {
            return false;
        }
        let Some(index) = self.position(image_id) else {
            return false;
        };
        let previous = self.images[index].bytes;
        self.images[index].bytes = bytes;
        self.bytes = self.bytes - previous + bytes;
        self.evict();
        true
    }

    /// Records the virtual placement a kitty `U=1` names (S5), returning whether the
    /// image it belongs to is registered.
    ///
    /// The record is kept apart from the anchored placements, so nothing that draws
    /// can see it: [`ImageStore::images`] hands out `StoredImage::placements`, and
    /// this never joins them. A second `U=1` naming the same `(i=, p=)` is that
    /// virtual placement asked for again — it replaces the first instead of stacking
    /// a copy beside it, the rule [`ImageStore::place`] applies to an anchored one.
    /// A sender that omits `p=` gets one virtual placement per image, because
    /// without an id nothing could select between two of them.
    ///
    /// It costs no budget: the bytes belong to the image, which is already counted
    /// (S3.7).
    pub fn place_virtual(&mut self, placement: VirtualPlacement) -> bool {
        if self.position(placement.image_id).is_none() {
            return false;
        }
        let existing = self.virtual_placements.iter_mut().find(|existing| {
            existing.image_id == placement.image_id
                && existing.placement_id == placement.placement_id
        });
        match existing {
            Some(existing) => *existing = placement,
            None => {
                // The count comes from the program like the registry does, so it is
                // bounded the same way: the oldest record goes first.
                if self.virtual_placements.len() >= MAX_VIRTUAL_PLACEMENTS {
                    self.virtual_placements.remove(0);
                }
                self.virtual_placements.push(placement);
            }
        }
        true
    }

    /// Virtual placements recorded so far, oldest first (S5).
    pub fn virtual_placements(&self) -> &[VirtualPlacement] {
        &self.virtual_placements
    }

    /// Drops every virtual placement of `image_id` (S9).
    fn forget_virtual_placements(&mut self, image_id: u32) {
        self.virtual_placements
            .retain(|placement| placement.image_id != image_id);
    }

    /// Drops every anchored placement of `image_id` and returns how many it removed
    /// (S5, S9).
    ///
    /// A kitty `a=p,U=1` says the cells that name the image draw it from now on, so an
    /// anchor of the same image is not a second layer of the picture but the same
    /// picture asked for twice: kept, it would show the image at two scales, one over
    /// the other. Only the anchoring goes — the image keeps its bytes, its registration
    /// and its virtual placements, and every other image keeps all of its placements.
    /// An id the registry does not hold removes nothing.
    pub fn forget_anchored_placements(&mut self, image_id: u32) -> usize {
        let Some(index) = self.position(image_id) else {
            return 0;
        };
        let placements = &mut self.images[index].placements;
        let removed = placements.len();
        placements.clear();
        removed
    }

    /// Drops every virtual placement and keeps the registered images (S9).
    ///
    /// This is the session policy — `terminal.images` was turned off — and not one of
    /// kitty's selectors: `d=a` clears the registry and leaves the virtual placements
    /// standing, while turning the feature off forgets everything the program asked
    /// for.
    pub fn clear_virtual_placements(&mut self) {
        self.virtual_placements.clear();
    }

    /// Adds a placement to the image `image_id` names, for `a=p` (S3.2).
    ///
    /// The bytes are already counted for the image, so another placement costs no
    /// budget (S3.7). Returns `false` when the registry holds no such image;
    /// nothing changes then (S3.4).
    ///
    /// A placement that names the `p=` one already carries is that same placement
    /// asked for again: kitty keys a placement on the pair `(i=, p=)`, so the second
    /// `a=p` **moves** it and never stacks a copy of the picture beside it (S2).
    /// Without a `p=` on either side the terminal owns the identity, and every
    /// placement a sender omits it from is its own, exactly as before (S4).
    pub fn place(&mut self, image_id: u32, placement: ImagePlacement) -> bool {
        let Some(index) = self.position(image_id) else {
            return false;
        };
        let placements = &mut self.images[index].placements;
        match placement.placement_id {
            Some(placement_id) => {
                let existing = placements
                    .iter_mut()
                    .find(|existing| existing.placement_id == Some(placement_id));
                match existing {
                    // Replaced in place, so the order the placements arrived in is
                    // the order they keep drawing in (S3.10).
                    Some(existing) => *existing = placement,
                    None => placements.push(placement),
                }
            }
            None => placements.push(placement),
        }
        true
    }

    /// Drops the one placement of the image `image_id` that `placement_id` names,
    /// and returns how many it removed: `1`, or `0` when either is not registered
    /// (S3).
    ///
    /// Kitty's `a=d` with `d=i` and a `p=` names one placement, never the picture
    /// behind it, so the image keeps its bytes and a later `a=p` draws them again
    /// without the sender transmitting anything: that is what a client that marks an
    /// image as already sent relies on. The image therefore survives even when this
    /// removes its last placement — the opposite of [`ImageStore::retain_anchored`],
    /// whose image lost the anchor that made it worth keeping. An image left drawing
    /// nowhere is not lost by it either: it stays until a delete or the budget
    /// removes it, and it is the first thing eviction takes (S9.2, S9.3).
    pub fn remove_placement(&mut self, image_id: u32, placement_id: u32) -> usize {
        // S9: a virtual placement is one of that image's placements too, so a `d=i`
        // with a `p=` removes the one it names. It drew nothing, so the returned
        // count — what the session stopped drawing — does not move for it.
        self.virtual_placements.retain(|placement| {
            placement.image_id != image_id || placement.placement_id != Some(placement_id)
        });
        let Some(index) = self.position(image_id) else {
            return 0;
        };
        let placements = &mut self.images[index].placements;
        let before = placements.len();
        placements.retain(|placement| placement.placement_id != Some(placement_id));
        before - placements.len()
    }

    /// Drops the image `image_id` names and returns how many placements went with
    /// it, or `0` when it was not registered.
    ///
    /// Its bytes are released with it. Kitty's `a=d` is the only caller (S5.2).
    pub fn remove_image(&mut self, image_id: u32) -> usize {
        // S9: `d=i` names the image, so its virtual placements go with it — even when
        // the registry no longer holds the image, which `d=a` can leave behind.
        self.forget_virtual_placements(image_id);
        let Some(index) = self.position(image_id) else {
            return 0;
        };
        let removed = self.images.remove(index);
        self.bytes -= removed.bytes;
        removed.placements.len()
    }

    /// Drops every placement anchored above `line`, which is what scrollback
    /// truncation reports.
    pub fn remove_before(&mut self, line: i32) {
        self.retain_anchored(|placement| placement.anchor_line >= line);
    }

    /// Moves every placement of every image by `delta` lines.
    ///
    /// New scrollback above the screen renumbers every buffer line by the same
    /// amount, so the anchors move together; images, pixels and the budget are
    /// untouched.
    pub fn shift_anchors(&mut self, delta: i32) {
        for image in &mut self.images {
            for placement in &mut image.placements {
                placement.anchor_line += delta;
            }
        }
    }

    /// Drops every image, drawn or not.
    ///
    /// Kitty's `a=d,d=a` deletes the whole registry with it (S5.8). Virtual
    /// placements are not images: `d=a` leaves them standing (S9), and the session
    /// policy that turns images off drops them through
    /// [`ImageStore::clear_virtual_placements`]. The alternate screen does **not**
    /// use it: that rule loses anchors, and an image with no anchor survives it
    /// (S9.2).
    pub fn clear(&mut self) {
        self.images.clear();
        self.bytes = 0;
    }

    /// Keeps only the placements the predicate accepts, recomputing the byte
    /// total. An image left with no placement is dropped with it, because it lost the
    /// anchor that made it worth keeping (S3.6). An image that already had none is
    /// kept: it has no anchor to lose, and only a delete or the budget may remove it
    /// (S9.2). Resizing uses this to drop the anchors whose buffer line the reflow
    /// removed.
    pub fn retain_anchored<F>(&mut self, mut keep: F)
    where
        F: FnMut(&ImagePlacement) -> bool,
    {
        self.images.retain_mut(|image| {
            if image.placements.is_empty() {
                return true;
            }
            image.placements.retain(|placement| keep(placement));
            !image.placements.is_empty()
        });
        self.bytes = self.images.iter().map(|image| image.bytes).sum();
    }

    /// Index of the image `image_id` names.
    fn position(&self, image_id: u32) -> Option<usize> {
        self.images
            .iter()
            .position(|image| image.image_id == Some(image_id))
    }
}

impl Default for ImageStore {
    /// A store with a 64 MiB budget, enough for several maximum-size images while
    /// still bounding the untrusted allocation.
    fn default() -> Self {
        Self::new(64 * 1024 * 1024)
    }
}

#[cfg(test)]
mod store_tests {
    use super::{
        ImagePlacement, ImageProtocol, ImageStore, MAX_IMAGES, MAX_VIRTUAL_PLACEMENTS, SourceRect,
        VirtualPlacement,
    };

    fn placement(anchor_line: i32) -> ImagePlacement {
        ImagePlacement {
            protocol: ImageProtocol::Kitty,
            anchor_line,
            column: 0,
            cols: 4,
            rows: 2,
            source: SourceRect::default(),
            origin: (0, 0),
            scaled: false,
            z: 0,
            placement_id: None,
        }
    }

    /// The same placement under the kitty `p=` that identifies it among the ones
    /// drawing its image (S2).
    fn identified(mut placement: ImagePlacement, placement_id: u32) -> ImagePlacement {
        placement.placement_id = Some(placement_id);
        placement
    }

    /// A kitty `U=1` virtual placement of `image_id`, optionally under the `p=` that
    /// names it among that image's virtual placements (S5).
    fn virtual_placement(image_id: u32, placement_id: Option<u32>) -> VirtualPlacement {
        VirtualPlacement {
            image_id,
            placement_id,
            columns: Some(2),
            rows: Some(1),
        }
    }

    #[test]
    fn the_registry_keeps_at_most_the_maximum_number_of_images() {
        // S3.5: the byte budget alone cannot bound the registry, because the struct
        // that holds a 1x1 image costs far more than its four pixels. Without the
        // count, a program could register millions of tiny images inside a budget
        // that claims to bound memory, and the fault would land in the allocator
        // rather than in the budget.
        let mut store = ImageStore::new(usize::MAX);
        for id in 0..(MAX_IMAGES as u32 + 1) {
            assert!(store.insert(Some(id), 4, placement(id as i32)));
        }
        assert_eq!(store.len(), MAX_IMAGES, "the count bounds the registry");
        assert_eq!(
            store.images()[0].image_id,
            Some(1),
            "the oldest image went first, like any other eviction"
        );

        // A placement costs no registry slot: only images do (S3.7).
        assert!(store.place(MAX_IMAGES as u32, placement(0)));
        assert_eq!(store.len(), MAX_IMAGES);
    }

    #[test]
    fn two_placements_of_one_image_cost_one_image_of_budget() {
        // S3.7: the budget counts pixels once per image. Three placements of one
        // 64-byte image cost 64 bytes, not 192, so they never evict each other.
        let mut store = ImageStore::new(128);
        assert!(store.insert(Some(7), 64, placement(1)));
        assert!(store.place(7, placement(2)));
        assert!(store.place(7, placement(3)));
        assert_eq!(store.total_bytes(), 64);
        assert_eq!(store.len(), 1, "one registered image");
        assert_eq!(store.images()[0].placements.len(), 3);
    }

    #[test]
    fn eviction_takes_the_oldest_image_and_all_its_placements() {
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(1), 40, placement(1)));
        assert!(store.place(1, placement(2)));
        assert!(store.insert(Some(2), 40, placement(3)));

        // A third image overflows the budget: the oldest goes with both of its
        // placements, and the byte total drops by its single image cost.
        assert!(store.insert(Some(3), 40, placement(4)));
        let ids: Vec<Option<u32>> = store.images().iter().map(|image| image.image_id).collect();
        assert_eq!(ids, vec![Some(2), Some(3)]);
        assert_eq!(store.total_bytes(), 80);
    }

    #[test]
    fn an_image_that_cannot_fit_alone_is_refused_and_the_store_is_untouched() {
        let mut store = ImageStore::new(10);
        assert!(store.insert(None, 4, placement(1)));
        assert!(!store.insert(None, 11, placement(2)));
        assert_eq!(store.len(), 1);
        assert_eq!(store.total_bytes(), 4);
        assert_eq!(store.images()[0].placements, vec![placement(1)]);
    }

    #[test]
    fn a_placement_for_an_unknown_image_changes_nothing() {
        let mut store = ImageStore::new(10);
        assert!(store.insert(Some(1), 4, placement(1)));
        assert!(!store.place(2, placement(2)));
        assert_eq!(store.len(), 1);
        assert_eq!(store.total_bytes(), 4);
        assert_eq!(store.images()[0].placements, vec![placement(1)]);
    }

    #[test]
    fn replacing_the_bytes_evicts_from_the_front_when_the_total_grows() {
        let mut store = ImageStore::new(20);
        assert!(store.insert(Some(1), 4, placement(1)));
        assert!(store.insert(Some(2), 8, placement(2)));
        // 4 + 18 exceeds 20, so the oldest image makes room for the growth.
        assert!(store.replace(2, 18));
        assert_eq!(store.len(), 1);
        assert_eq!(store.images()[0].image_id, Some(2));
        assert_eq!(store.total_bytes(), 18);
        assert!(!store.replace(3, 10), "nothing carries that id");
        assert!(!store.replace(2, 21), "the image alone exceeds the budget");
        assert_eq!(
            store.total_bytes(),
            18,
            "a refused replacement changes nothing"
        );
    }

    #[test]
    fn remove_image_reports_its_placements_and_frees_its_bytes() {
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(1), 4, placement(1)));
        assert!(store.place(1, placement(2)));
        assert!(store.insert(Some(2), 8, placement(3)));

        assert_eq!(store.remove_image(1), 2);
        assert_eq!(store.len(), 1);
        assert_eq!(store.total_bytes(), 8);
        assert_eq!(store.remove_image(1), 0, "it is already gone");
    }

    #[test]
    fn retain_anchored_drops_an_image_that_loses_every_placement() {
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(1), 4, placement(1)));
        assert!(store.place(1, placement(5)));
        assert!(store.insert(Some(2), 8, placement(2)));

        store.retain_anchored(|placement| placement.anchor_line >= 2);
        let ids: Vec<Option<u32>> = store.images().iter().map(|image| image.image_id).collect();
        assert_eq!(
            ids,
            vec![Some(1), Some(2)],
            "image 1 keeps its second placement"
        );
        assert_eq!(store.total_bytes(), 12, "bytes follow the surviving images");
        assert_eq!(store.images()[0].placements, vec![placement(5)]);
    }

    #[test]
    fn an_image_registered_without_a_placement_survives_the_grid_rules() {
        // S9.2: an image `a=t` transmitted draws nowhere, so it has no anchor to
        // lose and the rules that drop anchors must leave it registered.
        let mut store = ImageStore::new(100);
        assert!(store.store(Some(1), 4));
        assert_eq!(store.len(), 1);
        assert!(store.images()[0].placements.is_empty());

        store.remove_before(10);
        store.retain_anchored(|_| false);
        assert_eq!(store.len(), 1, "there is no anchor to lose");
        assert_eq!(store.total_bytes(), 4);

        // One that *has* a placement and loses it still goes with it.
        assert!(store.store(Some(2), 4));
        assert!(store.place(2, placement(1)));
        store.retain_anchored(|_| false);
        assert_eq!(store.len(), 1);
        assert_eq!(store.images()[0].image_id, Some(1));
    }

    #[test]
    fn an_image_without_placements_cannot_exceed_the_budget_alone() {
        // The budget is checked before the registration exists, exactly as for an
        // image that draws (S3.7).
        let mut store = ImageStore::new(10);
        assert!(!store.store(Some(1), 11));
        assert!(store.is_empty());
        assert_eq!(store.total_bytes(), 0);
    }

    #[test]
    fn re_placing_one_identity_moves_it_instead_of_stacking_another() {
        // S2: a placement is the pair `(i=, p=)`, so a second `a=p` naming the same
        // pair asks for that placement to move. Appending it instead leaves the
        // picture drawn twice, which is the ghost that landed over the neighbouring
        // pane in the report (S1).
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(7), 4, identified(placement(1), 3)));

        let mut moved = identified(placement(6), 3);
        moved.cols = 2;
        moved.z = -1;
        moved.source = SourceRect {
            x: 4,
            y: 8,
            width: Some(2),
            height: None,
        };
        assert!(store.place(7, moved));

        assert_eq!(
            store.images()[0].placements,
            vec![moved],
            "one placement, carrying the whole geometry of the second one"
        );
        assert_eq!(
            store.total_bytes(),
            4,
            "and no second image is accounted for"
        );
    }

    #[test]
    fn placements_with_different_identities_and_placements_without_one_coexist() {
        // S4: the identity is the pair, so two `p=` values of one image are two
        // placements. A sender that never names one keeps the behaviour that existed
        // before `p=` was read: every placement it sends is its own.
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(7), 4, identified(placement(1), 3)));
        assert!(store.place(7, identified(placement(2), 4)));
        assert_eq!(
            store.images()[0].placements,
            vec![identified(placement(1), 3), identified(placement(2), 4)],
            "a different p= is another placement"
        );

        assert!(store.insert(Some(8), 4, placement(1)));
        assert!(store.place(8, placement(2)));
        assert_eq!(
            store.images()[1].placements,
            vec![placement(1), placement(2)],
            "two unnamed placements stack, as they always did"
        );
    }

    #[test]
    fn moving_or_removing_one_identity_leaves_its_sibling_where_it_was() {
        // S2 with S3: the operation names one pair `(i=, p=)`, so the sibling has to
        // keep its anchor. A single placement cannot tell "replace this one" from
        // "replace them all", nor "remove this one" from "clear the list".
        let mut store = ImageStore::new(100);
        assert!(store.insert(Some(7), 4, identified(placement(1), 3)));
        assert!(store.place(7, identified(placement(5), 4)));
        assert!(store.place(7, identified(placement(9), 3)));
        assert_eq!(
            store.images()[0].placements,
            vec![identified(placement(9), 3), identified(placement(5), 4)],
            "the moved identity took its new anchor; its sibling kept line 5"
        );

        assert_eq!(store.remove_placement(7, 3), 1);
        assert_eq!(
            store.images()[0].placements,
            vec![identified(placement(5), 4)],
            "only the identity the delete named went"
        );
        assert_eq!(store.total_bytes(), 4, "the pixels stayed behind it");
        assert!(store.place(7, identified(placement(2), 3)));
        assert_eq!(
            store.images()[0].placements,
            vec![identified(placement(5), 4), identified(placement(2), 3)],
            "the deleted identity is placeable again from the same bytes"
        );
        assert_eq!(store.total_bytes(), 4, "no second image is accounted for");
    }

    #[test]
    fn eviction_removes_images_that_draw_nothing_before_older_ones() {
        // S9.3: what is not on screen is worth less than what is, so making room
        // takes the unplaced image even though it is newer than an anchored one.
        let mut store = ImageStore::new(8);
        assert!(store.insert(Some(1), 4, placement(1)), "oldest, drawn");
        assert!(store.store(Some(2), 4), "newer, draws nowhere");

        assert!(store.insert(Some(3), 4, placement(3)));
        let ids: Vec<Option<u32>> = store.images().iter().map(|image| image.image_id).collect();
        assert_eq!(
            ids,
            vec![Some(1), Some(3)],
            "the unplaced image made room; the older drawn one stayed"
        );
    }

    #[test]
    fn a_virtual_placement_is_recorded_where_no_drawing_reaches_it() {
        // S5: a virtual placement draws nothing by itself. It is recorded apart from
        // the anchored placements, and everything that draws iterates those, so the
        // record cannot reach a drawing pass at all.
        let mut store = ImageStore::new(1024);
        assert!(store.insert(Some(1), 4, placement(3)));
        assert!(store.place_virtual(virtual_placement(1, Some(9))));
        assert_eq!(store.virtual_placements().len(), 1);
        assert_eq!(
            store.images()[0].placements.len(),
            1,
            "the anchored placement is the only one that draws"
        );
        assert_eq!(
            store.total_bytes(),
            4,
            "a virtual placement costs no budget of its own"
        );

        // A second `U=1` naming the same pair is that virtual placement asked for
        // again, not a second copy of it.
        assert!(store.place_virtual(VirtualPlacement {
            image_id: 1,
            placement_id: Some(9),
            columns: Some(4),
            rows: Some(2),
        }));
        assert_eq!(store.virtual_placements().len(), 1);
        assert_eq!(store.virtual_placements()[0].columns, Some(4));

        // A virtual placement whose image nobody stored refers to nothing.
        assert!(!store.place_virtual(virtual_placement(2, None)));
        assert_eq!(store.virtual_placements().len(), 1);

        // The list is bounded like the registry, and the oldest goes first.
        for id in 0..(MAX_VIRTUAL_PLACEMENTS as u32 + 4) {
            assert!(store.place_virtual(virtual_placement(1, Some(1000 + id))));
        }
        assert_eq!(store.virtual_placements().len(), MAX_VIRTUAL_PLACEMENTS);
        assert_eq!(
            store.virtual_placements().last().map(|p| p.placement_id),
            Some(Some(1000 + MAX_VIRTUAL_PLACEMENTS as u32 + 3)),
            "the newest record is the last one kept"
        );
    }

    #[test]
    fn an_evicted_image_takes_its_virtual_placements_with_it() {
        // S5: the prototype is useless without the pixels the placeholder cells
        // would show, so the budget removes the record together with the image.
        // Left behind, it would report a grid for an image nothing holds, and an
        // image that later reused the id would find the old one waiting.
        let mut store = ImageStore::new(40);
        assert!(store.insert(Some(1), 40, placement(1)));
        assert!(store.place_virtual(virtual_placement(1, Some(9))));
        assert_eq!(store.virtual_placements().len(), 1);

        assert!(store.insert(Some(2), 40, placement(2)));
        let ids: Vec<Option<u32>> = store.images().iter().map(|image| image.image_id).collect();
        assert_eq!(
            ids,
            vec![Some(2)],
            "the budget evicted the only older image"
        );
        assert!(
            store.virtual_placements().is_empty(),
            "and the virtual placement of the evicted image went with it"
        );
    }

    #[test]
    fn only_an_image_delete_removes_a_virtual_placement() {
        // S9: virtual placements die with `d=i` and survive `d=a`, the selector that
        // clears the registry.
        let mut store = ImageStore::new(1024);
        assert!(store.insert(Some(1), 4, placement(3)));
        assert!(store.place_virtual(virtual_placement(1, Some(9))));
        assert!(store.place_virtual(virtual_placement(1, None)));
        assert_eq!(store.virtual_placements().len(), 2);

        store.clear();
        assert!(store.is_empty(), "d=a clears every image");
        assert_eq!(
            store.virtual_placements().len(),
            2,
            "but never a virtual placement"
        );

        // `d=i` names the image, so its virtual placements go with it even when the
        // registry no longer holds the image `d=a` already removed.
        assert_eq!(
            store.remove_image(1),
            0,
            "the anchors went with the registry"
        );
        assert!(store.virtual_placements().is_empty());

        // A `d=i` narrowed by a `p=` removes the one virtual placement it names and
        // counts nothing, because it drew nothing.
        assert!(store.insert(Some(2), 4, placement(0)));
        assert!(store.place_virtual(virtual_placement(2, Some(5))));
        assert!(store.place_virtual(virtual_placement(2, Some(6))));
        assert_eq!(store.remove_placement(2, 5), 0);
        let left: Vec<Option<u32>> = store
            .virtual_placements()
            .iter()
            .map(|placement| placement.placement_id)
            .collect();
        assert_eq!(left, vec![Some(6)], "only the pair it named went");

        // Turning images off is a policy, not a selector, so it forgets them all.
        store.clear_virtual_placements();
        assert!(store.virtual_placements().is_empty());
        assert_eq!(store.len(), 1, "the registered image is untouched");
    }

    #[test]
    fn a_virtual_placement_supersedes_the_anchors_of_its_image() {
        // S5 with S9: once the cells of an image draw it, an anchor of that image draws
        // the same picture a second time, at another scale. Forgetting the anchors keeps
        // the image, its bytes and its virtual placement, and touches no other image.
        let mut store = ImageStore::new(1024);
        assert!(store.insert(Some(7), 64, placement(1)));
        assert!(store.place(7, placement(2)));
        assert!(store.insert(Some(9), 32, placement(3)));
        assert!(store.place(9, placement(4)));
        assert!(store.place_virtual(virtual_placement(7, None)));
        let bytes = store.total_bytes();

        assert_eq!(
            store.forget_anchored_placements(7),
            2,
            "both anchors of image 7 went"
        );
        assert_eq!(
            store.images()[0].placements,
            Vec::new(),
            "the image draws through its placeholder cells now"
        );
        assert_eq!(
            store.virtual_placements(),
            [virtual_placement(7, None)],
            "the prototype the cells refer to stays"
        );
        assert_eq!(store.len(), 2, "the image is still registered");
        assert_eq!(
            store.total_bytes(),
            bytes,
            "its pixels were never part of the placement"
        );
        assert_eq!(
            store.images()[1].placements,
            vec![placement(3), placement(4)],
            "another image's placements are untouched"
        );

        assert_eq!(
            store.forget_anchored_placements(11),
            0,
            "an unknown image removes nothing"
        );
        assert_eq!(store.images()[1].placements, vec![placement(3), placement(4)]);
    }
}

#[cfg(test)]
mod notification_tests {
    use super::{
        ImageScanner, OscKind, ScanOutput, TerminalNotification, is_progress_report,
        notification_from,
    };

    #[test]
    fn progress_reports_are_not_notifications() {
        // ConEmu/Windows Terminal progress shares the OSC 9 introducer but is not a
        // message, so it must not reach the notification path.
        for body in ["4;1;50", "4;0;", "4;3;100"] {
            assert!(is_progress_report(body), "{body}");
            assert!(
                notification_from(OscKind::Notify9, body.as_bytes()).is_none(),
                "{body} must not become a notification"
            );
        }
        for body in ["hello", "4; foo", "4;1", "44;1;50", "build done"] {
            assert!(!is_progress_report(body), "{body}");
            assert!(
                notification_from(OscKind::Notify9, body.as_bytes()).is_some(),
                "{body} is a message"
            );
        }
    }
    /// Scans `chunks` with one scanner, merging the per-call results.
    fn scan(chunks: &[&[u8]]) -> ScanOutput {
        let mut scanner = ImageScanner::new();
        let mut merged = ScanOutput::default();
        for chunk in chunks {
            let output = scanner.scan(chunk);
            merged.passthrough.extend(output.passthrough);
            merged.messages.extend(output.messages);
            merged.notifications.extend(output.notifications);
            merged.replies.extend(output.replies);
            merged.dropped += output.dropped;
        }
        merged
    }

    fn only_notification(output: &ScanOutput) -> &TerminalNotification {
        assert_eq!(
            output.notifications.len(),
            1,
            "expected exactly one notification, got {:?}",
            output.notifications
        );
        &output.notifications[0]
    }

    #[test]
    fn osc_9_with_a_bel_terminator_is_captured() {
        let output = scan(&[b"before\x1b]9;build finished\x07after"]);
        assert_eq!(output.passthrough, b"beforeafter");
        let notification = only_notification(&output);
        assert_eq!(notification.title, None, "OSC 9 carries no title");
        assert_eq!(notification.body, "build finished");
    }

    #[test]
    fn osc_9_with_an_st_terminator_is_captured() {
        let output = scan(&[b"\x1b]9;done\x1b\\tail"]);
        assert_eq!(output.passthrough, b"tail");
        let notification = only_notification(&output);
        assert_eq!(notification.title, None);
        assert_eq!(notification.body, "done");
    }

    #[test]
    fn osc_777_notify_carries_a_title_and_a_body() {
        let output = scan(&[b"\x1b]777;notify;Build;done in 4s\x07"]);
        assert!(output.passthrough.is_empty());
        let notification = only_notification(&output);
        assert_eq!(notification.title.as_deref(), Some("Build"));
        assert_eq!(notification.body, "done in 4s");

        // ST closes it too.
        let output = scan(&[b"\x1b]777;notify;Build;done in 5s\x1b\\"]);
        let notification = only_notification(&output);
        assert_eq!(notification.title.as_deref(), Some("Build"));
        assert_eq!(notification.body, "done in 5s");
    }

    #[test]
    fn osc_777_with_another_subcommand_is_ignored() {
        const INPUT: &[u8] = b"\x1b]777;other;payload\x07after";
        let output = scan(&[INPUT]);
        assert!(
            output.notifications.is_empty(),
            "only `777;notify` is a desktop notification"
        );
        assert_eq!(
            output.passthrough, INPUT,
            "an OSC we do not own must stay byte-identical"
        );
    }

    #[test]
    fn a_notification_split_into_one_byte_chunks_is_reassembled() {
        const INPUT: &[u8] = b"\x1b]9;hello world\x07tail";
        let chunks: Vec<&[u8]> = INPUT.chunks(1).collect();
        let output = scan(&chunks);
        assert_eq!(output.passthrough, b"tail");
        let notification = only_notification(&output);
        assert_eq!(notification.body, "hello world");

        const TITLED: &[u8] = b"\x1b]777;notify;A title;A body\x1b\\";
        let chunks: Vec<&[u8]> = TITLED.chunks(1).collect();
        let output = scan(&chunks);
        assert!(output.passthrough.is_empty(), "{:?}", output.passthrough);
        let notification = only_notification(&output);
        assert_eq!(notification.title.as_deref(), Some("A title"));
        assert_eq!(notification.body, "A body");
    }

    #[test]
    fn a_foreign_osc_next_to_a_notification_stays_byte_identical() {
        // Everything that is neither an image nor a notification has to reach the
        // parser untouched, even in the same chunk as a captured sequence.
        let input: &[u8] =
            b"\x1b]0;title\x07\x1b]9;note\x07\x1b]8;;https://example.invalid/a\x1b\\\
link\x1b]8;;\x1b\\\x1b]1337;SetMark\x07\x1b]52;c;YWJj\x07text";
        let output = scan(&[input]);
        let expected: &[u8] = b"\x1b]0;title\x07\x1b]8;;https://example.invalid/a\x1b\\\
link\x1b]8;;\x1b\\\x1b]1337;SetMark\x07\x1b]52;c;YWJj\x07text";
        assert_eq!(
            output.passthrough,
            expected,
            "got {:?}",
            String::from_utf8_lossy(&output.passthrough)
        );
        let notification = only_notification(&output);
        assert_eq!(notification.body, "note");
    }

    #[test]
    fn the_xtversion_query_is_answered_and_passed_through_unchanged() {
        // Clients ask `CSI > q` to learn who runs them. The scanner answers it and
        // still hands the query to the parser, which ignores it, so the passthrough
        // stays byte-identical.
        let output = scan(&[b"\x1b[>q"]);
        assert_eq!(output.passthrough, b"\x1b[>q");
        let expected = format!("\x1bP>|AstraTerm({})\x1b\\", env!("CARGO_PKG_VERSION"));
        assert_eq!(output.replies, vec![expected.into_bytes()]);
    }

    #[test]
    fn the_xtversion_query_is_answered_however_the_stream_is_cut() {
        // The four bytes can arrive in any number of reads; the hold is bounded and
        // survives the cuts exactly like the `ESC` before an owned sequence does.
        const INPUT: &[u8] = b"ab\x1b[>qcd";
        let whole = scan(&[INPUT]);
        for cut in 1..INPUT.len() {
            let (head, tail) = INPUT.split_at(cut);
            let split = scan(&[head, tail]);
            assert_eq!(
                split.passthrough, whole.passthrough,
                "cut at {cut} changed the passthrough"
            );
            assert_eq!(
                split.replies, whole.replies,
                "cut at {cut} changed the replies"
            );
        }
        assert_eq!(whole.passthrough, INPUT);
        let one_byte_chunks: Vec<&[u8]> = INPUT.chunks(1).collect();
        assert_eq!(scan(&one_byte_chunks).replies, whole.replies);
    }

    #[test]
    fn a_foreign_csi_still_passes_through_byte_identical() {
        // Holding `ESC [` must delay bytes, never rewrite them: every CSI that is
        // not the version query is the parser's business, unchanged.
        const INPUT: &[u8] = b"\x1b[0m\x1b[?u\x1b[>1m\x1b[q\x1b[>5;2q\x1b[1;2Htext";
        let output = scan(&[INPUT]);
        assert_eq!(
            output.passthrough,
            INPUT,
            "got {:?}",
            String::from_utf8_lossy(&output.passthrough)
        );
        assert!(
            output.replies.is_empty(),
            "only `ESC [ > digits? q` is a version query: {:?}",
            output.replies
        );
    }

    #[test]
    fn an_over_long_parameter_run_and_a_query_flood_stay_bounded() {
        // Nothing here is unbounded: a parameter longer than the hold is a foreign
        // CSI and reaches the parser as written...
        let long: &[u8] = b"\x1b[>123456789q";
        let output = scan(&[long]);
        assert_eq!(output.passthrough, long);
        assert!(output.replies.is_empty(), "{:?}", output.replies);

        // ...and a stream of queries gets a bounded number of answers instead of one
        // reply per query.
        let flood: Vec<u8> = b"\x1b[>q".repeat(64);
        let output = scan(&[&flood]);
        assert_eq!(output.passthrough, flood);
        assert_eq!(output.replies.len(), 8, "the reply list is capped");
    }

    #[test]
    fn an_abandoned_csi_before_the_query_does_not_swallow_the_next_byte() {
        // S4: hiding the query left the parser mid-CSI, so `X` became the final byte
        // of `CSI X` (ECH) and was never printed. The query is answered, not removed.
        const INPUT: &[u8] = b"\x1b[\x1b[>qX";
        let output = scan(&[INPUT]);
        assert_eq!(output.passthrough, INPUT);
        assert_eq!(output.replies.len(), 1);
    }

    #[test]
    fn an_unterminated_notification_never_swallows_the_text_after_it() {
        // Abandoned at the pending bound: the scanner resyncs and nothing is
        // reported, exactly like an oversized image payload.
        let mut input = Vec::new();
        input.extend_from_slice(b"\x1b]9;");
        input.extend(std::iter::repeat_n(b'A', super::MAX_PENDING_BYTES + 1));
        let mut scanner = ImageScanner::new();
        let first = scanner.scan(&input);
        assert!(first.notifications.is_empty());
        assert_eq!(
            first.dropped, 1,
            "the abandoned sequence must be counted, not delivered"
        );
        assert_eq!(
            scanner.pending_bytes(),
            0,
            "nothing may stay buffered after abandoning a sequence"
        );
        let second = scanner.scan(b"after");
        assert!(second.notifications.is_empty());
        let mut passthrough = first.passthrough;
        passthrough.extend(second.passthrough);
        assert_eq!(
            passthrough, b"Aafter",
            "the scanner must resync at the hold bound instead of swallowing what follows: the \
             byte past the budget is the first byte of text again, not part of the sequence"
        );
    }
}

#[cfg(test)]
mod displacement_tests {
    use super::{ImageMessage, ImageScanner};

    /// Every message the scanner reports for `stream` fed in pieces of `piece`
    /// bytes; `piece` larger than the stream means a single call.
    fn scan_in_pieces(stream: &[u8], piece: usize) -> Vec<ImageMessage> {
        let mut scanner = ImageScanner::new();
        let mut messages = Vec::new();
        for chunk in stream.chunks(piece.max(1)) {
            messages.extend(scanner.scan(chunk).messages);
        }
        messages
    }

    #[test]
    fn the_displacement_is_the_same_however_the_stream_is_cut() {
        // S11.2: the displacement is a property of the stream, not of the read that
        // happened to complete the sequence. A per-call value would report 0 for a
        // sequence split across chunks while the single-call scan reports the text
        // flushed before it — the difference that made this test necessary.
        let first_text = b"prompt$ \x1b[2;3Htext before ";
        let middle = b"more text";
        let trailer = b"tail";

        let mut stream = Vec::new();
        stream.extend_from_slice(first_text);
        stream.extend_from_slice(b"\x1b_Ga=t,f=32,s=1,v=1,i=1;AAAA\x1b\\");
        stream.extend_from_slice(middle);
        stream.extend_from_slice(b"\x1b]1337;File=inline=1:aGk=\x07");
        stream.extend_from_slice(trailer);

        let whole = scan_in_pieces(&stream, stream.len());
        assert_eq!(whole.len(), 2, "one kitty sequence and one iTerm2 sequence");
        let kitty = b"a=t,f=32,s=1,v=1,i=1;AAAA".to_vec();
        assert_eq!(whole[0].payload, kitty);
        assert_eq!(
            whole[0].offset,
            first_text.len(),
            "the displacement counts the text flushed before the sequence"
        );
        assert_eq!(whole[1].payload, b"inline=1:aGk=".to_vec());
        assert_eq!(
            whole[1].offset,
            first_text.len() + middle.len(),
            "and the sequence bytes themselves are never part of it"
        );

        for piece in 1..=stream.len() {
            assert_eq!(
                scan_in_pieces(&stream, piece),
                whole,
                "cutting the stream every {piece} bytes must not move the sequences"
            );
        }
    }
}
