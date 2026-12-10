//! Streaming DEFLATE/zlib/gzip decompression.
//!
//! Provides [`StreamDecompressor`], a pull-based streaming decompressor that
//! works with any input source via the [`InputSource`] trait. Supports
//! `no_std + alloc` environments.
//!
//! # Cancellation and progress
//!
//! Callers can either check cancellation between [`StreamDecompressor::fill`]
//! calls (each `fill()` is bounded by the output capacity) or pass a
//! [`how_far::Pulse`] to [`StreamDecompressor::fill_with_pulse`] for
//! per-step cancellation checks and incremental output-byte progress reporting.

use alloc::vec;
use alloc::vec::Vec;

use crate::error::{DecompressionError, StreamError};

use super::{
    ChecksumPolicy, DEFLATE_BLOCKTYPE_DYNAMIC_HUFFMAN, DEFLATE_BLOCKTYPE_STATIC_HUFFMAN,
    DEFLATE_BLOCKTYPE_UNCOMPRESSED, DEFLATE_MAX_PRE_CODEWORD_LEN, DEFLATE_NUM_PRECODE_SYMS,
    DEFLATE_PRECODE_LENS_PERMUTATION, Decompressor, FASTLOOP_MAX_BYTES_READ,
    FASTLOOP_MAX_BYTES_WRITTEN, GZIP_CM_DEFLATE, GZIP_FCOMMENT, GZIP_FEXTRA, GZIP_FHCRC,
    GZIP_FNAME, GZIP_FRESERVED, GZIP_ID1, GZIP_ID2, HUFFDEC_DOUBLE_LITERAL, HUFFDEC_END_OF_BLOCK,
    HUFFDEC_EXCEPTIONAL, HUFFDEC_LITERAL, HUFFDEC_SUBTABLE_POINTER, LITLEN_DECODE_RESULTS,
    LITLEN_TABLEBITS, OFFSET_DECODE_RESULTS, OFFSET_TABLEBITS, PRECODE_DECODE_RESULTS,
    PRECODE_TABLEBITS, ZLIB_CINFO_32K_WINDOW, ZLIB_CM_DEFLATE, add_double_literals, bitmask,
    build_decode_table, build_litlen_decode_table_with_doubles, extract_varbits, extract_varbits8,
    put_lits, refill_bits, refill_bits_fast, table_lookup, wants_double_literals,
};

/// x86-64-v3 (AVX2, BMI1/2) build of the streaming decode loop: variable
/// shifts and bit masks become `shrx`/`bzhi`, as in libdeflate's BMI2 build.
/// Streaming inflate on zenpng's 106 PNG inputs, Core Ultra 7 265K: 1.105 ->
/// 1.066 of fdeflate's time. (The one-shot decoder measured slower with it.)
#[cfg(all(feature = "simd", target_arch = "x86_64"))]
mod v3 {
    use super::*;
    use archmage::prelude::*;

    #[arcane]
    pub(super) fn decompress_block_v3<S: InputSource>(
        _token: X64V3Token,
        d: &mut StreamDecompressor<S>,
    ) -> Result<(), StreamError<S::Error>> {
        d.decompress_block_impl()
    }
}

// ---------------------------------------------------------------------------
// InputSource trait
// ---------------------------------------------------------------------------

/// Buffered input source for streaming decompression.
///
/// This trait abstracts over different input sources (slices, `BufRead`, etc.)
/// with zero overhead when monomorphized. The design mirrors `BufRead` but
/// works in `no_std + alloc` environments.
pub trait InputSource {
    /// Error type for this source. Use `core::convert::Infallible` for infallible sources.
    type Error;

    /// Return a reference to available input bytes.
    ///
    /// Returns an empty slice when no more data is available (EOF).
    fn fill_buf(&mut self) -> Result<&[u8], Self::Error>;

    /// Mark `n` bytes as consumed. Must not exceed the length returned by `fill_buf`.
    fn consume(&mut self, n: usize);
}

/// `&[u8]` as an infallible, zero-cost input source.
impl InputSource for &[u8] {
    type Error = core::convert::Infallible;

    #[inline(always)]
    fn fill_buf(&mut self) -> Result<&[u8], core::convert::Infallible> {
        Ok(*self)
    }

    #[inline(always)]
    fn consume(&mut self, n: usize) {
        *self = &self[n..];
    }
}

/// Wraps a [`std::io::BufRead`] as an [`InputSource`].
#[cfg(feature = "std")]
#[derive(Debug)]
pub struct BufReadSource<R>(pub R);

#[cfg(feature = "std")]
impl<R: std::io::BufRead> InputSource for BufReadSource<R> {
    type Error = std::io::Error;

    #[inline]
    fn fill_buf(&mut self) -> Result<&[u8], std::io::Error> {
        std::io::BufRead::fill_buf(&mut self.0)
    }

    #[inline]
    fn consume(&mut self, n: usize) {
        std::io::BufRead::consume(&mut self.0, n);
    }
}

// ---------------------------------------------------------------------------
// Wrapper format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapperFormat {
    Raw,
    Zlib,
    Gzip,
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    WrapperHeader,
    BlockHeader,
    DynamicPrecodeLens {
        num_litlen_syms: usize,
        num_offset_syms: usize,
        num_explicit_precode_lens: usize,
        precode_idx: usize,
    },
    DynamicCodeLengths {
        num_litlen_syms: usize,
        num_offset_syms: usize,
    },
    CompressedData,
    UncompressedData {
        remaining: usize,
    },
    WrapperFooter,
    Done,
}

#[derive(Debug, Clone, Copy)]
struct PendingMatch {
    offset: usize,
    length: usize,
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Size of the internal input staging buffer.
// 512 bytes made the fastloop exit and refill every ~480 compressed bytes;
// 32 KiB measured 3% faster streaming on zenpng's 106 PNG inputs (4 KiB: 2.9%).
const INPUT_BUF_SIZE: usize = 32 * 1024;

/// Initial staging size; doubles up to [`INPUT_BUF_SIZE`] while the source
/// keeps filling it, so small streams don't zero 32 KiB they never use (64 px
/// PNG streams decoded 4% slower on x86 with a 32 KiB initial buffer).
const INPUT_BUF_INITIAL: usize = 4 * 1024;

/// Minimum lookback required for match references (32KB window).
const LOOKBACK_SIZE: usize = 32 * 1024;

/// Default output buffer capacity for [`StreamDecompressor`]: 64 KiB.
///
/// Good for general-purpose streaming. For scanline-at-a-time workloads
/// (e.g. PNG), use `2 * row_stride` instead.
pub const DEFAULT_CAPACITY: usize = 64 * 1024;

/// Maximum number of consecutive DEFLATE blocks that can be processed without
/// producing any output. Exceeding this returns
/// [`StallLimitExceeded`](DecompressionError::StallLimitExceeded).
///
/// No legitimate compressor produces thousands of consecutive empty blocks.
/// Even aggressive sync-flush protocols insert at most one empty stored block
/// per flush point. 10,000 is generous enough for any real stream while
/// keeping worst-case CPU waste under ~1 ms.
const MAX_BLOCKS_WITHOUT_OUTPUT: u64 = 10_000;

// ---------------------------------------------------------------------------
// StreamDecompressor
// ---------------------------------------------------------------------------

/// Pull-based streaming DEFLATE/zlib/gzip decompressor.
///
/// Generic over any [`InputSource`]. For `&[u8]`, this has zero overhead
/// from the source abstraction (the `Result<_, Infallible>` is eliminated).
///
/// # Capacity
///
/// The `capacity` parameter controls how many bytes of decompressed output
/// can be buffered before the caller must drain via [`peek()`](Self::peek) /
/// [`advance()`](Self::advance). Internally, the buffer is `32 KiB lookback + capacity`.
///
/// - For **scanline-at-a-time** (e.g. PNG): `2 * row_stride`
/// - For **general streaming**: [`DEFAULT_CAPACITY`] (64 KiB)
/// - Larger values mean fewer compaction cycles; smaller values use less memory.
///
/// # Usage
///
/// ```no_run
/// # use zenflate::decompress::streaming::{StreamDecompressor, InputSource, DEFAULT_CAPACITY};
/// # let compressed_data: &[u8] = &[];
/// let mut dec = StreamDecompressor::deflate(compressed_data, DEFAULT_CAPACITY);
/// while !dec.is_done() {
///     dec.fill().unwrap();
///     let data = dec.peek();
///     // process data...
///     let n = data.len();
///     dec.advance(n);
/// }
/// ```
pub struct StreamDecompressor<S> {
    source: S,
    inner: Decompressor,

    // Output buffer: starts at `capacity` bytes with output from offset 0, and
    // doubles toward [lookback (32KB) | peekable (capacity)] each time output
    // outgrows it, so a stream that fits in `capacity` never zero-fills the
    // 32 KiB window. Back-references are bounded by
    // `lookback_valid`, never by buffer position.
    buffer: Vec<u8>,
    capacity: usize,
    write_pos: usize,
    read_pos: usize,
    // Number of real produced bytes immediately preceding `write_pos` that are
    // valid back-reference targets. Saturates at `LOOKBACK_SIZE` (the maximum
    // legal DEFLATE back-ref distance).
    //
    // This is NOT derived from `write_pos`: after `reset` the buffer may still
    // hold a previous stream's bytes, and before the first compaction no
    // window exists at all. A malicious stream emitting a back-ref as the very
    // first symbol must not read stale bytes as "lookback".
    //
    // Updated by every write to `write_pos`, and re-clamped by
    // `compact_output` (which may reduce `write_pos`).
    lookback_valid: usize,

    // Internal input staging buffer
    input_buf: Vec<u8>,
    input_len: usize,
    input_pos: usize,
    // Total compressed bytes pulled from `source` so far.
    source_pulled: u64,

    // Bitstream state
    bitbuf: u64,
    bitsleft: u32,
    overread_count: usize,

    // State machine
    state: StreamState,
    is_final_block: bool,
    pending_match: Option<PendingMatch>,
    pending_literal: Option<u8>,
    /// Second literal of a double-literal entry that did not fit either;
    /// written after `pending_literal`.
    pending_literal2: Option<u8>,
    /// The current block's litlen table has no double-literal entries yet;
    /// the compressed-data loop adds them once enough input is staged
    /// (see `DOUBLE_LITERAL_MIN_INPUT`).
    doubles_pending: bool,

    // Wrapper format
    wrapper: WrapperFormat,

    // Checksum (Adler-32 for zlib, CRC-32 for gzip)
    checksum: u32,
    total_output: u64,
    // Position in buffer up to which checksum has been computed
    checksum_watermark: usize,

    // What to do with the wrapper checksum.
    checksum_policy: ChecksumPolicy,
    checksum_matched: Option<bool>,

    // Output size limit (decompression bomb defense)
    max_output_size: Option<usize>,
    // Total bytes decompressed (across all fill/compact cycles), for limit checking
    total_decompressed: u64,

    // Stall detection: blocks processed without output progress
    blocks_without_output: u64,

    // Segment mode: end cleanly when input runs out at a byte-aligned block
    // boundary (see `with_segment_end`).
    segment_end: bool,
    ended_at_segment_boundary: bool,

    // zlib continuation: the header was consumed elsewhere and the footer is
    // recorded (not verified), because this decoder's checksum covers only
    // its own part of the stream.
    verify_footer: bool,
    footer_checksum: Option<u32>,
}

impl<S: core::fmt::Debug> core::fmt::Debug for StreamDecompressor<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamDecompressor")
            .field("source", &self.source)
            .field("capacity", &self.capacity)
            .field("state", &self.state)
            .field("is_done", &(self.state == StreamState::Done))
            .finish_non_exhaustive()
    }
}

impl<S> StreamDecompressor<S> {
    /// Consume the decompressor and return the underlying input source.
    pub fn into_inner(self) -> S {
        self.source
    }

    /// Borrow the underlying input source.
    pub fn source_ref(&self) -> &S {
        &self.source
    }

    /// Total compressed input bytes consumed from the source up to the current
    /// decoder position (excluding any unread bytes buffered internally or
    /// trailing bytes after the end of the stream).
    #[must_use]
    pub fn input_consumed(&self) -> u64 {
        let unread_bitbuf = ((self.bitsleft / 8) as usize).saturating_sub(self.overread_count);
        let unread_stage = self.input_len.saturating_sub(self.input_pos);
        self.source_pulled
            .saturating_sub((unread_bitbuf + unread_stage) as u64)
    }

    /// Total decompressed output bytes produced so far (including unread bytes
    /// currently buffered in [`peek`](Self::peek)).
    #[must_use]
    pub fn output_written(&self) -> u64 {
        self.total_decompressed
    }

    /// Override the buffered output capacity before decoding begins.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    #[must_use]
    pub(crate) fn with_capacity(mut self, capacity: usize) -> Self {
        assert!(capacity > 0, "capacity must be at least 1");
        self.capacity = capacity;
        if !self.buffer.is_empty() {
            self.buffer.resize(self.write_pos + capacity, 0);
        }
        self
    }

    /// Seed up to 32 KiB of uncompressed LZ77 lookback dictionary before
    /// decoding begins. Dictionary bytes are never emitted to [`peek`](Self::peek)
    /// and are excluded from [`output_written`](Self::output_written) and
    /// running checksums.
    #[must_use]
    pub(crate) fn with_dictionary(mut self, dict: &[u8]) -> Self {
        let tail = &dict[dict.len().saturating_sub(LOOKBACK_SIZE)..];
        if !tail.is_empty() {
            let needed = tail.len() + self.capacity;
            if self.buffer.len() < needed {
                self.buffer.resize(needed, 0);
            }
            self.buffer[..tail.len()].copy_from_slice(tail);
            self.write_pos = tail.len();
            self.read_pos = tail.len();
            self.checksum_watermark = tail.len();
            self.lookback_valid = tail.len();
        }
        self
    }

