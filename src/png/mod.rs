//! PNG-specific DEFLATE helpers: independent strips for parallel encode and
//! decode.
//!
//! PNG's `iDOT` layout splits one zlib stream into strips of whole image
//! rows. Each strip is compressed without history from earlier strips, so
//! encoders can compress strips concurrently, decoders that understand
//! `iDOT` can inflate them concurrently with [`StripDecoder`], and the
//! concatenation stays one valid zlib stream that any serial decoder
//! (including [`Decompressor`](crate::Decompressor)) reads.
//!
//! With the `compress` feature, an encoder writes the [zlib header][strip-zlib-header],
//! each [compressed strip][strip-compress] in order, then the big-endian
//! Adler-32 of all filtered rows. Per-strip checksums join with
//! [`adler32_combine`](crate::adler32_combine), so each strip's checksum can
//! be computed alongside its compression. The caller owns buffering and
//! scheduling: a strip can be compressed as soon as its rows are filtered,
//! with one `StripCompressor` per worker on any thread pool, and its
//! compressed size can feed back into the filter choice for that strip.
//!
//! A parallel decoder opens each strip with
//! [`StripDecoder::first_strip`] or [`StripDecoder::continuation_strip`] and
//! checks how it ended: every strip but the last must end at a strip boundary,
//! and the last must reach the stream's final block and trailer. Then it joins
//! each strip's [`adler32()`](StripDecoder::adler32) with
//! [`adler32_combine`](crate::adler32_combine) and compares the result with
//! the last strip's [`trailer()`](StripDecoder::trailer). When those checks
//! pass, the strips decoded exactly as a serial decoder reads the stream.
//!
//! ```
//! # #[cfg(feature = "compress")]
//! # {
//! use zenflate::png::{StripCompressor, StripKind};
//! use zenflate::{Adler32Hasher, CompressionLevel, Decompressor, Unstoppable, adler32_combine};
//!
//! let strips: [&[u8]; 2] = [&[1u8; 40_000], &[2u8; 40_000]];
//! let mut c = StripCompressor::new(CompressionLevel::png(4));
//! let mut z = c.zlib_header().to_vec();
//! let mut adler = Adler32Hasher::INITIAL;
//! for (k, strip) in strips.iter().enumerate() {
//!     let mut out = vec![0u8; StripCompressor::bound(strip.len())];
//!     let kind = StripKind::from_is_last(k + 1 == strips.len());
//!     let n = c.compress(strip, &mut out, kind, Unstoppable).unwrap();
//!     z.extend_from_slice(&out[..n]);
//!     adler = adler32_combine(adler, Adler32Hasher::hash(strip), strip.len());
//! }
//! z.extend_from_slice(&adler.to_be_bytes());
//!
//! let mut back = vec![0u8; 80_000];
//! Decompressor::new().zlib_decompress(&z, &mut back, Unstoppable).unwrap();
//! assert_eq!(back, strips.concat());
//! # }
//! ```
//!
//! Decoding the strips independently (each could run on its own thread):
//!
//! ```
//! use zenflate::png::StripDecoder;
//! use zenflate::{Adler32Hasher, adler32_combine};
//! # // Two independent stored strips, with a full-flush marker between them.
//! # let z = b"\x78\x01\x00\x03\x00\xfc\xffabc\x00\x00\x00\xff\xff\
//! #           \x01\x03\x00\xfc\xffdef\x08\x1e\x02\x56";
//! # let starts = [2, 15];
//! # let strips = [b"abc", b"def"];
//! // `starts[k]` is where strip k's DEFLATE data begins in `z` (PNG's iDOT
//! // chunk records it); the first strip also takes the 2-byte zlib header.
//! let mut adler = Adler32Hasher::INITIAL;
//! let mut trailer = None;
//! for k in 0..strips.len() {
//!     let begin = if k == 0 { 0 } else { starts[k] };
//!     let end = starts.get(k + 1).copied().unwrap_or(z.len());
//!     let mut d = if k == 0 {
//!         StripDecoder::first_strip(&z[begin..end])
//!     } else {
//!         StripDecoder::continuation_strip(&z[begin..end])
//!     };
//!     let mut rows = Vec::new();
//!     while !d.is_done() {
//!         let n = {
//!             let got = d.fill().unwrap();
//!             rows.extend_from_slice(got);
//!             got.len()
//!         };
//!         d.advance(n);
//!     }
//!     assert_eq!(rows, strips[k]);
//!     let last = k + 1 == strips.len();
//!     assert_eq!(d.ended_at_strip_boundary(), !last);
//!     adler = adler32_combine(adler, d.adler32(), rows.len());
//!     trailer = d.trailer();
//! }
//! assert_eq!(trailer, Some(adler));
//! ```

