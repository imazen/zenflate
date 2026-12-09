//! Fast, 100% safe pure-Rust **gzip, zlib, and raw DEFLATE** compression and
//! decompression — spanning sub-millisecond real-time compression through
//! Zopfli-grade archival squeezing in one library, with zero C dependencies.
//!
//! - **Compression** ([`Compressor` type][Compressor]) — reusable
//!   buffer-to-buffer compression across effort `0..=200` (named presets,
//!   PNG-tuned modes, C `libdeflate` parity, and Zopfli-class full-optimal
//!   parsing), cooperative time budgets, progressive best-result checkpoints,
//!   and parallel gzip via
//!   [`Compressor::gzip_compress_parallel()`][Compressor-gzip_compress_parallel].
//! - **Whole-buffer decompression** ([`Decompressor`]) — fastest path, works in
//!   `no_std` without `alloc`.
//! - **Streaming decompression** ([`StreamDecompressor` type][StreamDecompressor]) —
//!   bounded-memory pull-based decoding over `&[u8]` or any `std::io::BufRead`
//!   via [`BufReadSource` adapter][BufReadSource].
//! - **Checksums & PNG strips** — SIMD-accelerated Adler-32 / CRC-32 and
//!   parallel strip compression/decompression in `zenflate::png`.
//!
//! # Quick start
//!
//! One-shot helpers return a `Vec` for a whole gzip or zlib buffer.
//! Compression requires `compress` and decompression requires `alloc`.
//!
//! ```
//! # #[cfg(feature = "compress")]
//! # {
//! use zenflate::CompressionLevel;
//!
//! let data: &[u8] = b"Hello, World! Hello, World! Hello, World!";
//!
//! // Compress to gzip with the balanced preset (`zlib_*` variants share this shape).
//! let compressed = zenflate::gzip_compress(data, CompressionLevel::balanced()).unwrap();
//!
//! // Decompress, capping output at 1 MiB to bound untrusted input.
//! let restored = zenflate::gzip_decompress(&compressed, 1024 * 1024).unwrap();
//! assert_eq!(restored, data);
//! # }
//! ```
//!
//! For incremental input, compressing into a caller-owned buffer, raw DEFLATE,
//! streaming, parallel gzip, or cancellation, drive the [compressor][Compressor] or
//! [`Decompressor`] directly:
//!
//! ```
//! # #[cfg(feature = "compress")]
//! # {
//! use zenflate::{Compressor, CompressionLevel, Decompressor, Unstoppable};
//!
//! let data = b"Hello, World! Hello, World! Hello, World!";
//!
//! // Compress (effort 15 = lazy matching, a good default)
//! let mut compressor = Compressor::new(CompressionLevel::balanced());
//! let bound = Compressor::deflate_compress_bound(data.len());
//! let mut compressed = vec![0u8; bound];
//! let csize = compressor.deflate_compress(data, &mut compressed, Unstoppable).unwrap();
//!
//! // Decompress
//! let mut decompressor = Decompressor::new();
//! let mut output = vec![0u8; data.len()];
//! let result = decompressor
//!     .deflate_decompress(&compressed[..csize], &mut output, Unstoppable)
//!     .unwrap();
//! assert_eq!(&output[..result.output_written], &data[..]);
//! # }
//! ```
//!
//! # Compression levels
//!
//! Use named presets or dial in a specific effort from 0 to 200:
//!
//! | Preset | Effort | Strategy |
//! |--------|--------|----------|
//! | [`CompressionLevel::none()`][CompressionLevel-none] | 0 | Store (no compression) |
//! | [`CompressionLevel::fastest()`][CompressionLevel-fastest] | 1 | Turbo hash table |
//! | [`CompressionLevel::fast()`][CompressionLevel-fast] | 10 | Greedy hash chains |
//! | [`CompressionLevel::balanced()`][CompressionLevel-balanced] | 15 | Lazy matching (default) |
//! | [`CompressionLevel::high()`][CompressionLevel-high] | 22 | Double-lazy matching |
//! | [`CompressionLevel::best()`][CompressionLevel-best] | 30 | Near-optimal parsing |
//!
//! [`CompressionLevel::new(n)`][CompressionLevel-new] accepts any effort 0-200
//! for fine-grained control between presets. Higher effort within a strategy
//! increases search depth and match quality. Efforts 31-200 engage the
//! Zopfli-style full-optimal parser — smoothly ramping from 3 iterations
//! (effort 31) to 15 iterations (effort 43), exact peak scoring from effort 60
//! up, and 184 iterations at effort 200.
//!
//! [`CompressionLevel::libdeflate(n)`][CompressionLevel-libdeflate] (0-12)
//! produces byte-identical output with C libdeflate.
//!
//! # Feature flags
//!
//! | Feature | Default | Effect |
//! |---------|---------|--------|
//! | `std` | yes | `std::io::{Read, BufRead}` integration (`BufReadSource`) |
//! | `alloc` | yes (via `std`) | Streaming and allocating gzip/zlib decompression |
//! | `compress` | yes | [`Compressor` type][Compressor] / [`CompressionLevel` type][CompressionLevel] (implies `alloc`) |
//! | `simd` | yes | Runtime-dispatched SIMD checksums + matchfinder multiversioning |
//! | `avx512` | yes | AVX-512 SIMD tiers (implies `simd`) |
//! | `threads` | yes | [`Compressor::gzip_compress_parallel()`][Compressor-gzip_compress_parallel] (implies `compress`) |
//! | `scan` | no | Count-only stream inspection |
//! | `unchecked` | no | Deprecated compatibility feature. |
//!
//! Every build enforces `#![forbid(unsafe_code)]` in this crate.
//!
//! Buffer-to-buffer decompression and both checksums are always available,
//! including `no_std` without `alloc`; the error types implement
//! [`core::error::Error`] unconditionally. For a minimal, fast-to-compile
//! decoder use `default-features = false, features = ["std"]` — two minimal
//! dependencies (`enough` + `how-far`), no proc macros, scalar checksums.