    /// What to do with the zlib/gzip checksum (see [`ChecksumPolicy`]).
    /// Default: [`ChecksumPolicy::Verify`]. With
    /// [`Ignore`](ChecksumPolicy::Ignore) decoding skips the checksum pass
    /// over the output (PNG decoders commonly ignore the IDAT Adler-32).
    /// Check [`checksum_matched()`](Self::checksum_matched) once
    /// [`is_done()`](Self::is_done). Kept across [`reset`](Self::reset).
    #[must_use]
    #[inline(always)]
    pub fn with_checksum(mut self, policy: ChecksumPolicy) -> Self {
        self.checksum_policy = policy;
        self
    }

    /// `true` is [`with_checksum(ChecksumPolicy::Report)`](Self::with_checksum),
    /// `false` is [`ChecksumPolicy::Verify`]. Prefer `with_checksum`.
    #[must_use]
    #[inline(always)]
    pub fn with_skip_checksum(self, skip: bool) -> Self {
        self.with_checksum(if skip {
            ChecksumPolicy::Report
        } else {
            ChecksumPolicy::Verify
        })
    }

    /// Whether the wrapper checksum matched after decompression.
    ///
    /// - `None` — footer not yet processed (raw DEFLATE or stream not finished),
    ///   or the policy is [`ChecksumPolicy::Ignore`]
    /// - `Some(true)` — checksum matched
    /// - `Some(false)` — checksum mismatch (also recorded before a
    ///   [`ChecksumPolicy::Verify`] error)
    #[must_use]
    pub fn checksum_matched(&self) -> Option<bool> {
        self.checksum_matched
    }

    /// Decode one *segment* of a larger DEFLATE stream.
    ///
    /// When enabled, running out of input exactly at a block boundary that is
    /// byte-aligned — with no unread bits left and no BFINAL block seen —
    /// ends the stream cleanly instead of reporting truncation:
    /// [`is_done()`](Self::is_done) and
    /// [`ended_at_segment_boundary()`](Self::ended_at_segment_boundary) both
    /// return true. This is the shape a zlib full flush (`00 00 ff ff`) or
    /// a non-final PNG strip produces. Public through
    /// [`png::StripDecoder`](crate::png::StripDecoder).
    ///
    /// The check is strict on purpose: if the segment ends mid-block, or
    /// with leftover bits, a decoder reading the whole stream serially would
    /// continue the current block (or read the next block header from those
    /// bits) rather than start fresh at the next segment's first byte. Such
    /// input still errors, so a caller that decodes segments independently
    /// can rely on "every non-final segment ended at a segment boundary"
    /// meaning its concatenated output equals a serial decode — provided each
    /// later segment is also decoded with this decompressor, which rejects
    /// back-references to data before its own start.
    ///
    /// A stream that reaches its BFINAL block ends normally (the wrapper
    /// footer is still read) and `ended_at_segment_boundary()` stays false.
    /// With the zlib wrapper, a segment end skips the Adler-32 footer, so
    /// [`checksum_matched()`](Self::checksum_matched) stays `None`.
    #[must_use]
    #[inline(always)]
    pub(crate) fn with_segment_end(mut self, enable: bool) -> Self {
        self.segment_end = enable;
        self
    }

    /// True when the stream ended at a segment boundary (see
    /// [`with_segment_end`](Self::with_segment_end)) rather than at a BFINAL
    /// block.
    #[must_use]
    pub(crate) fn ended_at_segment_boundary(&self) -> bool {
        self.ended_at_segment_boundary
    }

    /// Set a maximum output size limit for decompression.
    ///
    /// When set, decompression will return
    /// [`OutputLimitExceeded`](DecompressionError::OutputLimitExceeded) if the
    /// total decompressed output would exceed this many bytes. This defends
    /// against decompression bombs — small compressed inputs that expand to
    /// enormous output.
    ///
    /// `None` (the default) means unlimited.
    #[must_use]
    #[inline(always)]
    pub fn with_max_output_size(mut self, max: Option<usize>) -> Self {
        self.max_output_size = max;
        self
    }
}

/// Staged input below which the decode loop refills from the source.
const REFILL_BELOW: usize = 4096;

impl<S: InputSource> StreamDecompressor<S> {
    #[inline(always)]
    fn new(source: S, capacity: usize, wrapper: WrapperFormat) -> Self {
        assert!(capacity > 0, "capacity must be at least 1");
        let initial_state = if wrapper == WrapperFormat::Raw {
            StreamState::BlockHeader
        } else {
            StreamState::WrapperHeader
        };
        let checksum_init = match wrapper {
            WrapperFormat::Zlib => 1, // Adler-32 starts at 1
            _ => 0,
        };
        Self {
            source,
            inner: Decompressor::new(),
            buffer: Vec::new(),
            capacity,
            write_pos: 0,
            read_pos: 0,
            lookback_valid: 0,
            input_buf: vec![0u8; INPUT_BUF_INITIAL],
            input_len: 0,
            input_pos: 0,
            source_pulled: 0,
            bitbuf: 0,
            bitsleft: 0,
            overread_count: 0,
            state: initial_state,
            is_final_block: false,
            pending_match: None,
            pending_literal: None,
            pending_literal2: None,
            doubles_pending: false,
            wrapper,
            checksum: checksum_init,
            total_output: 0,
            checksum_watermark: 0,
            checksum_policy: ChecksumPolicy::Verify,
            checksum_matched: None,
            max_output_size: None,
            total_decompressed: 0,
            blocks_without_output: 0,
            segment_end: false,
            ended_at_segment_boundary: false,
            verify_footer: true,
            footer_checksum: None,
        }
    }

    /// Create a streaming decompressor for raw DEFLATE data.
    ///
    /// `capacity` is the maximum bytes of decompressed output buffered
    /// between [`peek()`](Self::peek)/[`advance()`](Self::advance) calls.
    /// Use [`DEFAULT_CAPACITY`] if unsure.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    #[inline(always)]
    pub fn deflate(source: S, capacity: usize) -> Self {
        Self::new(source, capacity, WrapperFormat::Raw)
    }

    /// Create a streaming decompressor for zlib-wrapped data.
    ///
    /// See [`deflate()`](Self::deflate) for the meaning of `capacity`.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    #[inline(always)]
    pub fn zlib(source: S, capacity: usize) -> Self {
        Self::new(source, capacity, WrapperFormat::Zlib)
    }