#![cfg_attr(
    feature = "compress",
    doc = r"

[strip-zlib-header]: self::StripCompressor::zlib_header
[strip-compress]: self::StripCompressor::compress
"
)]
#![cfg_attr(
    not(feature = "compress"),
    doc = r"

[strip-zlib-header]: https://docs.rs/zenflate/latest/zenflate/png/struct.StripCompressor.html#method.zlib_header
[strip-compress]: https://docs.rs/zenflate/latest/zenflate/png/struct.StripCompressor.html#method.compress
"
)]

use crate::decompress::streaming::{DEFAULT_CAPACITY, InputSource, StreamDecompressor};
use crate::error::StreamError;
#[cfg(feature = "compress")]
use crate::{Checkpoint, CheckpointAction, CompressionError, CompressionLevel, Compressor};

#[cfg(all(test, feature = "compress"))]
mod tests;

/// Whether a strip is followed by additional strips in the same zlib stream
/// or terminates the stream with a `BFINAL = 1` DEFLATE block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StripKind {
    /// Non-final strip: ends byte-aligned on a block boundary (`00 00 ff ff`
    /// sync-flush marker for compressed strips), ready to concatenate directly
    /// before the next strip.
    NonFinal,
    /// Final strip of the zlib stream: ends with a `BFINAL = 1` DEFLATE block.
    /// Append the 4-byte big-endian combined Adler-32 trailer afterwards.
    Final,
}

impl StripKind {
    /// Convert an `is_last` boolean (`true` → [`Final`](Self::Final),
    /// `false` → [`NonFinal`](Self::NonFinal)).
    #[must_use]
    pub const fn from_is_last(is_last: bool) -> Self {
        if is_last { Self::Final } else { Self::NonFinal }
    }

    /// Returns `true` for [`Final`](Self::Final) and `false` for
    /// [`NonFinal`](Self::NonFinal).
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Final)
    }
}

/// Uncompressed bytes immediately preceding a strip, used as an LZ77 lookback
/// dictionary (at most the trailing 32 KiB are read).
///
/// The history bytes are never emitted in the strip's compressed output or
/// included in its per-strip Adler-32 checksum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StripHistory<'a>(pub &'a [u8]);

impl<'a> StripHistory<'a> {
    /// Wrap the preceding uncompressed bytes as LZ77 strip history.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    /// Borrow the underlying history bytes.
    #[must_use]
    pub const fn as_bytes(self) -> &'a [u8] {
        self.0
    }
}

/// Compresses strips of one PNG zlib stream.
///
/// Each strip is raw DEFLATE with no zlib header or trailer and no hidden
/// state carried across strips. Output does not depend on how many strips this
/// compressor has already compressed, so strips can be spread over several
/// `StripCompressor`s (one per worker) and still produce the same bytes.
#[cfg(feature = "compress")]
#[derive(Clone, Debug)]
pub struct StripCompressor {
    inner: Compressor,
    header: [u8; 2],
    history_scratch: alloc::vec::Vec<u8>,
}

#[cfg(feature = "compress")]
impl StripCompressor {
    /// A strip compressor at `level` (any level, including full-optimal).
    #[must_use]
    pub fn new(level: CompressionLevel) -> Self {
        Self {
            inner: Compressor::new(level),
            header: crate::compress::zlib_header(level),
            history_scratch: alloc::vec::Vec::new(),
        }
    }