#![cfg_attr(
    feature = "compress",
    doc = r"

[Compressor]: crate::Compressor
[CompressionLevel]: crate::CompressionLevel
[CompressionLevel-none]: crate::CompressionLevel::none
[CompressionLevel-fastest]: crate::CompressionLevel::fastest
[CompressionLevel-fast]: crate::CompressionLevel::fast
[CompressionLevel-balanced]: crate::CompressionLevel::balanced
[CompressionLevel-high]: crate::CompressionLevel::high
[CompressionLevel-best]: crate::CompressionLevel::best
[CompressionLevel-new]: crate::CompressionLevel::new
[CompressionLevel-libdeflate]: crate::CompressionLevel::libdeflate
"
)]
#![cfg_attr(
    not(feature = "compress"),
    doc = r"

[Compressor]: https://docs.rs/zenflate/latest/zenflate/struct.Compressor.html
[CompressionLevel]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html
[CompressionLevel-none]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.none
[CompressionLevel-fastest]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.fastest
[CompressionLevel-fast]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.fast
[CompressionLevel-balanced]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.balanced
[CompressionLevel-high]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.high
[CompressionLevel-best]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.best
[CompressionLevel-new]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.new
[CompressionLevel-libdeflate]: https://docs.rs/zenflate/latest/zenflate/struct.CompressionLevel.html#method.libdeflate
"
)]
#![cfg_attr(
    feature = "alloc",
    doc = r"

[StreamDecompressor]: crate::StreamDecompressor
[InputSource]: crate::InputSource
"
)]
#![cfg_attr(
    not(feature = "alloc"),
    doc = r"

[StreamDecompressor]: https://docs.rs/zenflate/latest/zenflate/struct.StreamDecompressor.html
[InputSource]: https://docs.rs/zenflate/latest/zenflate/trait.InputSource.html
"
)]
#![cfg_attr(
    feature = "std",
    doc = r"

[BufReadSource]: crate::BufReadSource
"
)]
#![cfg_attr(
    not(feature = "std"),
    doc = r"

[BufReadSource]: https://docs.rs/zenflate/latest/zenflate/struct.BufReadSource.html
"
)]
#![cfg_attr(
    feature = "threads",
    doc = r"

[Compressor-gzip_compress_parallel]: crate::Compressor::gzip_compress_parallel
"
)]
#![cfg_attr(
    not(feature = "threads"),
    doc = r"

[Compressor-gzip_compress_parallel]: https://docs.rs/zenflate/latest/zenflate/struct.Compressor.html#method.gzip_compress_parallel
"
)]
#![forbid(unsafe_code)]
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub(crate) mod constants;
pub mod error;