    /// Create a streaming decompressor for the *tail* of a zlib stream whose
    /// 2-byte header (and earlier segments) were consumed elsewhere — for
    /// example the last of several independently decoded segments.
    ///
    /// Decoding starts at a block header. The Adler-32 footer is read but
    /// not verified, since this decoder only sees part of the stream: it is
    /// reported by [`footer_checksum()`](Self::footer_checksum), and this
    /// decoder's own Adler-32 (starting from 1, over its output only) by
    /// [`running_checksum()`](Self::running_checksum). Join the per-segment
    /// values with [`adler32_combine`](crate::adler32_combine) to verify.
    /// [`checksum_matched()`](Self::checksum_matched) stays `None`.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    pub(crate) fn zlib_continuation(source: S, capacity: usize) -> Self {
        let mut d = Self::new(source, capacity, WrapperFormat::Zlib);
        d.state = StreamState::BlockHeader;
        d.verify_footer = false;
        d
    }

    /// The checksum (Adler-32 for zlib, CRC-32 for gzip) of all output this
    /// decoder has produced so far, including output not yet consumed via
    /// [`advance()`](Self::advance). Always 0 for raw DEFLATE.
    pub(crate) fn running_checksum(&mut self) -> u32 {
        self.flush_checksum();
        self.checksum
    }

    /// The checksum stored in the stream's footer, once the footer has been
    /// read (zlib: the big-endian Adler-32; gzip: the CRC-32). `None` before
    /// the footer, for raw DEFLATE, and after a segment-boundary end.
    #[must_use]
    pub(crate) fn footer_checksum(&self) -> Option<u32> {
        self.footer_checksum
    }

    /// Create a streaming decompressor for gzip-wrapped data.
    ///
    /// See [`deflate()`](Self::deflate) for the meaning of `capacity`.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    #[inline(always)]
    pub fn gzip(source: S, capacity: usize) -> Self {
        Self::new(source, capacity, WrapperFormat::Gzip)
    }

    /// Borrow all available decompressed output. Zero-copy.
    #[inline]
    #[must_use]
    pub fn peek(&self) -> &[u8] {
        &self.buffer[self.read_pos..self.write_pos]
    }

    /// Mark `n` bytes of output as consumed.
    ///
    /// # Panics
    ///
    /// Panics if `n` exceeds the length of `peek()`.
    #[inline]
    pub fn advance(&mut self, n: usize) {
        assert!(
            n <= self.write_pos - self.read_pos,
            "advance({n}) exceeds available output ({})",
            self.write_pos - self.read_pos
        );
        self.read_pos += n;
    }

    /// Returns `true` when decompression and trailer processing have finished
    /// under the selected [`ChecksumPolicy`].
    #[inline]
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.state == StreamState::Done
    }

    /// Reset the decompressor for a new stream of the same format,
    /// keeping buffer allocations.
    ///
    /// The wrapper format (DEFLATE/zlib/gzip) is preserved from construction.
    /// To switch formats, construct a new `StreamDecompressor` instead.
    pub fn reset(&mut self, source: S) {
        let wrapper = self.wrapper;
        let checksum_init = match wrapper {
            WrapperFormat::Zlib => 1,
            _ => 0,
        };
        self.source = source;
        self.inner.reset_stream_state();
        self.write_pos = 0;
        self.read_pos = 0;
        self.lookback_valid = 0;
        self.input_len = 0;
        self.input_pos = 0;
        self.source_pulled = 0;
        self.bitbuf = 0;
        self.bitsleft = 0;
        self.overread_count = 0;
        self.state = if wrapper == WrapperFormat::Raw || !self.verify_footer {
            StreamState::BlockHeader
        } else {
            StreamState::WrapperHeader
        };
        self.is_final_block = false;
        self.ended_at_segment_boundary = false;
        self.footer_checksum = None;
        self.pending_match = None;
        self.pending_literal = None;
        self.pending_literal2 = None;
        self.doubles_pending = false;
        self.checksum = checksum_init;
        self.total_output = 0;
        self.checksum_watermark = 0;
        // Preserve the checksum policy and max_output_size across reset;
        // clear the result
        self.checksum_matched = None;
        self.total_decompressed = 0;
        self.blocks_without_output = 0;
    }

    // -----------------------------------------------------------------------
    // Internal: staging buffer management
    // -----------------------------------------------------------------------

    /// Compact the staging buffer and pull more data from the source.
    /// Safe to call at any time — preserves bytes from input_pos onward.
    fn fill_input(&mut self) -> Result<(), S::Error> {
        // Compact: move unconsumed data to front
        if self.input_pos > 0 {
            self.input_buf
                .copy_within(self.input_pos..self.input_len, 0);
            self.input_len -= self.input_pos;
            self.input_pos = 0;
        }
        // Fill remaining space from source, doubling the buffer (up to
        // INPUT_BUF_SIZE) each time the source fills it.
        loop {
            while self.input_len < self.input_buf.len() {
                let src = self.source.fill_buf()?;
                if src.is_empty() {
                    return Ok(());
                }
                let can_copy = src.len().min(self.input_buf.len() - self.input_len);
                self.input_buf[self.input_len..self.input_len + can_copy]
                    .copy_from_slice(&src[..can_copy]);
                self.input_len += can_copy;
                self.source.consume(can_copy);
                self.source_pulled += can_copy as u64;
            }
            if self.input_buf.len() >= INPUT_BUF_SIZE {
                return Ok(());
            }
            let grown = (self.input_buf.len() * 2).min(INPUT_BUF_SIZE);
            self.input_buf.resize(grown, 0);
        }
    }

    /// Ensure the staging buffer has at least `min_bytes` available.
    /// Returns false only if source is exhausted and fewer bytes remain.
    fn ensure_input_bytes(&mut self, min_bytes: usize) -> Result<bool, S::Error> {
        let available = self.input_len - self.input_pos;
        if available >= min_bytes {
            return Ok(true);
        }
        self.fill_input()?;
        Ok(self.input_len - self.input_pos >= min_bytes)
    }

    // -----------------------------------------------------------------------
    // Internal: output buffer management
    // -----------------------------------------------------------------------

    /// Compact the output buffer. Keeps the last 32KB as lookback.
    /// Must be called only after updating checksum up to write_pos.
    fn compact_output(&mut self) {
        let full = LOOKBACK_SIZE + self.capacity;
        if self.buffer.len() < full {
            // Output outgrew the buffer before it reached its full size: grow
            // instead of compacting. Doubling (not jumping straight to the
            // full window) keeps a stream that just fills `capacity` from
            // zeroing 32 KiB for the end-of-stream call that follows (half of
            // a 64x64 PNG's streaming decode instructions).
            self.buffer
                .resize((self.buffer.len() * 2).clamp(64, full), 0);
            return;
        }
        if self.read_pos <= LOOKBACK_SIZE {
            return;
        }
        // Update checksum for any data not yet checksummed before compaction
        self.flush_checksum();

        let keep_start = self.read_pos.saturating_sub(LOOKBACK_SIZE);
        let keep_len = self.write_pos - keep_start;
        self.buffer.copy_within(keep_start..self.write_pos, 0);
        self.read_pos -= keep_start;
        self.write_pos = keep_len;
        self.checksum_watermark = self.write_pos;
        // All `keep_len` bytes immediately before the new `write_pos` are
        // real output. Cap `lookback_valid` to that — back-refs cannot index
        // past the start of the buffer.
        self.lookback_valid = self.lookback_valid.min(self.write_pos);
    }

    fn output_space(&self) -> usize {
        self.buffer.len() - self.write_pos
    }

    fn peek_len(&self) -> usize {
        self.write_pos - self.read_pos
    }

    // -----------------------------------------------------------------------
    // Internal: checksum tracking
    // -----------------------------------------------------------------------

    /// Update checksum for all output written since last flush.
    fn flush_checksum(&mut self) {
        if self.wrapper == WrapperFormat::Raw || self.checksum_watermark >= self.write_pos {
            return;
        }
        let data = &self.buffer[self.checksum_watermark..self.write_pos];
        if self.checksum_policy == ChecksumPolicy::Ignore {
            self.total_output += data.len() as u64;
            self.checksum_watermark = self.write_pos;
            return;
        }
        match self.wrapper {
            WrapperFormat::Zlib => {
                self.checksum = crate::checksum::adler32(self.checksum, data);
            }
            WrapperFormat::Gzip => {
                self.checksum = crate::checksum::crc32(self.checksum, data);
            }
            WrapperFormat::Raw => {}
        }
        self.total_output += data.len() as u64;
        self.checksum_watermark = self.write_pos;
    }

    // -----------------------------------------------------------------------
    // fill() — the main entry point
    // -----------------------------------------------------------------------

    /// Pull from source, decompress into internal buffer.
    ///
    /// Returns a reference to available decompressed output (same as `peek()`).
    /// Call `peek()`/`advance()` to consume output, then `fill()` again.
    pub fn fill(&mut self) -> Result<&[u8], StreamError<S::Error>> {
        self.fill_with_pulse(&how_far::NoPulse)
    }

    /// Pull from source and decompress into the internal buffer while
    /// checking cancellation and reporting newly decompressed bytes through
    /// a [`how_far::Pulse`].
    ///
    /// Cancellation is checked before decoding begins (when the stream is not
    /// already [`is_done`](Self::is_done)) and on each internal state-machine
    /// step. Newly produced output bytes are reported via
    /// [`how_far::Report::advance`] whenever `pulse.may_report()` is `true`.
    pub fn fill_with_pulse(
        &mut self,
        pulse: &dyn how_far::Pulse,
    ) -> Result<&[u8], StreamError<S::Error>> {
        let stop = if pulse.may_stop() {
            Some(pulse as &dyn enough::Stop)
        } else {
            None
        };
        let report = if how_far::Report::may_report(pulse) {
            Some(pulse)
        } else {
            None
        };

        if self.state != StreamState::Done
            && let Some(s) = stop
        {
            s.check()
                .map_err(|reason| StreamError::Decompress(DecompressionError::from(reason)))?;
        }

        if self.peek_len() >= self.capacity || self.state == StreamState::Done {
            return Ok(self.peek());
        }

        if self.buffer.is_empty() {
            self.buffer.resize(self.write_pos + self.capacity, 0);
        } else if self.output_space() == 0 {
            self.compact_output();
        }

        loop {
            if self.state != StreamState::Done
                && let Some(s) = stop
            {
                s.check()
                    .map_err(|reason| StreamError::Decompress(DecompressionError::from(reason)))?;
            }
            let prev_write_pos = self.write_pos;

            match self.state {
                StreamState::WrapperHeader => {
                    self.parse_wrapper_header(stop)?;
                }
                StreamState::BlockHeader => {
                    // Only compact/refill when staged input is low (parse_block_header
                    // reads at most 8 bytes, and segment_end checks exhaustion).
                    if self.input_len - self.input_pos < 16 {
                        self.fill_input().map_err(StreamError::Source)?;
                    }
                    if self.segment_end
                        && self.input_pos >= self.input_len
                        && self.bitsleft as usize == 8 * self.overread_count
                    {
                        // Input exhausted at a byte-aligned block boundary.
                        self.ended_at_segment_boundary = true;
                        self.state = StreamState::Done;
                    } else {
                        self.parse_block_header()?;
                    }
                }
                StreamState::DynamicPrecodeLens {
                    num_litlen_syms,
                    num_offset_syms,
                    num_explicit_precode_lens,
                    precode_idx,
                } => {
                    // At most 18 * 3 = 54 bits (7 bytes) read in a single refill_bits call.
                    if self.input_len - self.input_pos < 16 {
                        self.fill_input().map_err(StreamError::Source)?;
                    }
                    self.parse_dynamic_precode_lens(
                        num_litlen_syms,
                        num_offset_syms,
                        num_explicit_precode_lens,
                        precode_idx,
                    )?;
                }
                StreamState::DynamicCodeLengths {
                    num_litlen_syms,
                    num_offset_syms,
                } => {
                    // At most 320 code lengths * 7 bits = 280 bytes + refill margin.
                    if self.input_len - self.input_pos < 512 {
                        self.fill_input().map_err(StreamError::Source)?;
                    }
                    self.parse_dynamic_code_lengths(num_litlen_syms, num_offset_syms)?;
                }
                StreamState::CompressedData => {
                    self.decompress_block()?;
                }
                StreamState::UncompressedData { remaining } => {
                    self.copy_uncompressed(remaining)?;
                }
                StreamState::WrapperFooter => {
                    self.parse_wrapper_footer()?;
                }
                StreamState::Done => {
                    return Ok(self.peek());
                }
            }

            // Track output progress for limit and stall checks
            let output_delta = self.write_pos - prev_write_pos;
            if output_delta > 0 {
                if let Some(p) = report {
                    p.advance(output_delta as u64);
                }
                self.total_decompressed += output_delta as u64;
                self.blocks_without_output = 0;

                // Check output size limit
                if let Some(max) = self.max_output_size
                    && self.total_decompressed > max as u64
                {
                    return Err(StreamError::Decompress(
                        DecompressionError::OutputLimitExceeded,
                    ));
                }
            } else if self.state == StreamState::BlockHeader || self.state == StreamState::Done {
                // A block completed without producing output
                self.blocks_without_output += 1;
                if self.blocks_without_output > MAX_BLOCKS_WITHOUT_OUTPUT {
                    return Err(StreamError::Decompress(
                        DecompressionError::StallLimitExceeded,
                    ));
                }
            }

            if self.peek_len() >= self.capacity || self.state == StreamState::Done {
                return Ok(self.peek());
            }

            // If no output progress was made and we have data to return,
            // return to the caller so they can drain and we can compact.
            if self.write_pos == prev_write_pos && self.peek_len() > 0 {
                return Ok(self.peek());
            }

            if self.output_space() == 0 {
                self.compact_output();
                if self.output_space() == 0 {
                    return Ok(self.peek());
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Wrapper header parsing
    // -----------------------------------------------------------------------

    fn parse_wrapper_header(
        &mut self,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), StreamError<S::Error>> {
        self.fill_input().map_err(StreamError::Source)?;

        match self.wrapper {
            WrapperFormat::Zlib => {
                let input = &self.input_buf[self.input_pos..self.input_len];
                if input.len() < 2 {
                    return Err(StreamError::Decompress(DecompressionError::InvalidHeader));
                }
                let hdr = u16::from_be_bytes([input[0], input[1]]);
                if !hdr.is_multiple_of(31)
                    || (input[0] & 0xF) != ZLIB_CM_DEFLATE
                    || (input[0] >> 4) > ZLIB_CINFO_32K_WINDOW
                    || (input[1] >> 5) & 1 != 0
                {
                    return Err(StreamError::Decompress(DecompressionError::InvalidHeader));
                }
                self.input_pos += 2;
                self.state = StreamState::BlockHeader;
            }
            WrapperFormat::Gzip => {
                self.parse_gzip_header(stop)?;
            }
            WrapperFormat::Raw => {
                self.state = StreamState::BlockHeader;
            }
        }
        Ok(())
    }

    fn ensure_header_bytes(
        &mut self,
        need: usize,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), StreamError<S::Error>> {
        while self.input_len - self.input_pos < need {
            if let Some(s) = stop {
                s.check()
                    .map_err(|reason| StreamError::Decompress(DecompressionError::from(reason)))?;
            }
            let prev = self.input_len - self.input_pos;
            self.fill_input().map_err(StreamError::Source)?;
            if self.input_len - self.input_pos == prev {
                return Err(StreamError::Decompress(DecompressionError::InvalidHeader));
            }
        }
        Ok(())
    }

    fn skip_header_bytes(
        &mut self,
        mut count: usize,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), StreamError<S::Error>> {
        while count > 0 {
            let avail = self.input_len - self.input_pos;
            if avail == 0 {
                if let Some(s) = stop {
                    s.check().map_err(|reason| {
                        StreamError::Decompress(DecompressionError::from(reason))
                    })?;
                }
                self.fill_input().map_err(StreamError::Source)?;
                if self.input_len - self.input_pos == 0 {
                    return Err(StreamError::Decompress(DecompressionError::InvalidHeader));
                }
                continue;
            }
            let step = avail.min(count);
            self.input_pos += step;
            count -= step;
        }
        Ok(())
    }

    fn skip_header_cstr(
        &mut self,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), StreamError<S::Error>> {
        loop {
            let slice = &self.input_buf[self.input_pos..self.input_len];
            if let Some(nul) = slice.iter().position(|&b| b == 0) {
                self.input_pos += nul + 1;
                return Ok(());
            }
            self.input_pos = self.input_len;
            if let Some(s) = stop {
                s.check()
                    .map_err(|reason| StreamError::Decompress(DecompressionError::from(reason)))?;
            }
            self.fill_input().map_err(StreamError::Source)?;
            if self.input_pos >= self.input_len {
                return Err(StreamError::Decompress(DecompressionError::InvalidHeader));
            }
        }
    }

    fn parse_gzip_header(
        &mut self,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), StreamError<S::Error>> {
        let bad = StreamError::Decompress(DecompressionError::InvalidHeader);
        self.ensure_header_bytes(10, stop)?;
        let hdr = &self.input_buf[self.input_pos..self.input_pos + 10];
        if hdr[0] != GZIP_ID1
            || hdr[1] != GZIP_ID2
            || hdr[2] != GZIP_CM_DEFLATE
            || hdr[3] & GZIP_FRESERVED != 0
        {
            return Err(bad);
        }
        let flg = hdr[3];
        self.input_pos += 10;

        if flg & GZIP_FEXTRA != 0 {
            self.ensure_header_bytes(2, stop)?;
            let xlen = u16::from_le_bytes([
                self.input_buf[self.input_pos],
                self.input_buf[self.input_pos + 1],
            ]) as usize;
            self.input_pos += 2;
            self.skip_header_bytes(xlen, stop)?;
        }
        if flg & GZIP_FNAME != 0 {
            self.skip_header_cstr(stop)?;
        }
        if flg & GZIP_FCOMMENT != 0 {
            self.skip_header_cstr(stop)?;
        }
        if flg & GZIP_FHCRC != 0 {
            self.skip_header_bytes(2, stop)?;
        }

        self.state = StreamState::BlockHeader;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Block header parsing
    // -----------------------------------------------------------------------

    fn parse_block_header(&mut self) -> Result<(), StreamError<S::Error>> {
        let bad = DecompressionError::BadData;
        let input = &self.input_buf[..self.input_len];

        refill_bits(
            &mut self.bitbuf,
            &mut self.bitsleft,
            input,
            &mut self.input_pos,
            &mut self.overread_count,
        )?;

        self.is_final_block = (self.bitbuf & 1) != 0;
        let block_type = ((self.bitbuf >> 1) & 3) as u32;

        if block_type == DEFLATE_BLOCKTYPE_DYNAMIC_HUFFMAN {
            let num_litlen_syms = 257 + ((self.bitbuf >> 3) & bitmask(5)) as usize;
            let num_offset_syms = 1 + ((self.bitbuf >> 8) & bitmask(5)) as usize;
            let num_explicit_precode_lens = 4 + ((self.bitbuf >> 13) & bitmask(4)) as usize;

            self.inner.static_codes_loaded = false;

            self.inner.precode_lens[DEFLATE_PRECODE_LENS_PERMUTATION[0] as usize] =
                ((self.bitbuf >> 17) & 7) as u8;
            self.bitbuf >>= 20;
            self.bitsleft -= 20;

            self.state = StreamState::DynamicPrecodeLens {
                num_litlen_syms,
                num_offset_syms,
                num_explicit_precode_lens,
                precode_idx: 1,
            };
        } else if block_type == DEFLATE_BLOCKTYPE_UNCOMPRESSED {
            // Uncompressed block: skip 3 header bits + padding to byte boundary,
            // then read LEN (16-bit LE) and NLEN (16-bit LE).
            //
            // We extract LEN/NLEN directly from bitbuf rather than rewinding
            // input_pos, because staging buffer compaction can reset input_pos
            // to near 0, making rewind impossible.
            //
            // After the 3 header bits, (bitsleft - 3) % 8 gives the padding
            // to the next stream byte boundary.
            let skip = 3 + (self.bitsleft - 3) % 8;
            self.bitbuf >>= skip as u64;
            self.bitsleft -= skip;

            // Now bitbuf is byte-aligned. We need 4 bytes for LEN/NLEN.
            let real_bytes = ((self.bitsleft / 8) as usize).saturating_sub(self.overread_count);
            if real_bytes < 4 {
                return Err(bad.into());
            }

            let len = (self.bitbuf & 0xFFFF) as u16 as usize;
            let nlen = ((self.bitbuf >> 16) & 0xFFFF) as u16;
            self.bitbuf >>= 32;
            self.bitsleft -= 32;

            if len != (!nlen) as usize {
                return Err(bad.into());
            }

            // Any remaining real bytes in bitbuf are the first bytes of the
            // uncompressed data. copy_uncompressed drains them before reading
            // from the staging buffer.
            self.state = StreamState::UncompressedData { remaining: len };
        } else if block_type == DEFLATE_BLOCKTYPE_STATIC_HUFFMAN {
            self.bitbuf >>= 3;
            self.bitsleft -= 3;

            if !self.inner.static_codes_loaded {
                self.inner.static_codes_loaded = true;

                if !self.inner.load_static_tables() {
                    return Err(bad.into());
                }
                // Double literals are added once enough input is staged.
                self.doubles_pending = true;
                self.inner.litlen_doubles = false;
            }

            self.state = StreamState::CompressedData;
        } else {
            return Err(bad.into());
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Dynamic Huffman: precode lengths
    // -----------------------------------------------------------------------

    fn parse_dynamic_precode_lens(
        &mut self,
        num_litlen_syms: usize,
        num_offset_syms: usize,
        num_explicit_precode_lens: usize,
        mut precode_idx: usize,
    ) -> Result<(), StreamError<S::Error>> {
        let bad = DecompressionError::BadData;
        let input = &self.input_buf[..self.input_len];

        refill_bits(
            &mut self.bitbuf,
            &mut self.bitsleft,
            input,
            &mut self.input_pos,
            &mut self.overread_count,
        )?;

        while precode_idx < num_explicit_precode_lens {
            self.inner.precode_lens[DEFLATE_PRECODE_LENS_PERMUTATION[precode_idx] as usize] =
                (self.bitbuf & 7) as u8;
            self.bitbuf >>= 3;
            self.bitsleft -= 3;
            precode_idx += 1;
        }

        for &perm in
            &DEFLATE_PRECODE_LENS_PERMUTATION[num_explicit_precode_lens..DEFLATE_NUM_PRECODE_SYMS]
        {
            self.inner.precode_lens[perm as usize] = 0;
        }

        if !build_decode_table(
            &mut self.inner.precode_decode_table,
            &self.inner.precode_lens,
            DEFLATE_NUM_PRECODE_SYMS,
            &PRECODE_DECODE_RESULTS,
            PRECODE_TABLEBITS,
            DEFLATE_MAX_PRE_CODEWORD_LEN,
            &mut self.inner.sorted_syms,
            None,
        ) {
            return Err(bad.into());
        }

        self.state = StreamState::DynamicCodeLengths {
            num_litlen_syms,
            num_offset_syms,
        };
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Dynamic Huffman: code lengths from precode
    // -----------------------------------------------------------------------

    fn parse_dynamic_code_lengths(
        &mut self,
        num_litlen_syms: usize,
        num_offset_syms: usize,
    ) -> Result<(), StreamError<S::Error>> {
        let bad = DecompressionError::BadData;
        let total_syms = num_litlen_syms + num_offset_syms;
        // We stored lens_idx in self.inner.lens during previous calls — we need
        // to track progress. Use a local that we save back on return.
        // Actually, we re-enter this function from scratch each time via the
        // state machine. The state stores num_litlen_syms and num_offset_syms.
        // We decode all code lengths in one go (they fit in a single staging fill).
        let mut i = 0usize;

        while i < total_syms {
            let input = &self.input_buf[..self.input_len];
            if self.bitsleft < DEFLATE_MAX_PRE_CODEWORD_LEN + 7 {
                refill_bits(
                    &mut self.bitbuf,
                    &mut self.bitsleft,
                    input,
                    &mut self.input_pos,
                    &mut self.overread_count,
                )?;
            }

            let entry = self.inner.precode_decode_table
                [(self.bitbuf & bitmask(DEFLATE_MAX_PRE_CODEWORD_LEN)) as usize];
            self.bitbuf >>= (entry & 0xFF) as u64;
            self.bitsleft -= entry & 0xFF;
            let presym = (entry >> 16) as usize;

            if presym < 16 {
                self.inner.lens[i] = presym as u8;
                i += 1;
                continue;
            }

            if presym == 16 {
                if i == 0 {
                    return Err(bad.into());
                }
                let rep_val = self.inner.lens[i - 1];
                let rep_count = 3 + (self.bitbuf & 3) as usize;
                self.bitbuf >>= 2;
                self.bitsleft -= 2;
                for j in 0..6 {
                    self.inner.lens[i + j] = rep_val;
                }
                i += rep_count;
            } else if presym == 17 {
                let rep_count = 3 + (self.bitbuf & 7) as usize;
                self.bitbuf >>= 3;
                self.bitsleft -= 3;
                for j in 0..10 {
                    self.inner.lens[i + j] = 0;
                }
                i += rep_count;
            } else {
                let rep_count = 11 + (self.bitbuf & bitmask(7)) as usize;
                self.bitbuf >>= 7;
                self.bitsleft -= 7;
                self.inner.lens[i..i + rep_count].fill(0);
                i += rep_count;
            }
        }

        if i != total_syms {
            return Err(bad.into());
        }

        if !build_decode_table(
            &mut self.inner.offset_decode_table,
            &self.inner.lens[num_litlen_syms..],
            num_offset_syms,
            &OFFSET_DECODE_RESULTS,
            OFFSET_TABLEBITS,
            15,
            &mut self.inner.sorted_syms,
            None,
        ) {
            return Err(bad.into());
        }

        let mut any_doubles = false;
        let ok = if wants_double_literals(self.input_len) {
            build_litlen_decode_table_with_doubles(
                &mut self.inner.litlen_decode_table,
                &self.inner.lens,
                num_litlen_syms,
                &LITLEN_DECODE_RESULTS,
                LITLEN_TABLEBITS,
                15,
                &mut self.inner.sorted_syms,
                &mut self.inner.litlen_tablebits,
                &mut any_doubles,
            )
        } else {
            build_decode_table(
                &mut self.inner.litlen_decode_table,
                &self.inner.lens,
                num_litlen_syms,
                &LITLEN_DECODE_RESULTS,
                LITLEN_TABLEBITS,
                15,
                &mut self.inner.sorted_syms,
                Some(&mut self.inner.litlen_tablebits),
            )
        };
        if !ok {
            return Err(bad.into());
        }
        self.doubles_pending = false;
        self.inner.litlen_doubles = any_doubles;

        self.state = StreamState::CompressedData;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Compressed data decoding (Huffman)
    // -----------------------------------------------------------------------

    /// Decode compressed data until the output buffer fills or the block
    /// ends. On x86-64-v3 CPUs this runs a BMI2 build (see `v3` below).
    fn decompress_block(&mut self) -> Result<(), StreamError<S::Error>> {
        #[cfg(all(feature = "simd", target_arch = "x86_64"))]
        {
            use archmage::SimdToken;
            if let Some(token) = archmage::X64V3Token::summon() {
                return v3::decompress_block_v3(token, self);
            }
        }
        self.decompress_block_impl()
    }

    #[inline(always)]
    fn decompress_block_impl(&mut self) -> Result<(), StreamError<S::Error>> {
        let bad = DecompressionError::BadData;

        // Handle pending match from previous fill()
        if let Some(pm) = self.pending_match.take() {
            let space = self.output_space();
            if space == 0 {
                self.pending_match = Some(pm);
                return Ok(());
            }
            if pm.length > space {
                // Partial write: fill available space, save remainder.
                // Match offset is relative, so the remaining portion
                // references the same lookback distance from the new write_pos.
                self.write_match_inline(pm.offset, space);
                self.pending_match = Some(PendingMatch {
                    offset: pm.offset,
                    length: pm.length - space,
                });
                return Ok(());
            }
            self.write_match_inline(pm.offset, pm.length);
            if self.peek_len() >= self.capacity {
                return Ok(());
            }
        }

        // Handle pending literals from previous fill() (buffer was full)
        while let Some(lit) = self.pending_literal.take() {
            if self.write_pos >= self.buffer.len() {
                self.pending_literal = Some(lit);
                return Ok(());
            }
            self.buffer[self.write_pos] = lit;
            self.write_pos += 1;
            self.lookback_valid = (self.lookback_valid + 1).min(LOOKBACK_SIZE);
            self.pending_literal = self.pending_literal2.take();
            if self.peek_len() >= self.capacity {
                return Ok(());
            }
        }

        let litlen_tablemask = bitmask(self.inner.litlen_tablebits) & bitmask(LITLEN_TABLEBITS);
        let out_fastloop_end = self.buffer.len().saturating_sub(FASTLOOP_MAX_BYTES_WRITTEN);

        // Outer loop: refills the staging buffer and re-enters the fastloop
        // whenever enough fresh input data is available. Without this, the
        // fastloop would only run once per decompress_block() call (on the
        // initial 512-byte staging buffer fill), leaving all subsequent
        // decompression to the slower generic loop.
        'refill: loop {
            // Refill the staging buffer only when it runs low: fill_input
            // compacts (moves the unread tail to the front), and this loop is
            // re-entered every time the output buffer fills, so refilling
            // unconditionally moved up to 32 KiB of staged input per entry.
            if self.input_len - self.input_pos < REFILL_BELOW {
                self.fill_input().map_err(StreamError::Source)?;
            }
            if self.doubles_pending && wants_double_literals(self.input_len - self.input_pos) {
                // Same decodes, fewer lookups: safe to switch mid-block.
                add_double_literals(
                    &mut self.inner.litlen_decode_table,
                    self.inner.litlen_tablebits,
                );
                self.doubles_pending = false;
                self.inner.litlen_doubles = true;
            }

            let input = &self.input_buf[..self.input_len];
            let in_fastloop_end = input.len().saturating_sub(FASTLOOP_MAX_BYTES_READ);

            // --- Fastloop ---
            // Extract hot variables into locals for register promotion.
            // The whole-buffer decompressor uses local &mut references which
            // LLVM keeps in registers. Struct field access through &mut self
            // can force loads/stores at function boundaries.
            if self.input_pos < in_fastloop_end && self.write_pos < out_fastloop_end {
                let mut bitbuf = self.bitbuf;
                let mut bitsleft = self.bitsleft;
                let mut in_pos = self.input_pos;
                let mut out_pos = self.write_pos;
                // Every byte from `real_start` to `out_pos` is real output (the
                // buffer holds zero-fill before the stream's first byte), so a
                // back-reference is valid iff `offset <= out_pos - real_start`.
                // Fixed for the whole fastloop: no per-symbol bookkeeping.
                let real_start = out_pos - self.lookback_valid;
                let doubles = self.inner.litlen_doubles;
                let litlen_tablebits = self.inner.litlen_tablebits;
                // Locals, not `self.` paths: through `&mut self` LLVM can't
                // prove the stores leave the Vec header and tables alone, and
                // reloads them every iteration.
                let litlen_table = &self.inner.litlen_decode_table;
                let offset_table = &self.inner.offset_decode_table;
                let buf = &mut self.buffer[..];

                refill_bits_fast(&mut bitbuf, &mut bitsleft, input, &mut in_pos);
                let mut entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);

                // Fastloop exit reason (avoids early returns that skip write-back)
                #[derive(PartialEq)]
                enum Exit {
                    Bounds,
                    EndOfBlock,
                    BadData,
                }

                let exit = 'fastloop: {
                    loop {
                        let mut saved_bitbuf = bitbuf;
                        bitbuf >>= (entry & 0xFF) as u64;
                        bitsleft -= entry & 0xFF;

                        if entry & HUFFDEC_LITERAL != 0 {
                            let lits = entry;
                            entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);
                            saved_bitbuf = bitbuf;
                            bitbuf >>= (entry & 0xFF) as u64;
                            bitsleft -= entry & 0xFF;
                            let n = put_lits(buf, out_pos, lits, doubles);
                            out_pos += n;

                            if entry & HUFFDEC_LITERAL != 0 {
                                let lits = entry;
                                entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);
                                saved_bitbuf = bitbuf;
                                bitbuf >>= (entry & 0xFF) as u64;
                                bitsleft -= entry & 0xFF;
                                let n = put_lits(buf, out_pos, lits, doubles);
                                out_pos += n;

                                if entry & HUFFDEC_LITERAL != 0 {
                                    let n = put_lits(buf, out_pos, entry, doubles);
                                    out_pos += n;
                                    entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);
                                    refill_bits_fast(
                                        &mut bitbuf,
                                        &mut bitsleft,
                                        input,
                                        &mut in_pos,
                                    );
                                    if in_pos < in_fastloop_end && out_pos < out_fastloop_end {
                                        continue;
                                    }
                                    break 'fastloop Exit::Bounds;
                                }
                            }
                        }

                        if entry & HUFFDEC_EXCEPTIONAL != 0 {
                            if entry & HUFFDEC_END_OF_BLOCK != 0 {
                                break 'fastloop Exit::EndOfBlock;
                            }
                            entry = table_lookup(
                                litlen_table,
                                (entry >> 16) as u64 + extract_varbits(bitbuf, (entry >> 8) & 0x3F),
                            );
                            saved_bitbuf = bitbuf;
                            bitbuf >>= (entry & 0xFF) as u64;
                            bitsleft -= entry & 0xFF;

                            if entry & HUFFDEC_LITERAL != 0 {
                                buf[out_pos] = (entry >> 16) as u8;
                                out_pos += 1;
                                entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);
                                refill_bits_fast(&mut bitbuf, &mut bitsleft, input, &mut in_pos);
                                if in_pos < in_fastloop_end && out_pos < out_fastloop_end {
                                    continue;
                                }
                                break 'fastloop Exit::Bounds;
                            }
                            if entry & HUFFDEC_END_OF_BLOCK != 0 {
                                break 'fastloop Exit::EndOfBlock;
                            }
                        }

                        // Decode match length
                        let length = (entry >> 16) as usize
                            + (extract_varbits8(saved_bitbuf, entry) >> ((entry >> 8) as u8 as u64))
                                as usize;

                        // Decode match offset
                        let mut oentry =
                            table_lookup(offset_table, bitbuf & bitmask(OFFSET_TABLEBITS));

                        // Conditional refill: after a multi-literal chain +
                        // length decode, bitsleft may be too low to consume
                        // the full offset entry and preload next litlen.
                        if bitsleft < 28 + litlen_tablebits {
                            refill_bits_fast(&mut bitbuf, &mut bitsleft, input, &mut in_pos);
                        }

                        if oentry & HUFFDEC_EXCEPTIONAL != 0 {
                            bitbuf >>= OFFSET_TABLEBITS as u64;
                            bitsleft -= OFFSET_TABLEBITS;
                            oentry = table_lookup(
                                offset_table,
                                (oentry >> 16) as u64
                                    + extract_varbits(bitbuf, (oentry >> 8) & 0x3F),
                            );
                        }
                        let saved_bitbuf_off = bitbuf;
                        bitbuf >>= (oentry & 0xFF) as u64;
                        bitsleft -= oentry & 0xFF;

                        let offset = (oentry >> 16) as usize
                            + (extract_varbits8(saved_bitbuf_off, oentry)
                                >> ((oentry >> 8) as u8 as u64))
                                as usize;

                        // Reject back-refs that point past produced output.
                        // `out_pos` alone is not the right bound: after a
                        // reset the buffer can hold a previous stream's bytes,
                        // which are NOT real lookback (see `lookback_valid`).
                        if offset == 0 || offset > out_pos - real_start {
                            break 'fastloop Exit::BadData;
                        }

                        // Refill BEFORE preload: after a multi-literal + match path,
                        // bitsleft can be < litlen_tablebits, causing the preload to
                        // read stale zero bits. Refilling first ensures enough valid
                        // bits for the table lookup.
                        refill_bits_fast(&mut bitbuf, &mut bitsleft, input, &mut in_pos);
                        entry = table_lookup(litlen_table, bitbuf & litlen_tablemask);

                        super::fastloop_match_copy::<false>(
                            buf,
                            out_pos,
                            out_pos - offset,
                            length,
                            offset,
                        );
                        out_pos += length;

                        if in_pos >= in_fastloop_end || out_pos >= out_fastloop_end {
                            break 'fastloop Exit::Bounds;
                        }
                    }
                };

                // Write back locals
                self.bitbuf = bitbuf;
                self.bitsleft = bitsleft;
                self.input_pos = in_pos;
                self.write_pos = out_pos;
                self.lookback_valid = (out_pos - real_start).min(LOOKBACK_SIZE);

                match exit {
                    Exit::EndOfBlock => {
                        self.finish_block()?;
                        return Ok(());
                    }
                    Exit::BadData => return Err(bad.into()),
                    Exit::Bounds => {}
                }
            }

            // --- Generic loop ---
            // Handles remaining symbols when the fastloop can't run (not enough
            // input runway or output space). Refills the staging buffer as needed
            // and jumps back to the fastloop via 'refill when fresh data arrives.
            loop {
                // Refill staging buffer when running low
                if self.input_len - self.input_pos < 16 {
                    let old_avail = self.input_len - self.input_pos;
                    self.fill_input().map_err(StreamError::Source)?;
                    let new_avail = self.input_len - self.input_pos;

                    // If new data was loaded and we had overread zeros in bitbuf
                    // from the previous staging buffer, purge them.
                    if self.overread_count > 0 && new_avail > old_avail {
                        let Some(real_bits) =
                            self.bitsleft.checked_sub(self.overread_count as u32 * 8)
                        else {
                            return Err(bad.into());
                        };
                        self.bitsleft = real_bits;
                        self.bitbuf &= bitmask(real_bits);
                        self.overread_count = 0;
                    }

                    // Re-enter fastloop if we got enough fresh data and have output space
                    if new_avail >= FASTLOOP_MAX_BYTES_READ + 16
                        && self.write_pos < out_fastloop_end
                    {
                        continue 'refill;
                    }
                }

                let input = &self.input_buf[..self.input_len];
                refill_bits(
                    &mut self.bitbuf,
                    &mut self.bitsleft,
                    input,
                    &mut self.input_pos,
                    &mut self.overread_count,
                )?;

                let mut entry = table_lookup(
                    &self.inner.litlen_decode_table,
                    self.bitbuf & litlen_tablemask,
                );
                let mut saved_bitbuf = self.bitbuf;
                self.bitbuf >>= (entry & 0xFF) as u64;
                self.bitsleft -= entry & 0xFF;

                // A double literal's second byte overlaps the flag bits, so
                // rule out literals before testing for a subtable pointer.
                if entry & (HUFFDEC_LITERAL | HUFFDEC_SUBTABLE_POINTER) == HUFFDEC_SUBTABLE_POINTER
                {
                    entry = table_lookup(
                        &self.inner.litlen_decode_table,
                        (entry >> 16) as u64 + extract_varbits(self.bitbuf, (entry >> 8) & 0x3F),
                    );
                    saved_bitbuf = self.bitbuf;
                    self.bitbuf >>= (entry & 0xFF) as u64;
                    self.bitsleft -= entry & 0xFF;
                }

                let value = entry >> 16;

                if entry & HUFFDEC_LITERAL != 0 {
                    let second =
                        (entry & HUFFDEC_DOUBLE_LITERAL != 0).then_some((entry >> 8) as u8);
                    if self.write_pos >= self.buffer.len() {
                        // Output buffer full — save literals and return to let fill() compact.
                        self.pending_literal = Some(value as u8);
                        self.pending_literal2 = second;
                        return Ok(());
                    }
                    self.buffer[self.write_pos] = value as u8;
                    self.write_pos += 1;
                    self.lookback_valid = (self.lookback_valid + 1).min(LOOKBACK_SIZE);
                    if let Some(lit) = second {
                        if self.write_pos >= self.buffer.len() {
                            self.pending_literal = Some(lit);
                            return Ok(());
                        }
                        self.buffer[self.write_pos] = lit;
                        self.write_pos += 1;
                        self.lookback_valid = (self.lookback_valid + 1).min(LOOKBACK_SIZE);
                    }
                    if self.peek_len() >= self.capacity {
                        return Ok(());
                    }
                    continue;
                }

                if entry & HUFFDEC_END_OF_BLOCK != 0 {
                    self.finish_block()?;
                    return Ok(());
                }

                // Decode match length
                let length = value as usize
                    + (extract_varbits8(saved_bitbuf, entry) >> ((entry >> 8) as u8 as u64))
                        as usize;

                // Decode match offset
                let mut oentry = table_lookup(
                    &self.inner.offset_decode_table,
                    self.bitbuf & bitmask(OFFSET_TABLEBITS),
                );
                if oentry & HUFFDEC_EXCEPTIONAL != 0 {
                    self.bitbuf >>= OFFSET_TABLEBITS as u64;
                    self.bitsleft -= OFFSET_TABLEBITS;
                    oentry = table_lookup(
                        &self.inner.offset_decode_table,
                        (oentry >> 16) as u64 + extract_varbits(self.bitbuf, (oentry >> 8) & 0x3F),
                    );
                }
                let saved_bitbuf_off = self.bitbuf;
                self.bitbuf >>= (oentry & 0xFF) as u64;
                self.bitsleft -= oentry & 0xFF;

                let offset = (oentry >> 16) as usize
                    + (extract_varbits8(saved_bitbuf_off, oentry) >> ((oentry >> 8) as u8 as u64))
                        as usize;

                // Reject back-refs that point past produced output. See the
                // analogous fastloop check for why `self.write_pos` alone is
                // not the correct upper bound at stream start.
                if offset == 0 || offset > self.lookback_valid {
                    return Err(bad.into());
                }

                let space = self.output_space();
                if length > space {
                    if space > 0 {
                        self.write_match_inline(offset, space);
                        self.pending_match = Some(PendingMatch {
                            offset,
                            length: length - space,
                        });
                    } else {
                        self.pending_match = Some(PendingMatch { offset, length });
                    }
                    return Ok(());
                }

                self.write_match_inline(offset, length);

                if self.peek_len() >= self.capacity {
                    return Ok(());
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Match writing helpers
    // -----------------------------------------------------------------------

    #[inline(always)]
    fn write_match_inline(&mut self, offset: usize, length: usize) {
        let src_start = self.write_pos - offset;
        if offset >= length {
            self.buffer
                .copy_within(src_start..src_start + length, self.write_pos);
        } else if offset == 1 {
            let byte = self.buffer[src_start];
            self.buffer[self.write_pos..self.write_pos + length].fill(byte);
        } else if length <= 32 {
            for i in 0..length {
                self.buffer[self.write_pos + i] = self.buffer[src_start + i];
            }
        } else {
            self.buffer
                .copy_within(src_start..src_start + offset, self.write_pos);
            let mut copied = offset;
            while copied < length {
                let chunk = copied.min(length - copied);
                self.buffer.copy_within(
                    self.write_pos..self.write_pos + chunk,
                    self.write_pos + copied,
                );
                copied += chunk;
            }
        }
        self.write_pos += length;
        self.lookback_valid = (self.lookback_valid + length).min(LOOKBACK_SIZE);
    }

    // -----------------------------------------------------------------------
    // Block completion
    // -----------------------------------------------------------------------

    fn finish_block(&mut self) -> Result<(), StreamError<S::Error>> {
        if self.is_final_block {
            // Verify overread count
            let extra_bytes = (self.bitsleft / 8) as usize;
            if self.overread_count > extra_bytes {
                return Err(DecompressionError::BadData.into());
            }
            if self.wrapper == WrapperFormat::Raw {
                self.state = StreamState::Done;
            } else {
                self.state = StreamState::WrapperFooter;
            }
        } else {
            self.state = StreamState::BlockHeader;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Uncompressed block copying
    // -----------------------------------------------------------------------

    fn copy_uncompressed(&mut self, mut remaining: usize) -> Result<(), StreamError<S::Error>> {
        // Phase 1: Drain any real bytes left in bitbuf from header parsing.
        // After parse_block_header extracts LEN/NLEN, the remaining bytes in
        // bitbuf are the first bytes of uncompressed data (overread bytes at
        // the high end are garbage and must not be copied).
        while remaining > 0 && self.output_space() > 0 {
            let real_in_bitbuf = ((self.bitsleft / 8) as usize).saturating_sub(self.overread_count);
            if real_in_bitbuf == 0 {
                break;
            }
            self.buffer[self.write_pos] = (self.bitbuf & 0xFF) as u8;
            self.bitbuf >>= 8;
            self.bitsleft -= 8;
            self.write_pos += 1;
            self.lookback_valid = (self.lookback_valid + 1).min(LOOKBACK_SIZE);
            remaining -= 1;
        }

        // If all real bytes are drained, clear bitbuf entirely
        if (self.bitsleft / 8) as usize <= self.overread_count {
            self.bitbuf = 0;
            self.bitsleft = 0;
            self.overread_count = 0;
        }

        if remaining == 0 {
            self.finish_block()?;
            return Ok(());
        }

        if self.output_space() == 0 {
            self.state = StreamState::UncompressedData { remaining };
            return Ok(());
        }

        // Phase 2: Read from staging buffer (bitbuf is empty now).
        self.ensure_input_bytes(1).map_err(StreamError::Source)?;
        let available = (self.input_len - self.input_pos).min(remaining);
        let can_write = available.min(self.output_space());

        if can_write == 0 {
            if remaining > 0 && self.output_space() == 0 {
                self.state = StreamState::UncompressedData { remaining };
                return Ok(());
            }
            if remaining > 0 {
                return Err(DecompressionError::BadData.into());
            }
        }

        self.buffer[self.write_pos..self.write_pos + can_write]
            .copy_from_slice(&self.input_buf[self.input_pos..self.input_pos + can_write]);
        self.write_pos += can_write;
        self.lookback_valid = (self.lookback_valid + can_write).min(LOOKBACK_SIZE);
        self.input_pos += can_write;

        let new_remaining = remaining - can_write;
        if new_remaining == 0 {
            self.finish_block()?;
        } else {
            self.state = StreamState::UncompressedData {
                remaining: new_remaining,
            };
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Wrapper footer parsing
    // -----------------------------------------------------------------------

    fn parse_wrapper_footer(&mut self) -> Result<(), StreamError<S::Error>> {
        let bad = DecompressionError::BadData;

        // Compute checksum for all output produced so far
        self.flush_checksum();

        // Byte-align: discard DEFLATE padding bits (bits after the last
        // code up to the next byte boundary).
        let padding = self.bitsleft % 8;
        self.bitbuf >>= padding as u64;
        self.bitsleft -= padding;

        let footer_size: usize = match self.wrapper {
            WrapperFormat::Zlib => 4,
            WrapperFormat::Gzip => 8,
            WrapperFormat::Raw => {
                self.state = StreamState::Done;
                return Ok(());
            }
        };

        // Collect footer bytes from three sources (in order):
        // 1. Real (non-overread) bytes already in bitbuf
        // 2. Remaining bytes in the staging buffer past input_pos
        // 3. More bytes pulled from the source
        let real_in_bitbuf = (self.bitsleft / 8) as usize - self.overread_count;
        let mut footer = [0u8; 8];
        let mut pos = 0;

        // Source 1: extract real bytes from bitbuf (LSB = earliest in stream)
        let from_bitbuf = real_in_bitbuf.min(footer_size);
        for _ in 0..from_bitbuf {
            footer[pos] = (self.bitbuf & 0xFF) as u8;
            self.bitbuf >>= 8;
            self.bitsleft -= 8;
            pos += 1;
        }

        // If all real bytes in bitbuf were consumed by the footer, clear any
        // overread zero-padding. Otherwise keep the trailing post-footer bytes
        // accounted for so `input_consumed()` stays byte-exact on concatenated
        // streams.
        if from_bitbuf < footer_size {
            self.bitbuf = 0;
            self.bitsleft = 0;
            self.overread_count = 0;
        }

        // Source 2 & 3: staging buffer then source
        while pos < footer_size {
            if self.input_pos < self.input_len {
                footer[pos] = self.input_buf[self.input_pos];
                self.input_pos += 1;
                pos += 1;
            } else {
                self.fill_input().map_err(StreamError::Source)?;
                if self.input_pos >= self.input_len {
                    return Err(bad.into());
                }
            }
        }

        // Verify footer
        let matched = match self.wrapper {
            WrapperFormat::Zlib => {
                let expected = u32::from_be_bytes([footer[0], footer[1], footer[2], footer[3]]);
                self.checksum == expected
            }
            WrapperFormat::Gzip => {
                let expected_crc = u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]);
                let expected_size =
                    u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]);
                self.checksum == expected_crc && (self.total_output as u32) == expected_size
            }
            WrapperFormat::Raw => unreachable!(),
        };

        self.footer_checksum = Some(match self.wrapper {
            WrapperFormat::Zlib => u32::from_be_bytes([footer[0], footer[1], footer[2], footer[3]]),
            _ => u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]),
        });
        if !self.verify_footer {
            self.state = StreamState::Done;
            return Ok(());
        }
        if self.checksum_policy == ChecksumPolicy::Ignore {
            let size_ok = self.wrapper != WrapperFormat::Gzip
                || (self.total_output as u32)
                    == u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]);
            if !size_ok {
                return Err(DecompressionError::ChecksumMismatch.into());
            }
            self.state = StreamState::Done;
            return Ok(());
        }
        self.checksum_matched = Some(matched);
        if !matched && self.checksum_policy == ChecksumPolicy::Verify {
            return Err(DecompressionError::ChecksumMismatch.into());
        }

        self.state = StreamState::Done;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// std integration: Read + BufRead
// ---------------------------------------------------------------------------

#[cfg(feature = "std")]
impl<R: std::io::BufRead> std::io::BufRead for StreamDecompressor<BufReadSource<R>> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.peek().is_empty() && !self.is_done() {
            self.fill().map_err(|e| match e {
                StreamError::Source(e) => e,
                StreamError::Decompress(e) => {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e)
                }
            })?;
        }
        Ok(self.peek())
    }

    fn consume(&mut self, amt: usize) {
        self.advance(amt);
    }
}

