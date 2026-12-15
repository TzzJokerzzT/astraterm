//! Pure image decoders for the three protocols the scanner captures.
//!
//! [`crate::image`] pulls kitty graphics, iTerm2 `OSC 1337;File=` and sixel out
//! of the byte stream and hands them over as raw, untrusted [`ImageMessage`]s.
//! This module turns those bytes into [`DecodedImage`]: width, height and a
//! tightly packed RGBA buffer (4 bytes per pixel, red first). Nothing here
//! touches the GPU, a window or the renderer, so every rule below is testable
//! from fixtures built inside the tests.
//!
//! S5.2: the bytes come from untrusted processes, including a remote host over
//! SSH, so every decoder is bounded:
//!
//! * the payload length is checked against [`DecodeLimits::max_input_bytes`]
//!   before any decoding;
//! * a declared or decoded dimension is checked against
//!   [`DecodeLimits::max_dimension`] and [`DecodeLimits::max_pixels`] *before*
//!   the pixel buffer is allocated, so a lying PNG header cannot reserve an
//!   enormous buffer;
//! * a payload that claims a feature this slice does not implement (iTerm2
//!   download-only, kitty formats other than PNG/RGB/RGBA) is refused with
//!   [`DecodeError::Unsupported`] instead of being decoded wrongly;
//! * the state a kitty chunked transfer needs is bounded too: [`ImageDecoder`]
//!   holds at most [`MAX_IN_FLIGHT_TRANSFERS`] transfers, caps each one at
//!   [`DecodeLimits::max_input_bytes`] and their total at twice that, and evicts
//!   the oldest transfer when either bound is reached (S1.3).
//!
//! Base64 is decoded here rather than through a new dependency: the three
//! protocols all wrap their payload in the standard alphabet, so the decoder is
//! a few dozen lines and keeps the dependency graph flat.

use std::ffi::OsStr;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use crate::image::{ImageMessage, ImageProtocol, MAX_IMAGE_BYTES};

/// Default pixel budget: 2048x2048 RGBA, 16 MiB of decoded pixels.
pub const DEFAULT_MAX_PIXELS: usize = 2048 * 2048;

/// Default per-axis bound for a decoded image, in pixels.
pub const DEFAULT_MAX_DIMENSION: u32 = 4096;

/// Bounds applied by [`decode`].
///
/// The defaults are conservative on purpose: a terminal image is a decorative
/// payload, and the cost of refusing an oversized one is a dropped image, while
/// the cost of accepting it is an unbounded allocation from untrusted bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Largest payload accepted, before base64 decoding or PNG expansion.
    pub max_input_bytes: usize,
    /// Largest accepted pixel count (`width * height`).
    pub max_pixels: usize,
    /// Largest accepted width or height, in pixels.
    pub max_dimension: u32,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: MAX_IMAGE_BYTES,
            max_pixels: DEFAULT_MAX_PIXELS,
            max_dimension: DEFAULT_MAX_DIMENSION,
        }
    }
}

/// A decoded image: tightly packed RGBA, 4 bytes per pixel, in row-major order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// `i=` of the kitty transfer that produced it; `None` for iTerm2 and sixel,
    /// which have no image identity to reuse.
    pub image_id: Option<u32>,
    /// Whether the transfer also asks for the image to be drawn, which is what
    /// separates kitty's `a=T` from `a=t` (S9.1).
    ///
    /// A transfer that does not draw leaves the image registered for a later `a=p`,
    /// so this must survive decoding: the decoder's caller is what decides whether to
    /// anchor a placement.
    pub display: bool,
    /// `U=1` on an `a=T` transfer: the sender transmits the pixels and declares a
    /// virtual placement in one command, so the caller registers the pixels and records
    /// a [`VirtualPlacement`](crate::image::VirtualPlacement) instead of anchoring a
    /// regular [`ImagePlacement`](crate::image::ImagePlacement).
    pub virtual_placement: bool,
    /// Placement fields of the same kitty header, for the anchoring slice.
    pub hints: PlacementHints,
}

/// Where a kitty sender asked for an image to be drawn (`c`, `r`, `x`, `y`, `w`,
/// `h`, `X`, `Y`, `z`, `p`).
///
/// The two pairs are easy to confuse and mean different things (S9.5): lowercase
/// `x`/`y` (with `w`/`h`) select the part of the image to draw, while capital `X`/`Y`
/// slide the drawing inside its anchor cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlacementHints {
    /// `c=`: width in cells, `None` when absent or `0` (automatic).
    pub columns: Option<u32>,
    /// `r=`: height in cells, `None` when absent or `0` (automatic).
    pub rows: Option<u32>,
    /// `x=`: first pixel column of the source rectangle (S9.5).
    pub x: u32,
    /// `y=`: first pixel row of the source rectangle (S9.5).
    pub y: u32,
    /// `w=`: width of the source rectangle in pixels, `None` when absent or `0`.
    pub width: Option<u32>,
    /// `h=`: height of the source rectangle in pixels, `None` when absent or `0`.
    pub height: Option<u32>,
    /// `X=`: pixel offset of the drawing inside the anchor cell (S9.5).
    pub offset_x: u32,
    /// `Y=`: pixel offset of the drawing inside the anchor cell (S9.5).
    pub offset_y: u32,
    /// `z=`: layer. Negative puts the image under the text.
    pub z: i32,
    /// `p=`: placement id, what a later `a=d` names.
    pub placement_id: Option<u32>,
}

impl DecodedImage {
    /// An image with no kitty identity or placement hints.
    ///
    /// The PNG, iTerm2 and sixel decoders produce pixels and nothing else;
    /// [`ImageDecoder`] stamps the kitty fields on the way out.
    fn plain(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgba,
            image_id: None,
            display: true,
            virtual_placement: false,
            hints: PlacementHints::default(),
        }
    }

    /// RGBA of one pixel, or `None` when the coordinates are outside the image.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.rgba
            .get(offset..offset + 4)
            .map(|px| [px[0], px[1], px[2], px[3]])
    }
}

/// What one image sequence produced.
///
/// A kitty `a=p` carries no pixels — it asks for an image that already arrived to
/// be drawn again — while a transfer produces the pixels to draw (S3.8). `None` in
/// the decoder's result keeps its own meaning, "chunk in flight", so the cases
/// never share a value.
///
/// `a=q` and `a=d` are the two control actions this slice attends (S5): neither
/// touches a pixel, one asks about an image and the other removes some. They are
/// values of their own rather than errors because the caller still has to act on
/// them: the query is answered and the deletion is applied (S5.1, S5.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A complete transfer: the pixels, and whether they are also drawn.
    ///
    /// [`DecodedImage::display`] is what separates `a=T` from `a=t`; the caller keeps
    /// or places the image accordingly (S9.1).
    Image(DecodedImage),
    /// A placement for the image `image_id` names, with no pixels of its own.
    Placement {
        image_id: u32,
        hints: PlacementHints,
    },
    /// `a=p,U=1`: the virtual placement a run of Unicode placeholder cells refers
    /// to (S5).
    ///
    /// It carries the image id, the requested `c`/`r` box and the optional `p=`,
    /// exactly like [`Decoded::Placement`], and what separates the two is what the
    /// caller must not do with it: a virtual placement has no anchor and draws
    /// nothing by itself. Reporting it apart is what keeps that decision in the
    /// anchoring model instead of inside a drawing loop.
    VirtualPlacement {
        image_id: u32,
        hints: PlacementHints,
    },
    /// `a=q`: report whether the payload the sender attached would load.
    ///
    /// Carries no pixels: the payload is decoded and thrown away, because a query
    /// never stores an image. The answer is built from `image_id`, whether the
    /// decode succeeded, and a fixed word, and from nothing else (S5.6).
    Query {
        /// `i=`: the id the sender named. It is echoed back, never looked up.
        image_id: u32,
        /// `q=`: how much silence the sender asked for. `0` answers always, `1`
        /// answers only a failed load and `2` answers nothing (S5.3).
        quiet: u8,
        /// Whether the attached payload decoded. This is what a client's "does
        /// this terminal speak the graphics protocol?" probe is really asking.
        loaded: bool,
    },
    /// `a=d`: remove the images [`DeleteSelector`] names (S5.2).
    Delete(DeleteSelector),
}

/// Which images a kitty `a=d` asks to remove (S5.7).
///
/// Two selectors are implemented, and a `p=` narrows the explicit `d=i` one to a
/// single placement. Every other one kitty defines — by cell, by pixel offset, by layer —
/// needs a matching rule against the anchoring model that this slice does not
/// define, so the decoder refuses those sequences with [`DecodeError::Unsupported`]
/// instead of deleting something the sender did not mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteSelector {
    /// `d=a`: every registered image, in every part of the buffer (S5.8).
    All,
    /// `d=i`, or a bare `a=d` with an `i=`: the image that id names and no other
    /// (S5.9).
    Image(u32),
    /// `d=i` with a `p=`: one placement of the image that `i=` names, which is how a
    /// client hides one drawing of an image it placed several times (S3).
    ///
    /// The pixels stay registered, so an `a=p` under the same `i=` draws again
    /// without the sender transmitting anything; only the anchoring goes.
    Placement {
        /// `i=`: the image the placement belongs to.
        image_id: u32,
        /// `p=`: which placement of that image, as the sender named it.
        placement_id: u32,
    },
}

/// Why a payload was not decoded.
///
/// Every variant is a refusal, never a partial image: a malformed sequence is
/// discarded so it cannot break the grid or the text stream (S5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The protocol, or a feature of it, is outside this slice (iTerm2
    /// download-only, kitty formats other than PNG/RGB/RGBA).
    Unsupported,
    /// The payload does not parse as the protocol it claims.
    Malformed(&'static str),
    /// A dimension, pixel count or the input length exceeded the limits.
    ///
    /// `width` and `height` describe the refused image; both are `0` when the
    /// input payload itself was too large to decode.
    TooLarge {
        width: u32,
        height: u32,
        max_dimension: u32,
        max_pixels: usize,
    },
    /// A `t=f`/`t=t` payload named something the file-transport policy refuses
    /// (P1): a path that is not absolute, carries a `..` component or a NUL, is
    /// longer than 4096 bytes, or does not open as a regular file (a symlink, a
    /// FIFO, a device, a directory, a socket), or whose filesystem work did not
    /// finish within [`FILE_TRANSPORT_DEADLINE`] or was refused by the in-flight cap
    /// (P7).
    ///
    /// The variant exists so the accounting one layer up can attribute the refusal
    /// without parsing the reason: the file transports are the only place where the
    /// bytes name something on the filesystem, and that is the refusal a reader of
    /// the drop counter is looking for.
    Refused(&'static str),
    /// The base64 wrapper is not valid standard base64.
    Base64,
    /// The payload decodes to nothing.
    Empty,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("image feature not supported"),
            Self::Malformed(reason) => write!(f, "malformed image payload: {reason}"),
            Self::TooLarge {
                width,
                height,
                max_dimension,
                max_pixels,
            } => write!(
                f,
                "image {width}x{height} exceeds limits (max dimension {max_dimension}, max pixels {max_pixels})"
            ),
            Self::Refused(reason) => write!(f, "refused image transport: {reason}"),
            Self::Base64 => f.write_str("invalid base64 payload"),
            Self::Empty => f.write_str("empty image payload"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes one captured image sequence.
///
/// This is the one-message entry point: it keeps no state, so it cannot
/// reassemble a kitty chunked transfer. Use [`ImageDecoder`] for a stream, which
/// is what the application does.
///
/// `Ok(None)` still means the message only opened a chunked transfer; the buffer
/// that would finish it does not outlive the call. Every other message produces
/// [`Decoded::Image`], [`Decoded::Placement`] or [`Decoded::VirtualPlacement`].
///
/// The payload length is checked first, then the protocol decides. Nothing is
/// allocated from a dimension the payload merely declares: every decoder checks
/// the width and height against `limits` before it sizes a pixel buffer.
pub fn decode(
    message: &ImageMessage,
    limits: &DecodeLimits,
) -> Result<Option<Decoded>, DecodeError> {
    ImageDecoder::new().decode(message, limits)
}

/// Largest number of kitty chunked transfers [`ImageDecoder`] holds at once.
pub const MAX_IN_FLIGHT_TRANSFERS: usize = 4;

/// The `key=value` fields of one kitty APC header.
#[derive(Clone, Copy, Debug)]
struct KittyHeader {
    /// `a=`: carry pixels, place an image that already arrived, query one or
    /// delete some.
    action: KittyAction,
    /// `f=`: 100 is PNG, 24 raw RGB, 32 raw RGBA.
    format: u32,
    /// `t=`: how the payload travels — the pixels themselves, or the base64 of a
    /// path policy P reads (S1, P1-P4).
    transport: KittyTransport,
    /// `s=`: pixels per row, required by the raw formats.
    width: Option<u32>,
    /// `v=`: rows, required by the raw formats.
    height: Option<u32>,
    /// `i=`: image id, what a chunked transfer is keyed on.
    id: Option<u32>,
    /// `m=`: `Some(true)` when more chunks follow. `None` means the sender left
    /// the field out, which kitty reads as "this is the last chunk".
    more: Option<bool>,
    /// `a=T` draws the image and `a=t` only registers it (S9.1). No `a=` at all keeps
    /// the behaviour every image had before the distinction was read: the payload is
    /// transferred and drawn.
    display: bool,
    /// `q=`: quiet level of a query, `0` when the sender named none (S5.3).
    quiet: u8,
    /// `d=`: which images an `a=d` selects. `None` when the sender named none, and
    /// then the `i=` decides (S5.9).
    delete: Option<DeleteField>,
    /// `U=1`: the placement is virtual, the prototype a run of Unicode placeholder
    /// cells refers to, and it draws nothing by itself (S5).
    placeholder: bool,
    /// `c=`, `r=`, `x=`, `y=`, `z=` and `p=`, carried to the anchoring model.
    hints: PlacementHints,
}

/// The `d=` value of an `a=d`, at the granularity this slice selects with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeleteField {
    /// `d=a`: everything.
    All,
    /// `d=i`: the `i=` the same header names.
    Image,
}

/// What an `a=` field asks for, limited to the actions this decoder implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KittyAction {
    /// `a=T`, `a=t`, or no `a=` at all: the payload carries the pixels.
    Transfer,
    /// `a=p`: draw the image an earlier transfer registered.
    Placement,
    /// `a=q`: report the state of one image and draw nothing (S5.1).
    Query,
    /// `a=d`: remove one image or all of them and draw nothing (S5.2).
    Delete,
}

/// Which transport a kitty APC asks its payload to travel by (S1).
///
/// Only a file transport makes the terminal touch the filesystem, so it is the only
/// one policy P governs: there the payload is not pixels but the base64 of a path
/// the *program* chose, which is why every rule of P1-P4 is a refusal path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum KittyTransport {
    /// `t=d`, or no `t=` at all: the payload is the image itself.
    #[default]
    Direct,
    /// `t=f`: the payload is the base64 of a path to read once (P1-P3).
    File,
    /// `t=t`: like [`KittyTransport::File`], and the path is unlinked afterwards
    /// when it resolves inside a directory the terminal owns (P4).
    TempFile,
}

/// One kitty transfer being reassembled from `m=1` chunks.
#[derive(Debug)]
struct KittyTransfer {
    /// `i=` of the transfer; every chunk of it carries the same value.
    id: u32,
    /// `f=` of the first chunk; later chunks do not repeat it.
    format: u32,
    /// `s=` of the first chunk, for the raw formats.
    width: Option<u32>,
    /// `v=` of the first chunk, for the raw formats.
    height: Option<u32>,
    /// Base64 text of every chunk so far, in arrival order.
    data: Vec<u8>,
    /// Whether the transfer also draws, from the first chunk's `a=` (S9.1).
    display: bool,
    /// Whether the first chunk carried `U=1` (combined transmit + virtual placement).
    placeholder: bool,
    /// Placement fields of the first chunk. Chunks after the first repeat only
    /// `m` and `i`, so the first one is the only place they appear.
    hints: PlacementHints,
}

/// Decodes a stream of image sequences, keeping the kitty chunked-transfer state.
///
/// kitty splits a transfer over several APCs: every chunk but the last carries
/// `m=1` and an `i=<id>`, and the last carries `m=0` or no `m` at all (S1.1). The
/// scanner hands each APC over as its own [`ImageMessage`], so the reassembly has
/// to live here rather than in [`crate::image`].
///
/// Transfers of different ids accumulate separately and may interleave; each one
/// is decoded when its final chunk arrives, with the `f=`, `s=` and `v=` of its
/// first chunk (S1.2). The state is bounded (S1.3): a transfer may not grow past
/// [`DecodeLimits::max_input_bytes`], the transfers in flight may not total more
/// than twice that, and at most [`MAX_IN_FLIGHT_TRANSFERS`] are held. Reaching
/// either of the last two bounds evicts the oldest transfer — freeing its buffer
/// and counting it in [`ImageDecoder::dropped`] — so a sender cannot make the
/// decoder grow without limit. A refused or evicted transfer never yields a
/// partial image (S1.4).
///
/// A decoder belongs to one session and dies with it, so a buffer left in flight
/// by a closed session is released with it.
#[derive(Debug, Default)]
pub struct ImageDecoder {
    /// Transfers in flight, oldest first; the front is the eviction candidate.
    transfers: Vec<KittyTransfer>,
    /// Transfers discarded to stay within the bounds.
    dropped: usize,
}