    /// Configure a cooperative per-strip time budget.
    ///
    /// See [`Compressor::with_time_budget`] for clock selection, check
    /// granularity, and finalization behavior.
    #[must_use]
    pub fn with_time_budget(mut self, budget: crate::TimeBudget) -> Self {
        self.inner.set_time_budget(Some(budget));
        self
    }

    /// Set or clear the cooperative per-strip time budget.
    pub fn set_time_budget(&mut self, budget: Option<crate::TimeBudget>) {
        self.inner.set_time_budget(budget);
    }

    /// Return the configured cooperative time budget, if any.
    #[must_use]
    pub fn time_budget(&self) -> Option<&crate::TimeBudget> {
        self.inner.time_budget()
    }

    /// Returns `true` if the most recent strip compression finalized early
    /// because its cooperative time budget expired.
    #[must_use]
    pub fn time_budget_expired(&self) -> bool {
        self.inner.time_budget_expired()
    }

    /// The 2-byte zlib header that [`Compressor::zlib_compress`] writes at
    /// this level, to put before the first strip.
    #[must_use]
    pub fn zlib_header(&self) -> [u8; 2] {
        self.header
    }

    /// Compress an independent `strip` (no LZ77 history from earlier strips).
    ///
    /// With [`StripKind::NonFinal`], the output ends byte-aligned on a block
    /// boundary with no final block (compressed strips end with the zlib
    /// full-flush marker `00 00 ff ff`). With [`StripKind::Final`], it ends
    /// with the stream's final block. Size `output` with [`bound`](Self::bound).
    ///
    /// # Errors
    ///
    /// [`CompressionError::InsufficientSpace`] if `output` is too small, or
    /// a stop error from `stop`. The compressor stays usable either way.
    pub fn compress(
        &mut self,
        strip: &[u8],
        output: &mut [u8],
        kind: StripKind,
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        self.inner
            .deflate_compress_segment(strip, kind.is_final(), output, stop)
    }

    /// Compress an independent `strip`, invoking `on_checkpoint` after each
    /// iterative refinement pass and on completion.
    ///
    /// Inspecting [`Checkpoint`] sizes and counters is O(1) with zero
    /// serialization overhead. Calling [`Checkpoint::write_deflate_to`] emits
    /// a strip segment matching [`compress`](Self::compress) (including the
    /// `00 00 ff ff` sync-flush marker for [`StripKind::NonFinal`]); calling
    /// [`Checkpoint::write_zlib_to`] or [`Checkpoint::write_zlib_with_adler32`]
    /// always emits a standalone valid zlib stream (appending an empty final
    /// stored block for [`StripKind::NonFinal`]).
    ///
    /// # Errors
    ///
    /// [`CompressionError::InsufficientSpace`] if `output` is too small,
    /// [`CompressionError::Stopped`] if `stop` fires or `on_checkpoint`
    /// returns [`CheckpointAction::Cancel`]. The compressor stays usable either
    /// way.
    pub fn compress_with_checkpoint<F>(
        &mut self,
        strip: &[u8],
        output: &mut [u8],
        kind: StripKind,
        stop: impl enough::Stop,
        on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        self.inner.deflate_compress_segment_with_checkpoint(
            strip,
            kind.is_final(),
            output,
            stop,
            on_checkpoint,
        )
    }