pub(crate) mod fast_bytes;

#[cfg(all(test, feature = "std", feature = "compress"))]
mod miri_tests;

pub mod checksum;
#[cfg(feature = "compress")]
pub mod compress;
pub mod decompress;
#[cfg(feature = "compress")]
pub(crate) mod matchfinder;
#[cfg(feature = "alloc")]
pub mod png;

pub use checksum::{Adler32Hasher, Crc32Hasher, adler32, adler32_combine, crc32, crc32_combine};
#[cfg(feature = "compress")]
pub use compress::{
    Checkpoint, CheckpointAction, CompressionLevel, Compressor, CompressorSnapshot, TimeBudget,
};
#[cfg(all(feature = "alloc", feature = "std"))]
pub use decompress::streaming::BufReadSource;
#[cfg(feature = "alloc")]
pub use decompress::streaming::{DEFAULT_CAPACITY, InputSource, StreamDecompressor};
pub use decompress::{ChecksumPolicy, DecompressOutcome, Decompressor};
#[cfg(feature = "scan")]
pub use decompress::{ScanError, ScanOutcome, deflate_scan, zlib_scan};
#[cfg(all(feature = "scan", feature = "alloc"))]
pub use decompress::{deflate_scan_with_pulse, zlib_scan_with_pulse};
pub use enough::{AsStopReason, Stop, StopReason, Unstoppable};
#[cfg(feature = "alloc")]
pub use error::StreamError;
pub use error::{CompressionError, DecompressionError};
#[cfg(feature = "alloc")]
pub use how_far::{NoPulse, Pulse, StopOnly};

// ---------------------------------------------------------------------------
// One-shot convenience functions
// ---------------------------------------------------------------------------
//
#[cfg(all(feature = "alloc", not(feature = "std")))]
use alloc::vec::Vec;

/// Compress a whole buffer into a gzip stream in one call.
///
/// Wraps [`Compressor::gzip_compress`], sizing the output via
/// [`Compressor::gzip_compress_bound`]. [`CompressionLevel::balanced()`] is a
/// good default. Allocation failure for the output buffer returns
/// [`CompressionError::InsufficientSpace`].
///
/// For incremental input, compressing into a caller-owned buffer, cancellation,
/// or parallel gzip, drive [`Compressor`] directly.
///
/// ```
/// use zenflate::CompressionLevel;
///
/// let original: &[u8] = b"the quick brown fox jumps over the lazy dog, again and again";
///
/// let compressed = zenflate::gzip_compress(original, CompressionLevel::balanced()).unwrap();
/// let restored = zenflate::gzip_decompress(&compressed, 1024 * 1024).unwrap();
///
/// assert_eq!(restored, original);
/// ```
#[cfg(feature = "compress")]
pub fn gzip_compress(data: &[u8], level: CompressionLevel) -> Result<Vec<u8>, CompressionError> {
    let mut compressor = Compressor::new(level);
    let mut out = zeroed_output(Compressor::gzip_compress_bound(data.len()))
        .map_err(|_| CompressionError::InsufficientSpace)?;
    let n = compressor.gzip_compress(data, &mut out, Unstoppable)?;
    out.truncate(n);
    Ok(out)
}

/// Decompress a whole gzip stream into a new `Vec` in one call.
///
/// Wraps [`Decompressor::gzip_decompress`]. If the decompressed length would
/// exceed `max_output_size`, returns [`DecompressionError::OutputLimitExceeded`].
/// The output buffer grows on demand up to this limit, subject to allocator
/// rounding. Allocation failure returns [`DecompressionError::InsufficientSpace`].
///
/// ```
/// # #[cfg(feature = "compress")]
/// # {
/// use zenflate::CompressionLevel;
///
/// let original: &[u8] = b"hello hello hello hello world world world";
/// let compressed = zenflate::gzip_compress(original, CompressionLevel::fast()).unwrap();
///
/// let restored = zenflate::gzip_decompress(&compressed, 64 * 1024).unwrap();
/// assert_eq!(restored, original);
/// # }
/// ```
#[cfg(feature = "alloc")]
pub fn gzip_decompress(data: &[u8], max_output_size: usize) -> Result<Vec<u8>, DecompressionError> {
    decompress_oneshot(data, max_output_size, |d, input, out| {
        d.gzip_decompress(input, out, Unstoppable)
    })
}