impl ImageDecoder {
    /// A decoder with nothing in flight.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes one captured sequence, reassembling kitty chunks across calls.
    ///
    /// `Ok(None)` means "accepted, but the transfer is not complete yet": a
    /// `m=1` chunk is neither an image nor an error. A transfer produces
    /// [`Decoded::Image`] and a kitty `a=p` produces [`Decoded::Placement`], or
    /// [`Decoded::VirtualPlacement`] when it also carries `U=1`; a refusal is the
    /// same error the equivalent single-message [`decode`] would give.
    pub fn decode(
        &mut self,
        message: &ImageMessage,
        limits: &DecodeLimits,
    ) -> Result<Option<Decoded>, DecodeError> {
        if message.payload.is_empty() {
            return Err(DecodeError::Empty);
        }
        if message.payload.len() > limits.max_input_bytes {
            return Err(too_large(limits));
        }
        match message.protocol {
            ImageProtocol::Kitty => self.decode_kitty(&message.payload, limits),
            ImageProtocol::Iterm2 => {
                decode_iterm2(&message.payload, limits).map(|image| Some(Decoded::Image(image)))
            }
            ImageProtocol::Sixel => {
                decode_sixel(&message.payload, limits).map(|image| Some(Decoded::Image(image)))
            }
        }
    }

    /// Number of chunked transfers in flight.
    pub fn pending_transfers(&self) -> usize {
        self.transfers.len()
    }

    /// Base64 bytes held for the transfers in flight.
    pub fn pending_bytes(&self) -> usize {
        self.transfers
            .iter()
            .map(|transfer| transfer.data.len())
            .sum()
    }

    /// Transfers discarded so far to stay within the bounds.
    ///
    /// Only evictions count. A transfer refused with an error is reported through
    /// the returned [`DecodeError`] instead, so the two are never confused.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Handles one kitty APC, returning pixels or a placement.
    fn decode_kitty(
        &mut self,
        payload: &[u8],
        limits: &DecodeLimits,
    ) -> Result<Option<Decoded>, DecodeError> {
        let (header, data) = match split_once(payload, b';') {
            Some((header, data)) => (header, data),
            None => (payload, &[][..]),
        };
        let header = parse_kitty_header(header)?;

        // Neither control action carries pixels, so both are decided before any of
        // the transfer machinery runs.
        match header.action {
            KittyAction::Query => {
                let image_id = header
                    .id
                    .ok_or(DecodeError::Malformed("kitty query without an image id"))?;
                // A query asks "would you be able to load this?", so the payload is
                // decoded and thrown away: the answer reports whether it loads,
                // never whether an image with that id is already stored (S5.1).
                // Every client that wants to know if this terminal speaks kitty
                // sends exactly this probe, and answering it wrongly is
                // indistinguishable from not supporting the protocol at all.
                let loaded = decode_kitty_data(&header, data, limits).is_ok();
                return Ok(Some(Decoded::Query {
                    image_id,
                    quiet: header.quiet,
                    loaded,
                }));
            }
            KittyAction::Delete => {
                return Ok(Some(Decoded::Delete(header.delete_selector()?)));
            }
            KittyAction::Transfer | KittyAction::Placement => {}
        }

        // `a=p` draws an image that already arrived: it names the id and the
        // geometry and carries no pixels, so the payload is never decoded (S3.2).
        // Without an id it names nothing, and no state is created for it (S3.9).
        if header.action == KittyAction::Placement {
            let image_id = header.id.ok_or(DecodeError::Malformed(
                "kitty placement without an image id",
            ))?;
            // S5: `U=1` asks for a virtual placement, so it is reported apart from a
            // placement that draws. The anchoring model records it where nothing that
            // draws can reach it, which is what makes a `U=1` stream change no pixels
            // on screen; the cells that refer to it are mapped by a later slice.
            if header.placeholder {
                return Ok(Some(Decoded::VirtualPlacement {
                    image_id,
                    hints: header.hints,
                }));
            }
            return Ok(Some(Decoded::Placement {
                image_id,
                hints: header.hints,
            }));
        }

        if header.more == Some(true) {
            // A file transport's payload is a path, and a path arrives whole: there is
            // no second half to concatenate, so a chunked file transport is refused
            // instead of being spliced into a pixel transfer (P1).
            if header.transport != KittyTransport::Direct {
                return Err(DecodeError::Malformed("chunked kitty file transport"));
            }
            // Only the first chunk of a transfer carries `i=`: every later chunk
            // carries `m` and optionally `q` and nothing else, and the protocol makes
            // the sender finish a transfer before any other graphics command. The id
            // therefore comes from the transfer already in flight. Requiring it on
            // every chunk refused every real transfer.
            let id = match header.id {
                Some(id) => id,
                None => self.transfers.last().map(|transfer| transfer.id).ok_or(
                    DecodeError::Malformed("kitty chunked transfer without an image id"),
                )?,
            };
            if data.is_empty() {
                return Err(DecodeError::Empty);
            }
            self.push_chunk(id, header, data, limits)?;
            return Ok(None);
        }

        // A final chunk (`m=0` or no `m`) either closes a transfer this decoder
        // holds, or is a complete single-chunk image. Kitty lets the sender spell
        // `m=0` out even when there is only one chunk, so an explicit last-chunk
        // flag without state is just an image, not a mistake.
        //
        // A terminator that names no image belongs to the transfer in flight: that is
        // how a sender spells it (`_Gq=2,m=0`). A message with **no** `m` at all is a
        // whole image of its own and is never spliced into a stray transfer.
        // A file transport never continues a transfer in flight: a path is not pixels,
        // so such a terminator is decoded on its own and never appended to a
        // transfer's base64.
        let closing = if header.transport == KittyTransport::Direct {
            match header.id {
                Some(id) => self.position(id),
                None if header.more == Some(false) => {
                    (!self.transfers.is_empty()).then(|| self.transfers.len() - 1)
                }
                None => None,
            }
        } else {
            None
        };
        if let Some(index) = closing {
            let mut transfer = self.transfers.remove(index);
            if transfer.data.len() + data.len() > limits.max_input_bytes {
                return Err(too_large(limits));
            }
            transfer.data.extend_from_slice(data);
            let mut image = finish_transfer(&transfer, limits)?;
            image.image_id = Some(transfer.id);
            image.display = transfer.display;
            image.virtual_placement = transfer.placeholder;
            image.hints = transfer.hints;
            return Ok(Some(Decoded::Image(image)));
        }

        let mut image = decode_kitty_data(&header, data, limits)?;
        image.image_id = header.id;
        image.display = header.display;
        image.virtual_placement = header.placeholder;
        image.hints = header.hints;
        Ok(Some(Decoded::Image(image)))
    }

    /// Appends one `m=1` chunk, keeping the in-flight bounds (S1.3).
    fn push_chunk(
        &mut self,
        id: u32,
        header: KittyHeader,
        data: &[u8],
        limits: &DecodeLimits,
    ) -> Result<(), DecodeError> {
        if let Some(index) = self.position(id)
            && self.transfers[index].data.len() + data.len() > limits.max_input_bytes
        {
            // The sender overran the per-transfer bound: refuse and free the buffer
            // instead of growing it or decoding a partial image.
            self.transfers.remove(index);
            return Err(too_large(limits));
        }
        let appending = self.position(id).is_some();
        self.make_room(
            id,
            data.len(),
            limits.max_input_bytes.saturating_mul(2),
            appending,
        );
        match self.position(id) {
            Some(index) => self.transfers[index].data.extend_from_slice(data),
            None => self.transfers.push(KittyTransfer {
                id,
                format: header.format,
                width: header.width,
                height: header.height,
                data: data.to_vec(),
                display: header.display,
                placeholder: header.placeholder,
                hints: header.hints,
            }),
        }
        Ok(())
    }

    fn position(&self, id: u32) -> Option<usize> {
        self.transfers.iter().position(|transfer| transfer.id == id)
    }

    /// Evicts the oldest transfers until one more of `incoming` bytes fits.
    ///
    /// `keep` is the transfer the caller is about to append to, and is never the
    /// one evicted: its own size is bounded by the per-transfer limit, which is
    /// half the aggregate bound, so evicting the others always makes room.
    ///
    /// The live-transfer count only matters when a **new** transfer is created:
    /// appending to one already in flight does not increase the count, so a
    /// continuation chunk must never evict a sibling transfer.
    fn make_room(&mut self, keep: u32, incoming: usize, aggregate_max: usize, appending: bool) {
        while (!appending && self.transfers.len() >= MAX_IN_FLIGHT_TRANSFERS)
            || self.pending_bytes() + incoming > aggregate_max
        {
            let Some(index) = self
                .transfers
                .iter()
                .position(|transfer| transfer.id != keep)
            else {
                break;
            };
            self.transfers.remove(index);
            self.dropped += 1;
        }
    }
}

/// The `TooLarge` a byte bound produces: no declared dimensions to report.
fn too_large(limits: &DecodeLimits) -> DecodeError {
    DecodeError::TooLarge {
        width: 0,
        height: 0,
        max_dimension: limits.max_dimension,
        max_pixels: limits.max_pixels,
    }
}

/// Decodes a completed transfer, using the header of its first chunk.
fn finish_transfer(
    transfer: &KittyTransfer,
    limits: &DecodeLimits,
) -> Result<DecodedImage, DecodeError> {
    let header = KittyHeader {
        action: KittyAction::Transfer,
        format: transfer.format,
        transport: KittyTransport::Direct,
        width: transfer.width,
        height: transfer.height,
        id: Some(transfer.id),
        more: None,
        quiet: 0,
        delete: None,
        display: transfer.display,
        placeholder: transfer.placeholder,
        hints: transfer.hints,
    };
    decode_kitty_data(&header, &transfer.data, limits)
}

/// Refuses a width/height pair that breaks the configured bounds.
///
/// The RGBA buffer is `pixels * 4` bytes, so the pixel count is also capped at
/// what a slice can address; that keeps every allocation derived from a checked
/// dimension representable and free of overflow.
fn check_dimensions(width: u32, height: u32, limits: &DecodeLimits) -> Result<(), DecodeError> {
    const MAX_RGBA_PIXELS: u64 = (isize::MAX as u64) / 4;
    if width == 0 || height == 0 {
        return Err(DecodeError::Malformed("zero dimension"));
    }
    let pixels = u64::from(width) * u64::from(height);
    if width > limits.max_dimension
        || height > limits.max_dimension
        || pixels > limits.max_pixels as u64
        || pixels > MAX_RGBA_PIXELS
    {
        return Err(DecodeError::TooLarge {
            width,
            height,
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        });
    }
    Ok(())
}

// --- Base64 ------------------------------------------------------------------

/// Decodes standard base64 (alphabet `+/`, `=` padding).
///
/// Line breaks, spaces and tabs are ignored because all three protocols wrap
/// long payloads; everything else outside the alphabet, a length that is not a
/// multiple of four and non-zero leftover bits are refused instead of guessed.
fn decode_base64(input: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut symbols = 0usize;
    let mut padding = 0usize;
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in input {
        match byte {
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            b'=' => {
                padding += 1;
                if padding > 2 {
                    return Err(DecodeError::Base64);
                }
                symbols += 1;
                continue;
            }
            _ => {}
        }
        if padding > 0 {
            // Data after the padding would silently change the decoded bytes.
            return Err(DecodeError::Base64);
        }
        let value = base64_value(byte).ok_or(DecodeError::Base64)?;
        symbols += 1;
        accumulator = (accumulator << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xff) as u8);
        }
    }
    if symbols == 0 || !symbols.is_multiple_of(4) {
        return Err(DecodeError::Base64);
    }
    if bits > 0 && accumulator & ((1 << bits) - 1) != 0 {
        return Err(DecodeError::Base64);
    }
    Ok(out)
}

fn base64_value(byte: u8) -> Option<u32> {
    let value = match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    };
    Some(u32::from(value))
}

// --- PNG ---------------------------------------------------------------------

/// Decodes a PNG payload into RGBA.
///
/// S5.2: the IHDR is read first and checked against the limits, so a header that
/// claims 60000x60000 is refused before the decoder allocates anything for those
/// dimensions. Only then is the image expanded and normalised to RGBA.
fn decode_png(bytes: &[u8], limits: &DecodeLimits) -> Result<DecodedImage, DecodeError> {
    use png::Transformations;

    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let (width, height) = decoder
        .read_header_info()
        .map_err(|_| DecodeError::Malformed("png header"))?
        .size();
    check_dimensions(width, height, limits)?;

    decoder.set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
    let mut reader = decoder
        .read_info()
        .map_err(|_| DecodeError::Malformed("png info"))?;
    let buffer_size = reader.output_buffer_size().ok_or(DecodeError::TooLarge {
        width,
        height,
        max_dimension: limits.max_dimension,
        max_pixels: limits.max_pixels,
    })?;
    let mut buffer = vec![0u8; buffer_size];
    let frame = reader
        .next_frame(&mut buffer)
        .map_err(|_| DecodeError::Malformed("png data"))?;

    // An APNG frame may be smaller than the canvas; re-check what was decoded.
    check_dimensions(frame.width, frame.height, limits)?;
    let pixels = (frame.width as usize) * (frame.height as usize);
    let source = &buffer[..frame.buffer_size()];
    let (color, depth) = reader.output_color_type();
    let rgba = png_to_rgba(source, pixels, color, depth)?;
    Ok(DecodedImage::plain(frame.width, frame.height, rgba))
}

/// Expands the decoder's output into tightly packed RGBA.
fn png_to_rgba(
    source: &[u8],
    pixels: usize,
    color: png::ColorType,
    depth: png::BitDepth,
) -> Result<Vec<u8>, DecodeError> {
    use png::{BitDepth, ColorType};

    let channels = match (color, depth) {
        (ColorType::Rgba, BitDepth::Eight) => 4,
        (ColorType::Rgb, BitDepth::Eight) => 3,
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => 2,
        (ColorType::Grayscale, BitDepth::Eight) => 1,
        // `normalize_to_color8` plus `ALPHA` should have produced one of these.
        _ => return Err(DecodeError::Malformed("png pixel format")),
    };
    let expected = pixels
        .checked_mul(channels)
        .ok_or(DecodeError::Malformed("png pixel data"))?;
    if source.len() != expected {
        return Err(DecodeError::Malformed("png pixel data"));
    }
    let mut rgba = Vec::with_capacity(pixels * 4);
    match channels {
        4 => rgba.extend_from_slice(source),
        3 => {
            for pixel in source.chunks(3) {
                if let [red, green, blue] = pixel {
                    rgba.extend_from_slice(&[*red, *green, *blue, 0xff]);
                }
            }
        }
        2 => {
            for pixel in source.chunks(2) {
                if let [gray, alpha] = pixel {
                    rgba.extend_from_slice(&[*gray, *gray, *gray, *alpha]);
                }
            }
        }
        _ => {
            for &gray in source {
                rgba.extend_from_slice(&[gray, gray, gray, 0xff]);
            }
        }
    }
    Ok(rgba)
}

// --- iTerm2 ------------------------------------------------------------------

/// Decodes an iTerm2 `OSC 1337;File=` payload: `<args>:<base64>`.
///
/// `inline=0` asks the terminal to save the file instead of showing it; this
/// slice has no download path (S5.2 forbids fetching anything), so that case is
/// `Unsupported` rather than an image. `width`, `height` and
/// `preserveAspectRatio` are display metadata: they scale the image when it is
/// drawn, never the pixels, so they are parsed and deliberately ignored here.
fn decode_iterm2(payload: &[u8], limits: &DecodeLimits) -> Result<DecodedImage, DecodeError> {
    let (args, data) =
        split_once(payload, b':').ok_or(DecodeError::Malformed("iterm2 payload without data"))?;
    for arg in args.split(|&byte| byte == b';') {
        if arg.is_empty() {
            continue;
        }
        let (key, value) =
            split_once(arg, b'=').ok_or(DecodeError::Malformed("iterm2 argument without value"))?;
        if key == b"inline" && value == b"0" {
            return Err(DecodeError::Unsupported);
        }
    }
    if data.is_empty() {
        return Err(DecodeError::Empty);
    }
    let bytes = decode_base64(data)?;
    decode_png(&bytes, limits)
}

// --- kitty graphics ----------------------------------------------------------