    /// Compress `strip`, letting LZ77 matches reach back into `history`
    /// (at most the trailing 32 KiB of `history` are used).
    ///
    /// `history` bytes are not encoded into `output`. The output depends only
    /// on `history` and `strip`, never on prior calls to this compressor, so
    /// strips can be compressed concurrently on separate workers. Full-optimal
    /// levels (efforts above 30) cannot use history and compress `strip` alone.
    ///
    /// Strips compressed with non-empty history cannot be decoded independently
    /// without passing the same preceding bytes to
    /// [`StripDecoder::with_history`]; do not use history for `iDOT` tables
    /// that require history-free random access. Size `output` with
    /// [`bound(strip.len())`](Self::bound).
    ///
    /// # Errors
    ///
    /// [`CompressionError::InsufficientSpace`] if `output` is too small, or
    /// a stop error from `stop`. The compressor stays usable either way.
    pub fn compress_with_history(
        &mut self,
        history: StripHistory<'_>,
        strip: &[u8],
        output: &mut [u8],
        kind: StripKind,
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        const WINDOW: usize = 32 * 1024;
        let tail = &history.0[history.0.len().saturating_sub(WINDOW)..];
        if tail.is_empty() || self.inner.is_full_optimal() {
            return self
                .inner
                .deflate_compress_segment(strip, kind.is_final(), output, stop);
        }
        self.history_scratch.clear();
        self.history_scratch.reserve(tail.len() + strip.len());
        self.history_scratch.extend_from_slice(tail);
        self.history_scratch.extend_from_slice(strip);
        self.inner.deflate_compress_segment_after(
            &self.history_scratch,
            tail.len(),
            kind.is_final(),
            output,
            stop,
        )
    }

    /// Checkpoint-enabled variant of
    /// [`compress_with_history`](Self::compress_with_history).
    ///
    /// # Errors
    ///
    /// [`CompressionError::InsufficientSpace`] if `output` is too small, or
    /// [`CompressionError::Stopped`] if `stop` fires or `on_checkpoint`
    /// returns [`CheckpointAction::Cancel`].
    pub fn compress_with_history_and_checkpoint<F>(
        &mut self,
        history: StripHistory<'_>,
        strip: &[u8],
        output: &mut [u8],
        kind: StripKind,
        stop: impl enough::Stop,
        on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        const WINDOW: usize = 32 * 1024;
        let tail = &history.0[history.0.len().saturating_sub(WINDOW)..];
        if tail.is_empty() || self.inner.is_full_optimal() {
            return self.inner.deflate_compress_segment_with_checkpoint(
                strip,
                kind.is_final(),
                output,
                stop,
                on_checkpoint,
            );
        }
        self.history_scratch.clear();
        self.history_scratch.reserve(tail.len() + strip.len());
        self.history_scratch.extend_from_slice(tail);
        self.history_scratch.extend_from_slice(strip);
        self.inner.deflate_compress_segment_after_with_checkpoint(
            &self.history_scratch,
            tail.len(),
            kind.is_final(),
            output,
            stop,
            on_checkpoint,
        )
    }

    /// Upper bound on [`compress`](Self::compress) output for a strip of
    /// `strip_len` bytes.
    #[must_use]
    pub fn bound(strip_len: usize) -> usize {
        Compressor::deflate_compress_segment_bound(strip_len)
    }
}

/// Decodes one strip of a PNG zlib stream on its own, as a stream.
///
/// The strip starts with an empty window, so it can be decoded on any
/// thread as soon as its compressed bytes are available. `source` holds the
/// strip's compressed bytes: for the first strip, starting with the zlib
/// header; for the last, ending with the Adler-32 trailer. Read output with
/// [`fill`](Self::fill), [`peek`](Self::peek) and [`advance`](Self::advance),
/// as with [`StreamDecompressor`].
///
/// A strip that cannot decode on its own (it ends mid-block or with
/// leftover bits, or refers back to data before its start) is an error,
/// never a silent mismatch with a serial decode. This decoder does not
/// verify the trailer itself, since a strip sees only part of the stream:
/// combine every strip's [`adler32()`](Self::adler32) and compare with the
/// last strip's [`trailer()`](Self::trailer).
#[derive(Debug)]
pub struct StripDecoder<S> {
    inner: StreamDecompressor<S>,
}

impl<S: InputSource> StripDecoder<S> {
    /// Open the first strip of a PNG zlib stream (`source` starts with the
    /// 2-byte zlib header).
    ///
    /// Uses [`DEFAULT_CAPACITY`] for the output buffer; call
    /// [`with_capacity`](Self::with_capacity) to override.
    pub fn first_strip(source: S) -> Self {
        let inner = StreamDecompressor::zlib(source, DEFAULT_CAPACITY)
            .with_checksum(crate::ChecksumPolicy::Report)
            .with_segment_end(true);
        Self { inner }
    }