/// Compress a whole buffer into a zlib stream in one call.
///
/// Wraps [`Compressor::zlib_compress`], sizing the output via
/// [`Compressor::zlib_compress_bound`]. Allocation failure for the output
/// buffer returns [`CompressionError::InsufficientSpace`].
///
/// For incremental input, compressing into a caller-owned buffer, or
/// cancellation, drive [`Compressor`] directly.
///
/// ```
/// use zenflate::CompressionLevel;
///
/// let original: &[u8] = b"the quick brown fox jumps over the lazy dog, again and again";
///
/// let compressed = zenflate::zlib_compress(original, CompressionLevel::balanced()).unwrap();
/// let restored = zenflate::zlib_decompress(&compressed, 1024 * 1024).unwrap();
///
/// assert_eq!(restored, original);
/// ```
#[cfg(feature = "compress")]
pub fn zlib_compress(data: &[u8], level: CompressionLevel) -> Result<Vec<u8>, CompressionError> {
    let mut compressor = Compressor::new(level);
    let mut out = zeroed_output(Compressor::zlib_compress_bound(data.len()))
        .map_err(|_| CompressionError::InsufficientSpace)?;
    let n = compressor.zlib_compress(data, &mut out, Unstoppable)?;
    out.truncate(n);
    Ok(out)
}

/// Decompress a whole zlib stream into a new `Vec` in one call.
///
/// Wraps [`Decompressor::zlib_decompress`]. If the decompressed length would
/// exceed `max_output_size`, returns [`DecompressionError::OutputLimitExceeded`].
/// The output buffer grows on demand up to this limit, subject to allocator
/// rounding. Allocation failure returns [`DecompressionError::InsufficientSpace`].
///
/// ```
/// # #[cfg(feature = "compress")]
/// # {
/// use zenflate::CompressionLevel;
///
/// let original: &[u8] = b"hello hello hello hello world world world";
/// let compressed = zenflate::zlib_compress(original, CompressionLevel::fast()).unwrap();
///
/// let restored = zenflate::zlib_decompress(&compressed, 64 * 1024).unwrap();
/// assert_eq!(restored, original);
/// # }
/// ```
#[cfg(feature = "alloc")]
pub fn zlib_decompress(data: &[u8], max_output_size: usize) -> Result<Vec<u8>, DecompressionError> {
    decompress_oneshot(data, max_output_size, |d, input, out| {
        d.zlib_decompress(input, out, Unstoppable)
    })
}

/// Shared grow-and-retry driver for the one-shot decompressors.
///
#[cfg(feature = "alloc")]
fn decompress_oneshot(
    data: &[u8],
    max_output_size: usize,
    decode: impl Fn(
        &mut Decompressor,
        &[u8],
        &mut [u8],
    ) -> Result<DecompressOutcome, DecompressionError>,
) -> Result<Vec<u8>, DecompressionError> {
    let mut decompressor = Decompressor::new().with_max_output_size(Some(max_output_size));
    // Heuristic start: ~4x the input (decompression expands), but never larger
    // than the ceiling.
    let cap = max_output_size.min(data.len().saturating_mul(4).max(64));
    let mut out = zeroed_output(cap).map_err(|_| DecompressionError::InsufficientSpace)?;
    loop {
        match decode(&mut decompressor, data, &mut out) {
            Ok(outcome) => {
                out.truncate(outcome.output_written);
                return Ok(out);
            }
            Err(DecompressionError::InsufficientSpace) => {
                if out.len() == max_output_size {
                    // Filled the whole ceiling and the stream still wants more.
                    return Err(DecompressionError::OutputLimitExceeded);
                }
                let cap = out.len().saturating_mul(2).min(max_output_size);
                // Reserve explicitly so Vec's amortized growth does not round past the limit.
                out.try_reserve_exact(cap - out.len())
                    .map_err(|_| DecompressionError::InsufficientSpace)?;
                out.resize(cap, 0);
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(feature = "alloc")]
fn zeroed_output(len: usize) -> Result<Vec<u8>, alloc::collections::TryReserveError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)?;
    out.resize(len, 0);
    Ok(out)
}