/// Decodes a kitty graphics payload: `<key=value,...>;<base64 data>`.
///
/// Supported in this slice: `f=100` (PNG) and `f=24`/`f=32` (raw RGB or RGBA with
/// `s=`/`v=`). Whether the payload arrived in one APC or in several is not this
/// function's business — [`ImageDecoder`] reassembles the latter — so it only sees
/// the concatenated base64 text and the header of the first chunk.
fn decode_kitty_data(
    header: &KittyHeader,
    data: &[u8],
    limits: &DecodeLimits,
) -> Result<DecodedImage, DecodeError> {
    if data.is_empty() {
        return Err(DecodeError::Empty);
    }

    // A file transport's payload is the base64 of a path, not pixels, so it goes
    // through the policy before any format dispatch of this function (P1-P3).
    if header.transport != KittyTransport::Direct {
        return decode_file_transport(header.transport, data, limits);
    }

    match header.format {
        100 => {
            let png = decode_base64(data)?;
            decode_png(&png, limits)
        }
        24 | 32 => {
            let (Some(width), Some(height)) = (header.width, header.height) else {
                return Err(DecodeError::Malformed("kitty raw image without size"));
            };
            check_dimensions(width, height, limits)?;
            let bytes = decode_base64(data)?;
            let channels = if header.format == 24 { 3 } else { 4 };
            raw_to_rgba(&bytes, width, height, channels)
        }
        _ => Err(DecodeError::Unsupported),
    }
}

// --- kitty file transports ----------------------------------------------------

/// Largest path a `t=f`/`t=t` payload may name, in bytes (P1).
///
/// A path the program named is untrusted input, so it is bounded before it reaches
/// the filesystem; 4096 is `PATH_MAX` on Linux, and the kernel refuses a longer one
/// anyway.
const MAX_TRANSPORT_PATH_BYTES: usize = 4096;

/// How long the caller waits for one file transport's filesystem work (P7).
///
/// P1 already checked the path, so this wait covers only the calls a hung mount can
/// block: `open`, `fstat`, `read` and the `t=t` unlink.
const FILE_TRANSPORT_DEADLINE: Duration = Duration::from_millis(100);

/// File-transport reads allowed in flight at once, process-wide (P7).
const MAX_FILE_TRANSPORT_READS: usize = 2;

/// The places a live file-transport worker holds, at most [`MAX_FILE_TRANSPORT_READS`].
///
/// The budget is process-wide because the resource is: every session's messages are
/// decoded on the same UI thread, so the threads a stuck mount leaves behind belong to
/// one process, not to one session. A per-decoder budget would let two sessions park
/// four stuck workers while still describing neither.
static TRANSPORT_READS: AtomicUsize = AtomicUsize::new(0);

/// The eight-byte PNG signature.
///
/// Sniffing it is all P3 needs: PNG is the only format this decoder accepts that
/// carries a signature in its bytes. The raw RGB/RGBA formats are recognised by
/// `s=`/`v=` alone and have nothing to sniff, so a file transport — where `f=` is
/// advisory — is either a PNG or refused.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Decodes a `t=f`/`t=t` payload: the base64 of a path, read under policy P.
///
/// Every rule of the policy is a refusal path, so each failure is an error and
/// nothing is drawn: P1 decides the path, P2 the size, P3 the format, and P4 is the
/// only filesystem mutation in this module — the unlink of the client's own
/// temporary file, best effort, inside the roots the policy names. P7 is where that
/// work runs: on a worker, with a deadline the caller does not wait past.
fn decode_file_transport(
    transport: KittyTransport,
    data: &[u8],
    limits: &DecodeLimits,
) -> Result<DecodedImage, DecodeError> {
    let path = transport_path(&decode_base64(data)?)?;
    let bytes = read_transport_file(transport, &path, limits)?;
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err(DecodeError::Unsupported);
    }
    decode_png(&bytes, limits)
}

/// Applies P1 to the path a file transport named, before anything is opened.
///
/// Every rule is checked here rather than left to the filesystem: a relative path
/// would be resolved against the terminal's own working directory, which is not the
/// program's, and a `..` would make the policy reason about a different path than
/// the one the program wrote.
fn transport_path(bytes: &[u8]) -> Result<PathBuf, DecodeError> {
    if bytes.contains(&0) {
        return Err(DecodeError::Refused(
            "file transport path contains a NUL byte",
        ));
    }
    if bytes.len() > MAX_TRANSPORT_PATH_BYTES {
        return Err(DecodeError::Refused(
            "file transport path is longer than 4096 bytes",
        ));
    }
    let path = Path::new(OsStr::from_bytes(bytes));
    if !path.is_absolute() {
        return Err(DecodeError::Refused("file transport path is not absolute"));
    }
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(DecodeError::Refused(
            "file transport path has a `..` component",
        ));
    }
    Ok(path.to_path_buf())
}

/// Runs one file transport's blocking work, waiting no longer than
/// [`FILE_TRANSPORT_DEADLINE`] for it (P7).
///
/// `O_NONBLOCK` does not make a regular file's `open` or `read` non-blocking, and the
/// size cap bounds bytes rather than time, so a path on an unresponsive network or
/// FUSE mount would hold the thread that owns the terminal for as long as the mount
/// stays stuck: no input, no rendering. The work runs on a detached worker instead, and
/// the caller gives up on it at the deadline.
fn read_transport_file(
    transport: KittyTransport,
    path: &Path,
    limits: &DecodeLimits,
) -> Result<Vec<u8>, DecodeError> {
    let path = path.to_path_buf();
    let limits = *limits;
    read_transport_within(
        move || {
            let bytes = read_transport_path(&path, &limits)?;
            if transport == KittyTransport::TempFile {
                // P4, still right after the successful read and before anything else
                // can fail, but on the worker as well: an unlink on a hung mount
                // blocks exactly like the `open` that precedes it.
                unlink_temp_transport(&path, &temp_transport_roots());
            }
            Ok(bytes)
        },
        FILE_TRANSPORT_DEADLINE,
    )
}

/// Runs `read` on a detached worker and waits for it at most `deadline` (P7).
///
/// The reader is a parameter so a test can hand in one that blocks and prove the
/// deadline without a real hung mount. Nothing joins the worker, so nothing it does
/// can hold the caller past the deadline.
fn read_transport_within<F>(read: F, deadline: Duration) -> Result<Vec<u8>, DecodeError>
where
    F: FnOnce() -> Result<Vec<u8>, DecodeError> + Send + 'static,
{
    // The place is taken before any worker exists, so a refused third transfer spawns no
    // thread at all.
    let place = FileTransportSlot::acquire()?;
    let (sender, receiver) = mpsc::channel();
    // Dropping the handle instead of joining it is what makes the worker detached. A
    // spawn that fails drops `sender` too, and the `Disconnected` arm below turns that
    // into a refusal rather than a panic on the caller's thread.
    let _ = std::thread::Builder::new().spawn(move || {
        // The place travels with the work and comes back when this closure ends: after an
        // answer, after a refusal, and while unwinding if `read` panics. The binding is
        // not decoration — a `move` closure captures only what its body mentions, so this
        // line is what hands the place to the worker instead of dropping it here.
        let _place = place;
        // A failed send means the caller already stopped waiting; the bytes are gone.
        let _ = sender.send(read());
    });
    match receiver.recv_timeout(deadline) {
        Ok(result) => result,
        // P7: the transfer is refused, the session counts it, and the caller moves on to
        // the next message. The place is deliberately **not** released here, because the
        // worker still holds a thread on a mount that has not answered. Releasing it on
        // timeout would spawn a fresh worker on every deadline, and a program naming
        // paths on a hung mount would then accumulate stuck threads for ever — which is
        // the one thing this cap exists to prevent. So at most `MAX_FILE_TRANSPORT_READS`
        // workers can ever be stuck, a third transfer is refused immediately with
        // `too many file transports are in flight`, and the UI thread keeps running
        // either way. A stuck mount therefore disables file transports until it answers,
        // and that is the correct degradation: the alternative is a process that answers
        // every later path by leaking another thread into a kernel that never returns.
        Err(mpsc::RecvTimeoutError::Timeout) => Err(DecodeError::Refused(
            "file transport read did not finish in time",
        )),
        // The worker panicked, or no thread could be started. Nothing is coming, so the
        // transfer is refused like any other; the place went with the worker's unwind, or
        // with the closure a failed spawn dropped.
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(DecodeError::Refused(
            "file transport read worker ended without an answer",
        )),
    }
}

/// One place in the process-wide file-transport cap, returned when dropped (P7).
///
/// A guard is held by the worker that owns the read, never by the caller that waits for
/// it: the place describes a thread that exists, not a wait somebody is sitting in.
struct FileTransportSlot;

impl FileTransportSlot {
    /// Takes a place, or refuses when every place is taken.
    fn acquire() -> Result<Self, DecodeError> {
        // Compare-and-set rather than load-then-add: two callers reading the same
        // count would both see a free place and the cap would be exceeded.
        TRANSPORT_READS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < MAX_FILE_TRANSPORT_READS).then_some(taken + 1)
            })
            .map(|_| Self)
            .map_err(|_| DecodeError::Refused("too many file transports are in flight"))
    }
}

impl Drop for FileTransportSlot {
    fn drop(&mut self) {
        TRANSPORT_READS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Opens the path P1 allows and reads at most `MAX_IMAGE_BYTES + 1` bytes of it (P2).
///
/// This is the blocking half of a file transport, and it runs on the worker (P7); the
/// order of its checks is the policy's. The flag set is P1's: `.read(true)` is the
/// `O_RDONLY` half (it is zero), plus `O_NOFOLLOW`, which refuses a link at the last
/// component instead of following it, and `O_CLOEXEC`, which keeps the descriptor out
/// of any child. `O_NONBLOCK` is the one flag P1 does not spell out and this needs
/// anyway: opening a FIFO read-only without it blocks until a writer appears, and
/// `fstat` refuses the FIFO a moment later regardless.
fn read_transport_path(path: &Path, limits: &DecodeLimits) -> Result<Vec<u8>, DecodeError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| DecodeError::Refused("file transport could not be opened"))?;
    // P1: `fstat` on the descriptor, never a `stat` on the path, so the type check
    // describes the file that was actually opened.
    let metadata = file
        .metadata()
        .map_err(|_| DecodeError::Refused("file transport could not be inspected"))?;
    if !metadata.is_file() {
        return Err(DecodeError::Refused("file transport is not a regular file"));
    }
    // P2: the size `fstat` reported refuses the file before a single byte is read.
    if metadata.len() > MAX_IMAGE_BYTES as u64 {
        return Err(too_large(limits));
    }
    // P2 again, for a file that grew between `fstat` and the read: the read is
    // bounded to one byte past the cap, so such a file is refused rather than read
    // whole. Nothing is ever written here.
    let mut bytes = Vec::new();
    let read = (&file)
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DecodeError::Refused("file transport could not be read"))?;
    if read > MAX_IMAGE_BYTES {
        return Err(too_large(limits));
    }
    Ok(bytes)
}

/// The directories P4 lets a `t=t` unlink reach into.
///
/// Two roots and no more: the system temp dir the client is expected to use, and
/// the per-user runtime dir when the session has one. Outside both, a payload
/// cannot make the terminal delete anything.
fn temp_transport_roots() -> Vec<PathBuf> {
    let mut roots = vec![std::env::temp_dir()];
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        roots.push(PathBuf::from(runtime));
    }
    roots
}

/// Unlinks a `t=t` path the terminal just read, only when it resolves inside one of
/// `roots` (P4).
///
/// The roots are a parameter rather than read from the environment here so the rule
/// is testable without rewriting `TMPDIR` or `XDG_RUNTIME_DIR` for a whole test
/// process. Both sides are canonicalised first, so a symlinked temp dir (or a `..`
/// hidden behind one) cannot make a path look like it is inside a root when it is
/// not. Best effort by design: P4 ignores the result, and the file simply stays.
fn unlink_temp_transport(path: &Path, roots: &[PathBuf]) {
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return;
    };
    let inside = roots
        .iter()
        .any(|root| std::fs::canonicalize(root).is_ok_and(|root| resolved.starts_with(&root)));
    if inside {
        let _ = std::fs::remove_file(&resolved);
    }
}

/// Parses the `key=value` fields of a kitty APC header.
///
/// `m=` is kept rather than judged here, because whether `m=0` is legal depends on
/// the state [`ImageDecoder`] holds.
fn parse_kitty_header(header: &[u8]) -> Result<KittyHeader, DecodeError> {
    let mut parsed = KittyHeader {
        action: KittyAction::Transfer,
        format: 32,
        transport: KittyTransport::Direct,
        width: None,
        height: None,
        id: None,
        more: None,
        quiet: 0,
        delete: None,
        display: true,
        placeholder: false,
        hints: PlacementHints::default(),
    };
    // `d=` is parsed wherever it appears, because a header may put its fields in
    // any order, and validated once the whole header is known.
    let mut saw_selector = false;
    for field in header.split(|&byte| byte == b',') {
        if field.is_empty() {
            continue;
        }
        let (key, value) =
            split_once(field, b'=').ok_or(DecodeError::Malformed("kitty header field"))?;
        match key {
            b"m" => {
                parsed.more = Some(match value {
                    b"0" => false,
                    b"1" => true,
                    _ => return Err(DecodeError::Malformed("kitty chunk flag")),
                });
            }
            b"i" => parsed.id = Some(parse_kitty_number(value, "kitty image id")?),
            b"f" => parsed.format = parse_kitty_number(value, "kitty format")?,
            b"s" => parsed.width = Some(parse_kitty_dimension(value)?),
            b"v" => parsed.height = Some(parse_kitty_dimension(value)?),
            // `a=T` transfers and draws, `a=t` only transfers (S9.1), `a=p` places
            // one that already arrived, `a=q` asks about one and `a=d` deletes some;
            // every other action (animation, frame control) is a message this slice
            // does not implement (S5.4, S6.1).
            b"a" if value == b"T" => {}
            b"a" if value == b"t" => parsed.display = false,
            b"a" if value == b"p" => parsed.action = KittyAction::Placement,
            b"a" if value == b"q" => parsed.action = KittyAction::Query,
            b"a" if value == b"d" => parsed.action = KittyAction::Delete,
            b"a" => return Err(DecodeError::Unsupported),
            // `d=` selects what an `a=d` deletes (S5.7). Only `a` (everything) and
            // `i` (the image `i=` names) are implemented, in either case: kitty writes
            // the same two selectors in lowercase and uppercase, and this terminal
            // always frees the data, so the case only names the targets (S9.6).
            // Selecting by placement, cell, offset or layer needs a matching rule this
            // slice does not define, so those values are refused.
            b"d" => match value {
                b"a" | b"A" => {
                    parsed.delete = Some(DeleteField::All);
                    saw_selector = true;
                }
                b"i" | b"I" => {
                    parsed.delete = Some(DeleteField::Image);
                    saw_selector = true;
                }
                _ => return Err(DecodeError::Unsupported),
            },
            // `t=` is the transport. `t=d` sends the pixels themselves; `t=f` names a
            // file and `t=t` a temporary one the client expects the terminal to
            // remove, and both are read only under policy P (S1, P1-P4). `t=s` reads
            // another process's shared segment — a different exposure from a path the
            // program could already read — so it stays refused, as does a transport
            // nobody defined (P6).
            b"t" if value == b"d" => {}
            b"t" if value == b"f" => parsed.transport = KittyTransport::File,
            b"t" if value == b"t" => parsed.transport = KittyTransport::TempFile,
            b"t" => return Err(DecodeError::Unsupported),
            // `U=` marks a placement as a virtual one: the prototype a run of
            // `U+10EEEE` cells refers to, which draws nothing on its own (S5). `U=0`
            // is an ordinary placement, the same as a header that names no `U=` at
            // all, and any other value is malformed rather than silently dropped.
            b"U" => match value {
                b"0" => {}
                b"1" => parsed.placeholder = true,
                _ => return Err(DecodeError::Malformed("kitty U")),
            },
            // Placement fields (S4). `c=0` and `r=0` mean "automatic", so they are
            // kept as `None` rather than as a zero-cell box.
            b"c" => parsed.hints.columns = parse_kitty_optional(value, "kitty c")?,
            b"r" => parsed.hints.rows = parse_kitty_optional(value, "kitty r")?,
            // Source rectangle of the placement (S9.5): which pixels of the image to
            // draw, in image coordinates. `w=0` and `h=0` mean "the rest of the
            // image", like the automatic `c=`/`r=` of S4.1.
            b"x" => parsed.hints.x = parse_kitty_number(value, "kitty x")?,
            b"y" => parsed.hints.y = parse_kitty_number(value, "kitty y")?,
            b"w" => parsed.hints.width = parse_kitty_optional(value, "kitty w")?,
            b"h" => parsed.hints.height = parse_kitty_optional(value, "kitty h")?,
            // Capital `X=`/`Y=` are the pixel offset of the drawing inside its anchor
            // cell (S9.5), a different thing from lowercase `x=`/`y=` above.
            b"X" => parsed.hints.offset_x = parse_kitty_number(value, "kitty X")?,
            b"Y" => parsed.hints.offset_y = parse_kitty_number(value, "kitty Y")?,
            b"p" => parsed.hints.placement_id = parse_kitty_optional(value, "kitty p")?,
            // `z` is the only signed field: a negative value puts the image under
            // the text.
            b"z" => parsed.hints.z = parse_kitty_signed(value, "kitty z")?,
            // Animation and frame-source fields: validated so a bad value is caught
            // here, then dropped, because no slice reads them yet (S6.1).
            b"C" => parse_kitty_dropped(value, "kitty C")?,
            b"I" => parse_kitty_dropped(value, "kitty I")?,
            b"S" => parse_kitty_dropped(value, "kitty S")?,
            b"O" => parse_kitty_dropped(value, "kitty O")?,
            b"H" => parse_kitty_dropped(value, "kitty H")?,
            b"V" => parse_kitty_dropped(value, "kitty V")?,
            // `q` is the quiet level of a query: 0 answers, 1 answers errors
            // only, 2 answers nothing.
            b"q" => {
                parsed.quiet = match value {
                    b"0" => 0,
                    b"1" => 1,
                    b"2" => 2,
                    _ => return Err(DecodeError::Malformed("kitty q")),
                }
            }
            // Any other key is a field this decoder does not understand, and the
            // sequence may well mean something else entirely.
            _ => return Err(DecodeError::Unsupported),
        }
    }
    // `d=` only means anything to `a=d`. A transfer or a placement that carries one
    // is refused, which is what it was before `a=d` existed, so nothing that used to
    // be refused is now drawn.
    if saw_selector && parsed.action != KittyAction::Delete {
        return Err(DecodeError::Unsupported);
    }
    // `U=1` describes a virtual placement: accepted on `a=p` and on `a=T` (including
    // omitted `a=`, which defaults to transmit-and-display). On `a=t`, `a=q` or `a=d`
    // it remains unsupported.
    if parsed.placeholder {
        match parsed.action {
            KittyAction::Placement => {}
            KittyAction::Transfer if parsed.display => {
                if parsed.id.is_none() {
                    return Err(DecodeError::Malformed(
                        "kitty virtual placement without an image id",
                    ));
                }
            }
            _ => return Err(DecodeError::Unsupported),
        }
    }
    Ok(parsed)
}