    /// Open a continuation strip of a PNG zlib stream (`source` starts at a
    /// raw DEFLATE block header after a strip boundary; if this is the final
    /// strip, `source` ends with the 4-byte big-endian Adler-32 trailer).
    ///
    /// Uses [`DEFAULT_CAPACITY`] for the output buffer; call
    /// [`with_capacity`](Self::with_capacity) to override, or
    /// [`with_history`](Self::with_history) if the strip was encoded with
    /// [`StripCompressor::compress_with_history`].
    pub fn continuation_strip(source: S) -> Self {
        let inner =
            StreamDecompressor::zlib_continuation(source, DEFAULT_CAPACITY).with_segment_end(true);
        Self { inner }
    }

    /// Override the output buffer capacity (in bytes) before decoding starts.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    #[must_use]
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.inner = self.inner.with_capacity(capacity);
        self
    }

    /// Seed up to 32 KiB of uncompressed LZ77 lookback history from the
    /// preceding strip before decoding starts.
    ///
    /// History bytes are never emitted to [`peek`](Self::peek) and are
    /// excluded from [`adler32`](Self::adler32) and
    /// [`output_written`](Self::output_written). Without `with_history`,
    /// back-references before this strip's start return
    /// [`DecompressionError::BadData`](crate::DecompressionError::BadData).
    #[must_use]
    pub fn with_history(mut self, history: StripHistory<'_>) -> Self {
        self.inner = self.inner.with_dictionary(history.0);
        self
    }

    /// Decode more output; see [`StreamDecompressor::fill`].
    ///
    /// # Errors
    ///
    /// A source error, or a decode error, including a strip that cannot be
    /// decoded on its own.
    pub fn fill(&mut self) -> Result<&[u8], StreamError<S::Error>> {
        self.inner.fill()
    }

    /// Decode more output while reporting decompressed bytes and checking
    /// cancellation through a [`how_far::Pulse`].
    ///
    /// See [`StreamDecompressor::fill_with_pulse`].
    pub fn fill_with_pulse(
        &mut self,
        pulse: &dyn how_far::Pulse,
    ) -> Result<&[u8], StreamError<S::Error>> {
        self.inner.fill_with_pulse(pulse)
    }

    /// Decoded output not yet consumed; see [`StreamDecompressor::peek`].
    #[must_use]
    pub fn peek(&self) -> &[u8] {
        self.inner.peek()
    }

    /// Consume `n` bytes of output; see [`StreamDecompressor::advance`].
    pub fn advance(&mut self, n: usize) {
        self.inner.advance(n);
    }

    /// True once the strip has ended, at a strip boundary or at the
    /// stream's trailer.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.inner.is_done()
    }

    /// True when the strip ended at a strip boundary: byte-aligned, on a
    /// block boundary, with no final block. Every strip but the last must
    /// end this way.
    #[must_use]
    pub fn ended_at_strip_boundary(&self) -> bool {
        self.inner.ended_at_segment_boundary()
    }

    /// The stream's Adler-32 trailer, once the last strip has read it.
    /// `None` for every other strip.
    #[must_use]
    pub fn trailer(&self) -> Option<u32> {
        self.inner.footer_checksum()
    }

    /// Adler-32 of this strip's output so far (starting from 1), including
    /// output not yet consumed. Join strips with
    /// [`adler32_combine`](crate::adler32_combine).
    pub fn adler32(&mut self) -> u32 {
        self.inner.running_checksum()
    }

    /// Total compressed input bytes consumed from the source up to the current
    /// decoder position.
    #[must_use]
    pub fn input_consumed(&self) -> u64 {
        self.inner.input_consumed()
    }

    /// Total decompressed output bytes produced for this strip so far
    /// (excluding any history supplied via [`with_history`](Self::with_history)).
    #[must_use]
    pub fn output_written(&self) -> u64 {
        self.inner.output_written()
    }

    /// Consume the decoder and return its input source.
    pub fn into_inner(self) -> S {
        self.inner.into_inner()
    }
}