#[cfg(feature = "std")]
impl<R: std::io::BufRead> std::io::Read for StreamDecompressor<BufReadSource<R>> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let available = std::io::BufRead::fill_buf(self)?;
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        std::io::BufRead::consume(self, n);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(all(test, not(miri), not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    pub(super) fn stream_decompress_all<S: InputSource>(
        dec: &mut StreamDecompressor<S>,
    ) -> Result<Vec<u8>, StreamError<S::Error>>
    where
        S::Error: core::fmt::Debug,
    {
        let mut output = Vec::new();
        while !dec.is_done() {
            dec.fill()?;
            let data = dec.peek();
            output.extend_from_slice(data);
            let n = data.len();
            dec.advance(n);
        }
        Ok(output)
    }

    #[test]
    fn test_stream_deflate_basic() {
        let data = b"Hello, World! Hello, World! Hello, World!";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], 64 * 1024);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(&output, data);
    }

    #[test]
    fn test_stream_zlib_basic() {
        let data = b"Hello, World! Hello, World! Hello, World!";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.zlib_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.zlib_compress(data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::zlib(&compressed[..csize], 64 * 1024);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(&output, data);
    }

    #[test]
    fn test_stream_gzip_basic() {
        let data = b"Hello, World! Hello, World! Hello, World!";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.gzip_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.gzip_compress(data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::gzip(&compressed[..csize], 64 * 1024);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(&output, data);
    }

    #[test]
    fn test_stream_all_levels_deflate() {
        let data: Vec<u8> = (0..=255).cycle().take(10_000).collect();
        for level in 0..=12 {
            let mut c =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let bound = c.deflate_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c.deflate_compress(&data, &mut compressed).unwrap();

            let mut dec = StreamDecompressor::deflate(&compressed[..csize], 64 * 1024);
            let output = stream_decompress_all(&mut dec).unwrap();
            assert_eq!(output, data, "deflate level {level}");
        }
    }

    #[test]
    fn test_stream_all_formats_all_levels() {
        let data: Vec<u8> = (0..=255).cycle().take(50_000).collect();
        for level in 0..=12 {
            let mut c =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());

            // DEFLATE
            {
                let bound = c.deflate_compress_bound(data.len());
                let mut compressed = vec![0u8; bound];
                let csize = c.deflate_compress(&data, &mut compressed).unwrap();
                let mut dec = StreamDecompressor::deflate(&compressed[..csize], 64 * 1024);
                let output = stream_decompress_all(&mut dec).unwrap();
                assert_eq!(output, data, "streaming deflate level {level}");
            }

            // zlib
            {
                let bound = c.zlib_compress_bound(data.len());
                let mut compressed = vec![0u8; bound];
                let csize = c.zlib_compress(&data, &mut compressed).unwrap();
                let mut dec = StreamDecompressor::zlib(&compressed[..csize], 64 * 1024);
                let output = stream_decompress_all(&mut dec).unwrap();
                assert_eq!(output, data, "streaming zlib level {level}");
            }

            // gzip
            {
                let bound = c.gzip_compress_bound(data.len());
                let mut compressed = vec![0u8; bound];
                let csize = c.gzip_compress(&data, &mut compressed).unwrap();
                let mut dec = StreamDecompressor::gzip(&compressed[..csize], 64 * 1024);
                let output = stream_decompress_all(&mut dec).unwrap();
                assert_eq!(output, data, "streaming gzip level {level}");
            }
        }
    }

    #[test]
    fn test_stream_small_capacity() {
        let data: Vec<u8> = (0..=255).cycle().take(10_000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(&data, &mut compressed).unwrap();

        // Small capacity to exercise compaction and re-entry
        let mut dec = StreamDecompressor::deflate(&compressed[..csize], 512);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output, data);
    }

    #[test]
    fn test_stream_parity_with_whole_buffer() {
        let data: Vec<u8> = (0..=255).cycle().take(100_000).collect();
        for level in [1, 6, 12] {
            let mut c =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let bound = c.deflate_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c.deflate_compress(&data, &mut compressed).unwrap();

            let mut d = Decompressor::new();
            let mut wb_output = vec![0u8; data.len()];
            let wb_size = d
                .deflate_decompress(&compressed[..csize], &mut wb_output, enough::Unstoppable)
                .unwrap()
                .output_written;

            let mut dec = StreamDecompressor::deflate(&compressed[..csize], 4096);
            let stream_output = stream_decompress_all(&mut dec).unwrap();

            assert_eq!(wb_size, stream_output.len(), "level {level}: size mismatch");
            assert_eq!(
                &wb_output[..wb_size],
                &stream_output,
                "level {level}: content mismatch"
            );
        }
    }

    #[test]
    fn test_stream_empty() {
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(1).unwrap());
        let bound = c.deflate_compress_bound(0);
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(&[], &mut compressed).unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], 1024);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn test_stream_all_zeros() {
        let data = vec![0u8; 100_000];
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(&data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], 8192);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output.len(), data.len());
        assert_eq!(output, data);
    }

    /// Custom InputSource that yields at most `chunk_size` bytes per fill_buf call.
    struct ChunkedSource<'a> {
        data: &'a [u8],
        chunk_size: usize,
    }

    impl InputSource for ChunkedSource<'_> {
        type Error = core::convert::Infallible;

        fn fill_buf(&mut self) -> Result<&[u8], core::convert::Infallible> {
            let n = self.data.len().min(self.chunk_size);
            Ok(&self.data[..n])
        }

        fn consume(&mut self, n: usize) {
            self.data = &self.data[n..];
        }
    }

    #[test]
    fn test_stream_chunk_stress_1byte() {
        // 1-byte-at-a-time input source — exercises staging buffer refill heavily
        let data: Vec<u8> = (0..=255).cycle().take(5_000).collect();
        for level in [1, 6, 12] {
            let mut c =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());

            for format in ["deflate", "zlib", "gzip"] {
                let (compressed, csize) = match format {
                    "deflate" => {
                        let bound = c.deflate_compress_bound(data.len());
                        let mut buf = vec![0u8; bound];
                        let n = c.deflate_compress(&data, &mut buf).unwrap();
                        (buf, n)
                    }
                    "zlib" => {
                        let bound = c.zlib_compress_bound(data.len());
                        let mut buf = vec![0u8; bound];
                        let n = c.zlib_compress(&data, &mut buf).unwrap();
                        (buf, n)
                    }
                    "gzip" => {
                        let bound = c.gzip_compress_bound(data.len());
                        let mut buf = vec![0u8; bound];
                        let n = c.gzip_compress(&data, &mut buf).unwrap();
                        (buf, n)
                    }
                    _ => unreachable!(),
                };

                let source = ChunkedSource {
                    data: &compressed[..csize],
                    chunk_size: 1,
                };
                let mut dec = match format {
                    "deflate" => StreamDecompressor::deflate(source, 1024),
                    "zlib" => StreamDecompressor::zlib(source, 1024),
                    "gzip" => StreamDecompressor::gzip(source, 1024),
                    _ => unreachable!(),
                };
                let output = stream_decompress_all(&mut dec).unwrap();
                assert_eq!(output, data, "{format} L{level} 1-byte chunks");
            }
        }
    }

    #[test]
    fn test_stream_chunk_stress_64byte() {
        // 64-byte chunks — typical small BufRead buffer
        let data: Vec<u8> = (0..=255).cycle().take(50_000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.gzip_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.gzip_compress(&data, &mut compressed).unwrap();

        let source = ChunkedSource {
            data: &compressed[..csize],
            chunk_size: 64,
        };
        let mut dec = StreamDecompressor::gzip(source, 4096);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output, data);
    }

    /// The streaming decode loop has an x86-64-v3 build chosen at runtime;
    /// disable tokens in every combination so the plain build is exercised
    /// too, at capacities that hit the fastloop, the slow path and pending
    /// literals/matches.
    #[test]
    #[cfg(feature = "simd")]
    fn stream_all_dispatch_tiers() {
        use archmage::testing::{CompileTimePolicy, for_each_token_permutation};

        let mut data = Vec::new();
        let mut x = 0x1234_5678u32;
        for i in 0..300_000usize {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            data.push(match (i / 4096) % 3 {
                0 => (i % 251) as u8,
                1 => (i / 64) as u8,
                _ => x as u8,
            });
        }
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let mut z = vec![0u8; c.zlib_compress_bound(data.len())];
        let n = c.zlib_compress(&data, &mut z).unwrap();
        let z = &z[..n];

        let report = for_each_token_permutation(CompileTimePolicy::Warn, |perm| {
            for capacity in [1, 7, 300, 4096, 1 << 18] {
                let mut d = StreamDecompressor::zlib(z, capacity);
                let out = stream_decompress_all(&mut d).unwrap();
                assert!(out == data, "capacity {capacity}, tier: {perm}");
            }
        });
        eprintln!("streaming permutation test: {report}");
    }

    #[test]
    fn test_stream_scanline() {
        // Simulates PNG scanline-at-a-time decompression:
        // fill until we have row_stride bytes, process, advance, repeat.
        let row_width = 640;
        let row_stride = 1 + row_width; // filter byte + pixel data
        let height = 100;
        let data: Vec<u8> = (0..=255).cycle().take(row_stride * height).collect();

        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.zlib_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.zlib_compress(&data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::zlib(&compressed[..csize], 2 * row_stride);
        let mut output = Vec::new();

        for _row in 0..height {
            while dec.peek().len() < row_stride {
                dec.fill().unwrap();
            }
            let row_data = &dec.peek()[..row_stride];
            output.extend_from_slice(row_data);
            dec.advance(row_stride);
        }

        assert_eq!(output, data);
    }

    #[test]
    fn test_stream_1mb_mixed() {
        // Exercises multi-block decompression with pseudo-random data that
        // triggers buffer-full compaction in the generic loop.
        let size = 1_000_000;
        let mut data = Vec::with_capacity(size);
        let mut state: u32 = 0xDEAD_BEEF;
        let mut i = 0;
        while i < size {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let byte = (state >> 16) as u8;
            if i % 256 == 0 && i + 32 <= size {
                data.extend(core::iter::repeat_n(byte, 32));
                i += 32;
            } else {
                data.push(byte);
                i += 1;
            }
        }
        data.truncate(size);

        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(&data, &mut compressed).unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], 64 * 1024);
        let mut output = Vec::new();
        while !dec.is_done() {
            dec.fill().unwrap();
            let chunk = dec.peek();
            output.extend_from_slice(chunk);
            let n = chunk.len();
            dec.advance(n);
        }
        assert_eq!(output.len(), data.len());
        assert_eq!(output, data);
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_stream_bufreader() {
        let data: Vec<u8> = (0..=255).cycle().take(50_000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.gzip_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.gzip_compress(&data, &mut compressed).unwrap();

        let cursor = std::io::Cursor::new(&compressed[..csize]);
        let reader = std::io::BufReader::new(cursor);
        let mut dec = StreamDecompressor::gzip(BufReadSource(reader), 64 * 1024);

        let mut output = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut output).unwrap();
        assert_eq!(output, data);
    }

    // -----------------------------------------------------------------------
    // skip_checksum tests (streaming)
    // -----------------------------------------------------------------------

    /// Corrupt Adler-32 in valid zlib stream: strict mode fails, skip mode succeeds.
    #[test]
    fn stream_zlib_skip_checksum_corrupt_adler() {
        let data: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.zlib_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.zlib_compress(&data, &mut compressed).unwrap();

        // Corrupt Adler-32 footer
        compressed[csize - 1] ^= 0xFF;

        // Strict: should fail
        let mut dec = StreamDecompressor::zlib(&compressed[..csize], 64 * 1024);
        let err = stream_decompress_all(&mut dec).unwrap_err();
        assert!(
            matches!(
                err,
                StreamError::Decompress(DecompressionError::ChecksumMismatch)
            ),
            "expected ChecksumMismatch, got: {err:?}"
        );

        // Skip: should succeed with checksum_matched = Some(false)
        let mut dec =
            StreamDecompressor::zlib(&compressed[..csize], 64 * 1024).with_skip_checksum(true);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output.len(), data.len());
        assert_eq!(output, data);
        assert_eq!(dec.checksum_matched(), Some(false));
    }

    /// Corrupt CRC32 in valid gzip stream: strict mode fails, skip mode succeeds.
    #[test]
    fn stream_gzip_skip_checksum_corrupt_crc() {
        let data: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.gzip_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.gzip_compress(&data, &mut compressed).unwrap();

        // Corrupt CRC32
        compressed[csize - 8] ^= 0xFF;

        // Strict: should fail
        let mut dec = StreamDecompressor::gzip(&compressed[..csize], 64 * 1024);
        let err = stream_decompress_all(&mut dec).unwrap_err();
        assert!(
            matches!(
                err,
                StreamError::Decompress(DecompressionError::ChecksumMismatch)
            ),
            "expected ChecksumMismatch, got: {err:?}"
        );

        // Skip: should succeed
        let mut dec =
            StreamDecompressor::gzip(&compressed[..csize], 64 * 1024).with_skip_checksum(true);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output.len(), data.len());
        assert_eq!(output, data);
        assert_eq!(dec.checksum_matched(), Some(false));
    }

    /// ignore_checksum: corrupt Adler-32 / CRC-32 footers decode without
    /// error and checksum_matched() stays None; gzip's length field is still
    /// checked; the setting survives reset().
    #[test]
    fn stream_ignore_checksum() {
        let data: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let mut z = vec![0u8; c.zlib_compress_bound(data.len())];
        let zn = c.zlib_compress(&data, &mut z).unwrap();
        let mut g = vec![0u8; c.gzip_compress_bound(data.len())];
        let gn = c.gzip_compress(&data, &mut g).unwrap();
        let (mut z, mut g) = (z[..zn].to_vec(), g[..gn].to_vec());

        // Valid streams.
        let mut d =
            StreamDecompressor::zlib(z.as_slice(), 1024).with_checksum(ChecksumPolicy::Ignore);
        assert_eq!(stream_decompress_all(&mut d).unwrap(), data);
        assert_eq!(d.checksum_matched(), None);

        // Corrupt checksums decode without error.
        z[zn - 1] ^= 0xFF;
        g[gn - 8] ^= 0xFF;
        let mut d =
            StreamDecompressor::zlib(z.as_slice(), 1024).with_checksum(ChecksumPolicy::Ignore);
        assert_eq!(stream_decompress_all(&mut d).unwrap(), data);
        assert_eq!(d.checksum_matched(), None);
        d.reset(z.as_slice());
        assert_eq!(stream_decompress_all(&mut d).unwrap(), data, "after reset");
        let mut d =
            StreamDecompressor::gzip(g.as_slice(), 1024).with_checksum(ChecksumPolicy::Ignore);
        assert_eq!(stream_decompress_all(&mut d).unwrap(), data);
        assert_eq!(d.checksum_matched(), None);

        // A wrong gzip length is still an error.
        g[gn - 4] ^= 0x01;
        let mut d =
            StreamDecompressor::gzip(g.as_slice(), 1024).with_checksum(ChecksumPolicy::Ignore);
        assert!(matches!(
            stream_decompress_all(&mut d),
            Err(StreamError::Decompress(
                DecompressionError::ChecksumMismatch
            ))
        ));
    }

    /// Valid zlib stream with skip_checksum: checksum_matched() == Some(true).
    #[test]
    fn stream_zlib_skip_checksum_valid_reports_true() {
        let data = b"hello stream skip_checksum test";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.zlib_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.zlib_compress(data, &mut compressed).unwrap();

        let mut dec =
            StreamDecompressor::zlib(&compressed[..csize], 64 * 1024).with_skip_checksum(true);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(&output, data);
        assert_eq!(dec.checksum_matched(), Some(true));
    }

    /// checksum_matched is None for raw DEFLATE streams (no wrapper checksum).
    #[test]
    fn stream_deflate_checksum_matched_is_none() {
        let data = b"raw deflate stream test";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let bound = c.deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c.deflate_compress(data, &mut compressed).unwrap();

        let mut dec =
            StreamDecompressor::deflate(&compressed[..csize], 64 * 1024).with_skip_checksum(true);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(&output, data);
        assert_eq!(dec.checksum_matched(), None);
    }

    #[test]
    fn stream_stall_detection_triggers_on_empty_blocks() {
        // Craft a DEFLATE stream with many empty static Huffman blocks.
        // Each empty static block is 10 bits: BFINAL(1) + BTYPE=01(2) + EOB(7).
        //
        // Non-final empty block: bits = 0b0000000_01_0 (LSB first in each field)
        //   BFINAL=0, BTYPE=0b01, EOB=0b0000000 → 10-bit value 0x002
        // Final empty block:
        //   BFINAL=1, BTYPE=0b01, EOB=0b0000000 → 10-bit value 0x003
        //
        // We need MAX_BLOCKS_WITHOUT_OUTPUT + 2 blocks to trigger the error
        // (the counter must exceed the limit, so we need limit+1 empty blocks,
        // plus one more to be safe).
        let num_empty = MAX_BLOCKS_WITHOUT_OUTPUT as usize + 2;

        // Pack bits LSB-first into bytes
        let mut bits: u64 = 0;
        let mut bitcount: u32 = 0;
        let mut bytes = Vec::new();

        for i in 0..num_empty {
            let is_final = i == num_empty - 1;
            // BFINAL (1 bit) + BTYPE=01 (2 bits) + EOB=0000000 (7 bits) = 10 bits
            // Non-final: 0b0000000010 = 0x002, final: 0b0000000011 = 0x003
            let block_bits: u64 = if is_final { 0x003 } else { 0x002 };
            bits |= block_bits << bitcount;
            bitcount += 10;

            while bitcount >= 8 {
                bytes.push((bits & 0xFF) as u8);
                bits >>= 8;
                bitcount -= 8;
            }
        }
        // Flush remaining bits
        if bitcount > 0 {
            bytes.push((bits & 0xFF) as u8);
        }

        let mut dec = StreamDecompressor::deflate(bytes.as_slice(), DEFAULT_CAPACITY);
        let err = stream_decompress_all(&mut dec).unwrap_err();
        match err {
            StreamError::Decompress(DecompressionError::StallLimitExceeded) => {}
            other => panic!("expected StallLimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn stream_stall_counter_resets_on_output() {
        // A stream that has some empty blocks, then a block with output, then
        // more empty blocks. The counter should reset on the output block,
        // so the total empty blocks can exceed the limit if they're not
        // consecutive.
        let mut bits: u64 = 0;
        let mut bitcount: u32 = 0;
        let mut bytes = Vec::new();

        let flush = |bits: &mut u64, bitcount: &mut u32, bytes: &mut Vec<u8>| {
            while *bitcount >= 8 {
                bytes.push((*bits & 0xFF) as u8);
                *bits >>= 8;
                *bitcount -= 8;
            }
        };

        // Emit some empty blocks (well under limit)
        let half_limit = MAX_BLOCKS_WITHOUT_OUTPUT as usize / 2;
        for _ in 0..half_limit {
            // Non-final empty static block: 0b0000000010 = 0x002
            bits |= 0x002u64 << bitcount;
            bitcount += 10;
            flush(&mut bits, &mut bitcount, &mut bytes);
        }

        // Emit a non-final static block with one literal byte (ASCII 'X' = 0x58)
        // BFINAL=0, BTYPE=01, then literal 0x58.
        // In static Huffman, literals 0-143 use 8-bit codes starting from
        // 0b00110000 (48). Literal 0x58 (88) -> code = 48 + 88 = 136 = 0b10001000.
        // DEFLATE codes are stored MSB-first within the bit field, but the bits
        // themselves are packed LSB-first into bytes. So we need to reverse the
        // 8-bit code: 0b10001000 reversed = 0b00010001 = 0x11.
        // Then EOB (256) = 7-bit code 0b0000000 reversed = 0b0000000.
        // BFINAL=0 + BTYPE=01 = 3 bits = 0x02
        bits |= 0x02u64 << bitcount;
        bitcount += 3;
        flush(&mut bits, &mut bitcount, &mut bytes);
        // Literal 0x58: static code reversed = 0x11
        bits |= 0x11u64 << bitcount;
        bitcount += 8;
        flush(&mut bits, &mut bitcount, &mut bytes);
        // EOB: 7-bit code 0x00
        bitcount += 7;
        flush(&mut bits, &mut bitcount, &mut bytes);

        // Emit more empty blocks (well under limit)
        for _ in 0..half_limit {
            // Non-final empty static block: 0x002
            bits |= 0x002u64 << bitcount;
            bitcount += 10;
            flush(&mut bits, &mut bitcount, &mut bytes);
        }

        // Final empty block: 0x003
        bits |= 0x003u64 << bitcount;
        bitcount += 10;
        flush(&mut bits, &mut bitcount, &mut bytes);

        if bitcount > 0 {
            bytes.push((bits & 0xFF) as u8);
        }

        // Total empty blocks = half_limit * 2 + 1 > MAX_BLOCKS_WITHOUT_OUTPUT
        // But no consecutive run exceeds the limit, so this should succeed.
        let mut dec = StreamDecompressor::deflate(bytes.as_slice(), DEFAULT_CAPACITY);
        let result = stream_decompress_all(&mut dec);
        match result {
            Ok(output) => {
                // Should contain exactly one byte from the non-empty block
                assert_eq!(output.len(), 1, "expected 1 byte of output");
            }
            Err(e) => panic!("should not stall with reset counter, got {e:?}"),
        }
    }

    /// Build a fixed-Huffman DEFLATE stream where the very first symbol is a
    /// length=258, distance=1 back-reference, followed by end-of-block.
    ///
    /// This is the malicious input for the H1 security regression: at the
    /// start of the stream there is no real lookback, so a back-reference of
    /// distance 1 must be rejected. A buggy decoder reads from the implicit
    /// zero-fill at the start of its lookback buffer and emits 258 zeros.
    fn craft_first_symbol_bad_backref() -> Vec<u8> {
        // DEFLATE bitstream order: bits packed LSB-first into bytes.
        // Huffman codes are listed MSB-first in the RFC, so they are
        // bit-reversed before insertion. Non-Huffman fields (block header,
        // length/distance extra bits) are written LSB-first directly.
        let mut bits: u64 = 0;
        let mut bitcount: u32 = 0;
        let mut bytes: Vec<u8> = Vec::new();

        let push_huffman =
            |bits: &mut u64, bitcount: &mut u32, bytes: &mut Vec<u8>, code: u32, len: u32| {
                // Reverse the `len` low bits of `code` (RFC 1951 sec 3.1.1).
                let mut rev: u64 = 0;
                for i in 0..len {
                    if (code >> i) & 1 != 0 {
                        rev |= 1 << (len - 1 - i);
                    }
                }
                *bits |= rev << *bitcount;
                *bitcount += len;
                while *bitcount >= 8 {
                    bytes.push((*bits & 0xFF) as u8);
                    *bits >>= 8;
                    *bitcount -= 8;
                }
            };

        let push_lsb =
            |bits: &mut u64, bitcount: &mut u32, bytes: &mut Vec<u8>, value: u64, len: u32| {
                *bits |= value << *bitcount;
                *bitcount += len;
                while *bitcount >= 8 {
                    bytes.push((*bits & 0xFF) as u8);
                    *bits >>= 8;
                    *bitcount -= 8;
                }
            };

        // Block header: BFINAL=1, BTYPE=01 (fixed Huffman). 3 bits LSB-first.
        push_lsb(&mut bits, &mut bitcount, &mut bytes, 0b011, 3);

        // Symbol 1: length-258 (literal/length code 285).
        // Fixed Huffman: 280..=287 use 8-bit codes 0b11000000..=0b11000111.
        // Code for 285 = 0b11000101.
        push_huffman(&mut bits, &mut bitcount, &mut bytes, 0b1100_0101, 8);
        // No extra bits for length 258.

        // Distance code 0 (= distance 1). Fixed: 5-bit codes 0..=29.
        push_huffman(&mut bits, &mut bitcount, &mut bytes, 0b00000, 5);
        // No extra bits for distance 1.

        // End-of-block: literal/length code 256.
        // Fixed Huffman: 256..=279 use 7-bit codes starting at 0b0000000.
        push_huffman(&mut bits, &mut bitcount, &mut bytes, 0b000_0000, 7);

        // Pad final byte if needed.
        if bitcount > 0 {
            bytes.push((bits & 0xFF) as u8);
        }
        bytes
    }

    #[test]
    fn stream_first_symbol_backref_into_lookback_is_rejected() {
        // H1 security regression: the streaming decompressor must not accept
        // a back-reference whose distance points into the lookback area
        // before any real output has been produced.
        let bad = craft_first_symbol_bad_backref();

        // Differential check: the whole-buffer decompressor correctly rejects
        // this stream. The streaming decompressor must do the same.
        let mut whole = crate::decompress::Decompressor::new();
        let mut whole_out = vec![0u8; 1024];
        let whole_result = whole.deflate_decompress(&bad, &mut whole_out, enough::Unstoppable);
        assert!(
            whole_result.is_err(),
            "whole-buffer decompressor must reject distance-into-implicit-lookback"
        );

        // The streaming decompressor must match the whole-buffer behavior.
        let mut dec = StreamDecompressor::deflate(bad.as_slice(), DEFAULT_CAPACITY);
        let stream_result = stream_decompress_all(&mut dec);
        match stream_result {
            Err(StreamError::Decompress(DecompressionError::BadData)) => {}
            Err(other) => panic!("streaming: expected DecompressionError::BadData, got {other:?}"),
            Ok(output) => panic!(
                "streaming accepted malicious stream and emitted {} bytes (likely zeros from implicit lookback)",
                output.len()
            ),
        }
    }

    #[test]
    fn stream_first_symbol_backref_with_small_capacity_is_rejected() {
        // Same regression check but exercising the generic (non-fastloop)
        // decode path by forcing a small output capacity. Both paths must
        // gate on real produced bytes, not raw `write_pos`.
        let bad = craft_first_symbol_bad_backref();
        let mut dec = StreamDecompressor::deflate(bad.as_slice(), 16);
        let result = stream_decompress_all(&mut dec);
        match result {
            Err(StreamError::Decompress(DecompressionError::BadData)) => {}
            other => panic!(
                "expected DecompressionError::BadData on tiny-capacity stream, got {other:?}"
            ),
        }
    }

    /// A buffer that fills exactly is grown only when a symbol needs the
    /// room: decode at capacities around the output size, with callers that
    /// drain everything and callers that take fixed-size rows (a partial row
    /// left in the buffer must still get more bytes).
    #[test]
    fn stream_exact_capacity_and_rows() {
        let data: Vec<u8> = (0..12_345u32)
            .map(|i| (i * 7 % 251) as u8 ^ (i / 300) as u8)
            .collect();
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let mut z = vec![0u8; c.zlib_compress_bound(data.len())];
        let n = c.zlib_compress(&data, &mut z).unwrap();
        let z = &z[..n];
        let len = data.len();
        for capacity in [1, 7, 64, len - 1, len, len + 1, 2 * len] {
            let mut d = StreamDecompressor::zlib(z, capacity);
            assert_eq!(
                stream_decompress_all(&mut d).unwrap(),
                data,
                "drain, cap {capacity}"
            );
            for row in [1usize, 97, 1000] {
                let mut d = StreamDecompressor::zlib(z, capacity.max(row));
                let mut out = Vec::new();
                loop {
                    while d.peek().len() < row && !d.is_done() {
                        d.fill().unwrap();
                    }
                    let take = d.peek().len().min(row);
                    if take == 0 {
                        break;
                    }
                    out.extend_from_slice(&d.peek()[..take]);
                    d.advance(take);
                }
                assert_eq!(out, data, "rows of {row}, cap {capacity}");
            }
        }
    }

    /// `reset` keeps the previous stream's decode tables (they are rebuilt
    /// before use), so a reused decoder must decode, and fail, exactly like a
    /// fresh one: dynamic and static blocks, truncations and corruptions,
    /// after streams that loaded different tables.
    #[test]
    fn stream_reset_matches_fresh_decoder() {
        let mut x = 0x9E37_79B9u32;
        let mut streams: Vec<Vec<u8>> = Vec::new();
        for (len, level) in [
            (0usize, 6),
            (10, 1),
            (300, 12),
            (5000, 6),
            (70_000, 9),
            (200, 0),
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    if (i / 700) % 2 == 0 {
                        (i % 13) as u8
                    } else {
                        x as u8
                    }
                })
                .collect();
            let mut c =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let mut z = vec![0u8; c.deflate_compress_bound(data.len())];
            let n = c.deflate_compress(&data, &mut z).unwrap();
            z.truncate(n);
            streams.push(z);
        }
        // Malformed variants: truncated, and with flipped bits.
        let n = streams.len();
        for k in 0..n {
            let z = streams[k].clone();
            if z.len() > 4 {
                streams.push(z[..z.len() / 2].to_vec());
                let mut flipped = z.clone();
                for i in (1..flipped.len()).step_by(7) {
                    flipped[i] ^= 0x10;
                }
                streams.push(flipped);
            }
        }
        let run = |d: &mut StreamDecompressor<&[u8]>| -> Result<Vec<u8>, String> {
            stream_decompress_all(d).map_err(|e| format!("{e:?}"))
        };
        for capacity in [64, DEFAULT_CAPACITY] {
            for a in &streams {
                for b in &streams {
                    let fresh = run(&mut StreamDecompressor::deflate(b.as_slice(), capacity));
                    let mut d = StreamDecompressor::deflate(a.as_slice(), capacity);
                    let _ = run(&mut d);
                    d.reset(b.as_slice());
                    assert_eq!(run(&mut d), fresh, "capacity {capacity}");
                }
            }
        }
    }

    #[test]
    fn stream_first_symbol_backref_after_reset_is_rejected() {
        // After `reset` the output buffer still holds the previous stream's
        // bytes (it is no longer zero-filled), at every capacity. A back-ref
        // as the new stream's first symbol must not read them.
        let bad = craft_first_symbol_bad_backref();
        // A valid stored block of 40 KiB of 0xAB fills (and, at small
        // capacities, grows and compacts) the buffer first.
        let payload = vec![0xABu8; 40 * 1024];
        let mut good = vec![0x00u8];
        for chunk in payload.chunks(0xFFFF) {
            let n = chunk.len() as u16;
            good.extend_from_slice(&n.to_le_bytes());
            good.extend_from_slice(&(!n).to_le_bytes());
            good.extend_from_slice(chunk);
        }
        good[0] = 0x01; // BFINAL stored block (single chunk)
        for capacity in [16, 4096, DEFAULT_CAPACITY] {
            let mut dec = StreamDecompressor::deflate(good.as_slice(), capacity);
            assert_eq!(stream_decompress_all(&mut dec).unwrap(), payload);
            dec.reset(bad.as_slice());
            match stream_decompress_all(&mut dec) {
                Err(StreamError::Decompress(DecompressionError::BadData)) => {}
                other => panic!("capacity {capacity}: expected BadData after reset, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_stream_gzip_header_over_32k() {
        let payload = b"hello after a >32 KiB RFC 1952 gzip header!";
        let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(6).unwrap());
        let mut raw_gz = vec![0u8; c.gzip_compress_bound(payload.len())];
        let gz_len = c.gzip_compress(payload, &mut raw_gz).unwrap();
        raw_gz.truncate(gz_len);

        // Build a valid gzip stream with >32 KiB FEXTRA + >32 KiB FNAME + >32 KiB FCOMMENT + FHCRC.
        let mut gz = Vec::new();
        gz.extend_from_slice(&[
            GZIP_ID1,
            GZIP_ID2,
            GZIP_CM_DEFLATE,
            GZIP_FEXTRA | GZIP_FNAME | GZIP_FCOMMENT | GZIP_FHCRC,
            0,
            0,
            0,
            0, // MTIME
            0, // XFL
            3, // OS
        ]);
        let xlen: u16 = 45_000;
        gz.extend_from_slice(&xlen.to_le_bytes());
        gz.extend(core::iter::repeat_n(0x42u8, xlen as usize));
        gz.extend(core::iter::repeat_n(b'f', 40_000));
        gz.push(0); // FNAME NUL
        gz.extend(core::iter::repeat_n(b'c', 40_000));
        gz.push(0); // FCOMMENT NUL
        gz.extend_from_slice(&[0x12, 0x34]); // FHCRC
        gz.extend_from_slice(&raw_gz[10..]);

        // One-shot baseline succeeds.
        let mut one_shot = vec![0u8; payload.len()];
        let outcome = Decompressor::new()
            .gzip_decompress(&gz, &mut one_shot, enough::Unstoppable)
            .unwrap();
        assert_eq!(outcome.output_written, payload.len());
        assert_eq!(&one_shot, payload);

        // Streaming succeeds both from a whole slice and from 1-byte chunks.
        let mut dec = StreamDecompressor::gzip(gz.as_slice(), 1024);
        assert_eq!(stream_decompress_all(&mut dec).unwrap(), payload);
        assert_eq!(dec.input_consumed(), gz.len() as u64);

        let src = ChunkedSource {
            data: &gz,
            chunk_size: 137,
        };
        let mut dec = StreamDecompressor::gzip(src, 1024);
        assert_eq!(stream_decompress_all(&mut dec).unwrap(), payload);
        assert_eq!(dec.input_consumed(), gz.len() as u64);

        // Truncated inside >32 KiB FEXTRA or FNAME must still return InvalidHeader.
        let trunc_extra = &gz[..10 + 2 + 40_000];
        let mut dec = StreamDecompressor::gzip(trunc_extra, 1024);
        assert!(matches!(
            stream_decompress_all(&mut dec),
            Err(StreamError::Decompress(DecompressionError::InvalidHeader))
        ));

        let trunc_fname = &gz[..10 + 2 + xlen as usize + 35_000];
        let mut dec = StreamDecompressor::gzip(trunc_fname, 1024);
        assert!(matches!(
            stream_decompress_all(&mut dec),
            Err(StreamError::Decompress(DecompressionError::InvalidHeader))
        ));
    }

    #[test]
    fn test_stream_gzip_large_header_respects_stop() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct CancelAfter(AtomicUsize);
        impl enough::Stop for CancelAfter {
            fn check(&self) -> Result<(), enough::StopReason> {
                match self.0.load(Ordering::Relaxed) {
                    0 => Err(enough::StopReason::Cancelled),
                    n => {
                        self.0.store(n - 1, Ordering::Relaxed);
                        Ok(())
                    }
                }
            }
        }

        // 128 KiB FNAME without NUL: must cancel promptly instead of scanning all.
        let mut gz = vec![
            GZIP_ID1,
            GZIP_ID2,
            GZIP_CM_DEFLATE,
            GZIP_FNAME,
            0,
            0,
            0,
            0,
            0,
            3,
        ];
        gz.extend(core::iter::repeat_n(b'a', 128 * 1024));
        let mut dec = StreamDecompressor::gzip(gz.as_slice(), 1024);
        let stop = CancelAfter(AtomicUsize::new(3));
        let pulse = how_far::StopOnly::new(stop);
        let err = dec.fill_with_pulse(&pulse).unwrap_err();
        assert!(matches!(
            err,
            StreamError::Decompress(DecompressionError::Stopped(enough::StopReason::Cancelled))
        ));
    }
}