impl KittyHeader {
    /// Which images an `a=d` deletes (S5.7, S5.9).
    ///
    /// With no `d=`, the `i=` decides: a header that names an image deletes that
    /// image and nothing else, which is the deliberate deviation from kitty — the
    /// destructive "delete everything" stays behind the explicit `d=a`. A `p=`
    /// narrows an explicit `d=i` further, to the one placement it names (S3).
    fn delete_selector(&self) -> Result<DeleteSelector, DecodeError> {
        match (self.delete, self.id, self.hints.placement_id) {
            // `d=a` is the whole registry whatever else the header names.
            (Some(DeleteField::All), _, _) => Ok(DeleteSelector::All),
            // A `p=` narrows only the selector it may narrow, so that selector has to
            // be named: without `d=i` the baseline reading of `a=d,i=5` stands, which
            // removed the image and its bytes rather than one placement of it (S3, S4).
            (Some(DeleteField::Image), Some(image_id), Some(placement_id)) => {
                Ok(DeleteSelector::Placement {
                    image_id,
                    placement_id,
                })
            }
            (Some(DeleteField::Image), Some(id), None) | (None, Some(id), _) => {
                Ok(DeleteSelector::Image(id))
            }
            (Some(DeleteField::Image), None, _) => {
                Err(DecodeError::Malformed("kitty delete without an image id"))
            }
            (None, None, _) => Ok(DeleteSelector::All),
        }
    }
}

fn parse_kitty_number(value: &[u8], reason: &'static str) -> Result<u32, DecodeError> {
    parse_number(value)
        .map(|(value, _)| value)
        .map_err(|_| DecodeError::Malformed(reason))
}

/// Parses a field the decoder validates but does not keep.
///
/// The alternative — the catch-all this replaced — accepted any value for a key
/// it knew, so `c=wide` produced an image placed at a size nobody asked for.
fn parse_kitty_dropped(value: &[u8], reason: &'static str) -> Result<(), DecodeError> {
    parse_kitty_number(value, reason).map(|_| ())
}

/// Parses a field where `0` means "automatic" rather than zero (`c=`, `r=`, `p=`).
fn parse_kitty_optional(value: &[u8], reason: &'static str) -> Result<Option<u32>, DecodeError> {
    match parse_kitty_number(value, reason)? {
        0 => Ok(None),
        number => Ok(Some(number)),
    }
}

/// Parses a field that may carry a sign, which only `z=` does.
fn parse_kitty_signed(value: &[u8], reason: &'static str) -> Result<i32, DecodeError> {
    let (negative, digits) = match value.first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let magnitude = parse_kitty_number(digits, reason)?;
    let Ok(magnitude) = i32::try_from(magnitude) else {
        return Err(DecodeError::Malformed(reason));
    };
    Ok(if negative { -magnitude } else { magnitude })
}

fn parse_kitty_dimension(value: &[u8]) -> Result<u32, DecodeError> {
    parse_kitty_number(value, "kitty dimension")
}

/// Wraps raw RGB or RGBA bytes as an RGBA image.
fn raw_to_rgba(
    bytes: &[u8],
    width: u32,
    height: u32,
    channels: usize,
) -> Result<DecodedImage, DecodeError> {
    let pixels = (width as usize) * (height as usize);
    let expected = pixels
        .checked_mul(channels)
        .ok_or(DecodeError::Malformed("kitty raw size"))?;
    if bytes.len() != expected {
        return Err(DecodeError::Malformed("kitty raw size"));
    }
    let mut rgba = Vec::with_capacity(pixels * 4);
    if channels == 4 {
        rgba.extend_from_slice(bytes);
    } else {
        for pixel in bytes.chunks(3) {
            if let [red, green, blue] = pixel {
                rgba.extend_from_slice(&[*red, *green, *blue, 0xff]);
            }
        }
    }
    Ok(DecodedImage::plain(width, height, rgba))
}

// --- sixel -------------------------------------------------------------------

/// Default sixel palette: a 16-entry VT340-like base palette repeated over the
/// 256 registers, so a payload that selects a colour without defining it still
/// paints something deterministic.
fn default_sixel_palette() -> [[u8; 4]; 256] {
    const BASE: [[u8; 3]; 16] = [
        [0, 0, 0],
        [0, 0, 100],
        [0, 100, 0],
        [0, 100, 100],
        [100, 0, 0],
        [100, 0, 100],
        [100, 100, 0],
        [100, 100, 100],
        [50, 50, 50],
        [0, 0, 50],
        [0, 50, 0],
        [0, 50, 50],
        [50, 0, 0],
        [50, 0, 50],
        [50, 50, 0],
        [80, 80, 80],
    ];
    let mut palette = [[0u8; 4]; 256];
    for (index, entry) in palette.iter_mut().enumerate() {
        let base = BASE[index % BASE.len()];
        entry[0] = scale_percent(u32::from(base[0]));
        entry[1] = scale_percent(u32::from(base[1]));
        entry[2] = scale_percent(u32::from(base[2]));
        entry[3] = 0xff;
    }
    palette
}

/// Converts a 0-100 sixel colour component to 0-255, clamping out-of-range input.
fn scale_percent(value: u32) -> u8 {
    (value.min(100) * 255 / 100) as u8
}

/// Decodes a sixel DCS payload into an RGBA image with a transparent background.
///
/// The payload is parsed twice: the first pass validates every painted pixel
/// against the limits and returns the final extent, the second pass paints into
/// an exactly-sized buffer. That keeps the allocation equal to the painted area
/// and means an oversized image is refused before anything is reserved. A
/// declared raster size (`"Pan;Pad;Ph;Pv`) is only validated against the limits,
/// never used to size the canvas: the pixels outside the painted area would be
/// transparent anyway.
fn decode_sixel(payload: &[u8], limits: &DecodeLimits) -> Result<DecodedImage, DecodeError> {
    let (width, height) = run_sixel(payload, limits, |_, _, _| {})?;
    if width == 0 || height == 0 {
        return Err(DecodeError::Empty);
    }
    check_dimensions(width, height, limits)?;
    let stride = width as usize;
    let mut rgba = vec![0u8; stride * height as usize * 4];
    run_sixel(payload, limits, |x, y, color| {
        let offset = (y as usize * stride + x as usize) * 4;
        rgba[offset..offset + 4].copy_from_slice(&color);
    })?;
    Ok(DecodedImage::plain(width, height, rgba))
}

/// Runs the sixel state machine, reporting every painted pixel to `paint`.
///
/// Returns the painted extent (`width`, `height`) in pixels.
fn run_sixel<F>(
    payload: &[u8],
    limits: &DecodeLimits,
    mut paint: F,
) -> Result<(u32, u32), DecodeError>
where
    F: FnMut(u32, u32, [u8; 4]),
{
    let mut palette = default_sixel_palette();
    let mut color = 0usize;
    let mut x: u32 = 0;
    let mut band: u32 = 0;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut repeat: Option<u32> = None;
    let mut pos = 0;

    while pos < payload.len() {
        let byte = payload[pos];
        match byte {
            b'"' => {
                pos = parse_raster_attributes(payload, pos + 1, limits)?;
                repeat = None;
            }
            b'#' => {
                pos = parse_sixel_color(payload, pos + 1, &mut palette, &mut color)?;
                repeat = None;
            }
            b'!' => {
                let (count, next) = parse_number_at(payload, pos + 1)?;
                if count == 0 {
                    return Err(DecodeError::Malformed("sixel repeat count"));
                }
                repeat = Some(count);
                pos = next;
            }
            b'$' => {
                x = 0;
                repeat = None;
                pos += 1;
            }
            b'-' => {
                band = band
                    .checked_add(1)
                    .ok_or(DecodeError::Malformed("sixel band overflow"))?;
                x = 0;
                repeat = None;
                pos += 1;
            }
            b'?'..=b'~' => {
                let bits = byte - b'?'; // six vertical pixels in one character
                let times = repeat.take().unwrap_or(1);
                for _ in 0..times {
                    for bit in 0..6u32 {
                        if bits & (1 << bit) == 0 {
                            continue;
                        }
                        let y = band
                            .checked_mul(6)
                            .and_then(|base| base.checked_add(bit))
                            .ok_or(DecodeError::Malformed("sixel band overflow"))?;
                        let extent_width = x
                            .checked_add(1)
                            .ok_or(DecodeError::Malformed("sixel column overflow"))?;
                        let extent_height = y
                            .checked_add(1)
                            .ok_or(DecodeError::Malformed("sixel row overflow"))?;
                        let extent_width = width.max(extent_width);
                        let extent_height = height.max(extent_height);
                        if extent_width > limits.max_dimension
                            || extent_height > limits.max_dimension
                            || u64::from(extent_width) * u64::from(extent_height)
                                > limits.max_pixels as u64
                        {
                            return Err(DecodeError::TooLarge {
                                width: extent_width,
                                height: extent_height,
                                max_dimension: limits.max_dimension,
                                max_pixels: limits.max_pixels,
                            });
                        }
                        width = extent_width;
                        height = extent_height;
                        paint(x, y, palette[color]);
                    }
                    x = x
                        .checked_add(1)
                        .ok_or(DecodeError::Malformed("sixel column overflow"))?;
                }
                pos += 1;
            }
            _ => {
                // Whitespace and unknown controls are not pixel data.
                repeat = None;
                pos += 1;
            }
        }
    }
    Ok((width, height))
}

/// Parses `"Pan;Pad;Ph;Pv` and checks a declared size against the limits.
fn parse_raster_attributes(
    payload: &[u8],
    mut pos: usize,
    limits: &DecodeLimits,
) -> Result<usize, DecodeError> {
    let mut values: [u32; 4] = [0; 4];
    let mut count = 0;
    while pos < payload.len() && payload[pos].is_ascii_digit() && count < values.len() {
        let (value, next) = parse_number_at(payload, pos)?;
        values[count] = value;
        count += 1;
        pos = next;
        if pos < payload.len() && payload[pos] == b';' {
            pos += 1;
        } else {
            break;
        }
    }
    if count >= 4 {
        let (width, height) = (values[2], values[3]);
        if width > limits.max_dimension
            || height > limits.max_dimension
            || u64::from(width) * u64::from(height) > limits.max_pixels as u64
        {
            return Err(DecodeError::TooLarge {
                width,
                height,
                max_dimension: limits.max_dimension,
                max_pixels: limits.max_pixels,
            });
        }
    }
    Ok(pos)
}

/// Parses `#Pc` (select), `#Pc;2;Pr;Pg;Pb` (define RGB, components 0-100) and
/// `#Pc;1;Ph;Pl;Ps` (define HLS).
fn parse_sixel_color(
    payload: &[u8],
    pos: usize,
    palette: &mut [[u8; 4]; 256],
    color: &mut usize,
) -> Result<usize, DecodeError> {
    let (index, mut pos) = parse_number_at(payload, pos)?;
    if index > 255 {
        return Err(DecodeError::Malformed("sixel colour index"));
    }
    *color = index as usize;
    if pos >= payload.len() || payload[pos] != b';' {
        return Ok(pos);
    }
    // A definition: `;Pu;Px;Py;Pz`.
    let (space, next) = parse_number_at(payload, pos + 1)?;
    pos = next;
    match space {
        // 1 is HLS and 2 is RGB.
        1 | 2 => {}
        _ => return Err(DecodeError::Malformed("sixel colour space")),
    }
    let mut components = [0u32; 3];
    for component in &mut components {
        if pos >= payload.len() || payload[pos] != b';' {
            return Err(DecodeError::Malformed("sixel colour definition"));
        }
        let (value, next) = parse_number_at(payload, pos + 1)?;
        *component = value;
        pos = next;
    }
    palette[*color] = match space {
        // HLS: the hue is an angle in degrees, so it is not a 0-100 component and
        // is not clamped like one.
        1 => hls_to_rgba(components[0], components[1], components[2]),
        _ => [
            scale_percent(components[0]),
            scale_percent(components[1]),
            scale_percent(components[2]),
            0xff,
        ],
    };
    Ok(pos)
}

/// Converts an HLS triple to RGBA: hue in degrees, lightness and saturation in
/// percent, as the sixel specification defines them.
///
/// The hue is an angle, so a value outside `0..360` wraps around the circle
/// (`480°` is `120°`) instead of being refused; lightness and saturation are
/// clamped to `0..=100` like the RGB components. No input can panic: the result is
/// clamped to the byte range.
fn hls_to_rgba(hue: u32, lightness: u32, saturation: u32) -> [u8; 4] {
    let sector = (hue % 360) as f32 / 60.0;
    let lightness = f32::from(lightness.min(100) as u8) / 100.0;
    let saturation = f32::from(saturation.min(100) as u8) / 100.0;

    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let second = chroma * (1.0 - ((sector % 2.0) - 1.0).abs());
    let (red, green, blue) = match sector as u32 {
        0 => (chroma, second, 0.0),
        1 => (second, chroma, 0.0),
        2 => (0.0, chroma, second),
        3 => (0.0, second, chroma),
        4 => (second, 0.0, chroma),
        _ => (chroma, 0.0, second),
    };

    let base = lightness - chroma / 2.0;
    let channel = |value: f32| ((value + base) * 255.0).round().clamp(0.0, 255.0) as u8;
    [channel(red), channel(green), channel(blue), 0xff]
}

// --- byte helpers ------------------------------------------------------------

fn split_once(bytes: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == delimiter)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

/// Parses decimal digits at `pos`, returning the value and the position after it.
fn parse_number_at(bytes: &[u8], mut pos: usize) -> Result<(u32, usize), DecodeError> {
    let start = pos;
    let mut value: u32 = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u32::from(bytes[pos] - b'0')))
            .ok_or(DecodeError::Malformed("number overflow"))?;
        pos += 1;
    }
    if pos == start {
        return Err(DecodeError::Malformed("number expected"));
    }
    Ok((value, pos))
}

/// Parses a whole field as a decimal number, rejecting trailing bytes.
fn parse_number(bytes: &[u8]) -> Result<(u32, usize), DecodeError> {
    let (value, pos) = parse_number_at(bytes, 0)?;
    if pos != bytes.len() {
        return Err(DecodeError::Malformed("trailing bytes in number"));
    }
    Ok((value, pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    fn b64_encode(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(B64[(n >> 18) as usize & 63]);
            out.push(B64[(n >> 12) as usize & 63]);
            out.push(if chunk.len() > 1 {
                B64[(n >> 6) as usize & 63]
            } else {
                b'='
            });
            out.push(if chunk.len() > 2 {
                B64[n as usize & 63]
            } else {
                b'='
            });
        }
        out
    }

    fn png_bytes(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(rgba).unwrap();
            writer.finish().unwrap();
        }
        out
    }

    fn truncated_png(width: u32, height: u32) -> Vec<u8> {
        // Signature (8 bytes) plus the IHDR chunk (4 length + 4 type + 13 data + 4
        // CRC) is the whole header: no IDAT at all. If a decoder expanded before
        // checking the dimensions it would fail here with `Malformed`; the tests
        // rely on that difference.
        let png = png_bytes(width, height, &vec![0u8; (width * height * 4) as usize]);
        png[..33].to_vec()
    }

    fn message(protocol: ImageProtocol, payload: impl Into<Vec<u8>>) -> ImageMessage {
        ImageMessage {
            protocol,
            payload: payload.into(),
            offset: 0,
        }
    }

    /// The image a single-message decode produced, failing the test otherwise.
    fn decoded_image(message: &ImageMessage, limits: &DecodeLimits) -> DecodedImage {
        match decode(message, limits).expect("payload decodes") {
            Some(Decoded::Image(image)) => image,
            other => panic!("expected a decoded image, got {other:?}"),
        }
    }

    /// The image a decoder call produced, for the callers that expect one.
    fn expect_image(decoded: Decoded) -> DecodedImage {
        match decoded {
            Decoded::Image(image) => image,
            other => panic!("expected an image, got {other:?}"),
        }
    }

    fn kitty_png(png: &[u8]) -> ImageMessage {
        let mut payload = b"f=100;".to_vec();
        payload.extend_from_slice(&b64_encode(png));
        message(ImageProtocol::Kitty, payload)
    }

    fn iterm2_png(png: &[u8]) -> ImageMessage {
        let mut payload = b"inline=1;width=2;height=2;preserveAspectRatio=1:".to_vec();
        payload.extend_from_slice(&b64_encode(png));
        message(ImageProtocol::Iterm2, payload)
    }

    #[test]
    fn base64_handles_padding_line_breaks_and_invalid_alphabet() {
        assert_eq!(decode_base64(b"aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64(b"YQ==").unwrap(), b"a");
        assert_eq!(decode_base64(b"YWI=").unwrap(), b"ab");
        assert_eq!(
            decode_base64(b"aGVs\nbG8=\r\n").unwrap(),
            b"hello",
            "line breaks inside the payload are ignored"
        );
        assert_eq!(decode_base64(b" aG Vs bG8= ").unwrap(), b"hello");
        assert_eq!(decode_base64(b"aGVs*bG8="), Err(DecodeError::Base64));
        assert_eq!(decode_base64(b"aGVsbG8"), Err(DecodeError::Base64));
        assert_eq!(decode_base64(b"YQ==YQ=="), Err(DecodeError::Base64));
        assert_eq!(decode_base64(b""), Err(DecodeError::Base64));
    }

    #[test]
    fn png_over_max_dimension_is_rejected_before_expanding() {
        let limits = DecodeLimits {
            max_dimension: 2,
            ..DecodeLimits::default()
        };
        let err = decode(&kitty_png(&truncated_png(4, 2)), &limits).unwrap_err();
        assert!(
            matches!(
                err,
                DecodeError::TooLarge {
                    width: 4,
                    height: 2,
                    ..
                }
            ),
            "expected TooLarge from the IHDR, got {err:?}"
        );
    }

    #[test]
    fn png_over_max_pixels_is_rejected() {
        let limits = DecodeLimits {
            max_pixels: 8,
            ..DecodeLimits::default()
        };
        let err = decode(&kitty_png(&truncated_png(4, 4)), &limits).unwrap_err();
        assert!(
            matches!(
                err,
                DecodeError::TooLarge {
                    width: 4,
                    height: 4,
                    ..
                }
            ),
            "expected TooLarge from the IHDR, got {err:?}"
        );
    }

    #[test]
    fn png_roundtrip_keeps_rgba_order() {
        let rgba = [
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            10, 20, 30, 40, // translucent
        ];
        let image = decoded_image(
            &iterm2_png(&png_bytes(2, 2, &rgba)),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.rgba, rgba);
        assert_eq!(image.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(image.pixel(1, 1), Some([10, 20, 30, 40]));
        assert_eq!(image.pixel(2, 0), None);
    }

    #[test]
    fn iterm2_inline_zero_is_unsupported() {
        let payload = b"inline=0;width=2;height=2:not-base64!!".to_vec();
        assert_eq!(
            decode(
                &message(ImageProtocol::Iterm2, payload),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Unsupported)
        );
    }

    #[test]
    fn iterm2_inline_image_decodes_to_the_expected_pixels() {
        let rgba = [1, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let image = decoded_image(
            &iterm2_png(&png_bytes(2, 2, &rgba)),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(image.pixel(1, 0), Some([4, 5, 6, 7]));
        assert_eq!(image.pixel(0, 1), Some([8, 9, 10, 11]));
        assert_eq!(image.pixel(1, 1), Some([12, 13, 14, 15]));
    }

    #[test]
    fn kitty_single_chunk_png_decodes_to_the_expected_pixels() {
        let rgba = [9, 8, 7, 255, 6, 5, 4, 3, 2, 1, 0, 255, 100, 110, 120, 130];
        let image = decoded_image(
            &kitty_png(&png_bytes(2, 2, &rgba)),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.pixel(0, 0), Some([9, 8, 7, 255]));
        assert_eq!(image.pixel(1, 1), Some([100, 110, 120, 130]));
    }

    #[test]
    fn kitty_wire_chunking_is_accepted_and_reassembled() {
        // This used to be refused with `Unsupported`; S1.1 makes it the legal way
        // to send a payload that does not fit in one APC.
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        // One 1x2 RGBA image (8 bytes, 12 base64 symbols) split in two APCs; the
        // second one repeats only the id, exactly as kitty sends it.
        let encoded = b64_encode(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut first = b"i=3,f=32,s=1,v=2,m=1;".to_vec();
        first.extend_from_slice(&encoded[..6]);
        let mut last = b"i=3;".to_vec();
        last.extend_from_slice(&encoded[6..]);
        assert_eq!(
            decoder
                .decode(&message(ImageProtocol::Kitty, first), &limits)
                .unwrap(),
            None,
            "an m=1 chunk is not an image yet"
        );
        let image = expect_image(
            decoder
                .decode(&message(ImageProtocol::Kitty, last), &limits)
                .unwrap()
                .expect("the final chunk completes the transfer"),
        );
        // `f=`, `s=` and `v=` came from the first chunk, which the last one does
        // not repeat.
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 4]));
        assert_eq!(image.pixel(0, 1), Some([5, 6, 7, 8]));
    }

    #[test]
    fn kitty_raw_rgb_is_expanded_to_rgba() {
        let mut payload = b"f=24,s=2,v=1;".to_vec();
        payload.extend_from_slice(&b64_encode(&[1, 2, 3, 4, 5, 6]));
        let image = decoded_image(
            &message(ImageProtocol::Kitty, payload),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(image.pixel(1, 0), Some([4, 5, 6, 255]));
    }

    #[test]
    fn kitty_raw_rgba_keeps_the_alpha_channel() {
        let mut payload = b"f=32,s=1,v=2;".to_vec();
        payload.extend_from_slice(&b64_encode(&[1, 2, 3, 4, 5, 6, 7, 8]));
        let image = decoded_image(
            &message(ImageProtocol::Kitty, payload),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 4]));
        assert_eq!(image.pixel(0, 1), Some([5, 6, 7, 8]));
    }

    #[test]
    fn sixel_colors_repeats_and_band_moves_paint_the_expected_pixels() {
        // Red across the first four columns, `$` back to column 0, blue over rows
        // 0 and 1, `-` to the next band and red again on columns 0 and 1.
        let payload = b"#0;2;100;0;0#0!4@$#1;2;0;0;100#1!4B-#0!2@".to_vec();
        let image = decoded_image(
            &message(ImageProtocol::Sixel, payload),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (4, 7));
        assert_eq!(
            image.pixel(0, 0),
            Some([0, 0, 255, 255]),
            "blue wins the second pass"
        );
        assert_eq!(image.pixel(3, 0), Some([0, 0, 255, 255]));
        assert_eq!(image.pixel(0, 1), Some([0, 0, 255, 255]));
        assert_eq!(image.pixel(3, 1), Some([0, 0, 255, 255]));
        assert_eq!(
            image.pixel(0, 2),
            Some([0, 0, 0, 0]),
            "background is transparent"
        );
        assert_eq!(image.pixel(2, 1), Some([0, 0, 255, 255]));
        assert_eq!(image.pixel(0, 6), Some([255, 0, 0, 255]));
        assert_eq!(image.pixel(1, 6), Some([255, 0, 0, 255]));
        assert_eq!(image.pixel(2, 6), Some([0, 0, 0, 0]));
    }

    #[test]
    fn sixel_over_max_pixels_is_refused() {
        let limits = DecodeLimits {
            max_pixels: 16,
            ..DecodeLimits::default()
        };
        let payload = b"#0;2;0;0;0#0!100~".to_vec();
        let err = decode(&message(ImageProtocol::Sixel, payload), &limits).unwrap_err();
        assert!(
            matches!(err, DecodeError::TooLarge { .. }),
            "expected TooLarge, got {err:?}"
        );
    }

    /// Decodes one sixel payload defining its palette through `definitions`.
    fn sixel_with(definitions: &[u8]) -> Result<DecodedImage, DecodeError> {
        decode(
            &message(ImageProtocol::Sixel, definitions.to_vec()),
            &DecodeLimits::default(),
        )
        .map(|decoded| match decoded {
            Some(Decoded::Image(image)) => image,
            other => panic!("expected a sixel image, got {other:?}"),
        })
    }

    #[test]
    fn sixel_hls_palette_paints_the_encoded_colours() {
        // S5: `#Pc;1;Ph;Pl;Ps` is HLS, with the hue in degrees; before this the
        // decoder refused it with `Unsupported` and the image was dropped.
        let image = sixel_with(b"#0;1;0;50;100#0@#1;1;120;50;100#1@#2;1;240;50;100#2@").unwrap();
        assert_eq!((image.width, image.height), (3, 1));
        assert_eq!(image.pixel(0, 0), Some([255, 0, 0, 255]), "hue 0 is red");
        assert_eq!(
            image.pixel(1, 0),
            Some([0, 255, 0, 255]),
            "hue 120 is green"
        );
        assert_eq!(image.pixel(2, 0), Some([0, 0, 255, 255]), "hue 240 is blue");
    }

    #[test]
    fn sixel_hls_lightness_is_the_grey_ramp() {
        let image = sixel_with(b"#0;1;0;40;0#0@#1;1;0;0;0#1@#2;1;0;100;0#2@").unwrap();
        assert_eq!(image.pixel(0, 0), Some([102, 102, 102, 255]), "L 40");
        assert_eq!(image.pixel(1, 0), Some([0, 0, 0, 255]), "L 0 is black");
        assert_eq!(
            image.pixel(2, 0),
            Some([255, 255, 255, 255]),
            "L 100 is white whatever the hue"
        );
    }

    #[test]
    fn sixel_hls_hue_matches_the_rgb_form_of_the_same_colour() {
        // The fidelity claim of S5: an HLS definition and the RGB definition of the
        // same colour must paint the same pixels.
        let hls = sixel_with(b"#0;1;60;50;100#0@").unwrap();
        let rgb = sixel_with(b"#0;2;100;100;0#0@").unwrap();
        assert_eq!(hls.pixel(0, 0), Some([255, 255, 0, 255]));
        assert_eq!(hls.pixel(0, 0), rgb.pixel(0, 0));
    }

    #[test]
    fn sixel_hls_hue_wraps_around_the_circle() {
        let image = sixel_with(b"#0;1;360;50;100#0@#1;1;480;50;100#1@").unwrap();
        assert_eq!(image.pixel(0, 0), Some([255, 0, 0, 255]), "360 == 0");
        assert_eq!(image.pixel(1, 0), Some([0, 255, 0, 255]), "480 == 120");
    }

    #[test]
    fn an_unrepresentable_sixel_palette_is_refused_without_panicking() {
        for payload in [
            // Truncated definitions: a component is missing.
            &b"#0;1;0;50"[..],
            &b"#0;1;0;50;"[..],
            // A hue that cannot be decoded into a number.
            &b"#0;1;99999999999999999999;50;100"[..],
            // A colour space that is neither RGB nor HLS.
            &b"#0;3;0;50;100"[..],
            // A register outside the 256 the protocol addresses.
            &b"#256;1;0;50;100"[..],
        ] {
            let err = sixel_with(payload)
                .err()
                .unwrap_or_else(|| panic!("{payload:?} must be refused, not decoded"));
            assert!(
                matches!(err, DecodeError::Malformed(_)),
                "{payload:?} gave {err:?}"
            );
        }
    }

    // --- kitty chunked transfers (S1.1 - S1.4) -------------------------------

    /// One kitty APC: `a=T,<extra>[,i=<id>][,m=<flag>];<base64 data>`.
    fn kitty_chunk(extra: &str, id: Option<u32>, more: Option<bool>, data: &[u8]) -> ImageMessage {
        let mut header = String::from("a=T");
        if !extra.is_empty() {
            header.push(',');
            header.push_str(extra);
        }
        if let Some(id) = id {
            header.push_str(&format!(",i={id}"));
        }
        match more {
            Some(true) => header.push_str(",m=1"),
            Some(false) => header.push_str(",m=0"),
            None => {}
        }
        let mut payload = header.into_bytes();
        payload.push(b';');
        payload.extend_from_slice(data);
        message(ImageProtocol::Kitty, payload)
    }

    /// Splits `data` into at most `count` even pieces, so one fixture can be sent
    /// over several chunks.
    fn split_evenly(data: &[u8], count: usize) -> Vec<Vec<u8>> {
        let size = data.len().div_ceil(count).max(1);
        data.chunks(size).map(|piece| piece.to_vec()).collect()
    }

    /// `count` chunks of one transfer: every one but the last carries `m=1`, the
    /// last carries `m=0`.
    fn chunked(extra: &str, id: u32, data: &[u8], count: usize) -> Vec<ImageMessage> {
        let pieces = split_evenly(data, count);
        let last = pieces.len() - 1;
        pieces
            .iter()
            .enumerate()
            .map(|(index, piece)| kitty_chunk(extra, Some(id), Some(index < last), piece))
            .collect()
    }

    /// Feeds `messages` in order and collects the images they produced.
    fn decode_all(
        decoder: &mut ImageDecoder,
        messages: &[ImageMessage],
        limits: &DecodeLimits,
    ) -> Vec<DecodedImage> {
        messages
            .iter()
            .filter_map(
                |message| match decoder.decode(message, limits).expect("chunk accepted") {
                    Some(Decoded::Image(image)) => Some(image),
                    None => None,
                    Some(other) => panic!("expected an image, got {other:?}"),
                },
            )
            .collect()
    }

    #[test]
    fn a_chunk_stream_names_the_image_only_in_its_first_chunk() {
        // S1.1 and how a real sender spells a chunked transfer: the first chunk
        // carries the whole header, every later chunk carries `m` and optionally `q`
        // and nothing else, and the last one says `m=0`. Requiring `i=` on every
        // chunk — which the fixtures used to do — refused every transfer a client
        // actually sends, so the image never arrived and nothing was drawn.
        let rgba = [1, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let png = png_bytes(2, 2, &rgba);
        let limits = DecodeLimits::default();
        let whole = match decode(&kitty_png(&png), &limits).unwrap() {
            Some(Decoded::Image(image)) => image,
            other => panic!("expected an image, got {other:?}"),
        };

        let encoded = b64_encode(&png);
        let (head, rest) = encoded.split_at(8);
        let with_header = |header: &[u8], body: &[u8]| {
            let mut payload = header.to_vec();
            payload.extend_from_slice(body);
            message(ImageProtocol::Kitty, payload)
        };

        let mut decoder = ImageDecoder::new();
        assert_eq!(
            decoder
                .decode(&with_header(b"f=100,i=9,m=1;", head), &limits)
                .unwrap(),
            None,
            "the first chunk only starts the transfer"
        );
        assert_eq!(
            decoder
                .decode(&with_header(b"q=2,m=1;", &rest[..6]), &limits)
                .unwrap(),
            None,
            "a continuation chunk names no image"
        );
        let image = match decoder
            .decode(&with_header(b"q=2,m=0;", &rest[6..]), &limits)
            .unwrap()
        {
            Some(Decoded::Image(image)) => image,
            other => panic!("expected the finished image, got {other:?}"),
        };
        assert_eq!(image.rgba, whole.rgba, "the chunks reassembled in order");
        assert_eq!(
            image.image_id,
            Some(9),
            "the id comes from the first chunk and reaches the image"
        );
        assert_eq!(decoder.pending_transfers(), 0, "the transfer is closed");
    }

    #[test]
    fn a_kitty_png_split_in_two_chunks_decodes_like_a_single_chunk() {
        let rgba = [1, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let png = png_bytes(2, 2, &rgba);
        let limits = DecodeLimits::default();
        // The same `i=` as the chunked messages below: the identity of the image is
        // part of the result now (T3a), so comparing the pixels and the refusals
        // means comparing two images that name the same id.
        let whole = decoded_image(&kitty_png_with_header(b"f=100,i=1", &png), &limits);

        let mut decoder = ImageDecoder::new();
        let messages = chunked("f=100", 1, &b64_encode(&png), 2);
        let images = decode_all(&mut decoder, &messages, &limits);
        assert_eq!(images.len(), 1, "only the last chunk produces an image");
        assert_eq!(images[0], whole);
        assert_eq!(images[0].pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(images[0].pixel(1, 1), Some([12, 13, 14, 15]));
        assert_eq!(
            decoder.pending_transfers(),
            0,
            "the finished transfer frees its buffer"
        );
        assert_eq!(decoder.pending_bytes(), 0);
    }

    #[test]
    fn a_kitty_png_split_in_three_chunks_decodes_like_a_single_chunk() {
        let rgba = [3, 1, 4, 255, 1, 5, 9, 2, 6, 5, 3, 5, 9, 7, 9, 200];
        let png = png_bytes(2, 2, &rgba);
        let limits = DecodeLimits::default();
        let whole = decoded_image(&kitty_png_with_header(b"f=100,i=2", &png), &limits);

        let mut decoder = ImageDecoder::new();
        let messages = chunked("f=100", 2, &b64_encode(&png), 3);
        assert_eq!(messages.len(), 3);
        let images = decode_all(&mut decoder, &messages, &limits);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0], whole);
        assert_eq!(images[0].pixel(1, 0), Some([1, 5, 9, 2]));
        assert_eq!(images[0].pixel(1, 1), Some([9, 7, 9, 200]));
        assert_eq!(decoder.pending_transfers(), 0);
    }

    #[test]
    fn two_interleaved_kitty_transfers_decode_separately() {
        let a = [1u8, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let b = [
            90u8, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105,
        ];
        let limits = DecodeLimits::default();
        let chunks_a = chunked("f=100", 1, &b64_encode(&png_bytes(2, 2, &a)), 2);
        let chunks_b = chunked("f=100", 2, &b64_encode(&png_bytes(2, 2, &b)), 2);

        let mut decoder = ImageDecoder::new();
        assert_eq!(decoder.decode(&chunks_a[0], &limits).unwrap(), None);
        assert_eq!(decoder.decode(&chunks_b[0], &limits).unwrap(), None);
        assert_eq!(decoder.pending_transfers(), 2, "both ids are in flight");

        let first = expect_image(
            decoder
                .decode(&chunks_a[1], &limits)
                .unwrap()
                .expect("A finished"),
        );
        let second = expect_image(
            decoder
                .decode(&chunks_b[1], &limits)
                .unwrap()
                .expect("B finished"),
        );
        assert_eq!((first.width, first.height), (2, 2));
        assert_eq!(first.pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(first.pixel(1, 1), Some([12, 13, 14, 15]));
        assert_eq!((second.width, second.height), (2, 2));
        assert_eq!(second.pixel(0, 0), Some([90, 91, 92, 93]));
        assert_eq!(second.pixel(1, 1), Some([102, 103, 104, 105]));
        assert_eq!(decoder.pending_transfers(), 0);
    }

    #[test]
    fn a_chunk_without_an_image_id_is_malformed() {
        let mut decoder = ImageDecoder::new();
        let message = kitty_chunk("f=100", None, Some(true), b"AAAA");
        assert_eq!(
            decoder.decode(&message, &DecodeLimits::default()),
            Err(DecodeError::Malformed(
                "kitty chunked transfer without an image id"
            ))
        );
        assert_eq!(
            decoder.pending_transfers(),
            0,
            "a refused chunk must not leave state behind"
        );
        assert_eq!(decoder.pending_bytes(), 0);
    }

    #[test]
    fn an_explicit_last_chunk_without_state_is_a_single_chunk_image() {
        // Kitty lets the sender spell `m=0` on a lone chunk. Refusing it would drop
        // images the previous decoder accepted, so it decodes as one chunk here.
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        let raw = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let message = kitty_chunk("f=32,s=2,v=1", Some(7), Some(false), &b64_encode(&raw));
        let image = expect_image(
            decoder
                .decode(&message, &limits)
                .unwrap()
                .expect("an image, not a chunk"),
        );
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(decoder.pending_transfers(), 0);
    }

    #[test]
    fn a_transfer_over_the_per_transfer_bound_is_too_large() {
        let limits = DecodeLimits {
            max_input_bytes: 80,
            ..DecodeLimits::default()
        };
        let mut decoder = ImageDecoder::new();
        let data = vec![b'A'; 40];
        for _ in 0..2 {
            assert_eq!(
                decoder
                    .decode(&kitty_chunk("f=100", Some(1), Some(true), &data), &limits)
                    .unwrap(),
                None
            );
        }
        let err = decoder
            .decode(&kitty_chunk("f=100", Some(1), Some(true), &data), &limits)
            .unwrap_err();
        assert!(
            matches!(err, DecodeError::TooLarge { .. }),
            "expected TooLarge, got {err:?}"
        );
        assert_eq!(
            decoder.pending_transfers(),
            0,
            "the overrun transfer is discarded, not grown"
        );
        assert_eq!(decoder.pending_bytes(), 0);
    }

    #[test]
    fn a_continuation_chunk_never_evicts_another_transfer() {
        // Four transfers live is the bound, not a reason to evict when a chunk
        // simply continues one of them: the count is not growing.
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        let mut chunks = Vec::new();
        for id in 1..=4u32 {
            let raw = [id as u8, 2, 3, 4, 5, 6, 7, 8];
            chunks.push(chunked("f=32,s=2,v=1", id, &b64_encode(&raw), 2));
        }
        for chunk in &chunks {
            decoder.decode(&chunk[0], &limits).unwrap();
        }
        assert_eq!(decoder.pending_transfers(), MAX_IN_FLIGHT_TRANSFERS);
        assert_eq!(decoder.dropped(), 0);

        let image = expect_image(
            decoder
                .decode(&chunks[0][1], &limits)
                .unwrap()
                .expect("the continued transfer finishes"),
        );
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(decoder.dropped(), 0, "no sibling transfer was evicted");
        assert_eq!(decoder.pending_transfers(), 3);
    }

    #[test]
    fn the_oldest_transfer_is_evicted_so_the_other_ones_still_decode() {
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        // Each transfer is one 2x1 RGBA image (8 bytes, 12 base64 symbols) sent in
        // two chunks, so every id can be finished and checked afterwards.
        let mut finals = Vec::new();
        for id in 1..=5u32 {
            let raw = [id as u8, 2, 3, 4, 5, 6, 7, 8];
            let chunks = chunked("f=32,s=2,v=1", id, &b64_encode(&raw), 2);
            assert_eq!(
                decoder.decode(&chunks[0], &limits).unwrap(),
                None,
                "id {id}"
            );
            finals.push(chunks[1].clone());
        }
        assert_eq!(
            decoder.pending_transfers(),
            MAX_IN_FLIGHT_TRANSFERS,
            "only four transfers are held"
        );
        assert_eq!(
            decoder.dropped(),
            1,
            "the oldest transfer is evicted and counted"
        );

        // Id 1 lost its state. Its final chunk is now read as a standalone image
        // and, being half a frame, must not decode: no silent success either way.
        assert!(
            decoder.decode(&finals[0], &limits).is_err(),
            "half a frame must not decode as an image"
        );
        for (offset, final_chunk) in finals[1..].iter().enumerate() {
            let id = offset as u8 + 2;
            let image = expect_image(
                decoder
                    .decode(final_chunk, &limits)
                    .unwrap()
                    .unwrap_or_else(|| panic!("id {id} must still finish")),
            );
            assert_eq!((image.width, image.height), (2, 1));
            assert_eq!(image.pixel(0, 0), Some([id, 2, 3, 4]));
            assert_eq!(image.pixel(1, 0), Some([5, 6, 7, 8]));
        }
        assert_eq!(decoder.pending_transfers(), 0);
    }

    #[test]
    fn the_aggregate_bound_evicts_the_oldest_transfer() {
        // A 5x5 RGBA image is 100 bytes, 136 base64 symbols. With a 200-byte
        // per-message bound the aggregate bound is 400 symbols: one nearly-full
        // transfer plus the first chunk of three others no longer fits.
        let limits = DecodeLimits {
            max_input_bytes: 200,
            ..DecodeLimits::default()
        };
        let raw: Vec<u8> = (0..100u8).collect();
        let encoded = b64_encode(&raw);
        assert_eq!(encoded.len(), 136);
        let body = |id: u32, more: bool, data: &[u8]| {
            kitty_chunk("f=32,s=5,v=5", Some(id), Some(more), data)
        };

        let mut decoder = ImageDecoder::new();
        // Id 1 holds 170 symbols of a payload that is never finished.
        let filler = vec![b'A'; 170];
        assert_eq!(
            decoder.decode(&body(1, true, &filler), &limits).unwrap(),
            None
        );
        // Ids 2 and 3 hold the first chunk of a real image each.
        for id in 2..=3u32 {
            assert_eq!(
                decoder
                    .decode(&body(id, true, &encoded[..100]), &limits)
                    .unwrap(),
                None
            );
        }
        assert_eq!(decoder.pending_bytes(), 370);

        // The fourth first-chunk pushes the total to 470, past the 400-symbol
        // aggregate bound, so the oldest transfer is evicted — not the newest.
        assert_eq!(
            decoder
                .decode(&body(4, true, &encoded[..100]), &limits)
                .unwrap(),
            None
        );
        assert_eq!(decoder.dropped(), 1);
        assert_eq!(decoder.pending_transfers(), 3);
        assert_eq!(decoder.pending_bytes(), 300);

        // The evicted id is gone; the ones that remain still finish normally.
        assert!(matches!(
            decoder.decode(&body(1, false, b"AAAA"), &limits),
            Err(DecodeError::Malformed(_))
        ));
        let image = expect_image(
            decoder
                .decode(&body(2, false, &encoded[100..]), &limits)
                .unwrap()
                .expect("id 2 finished"),
        );
        assert_eq!((image.width, image.height), (5, 5));
        assert_eq!(image.pixel(0, 0), Some([0, 1, 2, 3]));
        assert_eq!(image.pixel(4, 4), Some([96, 97, 98, 99]));
    }

    #[test]
    fn a_lone_chunk_does_not_disturb_a_later_single_chunk_image() {
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        let rgba = [7, 8, 9, 255, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let png = png_bytes(2, 2, &rgba);

        // A transfer that never finishes stays in flight; it must not be spliced
        // into the single-chunk image that arrives next.
        let stray = chunked("f=100", 4, &b64_encode(&png), 2);
        assert_eq!(decoder.decode(&stray[0], &limits).unwrap(), None);
        assert!(decoder.pending_bytes() > 0);

        let image = expect_image(
            decoder
                .decode(&kitty_png(&png), &limits)
                .unwrap()
                .expect("a single-chunk image"),
        );
        assert_eq!(image.pixel(0, 0), Some([7, 8, 9, 255]));
        assert_eq!(image.pixel(1, 1), Some([9, 10, 11, 12]));
        assert_eq!(
            decoder.pending_transfers(),
            1,
            "the stray chunk is still in flight, untouched"
        );
        assert!(decoder.pending_bytes() > 0);
    }

    /// A single-chunk kitty transfer whose header is `header` instead of the bare
    /// `f=100`, so a test can add fields and prove what they do.
    fn kitty_png_with_header(header: &[u8], png: &[u8]) -> ImageMessage {
        let mut payload = header.to_vec();
        payload.push(b';');
        payload.extend_from_slice(&b64_encode(png));
        message(ImageProtocol::Kitty, payload)
    }

    #[test]
    fn kitty_unknown_header_key_is_refused() {
        // S2.1: a key outside the allowlist used to be swallowed by a catch-all, so
        // a sequence nobody understands was drawn as if it were a plain transfer.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        assert_eq!(
            decode(
                &kitty_png_with_header(b"f=100,zzz=1", &png),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Unsupported)
        );
    }

    #[test]
    fn a_kitty_placement_without_an_image_id_is_malformed() {
        // S3.9: `a=p` names an image it does not carry, so `i=` is mandatory and a
        // payload without it says which field is missing instead of `Unsupported`.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=p;".to_vec()),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Malformed(
                "kitty placement without an image id"
            ))
        );
    }

    #[test]
    fn a_kitty_placement_returns_the_image_id_and_hints_without_pixels() {
        // S3.8: `a=p` is neither an error nor an image. It names the id and the
        // geometry, so the caller adds a placement without decoding any data.
        assert_eq!(
            decode(
                &message(
                    ImageProtocol::Kitty,
                    b"a=p,i=7,c=2,r=1,x=3,y=4,z=5,p=6".to_vec()
                ),
                &DecodeLimits::default()
            ),
            Ok(Some(Decoded::Placement {
                image_id: 7,
                hints: PlacementHints {
                    columns: Some(2),
                    rows: Some(1),
                    x: 3,
                    y: 4,
                    width: None,
                    height: None,
                    offset_x: 0,
                    offset_y: 0,
                    z: 5,
                    placement_id: Some(6),
                },
            }))
        );
    }

    #[test]
    fn a_unicode_placeholder_placement_is_reported_without_pixels() {
        // S5: `a=p,U=1` is a virtual placement. It names the image, the cell box and
        // the optional `p=`, and carries no pixels, so the caller records it instead
        // of anchoring it.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=p,U=1,i=7,c=2,r=1,p=6".to_vec()),
                &DecodeLimits::default()
            ),
            Ok(Some(Decoded::VirtualPlacement {
                image_id: 7,
                hints: PlacementHints {
                    columns: Some(2),
                    rows: Some(1),
                    placement_id: Some(6),
                    ..PlacementHints::default()
                },
            }))
        );
    }

    #[test]
    fn a_virtual_placement_without_a_placement_id_or_a_box_is_accepted() {
        // S5: `p=` is optional, and `c=`/`r=` keep the automatic default every other
        // placement has, so a bare `a=p,U=1,i=7` is a virtual placement with no box of
        // its own rather than a malformed header.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=p,U=1,i=7".to_vec()),
                &DecodeLimits::default()
            ),
            Ok(Some(Decoded::VirtualPlacement {
                image_id: 7,
                hints: PlacementHints::default(),
            }))
        );
    }

    #[test]
    fn a_virtual_placement_without_an_image_id_is_malformed() {
        // S5: the cells name their image through their foreground colour, so the
        // `i=` is the whole meaning of a virtual placement. Without it the header
        // names no image, exactly like an `a=p` without one.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=p,U=1;".to_vec()),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Malformed(
                "kitty placement without an image id"
            ))
        );
    }

    #[test]
    fn only_zero_and_one_are_unicode_placeholder_values() {
        // S10: `U=0` still means an ordinary placement, and any other number is
        // malformed instead of a field that is read and silently ignored.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=p,i=7,U=0".to_vec()),
                &DecodeLimits::default()
            ),
            Ok(Some(Decoded::Placement {
                image_id: 7,
                hints: PlacementHints::default(),
            }))
        );
        for header in [&b"a=p,i=7,U=2"[..], &b"a=p,i=7,U=yes"[..]] {
            assert_eq!(
                decode(
                    &message(ImageProtocol::Kitty, header.to_vec()),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Malformed("kitty U")),
                "{header:?}"
            );
        }
    }

    #[test]
    fn kitty_placement_hints_reach_the_decoded_image() {
        // T3a: the hints stop dying in the parser. `c=0` and `r=0` mean "automatic"
        // in the protocol, so they arrive as `None`, not as a zero-cell box.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let image = decoded_image(
            &kitty_png_with_header(b"f=100,i=9,p=4,c=3,r=0,x=1,y=2,z=-2", &png),
            &DecodeLimits::default(),
        );
        assert_eq!(image.image_id, Some(9));
        assert_eq!(image.hints.columns, Some(3));
        assert_eq!(image.hints.rows, None, "r=0 means automatic");
        assert_eq!((image.hints.x, image.hints.y), (1, 2));
        assert_eq!(image.hints.z, -2);
        assert_eq!(image.hints.placement_id, Some(4));
    }

    #[test]
    fn a_transfer_decodes_whether_it_draws() {
        // S9.1: `a=T` transmits and draws, `a=t` only transmits. The distinction has
        // to survive the decoder, because the caller is what draws.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        for (header, display) in [
            (&b"f=100,a=T"[..], true),
            (&b"f=100,a=t"[..], false),
            (&b"f=100"[..], true),
        ] {
            let image = decoded_image(
                &kitty_png_with_header(header, &png),
                &DecodeLimits::default(),
            );
            assert_eq!(image.display, display, "{header:?}");
        }

        // A chunked transfer carries the action on its first chunk, like its other
        // header fields.
        let body = b64_encode(&png);
        let (head, tail) = body.split_at(body.len() / 2);
        let first = message(
            ImageProtocol::Kitty,
            [b"a=t,f=100,i=7,m=1;".as_slice(), head].concat(),
        );
        let mut decoder = ImageDecoder::new();
        assert_eq!(decoder.decode(&first, &DecodeLimits::default()), Ok(None));
        let rest = message(
            ImageProtocol::Kitty,
            [b"i=7,m=0;".as_slice(), tail].concat(),
        );
        let Some(Decoded::Image(image)) = decoder
            .decode(&rest, &DecodeLimits::default())
            .expect("the transfer completes")
        else {
            panic!("the final chunk produces an image");
        };
        assert!(!image.display, "the first chunk decided it");
    }

    #[test]
    fn kitty_source_rectangle_and_cell_offset_reach_the_image() {
        // S9.5: `x=`, `y=`, `w=` and `h=` are the source rectangle and `X=`/`Y=` the
        // offset inside the cell. They used to be either dropped or swapped.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let image = decoded_image(
            &kitty_png_with_header(b"f=100,i=9,x=3,y=4,w=5,h=6,X=7,Y=8", &png),
            &DecodeLimits::default(),
        );
        assert_eq!((image.hints.x, image.hints.y), (3, 4));
        assert_eq!((image.hints.width, image.hints.height), (Some(5), Some(6)));
        assert_eq!((image.hints.offset_x, image.hints.offset_y), (7, 8));
    }

    #[test]
    fn a_protocol_without_placement_hints_carries_none() {
        // The iTerm2 decoder knows nothing about kitty's fields; it must not invent
        // them, and an image with no `i=` has no identity to reuse.
        let rgba = [1, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let image = decoded_image(
            &iterm2_png(&png_bytes(2, 2, &rgba)),
            &DecodeLimits::default(),
        );
        assert_eq!(image.image_id, None);
        assert_eq!(image.hints, PlacementHints::default());
    }

    #[test]
    fn kitty_placement_hints_are_accepted_and_change_nothing() {
        // S2.2: the fields the protocol lets a sender add to a plain transfer are
        // parsed and then ignored until there is a placement model (S3, S4).
        let rgba = [1, 2, 3, 255, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let png = png_bytes(2, 2, &rgba);
        let plain = decoded_image(&kitty_png(&png), &DecodeLimits::default());
        let hinted = decoded_image(
            &kitty_png_with_header(
                b"f=100,i=5,p=7,c=3,r=2,x=1,y=2,X=0,Y=1,z=-1,q=1,C=1,U=0",
                &png,
            ),
            &DecodeLimits::default(),
        );
        assert_eq!((hinted.width, hinted.height), (plain.width, plain.height));
        assert_eq!(hinted.pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(hinted.pixel(1, 1), plain.pixel(1, 1));
    }

    #[test]
    fn kitty_known_key_with_a_bad_value_is_malformed_with_its_own_reason() {
        // S2.3: a known key that does not parse is a malformed payload, not an
        // unsupported feature, and the reason names the key that failed.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        for (header, reason) in [
            (&b"f=100,c=wide"[..], "kitty c"),
            (&b"f=100,r="[..], "kitty r"),
            (&b"f=100,z=near"[..], "kitty z"),
            (&b"f=100,q=9"[..], "kitty q"),
        ] {
            assert_eq!(
                decode(
                    &kitty_png_with_header(header, &png),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Malformed(reason)),
                "{header:?}"
            );
        }
    }

    #[test]
    fn a_query_returns_the_image_id_and_the_quiet_level() {
        // S5.1: `a=q` asks the terminal for the state of one image and carries no
        // pixels, so it is neither an image nor a placement. `q=` is the quiet level
        // the caller answers with, and an absent one is level 0 (always answer).
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=q,i=5".to_vec()),
                &DecodeLimits::default()
            ),
            Ok(Some(Decoded::Query {
                image_id: 5,
                quiet: 0,
                loaded: false
            }))
        );
        for (header, quiet) in [
            (&b"a=q,i=5,q=1"[..], 1u8),
            (&b"a=q,q=2,i=5"[..], 2),
            (&b"a=q,i=5,q=0"[..], 0),
        ] {
            assert_eq!(
                decode(
                    &message(ImageProtocol::Kitty, header.to_vec()),
                    &DecodeLimits::default()
                ),
                Ok(Some(Decoded::Query {
                    image_id: 5,
                    quiet,
                    loaded: false
                })),
                "{header:?}"
            );
        }
        // A query names the image it asks about, so without `i=` there is nothing to
        // answer and the payload says which field is missing.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=q,q=1".to_vec()),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Malformed("kitty query without an image id"))
        );
        // The `q=` of a query is the one already whitelisted: 0, 1 or 2.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=q,i=5,q=3".to_vec()),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Malformed("kitty q"))
        );
    }

    #[test]
    fn a_delete_without_a_selector_deletes_the_named_image_only() {
        // S5.9: this is a deliberate deviation from kitty, whose bare `a=d` deletes
        // everything. Here the destructive case has to be spelled out, so `a=d,i=5`
        // deletes image 5 and only an explicit `d=a` deletes the whole registry.
        for (header, selector) in [
            (&b"a=d,i=5"[..], DeleteSelector::Image(5)),
            (&b"a=d,i=5,d=i"[..], DeleteSelector::Image(5)),
            (&b"a=d,i=5,d=I"[..], DeleteSelector::Image(5)),
            // S3: `p=` needs an explicit `d=i` to narrow a delete, so without one
            // `a=d,i=5,p=3` keeps the baseline reading above — image 5 and its bytes
            // go — while the two `d=i` spellings below delete one placement.
            (&b"a=d,i=5,p=3"[..], DeleteSelector::Image(5)),
            (
                &b"a=d,d=i,i=5,p=3"[..],
                DeleteSelector::Placement {
                    image_id: 5,
                    placement_id: 3,
                },
            ),
            (
                &b"a=d,d=I,i=5,p=3"[..],
                DeleteSelector::Placement {
                    image_id: 5,
                    placement_id: 3,
                },
            ),
            (&b"a=d,d=a"[..], DeleteSelector::All),
            (&b"a=d,d=A"[..], DeleteSelector::All),
            (&b"a=d,i=5,d=a"[..], DeleteSelector::All),
            (&b"a=d"[..], DeleteSelector::All),
        ] {
            assert_eq!(
                decode(
                    &message(ImageProtocol::Kitty, header.to_vec()),
                    &DecodeLimits::default()
                ),
                Ok(Some(Decoded::Delete(selector))),
                "{header:?}"
            );
        }
        // `d=i` selects by id, so the id it selects by is mandatory.
        assert_eq!(
            decode(
                &message(ImageProtocol::Kitty, b"a=d,d=i".to_vec()),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Malformed("kitty delete without an image id"))
        );
    }

    #[test]
    fn a_delete_with_an_unsupported_selector_is_refused() {
        // S5.7: selecting by placement, cell, offset or layer needs a matching rule
        // this slice does not define, so those selectors are refused instead of
        // deleting something nobody asked for. `d=` belongs to `a=d`, so anywhere else
        // it is refused exactly as it was before this slice.
        for header in [
            &b"a=d,d=p"[..],
            &b"a=d,d=c"[..],
            &b"a=d,d=x"[..],
            &b"a=d,d=y"[..],
            &b"a=d,d=z"[..],
            &b"a=d,d=w"[..],
        ] {
            assert_eq!(
                decode(
                    &message(ImageProtocol::Kitty, header.to_vec()),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Unsupported),
                "{header:?}"
            );
        }
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        assert_eq!(
            decode(
                &kitty_png_with_header(b"f=100,d=a", &png),
                &DecodeLimits::default()
            ),
            Err(DecodeError::Unsupported),
            "a transfer carries no delete selector"
        );
    }

    #[test]
    fn a_file_transport_decodes_while_shared_memory_and_placeholders_stay_refused() {
        // S1, S6.2 and P6: `t=f` names a path the policy reads, so it decodes now.
        // `t=s` reads another process's shared segment — a different exposure from a
        // path the program could already read — and a transmit-only transfer (`a=t`)
        // carrying `U=1` is not a valid virtual-placement command (`a=p` or `a=T` is).
        // Both stay refused, and so does a transport nobody defined.
        // A real read takes a place in the process-wide cap, so this case runs under the
        // lock that keeps every such case apart.
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("transport-and-placeholder");
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let path = scratch.file("image.png", &png);
        let image = decoded_image(
            &kitty_file_transport(b"f=100,t=f", &path),
            &DecodeLimits::default(),
        );
        assert_eq!(
            image.pixel(0, 0),
            Some([1, 2, 3, 4]),
            "t=f reads a file now"
        );

        for header in [
            &b"f=100,t=s"[..],
            &b"a=t,f=100,U=1,i=1"[..],
            &b"f=100,t=x"[..],
        ] {
            assert_eq!(
                decode(
                    &kitty_png_with_header(header, &png),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Unsupported),
                "{header:?}"
            );
        }
    }

    #[test]
    fn a_combined_transfer_virtual_placement_decodes_single_and_chunked() {
        let png = png_bytes(1, 1, &[9, 8, 7, 6]);
        let image = decoded_image(
            &kitty_png_with_header(b"a=T,U=1,f=100,i=7,c=2,r=1,p=6", &png),
            &DecodeLimits::default(),
        );
        assert!(image.virtual_placement);
        assert_eq!(image.image_id, Some(7));
        assert_eq!(image.hints.columns, Some(2));
        assert_eq!(image.hints.rows, Some(1));
        assert_eq!(image.hints.placement_id, Some(6));
        assert_eq!(image.pixel(0, 0), Some([9, 8, 7, 6]));

        let bare = decoded_image(
            &kitty_png_with_header(b"a=T,U=1,f=100,i=7", &png),
            &DecodeLimits::default(),
        );
        assert!(bare.virtual_placement);
        assert_eq!(bare.image_id, Some(7));
        assert_eq!(bare.hints, PlacementHints::default());

        // Multi-chunk `m=1` raw RGBA transfer matching `ratatui-image` (`fist`):
        // only the first chunk carries `a=T,U=1,i=...,s=...,v=...`, and the closing
        // chunk omits `i=`.
        let raw_b64 = b64_encode(&[10, 20, 30, 255, 40, 50, 60, 255]);
        let (first, rest) = raw_b64.split_at(raw_b64.len() / 2);
        let mut decoder = ImageDecoder::new();
        assert_eq!(
            decoder.decode(
                &message(
                    ImageProtocol::Kitty,
                    [
                        b"q=2,i=1367837389,a=T,U=1,f=32,t=d,s=2,v=1,m=1;".as_slice(),
                        first,
                    ]
                    .concat()
                ),
                &DecodeLimits::default()
            ),
            Ok(None)
        );
        let decoded = decoder
            .decode(
                &message(
                    ImageProtocol::Kitty,
                    [b"q=2,m=0;".as_slice(), rest].concat(),
                ),
                &DecodeLimits::default(),
            )
            .expect("closing chunk decodes")
            .expect("closing chunk completes the image");
        let chunked = expect_image(decoded);
        assert!(chunked.virtual_placement);
        assert_eq!(chunked.image_id, Some(1367837389));
        assert_eq!(chunked.pixel(0, 0), Some([10, 20, 30, 255]));
        assert_eq!(chunked.pixel(1, 0), Some([40, 50, 60, 255]));
    }

    #[test]
    fn a_combined_transfer_virtual_placement_requires_an_image_id() {
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        for header in [&b"a=T,U=1,f=100"[..], &b"U=1,f=100"[..]] {
            assert_eq!(
                decode(
                    &kitty_png_with_header(header, &png),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Malformed(
                    "kitty virtual placement without an image id"
                )),
                "{header:?}"
            );
        }
    }

    #[test]
    fn a_non_display_action_with_unicode_placeholder_stays_unsupported() {
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        for header in [
            &b"a=t,U=1,f=100,i=7"[..],
            &b"a=d,U=1,i=7"[..],
            &b"a=q,U=1,f=100,i=7"[..],
        ] {
            assert_eq!(
                decode(
                    &kitty_png_with_header(header, &png),
                    &DecodeLimits::default()
                ),
                Err(DecodeError::Unsupported),
                "{header:?}"
            );
        }
    }

    // --- kitty file transports (S1, P1-P4) ----------------------------------

    /// A scratch directory under the system temp dir, removed when the test ends.
    ///
    /// P4 only unlinks a `t=t` path that resolves inside `std::env::temp_dir()` or
    /// `$XDG_RUNTIME_DIR`, so the fixtures have to live in the temp dir; nothing is
    /// ever written inside the worktree.
    struct ScratchDir {
        path: std::path::PathBuf,
    }

    impl ScratchDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "astraterm-transport-{}-{unique}-{label}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("scratch directory in the temp dir");
            Self { path }
        }

        fn path(&self) -> &std::path::Path {
            &self.path
        }

        /// Writes `bytes` inside the directory and returns the path it landed on.
        fn file(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
            let path = self.path.join(name);
            std::fs::write(&path, bytes).expect("scratch file");
            path
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// One kitty APC whose payload is the base64 of `path`, which is the form
    /// `snacks.nvim` uses for a local image: `t=f` plus the media type it guessed.
    fn kitty_path_transport(header: &[u8], path: &[u8]) -> ImageMessage {
        let mut payload = header.to_vec();
        payload.push(b';');
        payload.extend_from_slice(&b64_encode(path));
        message(ImageProtocol::Kitty, payload)
    }

    fn kitty_file_transport(header: &[u8], path: &std::path::Path) -> ImageMessage {
        use std::os::unix::ffi::OsStrExt;

        kitty_path_transport(header, path.as_os_str().as_bytes())
    }

    /// Decodes one sequence that must be refused and returns the error it produced.
    ///
    /// A refusal is the whole observable effect at this layer: the decoder returns an
    /// error and nothing to draw, so no placement is created and no cell changes. P5
    /// is accounted one layer up, in `SessionImages::dropped`
    /// (`crates/app/src/ui.rs`), which counts every `DecodeError`; the decoder has no
    /// counter of its own to bump, so each refusal is a distinct variant (`Refused`,
    /// `TooLarge`, `Unsupported`, `Base64`) for that counter to attribute. Asserting
    /// the counter itself belongs with the caller that owns it.
    fn refusal(sequence: &ImageMessage) -> DecodeError {
        match decode(sequence, &DecodeLimits::default()) {
            Err(error) => error,
            Ok(decoded) => panic!("expected a refusal, got {decoded:?}"),
        }
    }

    #[test]
    fn a_file_transport_png_decodes_to_the_same_pixels_as_a_direct_one() {
        // S1: the transport snacks.nvim uses for a local image. The payload is the
        // base64 of the path, so the pixels can only come from the file.
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("same-pixels");
        let rgba = [9, 8, 7, 255, 6, 5, 4, 3, 2, 1, 0, 255, 100, 110, 120, 130];
        let png = png_bytes(2, 2, &rgba);
        let path = scratch.file("image.png", &png);
        let limits = DecodeLimits::default();

        let direct = decoded_image(&kitty_png(&png), &limits);
        let from_file = decoded_image(&kitty_file_transport(b"f=100,t=f", &path), &limits);
        assert_eq!((from_file.width, from_file.height), (2, 2));
        assert_eq!(
            from_file.rgba, direct.rgba,
            "the same bytes give the same pixels"
        );
        assert_eq!(from_file.pixel(1, 1), Some([100, 110, 120, 130]));
        assert!(path.exists(), "t=f is read, never removed");
    }

    #[test]
    fn a_relative_file_transport_path_is_refused() {
        // P1: a program names the path, so only an absolute one is read — the
        // terminal never resolves it against whatever its own working directory
        // happens to be.
        let error = refusal(&kitty_path_transport(b"f=100,t=f", b"local/image.png"));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_path_with_a_parent_component_is_refused() {
        // P1: `..` is refused even when the path resolves to a file the policy would
        // otherwise allow, because the rule reasons about the path the program wrote,
        // not about where it lands.
        let scratch = ScratchDir::new("parent-component");
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let path = scratch.file("image.png", &png);
        let with_parent = scratch
            .path()
            .join("..")
            .join(scratch.path().file_name().expect("a scratch name"))
            .join("image.png");
        assert_eq!(
            std::fs::canonicalize(&with_parent).expect("the fixture resolves"),
            std::fs::canonicalize(&path).expect("the direct path resolves"),
            "the fixture has to name the same file, or it proves nothing"
        );
        let error = refusal(&kitty_file_transport(b"f=100,t=f", &with_parent));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_path_with_a_nul_byte_is_refused() {
        // P1: a NUL inside the path would truncate it at the `open`, so the policy
        // refuses it before anything reaches the filesystem.
        let error = refusal(&kitty_path_transport(b"f=100,t=f", b"/tmp/has\0nul.png"));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_path_over_4096_bytes_is_refused() {
        // P1 caps the path at 4096 bytes. The admitting side of that boundary is not
        // exercised: Linux counts the terminating NUL inside `PATH_MAX`, so a path of
        // exactly 4096 bytes cannot be opened anyway. A normal-length path is already
        // covered by the decoding tests above.
        let mut path = vec![b'/'];
        path.resize(4097, b'a');
        let error = refusal(&kitty_path_transport(b"f=100,t=f", &path));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_symlink_is_refused() {
        // P1: `O_NOFOLLOW` refuses the last component when it is a link, so a payload
        // cannot reach a target the policy would not have allowed by name.
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("symlink");
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let target = scratch.file("image.png", &png);
        let direct = decoded_image(
            &kitty_file_transport(b"f=100,t=f", &target),
            &DecodeLimits::default(),
        );
        assert_eq!(
            direct.pixel(0, 0),
            Some([1, 2, 3, 4]),
            "the target is readable"
        );

        let link = scratch.path().join("link.png");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let error = refusal(&kitty_file_transport(b"f=100,t=f", &link));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_fifo_is_refused_without_blocking() {
        // P1: the descriptor opens with `O_NONBLOCK`, so a FIFO with no writer returns
        // instead of stalling the caller, and `fstat` then refuses it because it is
        // not `S_IFREG`. A blocking open would hang this test forever, which is the
        // failure the flag exists to prevent.
        use std::os::unix::ffi::OsStrExt;

        let _serial = file_transport_case();
        let scratch = ScratchDir::new("fifo");
        let fifo = scratch.path().join("pipe");
        let c_path =
            std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("no NUL in the path");
        // SAFETY: `mkfifo` only reads the NUL-terminated path and the mode.
        let created = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(created, 0, "mkfifo: {}", std::io::Error::last_os_error());

        let error = refusal(&kitty_file_transport(b"f=100,t=f", &fifo));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_directory_is_refused() {
        // P1: a directory opens read-only on Linux, so the descriptor type is what
        // refuses it, and no directory listing is ever produced.
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("directory");
        let directory = scratch.path().join("folder");
        std::fs::create_dir(&directory).expect("scratch directory");
        let error = refusal(&kitty_file_transport(b"f=100,t=f", &directory));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_character_device_is_refused() {
        // P1 accepts `S_IFREG` and nothing else, so `/dev/null` — openable, readable
        // and never an image — is refused as a device rather than read.
        let _serial = file_transport_case();
        let error = refusal(&kitty_file_transport(
            b"f=100,t=f",
            std::path::Path::new("/dev/null"),
        ));
        assert!(matches!(error, DecodeError::Refused(_)), "got {error:?}");
    }

    #[test]
    fn a_file_transport_over_the_size_cap_is_refused_before_it_is_read() {
        // P2: `st_size` refuses the file before the read. The fixture is a sparse
        // file one byte past the cap whose access time is set to the past: under the
        // default `relatime` mount option a read updates an access time older than
        // the modification time, so the unchanged time proves the bytes were never
        // read. (On a `noatime` mount that half is vacuous; the `TooLarge` assertion
        // still carries the rule, and the file still existing proves P2 wrote
        // nothing.)
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("size-cap");
        let path = scratch.path().join("over-the-cap.png");
        let file = std::fs::File::create(&path).expect("scratch file");
        file.set_len(u64::try_from(MAX_IMAGE_BYTES).expect("fits in u64") + 1)
            .expect("a sparse file one byte past the cap");
        let ancient = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        file.set_times(std::fs::FileTimes::new().set_accessed(ancient))
            .expect("set the access time");
        drop(file);

        let error = refusal(&kitty_file_transport(b"f=100,t=f", &path));
        assert!(
            matches!(error, DecodeError::TooLarge { .. }),
            "got {error:?}"
        );
        assert!(path.exists(), "P2 writes nothing and removes nothing");
        let after_refusal = std::fs::metadata(&path)
            .expect("the file is still there")
            .accessed()
            .expect("an access time");

        // Positive control: one byte through a fresh descriptor tells whether this
        // mount records accesses at all, and so whether the check below is armed. On
        // `relatime` (the Linux default) that read moves an access time older than the
        // modification time, which is exactly the change the refusal would have caused
        // had it read the file; on `noatime` nothing moves and the `TooLarge` assertion
        // above is what carries P2 on its own.
        let control = std::fs::File::open(&path).expect("reopen the fixture");
        (&control)
            .take(1)
            .read_to_end(&mut Vec::new())
            .expect("read one byte as the control");
        let armed = std::fs::metadata(&path)
            .expect("the file is still there")
            .accessed()
            .expect("an access time")
            != ancient;

        assert_eq!(
            after_refusal, ancient,
            "P2 refuses from `st_size`, so nothing was read (access-time probe armed: {armed})"
        );
    }

    #[test]
    fn a_file_transport_ignores_the_declared_media_type() {
        // P3: `f=` is advisory. A declared PNG whose bytes are not one is refused…
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("sniff");
        let not_png = scratch.file("notes.png", b"this is not a png at all");
        let error = refusal(&kitty_file_transport(b"f=100,t=f", &not_png));
        assert!(matches!(error, DecodeError::Unsupported), "got {error:?}");

        // …and a declared raw format whose bytes sniff as PNG is accepted, because the
        // sniffed format is what the decoder dispatches on, not the header.
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let path = scratch.file("actually.png", &png);
        let image = decoded_image(
            &kitty_file_transport(b"f=24,s=1,v=1,t=f", &path),
            &DecodeLimits::default(),
        );
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 4]));
    }

    #[test]
    fn a_chunked_file_transport_is_refused() {
        // A file transport carries a path, and a path arrives whole. `m=1` would
        // otherwise start concatenating a path into the base64 of a pixel transfer.
        let scratch = ScratchDir::new("chunked");
        let path = scratch.file("image.png", &png_bytes(1, 1, &[1, 2, 3, 4]));
        let mut decoder = ImageDecoder::new();
        let error = decoder
            .decode(
                &kitty_file_transport(b"f=100,t=f,i=1,m=1", &path),
                &DecodeLimits::default(),
            )
            .expect_err("a chunked file transport is refused");
        assert_eq!(
            error,
            DecodeError::Malformed("chunked kitty file transport")
        );
        assert_eq!(
            decoder.pending_transfers(),
            0,
            "nothing is held for a later chunk"
        );
        assert!(
            path.exists(),
            "the payload was refused before the path was read"
        );
    }

    #[test]
    fn a_temp_file_transport_unlinks_the_path_it_read() {
        // P4: the kitty spec has the terminal remove the client's temporary file.
        // This one lives inside `std::env::temp_dir()`, so it goes after the read; a
        // `t=f` payload in the same directory is read and kept.
        let _serial = file_transport_case();
        let scratch = ScratchDir::new("temp-unlink");
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let limits = DecodeLimits::default();
        let removed = scratch.file("temp.png", &png);
        let image = decoded_image(&kitty_file_transport(b"f=100,t=t", &removed), &limits);
        assert_eq!(
            image.pixel(0, 0),
            Some([1, 2, 3, 4]),
            "the file was read first"
        );
        assert!(
            !removed.exists(),
            "the temporary file is removed after the read"
        );

        let kept = scratch.file("direct.png", &png);
        decoded_image(&kitty_file_transport(b"f=100,t=f", &kept), &limits);
        assert!(kept.exists(), "t=f is read, never removed");
    }

    #[test]
    fn a_temp_file_outside_the_unlink_roots_is_kept() {
        // P4 confines the unlink to `std::env::temp_dir()` and `$XDG_RUNTIME_DIR`, so
        // a payload cannot delete an arbitrary path. The roots are a parameter of the
        // helper instead of being read from the environment, which is what makes the
        // "outside" case testable without rewriting `TMPDIR` for every other test in
        // this process.
        let root = ScratchDir::new("unlink-root");
        let elsewhere = ScratchDir::new("unlink-outside");
        let roots = [root.path().to_path_buf()];

        let outside = elsewhere.file("kept.png", b"kept");
        unlink_temp_transport(&outside, &roots);
        assert!(
            outside.exists(),
            "a path outside every root is never deleted"
        );

        let inside = root.file("deleted.png", b"deleted");
        unlink_temp_transport(&inside, &roots);
        assert!(!inside.exists(), "a path inside a root is removed");
    }

    // --- the file-transport deadline and in-flight cap (P7) -----------------

    // The cap is process-wide now, so every case that takes a place shares it with every
    // other case in this process, including the P1-P6 cases that read a real file; the
    // cases below run one at a time under one lock for that reason.

    /// Orders every case in this module that can take a place in the P7 cap.
    ///
    /// The cap is a process-wide static and the cases that read a real file share it, so
    /// two of them running at once could refuse each other's transfer for a reason that
    /// has nothing to do with the case. This lock exists only to keep them apart; it
    /// guards no data of its own.
    static FILE_TRANSPORT_CASES: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Takes the file-transport case lock, once every place an earlier case left with a
    /// worker has come back.
    ///
    /// The waiting happens first because a place is returned by the worker that held it,
    /// and that worker can outlive the case that started it.
    fn file_transport_case() -> std::sync::MutexGuard<'static, ()> {
        // A case that panicked while holding the lock must not fail the ones after it.
        let guard = FILE_TRANSPORT_CASES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        expect_places(0);
        guard
    }

    /// The places the process-wide file-transport cap has taken right now.
    fn places_taken() -> usize {
        TRANSPORT_READS.load(Ordering::SeqCst)
    }

    /// Asserts that `expected` places are taken, polling for up to a second for them.
    ///
    /// A place is returned by the worker that held it — when the worker answers, or while
    /// it unwinds — so reading the count once would race that thread instead of testing
    /// it. The wait is bounded, so a place nobody returns fails the case instead of
    /// hanging it.
    fn expect_places(expected: usize) {
        let started = std::time::Instant::now();
        let mut seen = places_taken();
        while seen != expected && started.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
            seen = places_taken();
        }
        assert_eq!(
            seen, expected,
            "the file-transport places settled elsewhere"
        );
    }

    #[test]
    fn a_fast_transport_reader_still_decodes_the_png() {
        // P7 only moves where the work runs: a reader that answers inside the deadline
        // hands back the same bytes, and they still decode. The whole way through a real
        // file is `a_file_transport_png_decodes_to_the_same_pixels_as_a_direct_one`.
        let _serial = file_transport_case();
        let png = png_bytes(1, 1, &[1, 2, 3, 4]);
        let bytes = read_transport_within(move || Ok(png), FILE_TRANSPORT_DEADLINE)
            .expect("a reader inside the deadline is accepted");
        let image = decode_png(&bytes, &DecodeLimits::default()).expect("the bytes still decode");
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 4]));
    }

    #[test]
    fn a_transport_read_that_outlives_the_deadline_is_refused_at_once() {
        // P7: a regular file on a hung mount blocks `open` and `read` whatever
        // `O_NONBLOCK` says, so the caller waits for the deadline and not for the read.
        // The elapsed time is the assertion that matters: the reader takes 400 ms.
        let _serial = file_transport_case();
        let started = std::time::Instant::now();
        let error = read_transport_within(
            || {
                std::thread::sleep(Duration::from_millis(400));
                Ok(Vec::new())
            },
            Duration::from_millis(20),
        )
        .expect_err("a reader past the deadline is refused");
        let elapsed = started.elapsed();
        assert_eq!(
            error,
            DecodeError::Refused("file transport read did not finish in time")
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "the caller gave up on the deadline, not on the 400 ms read: {elapsed:?}"
        );
        // The place is not the caller's to release: the worker that is still sleeping
        // gives it back when it ends, so the case finishes by waiting for that rather
        // than reading the count.
        expect_places(0);
    }

    #[test]
    fn a_third_concurrent_file_transport_is_refused() {
        // P7: two reads may be in flight at once across the whole process. The two places
        // are taken at the guard the decoder itself goes through, so the case is
        // deterministic and no test needs a real slow file; a reader that must not run
        // proves the refusal happens before a worker starts.
        let _serial = file_transport_case();
        let first = FileTransportSlot::acquire().expect("the first read is admitted");
        let second = FileTransportSlot::acquire().expect("the second is too");
        assert_eq!(
            places_taken(),
            MAX_FILE_TRANSPORT_READS,
            "both places are taken"
        );
        // A reader that would return at once: had a worker started, the seam would have
        // its bytes instead of this refusal, so the reason proves nothing was spawned.
        let error = read_transport_within(|| Ok(Vec::new()), FILE_TRANSPORT_DEADLINE)
            .expect_err("the third read is refused");
        assert_eq!(
            error,
            DecodeError::Refused("too many file transports are in flight")
        );
        drop((first, second));
        assert_eq!(places_taken(), 0, "the guards gave the places back");

        // A real decoder refuses with the same reason while the places are taken, and the
        // same message decodes once they are free, so the refusal was the cap and not the
        // path. The cap is filled at the slot now that no decoder holds a counter.
        let scratch = ScratchDir::new("in-flight-cap");
        let path = scratch.file("image.png", &png_bytes(1, 1, &[1, 2, 3, 4]));
        let limits = DecodeLimits::default();
        let mut decoder = ImageDecoder::new();
        let filled = [
            FileTransportSlot::acquire().expect("a place is free"),
            FileTransportSlot::acquire().expect("the other is too"),
        ];
        assert_eq!(
            decoder.decode(&kitty_file_transport(b"f=100,t=f", &path), &limits),
            Err(DecodeError::Refused(
                "too many file transports are in flight"
            ))
        );
        drop(filled);
        let image = expect_image(
            decoder
                .decode(&kitty_file_transport(b"f=100,t=f", &path), &limits)
                .expect("the cap is free again")
                .expect("a complete transfer, not a chunk"),
        );
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.pixel(0, 0), Some([1, 2, 3, 4]));
    }

    #[test]
    fn a_deadline_refusal_is_accounted_like_any_other_refusal() {
        // P5 and P7: the decoder keeps no drop counter of its own to bump, because the
        // session counts every `DecodeError` it returns (`SessionImages::dropped`,
        // `crates/app/src/ui.rs`). A deadline refusal therefore leaves through the same
        // `Refused` variant, with the reason P7 names, as every other refusal — and it
        // does not release the place it held on the way out, because that place is the
        // worker's (`a_hung_reader_keeps_its_place_after_the_deadline` states that).
        let _serial = file_transport_case();
        // The reader is held on a gate instead of a sleep: the place has to be provably
        // still held when the count is asserted, and a sleep only makes that likely — a
        // test thread descheduled past it would see the worker end first.
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let error = read_transport_within(
            move || {
                let _ = blocked.recv();
                Ok(b"too late".to_vec())
            },
            Duration::from_millis(10),
        )
        .expect_err("a reader past the deadline is refused");
        assert!(
            matches!(error, DecodeError::Refused(_)),
            "the session's counter attributes this refusal: {error:?}"
        );
        assert_eq!(
            error,
            DecodeError::Refused("file transport read did not finish in time")
        );
        // The worker is still inside the gate, so it still holds its place.
        assert_eq!(places_taken(), 1, "the gated worker holds its place");
        // Dropping the gate lets that worker end and return the place on its own thread,
        // which is why the count is polled rather than read once. Nothing is left behind.
        drop(gate);
        expect_places(0);
    }

    #[test]
    fn a_hung_reader_keeps_its_place_after_the_deadline() {
        // P7, the truth the cap now rests on: the worker that is stuck on a mount that
        // never answers keeps its place after the caller stops waiting. That is what stops
        // a program naming such paths from spawning a fresh stuck thread on every
        // deadline. With two places, one stuck read still leaves room for exactly one more
        // transfer; the second stuck read is what disables file transports until the mount
        // answers, and that degradation is the point.
        let _serial = file_transport_case();
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let error = read_transport_within(
            move || {
                let _ = blocked.recv();
                Ok(Vec::new())
            },
            Duration::from_millis(20),
        )
        .expect_err("a reader that never answers is refused");
        assert_eq!(
            error,
            DecodeError::Refused("file transport read did not finish in time")
        );
        // Right after the call returns, the stuck worker still holds its place.
        assert_eq!(places_taken(), 1, "the hung worker kept its place");
        // The other place is free, so a later transfer is still admitted.
        let bytes = read_transport_within(|| Ok(b"later".to_vec()), FILE_TRANSPORT_DEADLINE)
            .expect("the other place is free");
        assert_eq!(bytes, b"later");
        // Releasing the stuck worker is what gives the place back, on that thread, so the
        // count is polled rather than read once.
        drop(gate);
        expect_places(0);
    }

    #[test]
    fn a_worker_that_panics_is_refused_and_releases_its_place() {
        // P7: the worker owns the place, so a panic unwinds through it and the place comes
        // back on that thread — eventually, once the unwind has run, which is why the count
        // is polled. The panic the worker prints is this test's own and it does not fail
        // the test.
        let _serial = file_transport_case();
        let error = read_transport_within(
            || -> Result<Vec<u8>, DecodeError> { panic!("worker panics on purpose") },
            FILE_TRANSPORT_DEADLINE,
        )
        .expect_err("a worker that never answers is refused");
        assert_eq!(
            error,
            DecodeError::Refused("file transport read worker ended without an answer")
        );
        expect_places(0);
    }
}