/// Tests that require the crate's own `Compressor` (everything in `tests`
/// above decodes fixed bytes or libdeflater-compressed data and stays live
/// in decode-only builds).
#[cfg(all(test, feature = "compress", not(miri), not(target_arch = "wasm32")))]
mod compress_dependent_tests {
    use super::tests::stream_decompress_all;
    use super::*;
    use alloc::vec;

    #[test]
    fn stream_max_output_size_allows_within_limit() {
        let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
        let mut c = crate::Compressor::new(crate::CompressionLevel::fastest());
        let bound = crate::Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], DEFAULT_CAPACITY)
            .with_max_output_size(Some(1000));
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output.len(), 1000);
        assert_eq!(output, data);
    }

    #[test]
    fn stream_max_output_size_rejects_over_limit() {
        let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
        let mut c = crate::Compressor::new(crate::CompressionLevel::fastest());
        let bound = crate::Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], DEFAULT_CAPACITY)
            .with_max_output_size(Some(500));
        let err = stream_decompress_all(&mut dec).unwrap_err();
        match err {
            StreamError::Decompress(DecompressionError::OutputLimitExceeded) => {}
            other => panic!("expected OutputLimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn stream_max_output_size_none_is_unlimited() {
        let data: Vec<u8> = vec![0u8; 65536];
        let mut c = crate::Compressor::new(crate::CompressionLevel::fastest());
        let bound = crate::Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut dec = StreamDecompressor::deflate(&compressed[..csize], DEFAULT_CAPACITY);
        let output = stream_decompress_all(&mut dec).unwrap();
        assert_eq!(output.len(), 65536);
    }
}
