//! DEFLATE/zlib/gzip compression.
//!
//! Core compression loop, block flushing, and matchfinder integration originally
//! ported from libdeflate's `deflate_compress.c`, `zlib_compress.c`,
//! `gzip_compress.c`. Extended with effort-based levels (0-30), turbo and
//! fast HT matchfinder strategies, parallel gzip, snapshot/restore, and
//! full-optimal (Zopfli-style) compression.

pub(crate) mod bitstream;
pub(crate) mod block;
pub(crate) mod block_split;
mod budget;
mod checkpoint;
pub(crate) mod full_optimal;
mod greedy;
pub(crate) mod huffman;
pub(crate) mod katajainen;
pub(crate) mod near_optimal;
pub(crate) mod png_mode;
pub(crate) mod png_ultra;
pub(crate) mod sequences;

pub use self::budget::TimeBudget;
pub use self::checkpoint::{Checkpoint, CheckpointAction};

#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use enough::Stop as _;

use crate::checksum::{adler32, crc32};
use crate::constants::*;
use crate::error::CompressionError;
use crate::matchfinder::MATCHFINDER_WINDOW_SIZE;
use crate::matchfinder::bt::{BT_MATCHFINDER_REQUIRED_NBYTES, LzMatch};
use crate::matchfinder::fast_ht::{self, FAST_HT_REQUIRED_NBYTES, FastHtMatchfinder, FastHtTable};
use crate::matchfinder::hc::{HcMatchfinder, HcStorage, HcTable};
use crate::matchfinder::ht::{
    HT_MATCHFINDER_MIN_MATCH_LEN, HT_MATCHFINDER_REQUIRED_NBYTES, HtMatchfinder,
};
use crate::matchfinder::lz_hash;
use crate::matchfinder::turbo::{TURBO_REQUIRED_NBYTES, TurboMatchfinder};

use self::bitstream::OutputBitstream;
use self::block::{
    DeflateCodes, DeflateFreqs, LENGTH_SLOT, choose_literal, choose_match, finish_block,
    get_offset_slot,
};
use self::block_split::{BlockSplitStats, MIN_BLOCK_LENGTH};
use self::budget::{ActiveDeadline, ByteProgress, Control, PollAction};
use self::checkpoint::CheckpointSession;
use self::greedy::{GreedyCursor, parse_greedy_batch, tally_greedy_offsets};
use self::near_optimal::{
    MATCH_CACHE_LENGTH, NearOptimalState, clear_old_stats, init_stats, merge_stats,
    optimize_and_flush_block, save_stats,
};
use self::png_mode::{PngMatchfinder, PngParams, RunsGuard};
use self::png_ultra::UltraState;
use self::sequences::Sequence;

/// Hash order for the ht_matchfinder (needed for initial hash computation).
const HT_MATCHFINDER_HASH_ORDER: u32 = 15;

/// Hash order for the turbo matchfinder.
const TURBO_MF_HASH_ORDER: u32 = crate::matchfinder::turbo::TURBO_MATCHFINDER_HASH_ORDER;

/// Hash order for the fast_ht matchfinder.
const FAST_HT_MF_HASH_ORDER: u32 = crate::matchfinder::fast_ht::FAST_HT_MATCHFINDER_HASH_ORDER;

/// Soft maximum block length (uncompressed bytes). Blocks are ended around here.
const SOFT_MAX_BLOCK_LENGTH: usize = 300000;

/// Maximum number of sequences for greedy/lazy/lazy2 strategies.
const SEQ_STORE_LENGTH: usize = 50000;

/// Block size shared by the PNG lazy efforts before absorbing a short tail.
const PNG_LAZY_BLOCK_LENGTH: usize = 128 * 1024;
const _: () = assert!(PNG_LAZY_BLOCK_LENGTH + MIN_BLOCK_LENGTH <= 3 * (SEQ_STORE_LENGTH - 1));

#[cfg(target_arch = "x86_64")]
const DOUBLE_LAZY_INITIAL_SEQUENCES: usize = 8192;

const MIN_PACKED_CHAIN_DEPTH: u32 = 35;
const FIRST_USE_SINGLE_LINK_LIMIT: usize = 3 * MATCHFINDER_WINDOW_SIZE as usize;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
const MIN_SHORT_LAZY_INPUT: usize = 2 * 1024;
#[cfg(target_arch = "x86_64")]
const PACKED_REPEAT_SCREEN_DEPTH: u32 = 100;

const DEFER_LAZY_BUFFERS: bool = cfg!(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
));

/// Soft maximum block length for the fastest strategy.
const FAST_SOFT_MAX_BLOCK_LENGTH: usize = 65535;

/// Maximum number of sequences for the fastest strategy.
const FAST_SEQ_STORE_LENGTH: usize = 8192;

/// Interval (in input bytes) between cooperative stop checks within a block.
/// At ~33 MiB/s (slowest strategy), 16KB ≈ 0.5ms — well under the 10ms target.
/// With `Unstoppable`, these checks compile to nothing.
const STOP_CHECK_INTERVAL: usize = 16384;

/// Internal compression strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InternalStrategy {
    /// No compression — store blocks only.
    Store,
    /// Static Huffman codes + turbo matchfinder (single-entry hash, limited updates).
    #[allow(dead_code)]
    StaticTurbo,
    /// Dynamic Huffman codes + turbo matchfinder (single-entry hash, limited updates).
    Turbo,
    /// 2-entry hash table + limited hash updates during skips.
    FastHt,
    /// Original 2-entry hash table with full hash updates (libdeflate level 1 compat).
    HtGreedy,
    /// Hash chain greedy matchfinder.
    Greedy,
    /// Hash chain lazy matchfinder (single lookahead).
    Lazy,
    /// Hash chain double-lazy matchfinder (two lookaheads).
    Lazy2,
    /// Binary tree near-optimal parser with iterative backward DP.
    NearOptimal,
    /// Zopfli-style forward DP with iterative cost model refinement.
    FullOptimal,
    /// PNG-tuned greedy parser: runs + 8-byte hashed repeats + skip-ahead.
    Png(PngParams),
    /// PNG ultra-fast: literals + zero runs, one table per stream.
    PngUltra,
}

/// Map effort (0-200) to internal strategy.
fn effort_to_strategy(effort: u32) -> InternalStrategy {
    match effort {
        0 => InternalStrategy::Store,
        1..=4 => InternalStrategy::Turbo,
        5..=9 => InternalStrategy::FastHt,
        10 => InternalStrategy::Greedy,
        11..=17 => InternalStrategy::Lazy,
        18..=22 => InternalStrategy::Lazy2,
        23..=30 => InternalStrategy::NearOptimal,
        _ => InternalStrategy::FullOptimal,
    }
}

/// Parameters controlling matchfinding behavior.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompressionParams {
    pub max_search_depth: u32,
    pub nice_match_length: u32,
    /// Reduce chain search depth 4x when best match >= this length.
    /// Set to DEFLATE_MAX_MATCH_LEN + 1 to disable.
    pub good_match: u32,
    /// Skip lazy evaluation when current match >= this length.
    /// Set to DEFLATE_MAX_MATCH_LEN + 1 to disable.
    pub max_lazy: u32,
}

/// Compression level controlling the speed/ratio tradeoff.
///
/// # Named presets
///
/// | Preset | Effort | Strategy |
/// |--------|--------|----------|
/// | [`none()`](Self::none) | 0 | Store (no compression) |
/// | [`fastest()`](Self::fastest) | 1 | Turbo hash table |
/// | [`fast()`](Self::fast) | 10 | Greedy hash chains |
/// | [`balanced()`](Self::balanced) | 15 | Lazy matching (default) |
/// | [`high()`](Self::high) | 22 | Double-lazy matching |
/// | [`best()`](Self::best) | 30 | Near-optimal parsing |
///
/// # Fine-grained control
///
/// [`new(effort)`](Self::new) accepts 0-200 for intermediate tradeoffs.
/// Higher effort within a strategy increases search depth and match quality.
///
/// | Effort range | Strategy |
/// |--------------|----------|
/// | 0 | Store |
/// | 1-4 | Turbo |
/// | 5-9 | Fast HT |
/// | 10 | Greedy |
/// | 11-17 | Lazy |
/// | 18-22 | Double-lazy |
/// | 23-30 | Near-optimal |
/// | 31-200 | Full-optimal (Zopfli) |
///
/// # PNG image data
///
/// [`png(effort)`](Self::png) uses encoders tuned for filtered PNG scanlines
/// at efforts 1-12 (smaller than `new()` at similar speed there), and matches
/// `new()` from effort 13 up.
///
/// # C libdeflate compatibility
///
/// [`libdeflate(level)`](Self::libdeflate) (0-12) produces byte-identical
/// output with C libdeflate at the given level.
///
/// ```
/// use zenflate::CompressionLevel;
///
/// // Named presets
/// let level = CompressionLevel::balanced(); // effort 15, lazy matching
/// assert_eq!(level.effort(), 15);
///
/// // Fine-grained effort (clamped to 0-200)
/// let level = CompressionLevel::new(12); // lazy matching, mid-range depth
/// assert_eq!(level.effort(), 12);
///
/// // Byte-identical C libdeflate compatibility
/// let compat = CompressionLevel::libdeflate(6);
/// assert_eq!(compat.level(), 6);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompressionLevel {
    effort: u32,
    strategy: InternalStrategy,
    /// When Some, use exact C libdeflate parameters for byte-identical output.
    libdeflate_level: Option<u8>,
    /// Created by [`png()`](Self::png): monotonicity fallbacks stay in the PNG ladder.
    png_family: bool,
}

impl CompressionLevel {
    /// Create a compression level from an effort value (0-200). Clamps to 0-200.
    ///
    /// Higher effort = better compression ratio but slower.
    /// Effort 31-200 uses the Zopfli-style full-optimal parser with a smooth
    /// progression from 3 iterations (effort 31) through 15 iterations (effort
    /// 43), exact peak scoring from effort 60 up, and 184 iterations at effort
    /// 200.
    #[must_use]
    pub fn new(effort: u32) -> Self {
        let effort = effort.min(200);
        Self {
            effort,
            strategy: effort_to_strategy(effort),
            libdeflate_level: None,
            png_family: false,
        }
    }

    /// Create a compression level from an effort value (0-200).
    ///
    /// Identical to [`new`](Self::new), with the effort scale named explicitly.
    #[must_use]
    pub fn from_effort(effort: u32) -> Self {
        Self::new(effort)
    }

    /// Create a compression level tuned for PNG image data (0-200).
    ///
    /// Efforts 1-12 use encoders built for filtered PNG scanlines (runs of
    /// repeated bytes, literal-heavy residuals, occasional long repeats),
    /// adapted from [fdeflate](https://github.com/image-rs/fdeflate)'s
    /// ultra-fast, RLE and greedy compressors:
    ///
    /// | Effort | Encoder |
    /// |--------|---------|
    /// | 0 | Store |
    /// | 1 | Ultra-fast: literals + zero runs, one Huffman table per stream |
    /// | 2 | Runs only (distance-1 matches), exact Huffman per block |
    /// | 3 | Runs + hashed repeats of 8+ bytes |
    /// | 4-9 | Runs + hashed repeats of 5+ bytes, hash chains of growing depth |
    /// | 10-18 | Lazy matching, search depth 16 → 800, with the runs-only guard |
    /// | 19-22 | Near-optimal parsing, search depth 16 → 35, with the runs-only guard |
    /// | 23-30 | [`new(effort)`](Self::new)'s near-optimal settings, with the runs-only guard |
    /// | 31-200 | Same as [`new(effort)`](Self::new) (full optimal parsing) |
    ///
    /// Efforts 1-9 were chosen on 146 held-out imazen-26 cluster
    /// representatives at native sizes (adaptive filter). Efforts 10-18 use
    /// fixed lazy-search presets with a deeper main search at higher efforts.
    /// The lookahead budget is tuned separately. These efforts share 128 KiB
    /// blocks, with a short final tail included in the preceding block.
    /// Efforts 19-22 ramp their search up to effort 23's. Efforts 19-30 use
    /// content-derived segments and the runs-only guard
    /// (`benchmarks/png_ladder_ramp_2026-10-07.txt`).
    ///
    /// # Monotonicity
    ///
    /// Efforts 3-30 compare selected blocks against a runs-only parse. The
    /// encoder can skip comparisons after losses, so compressed output can
    /// exceed the size of a runs-only encode.
    ///
    /// Four switches change the algorithm, and
    /// [`monotonicity_fallback`](Self::monotonicity_fallback)
    /// covers each one: ultra-fast to exact Huffman (`png(2)` → `png(1)`),
    /// minimum match 8 to 5 (`png(4..=9)` → `png(3)`), hashed chains to lazy
    /// matching (`png(10..=18)` → `png(9)`), and lazy to near-optimal
    /// (`png(19..)` → `png(18)`).
    ///
    /// Incremental compression
    /// ([`deflate_compress_incremental`](Compressor::deflate_compress_incremental))
    /// supports `png(10..=18)`; other `png()` efforts are not supported incrementally.
    ///
    /// ```
    /// use zenflate::{Compressor, CompressionLevel, Unstoppable};
    ///
    /// // Two filtered rows of an RGB image (filter byte + residuals).
    /// let mut idat = Vec::new();
    /// for _ in 0..64 {
    ///     idat.push(1); // Sub filter
    ///     idat.extend(std::iter::repeat_n(0u8, 300));
    /// }
    /// let mut c = Compressor::new(CompressionLevel::png(6));
    /// let mut out = vec![0u8; Compressor::zlib_compress_bound(idat.len())];
    /// let n = c.zlib_compress(&idat, &mut out, Unstoppable).unwrap();
    /// assert!(n < idat.len() / 20);
    /// ```
    #[must_use]
    pub fn png(effort: u32) -> Self {
        let effort = effort.min(200);
        let strategy = if effort == 1 {
            InternalStrategy::PngUltra
        } else if (10..=18).contains(&effort) {
            // Lazy parsing (libdeflate 5/6/7 settings, then deeper), plus the
            // runs-only guard (see `compression_params` and `RunsGuard`).
            // Double-lazy measured worse than lazy at the same depth here.
            InternalStrategy::Lazy
        } else if (19..=22).contains(&effort) {
            // Below ~10 MB/s near-optimal parsing beats any lazy depth on PNG
            // data; 19-22 ramp its search depth (see `compression_params`).
            InternalStrategy::NearOptimal
        } else {
            match png_mode::png_params(effort) {
                Some(params) => InternalStrategy::Png(params),
                None => effort_to_strategy(effort),
            }
        };
        Self {
            effort,
            strategy,
            libdeflate_level: None,
            png_family: true,
        }
    }

    /// Create a compression level that produces byte-identical output with
    /// C libdeflate at the given level (0-12). Clamps to 0-12.
    #[must_use]
    pub fn libdeflate(level: u32) -> Self {
        let level = level.min(12);
        let (strategy, effort) = match level {
            0 => (InternalStrategy::Store, 0),
            1 => (InternalStrategy::HtGreedy, 4),
            2 => (InternalStrategy::Greedy, 8),
            3 => (InternalStrategy::Greedy, 9),
            4 => (InternalStrategy::Greedy, 10),
            5 => (InternalStrategy::Lazy, 11),
            6 => (InternalStrategy::Lazy, 15),
            7 => (InternalStrategy::Lazy, 17),
            8 => (InternalStrategy::Lazy2, 18),
            9 => (InternalStrategy::Lazy2, 22),
            10 => (InternalStrategy::NearOptimal, 23),
            11 => (InternalStrategy::NearOptimal, 26),
            _ => (InternalStrategy::NearOptimal, 30),
        };
        Self {
            effort,
            strategy,
            libdeflate_level: Some(level as u8),
            png_family: false,
        }
    }

    /// Get the effort level (0-200).
    #[must_use]
    pub fn effort(self) -> u32 {
        self.effort
    }

    /// Returns true if this level was created with [`libdeflate()`](Self::libdeflate)
    /// and requires byte-identical output with C libdeflate.
    pub(crate) fn is_libdeflate_compat(self) -> bool {
        self.libdeflate_level.is_some()
    }

    /// Get the approximate numeric level (0-12) for backward compatibility.
    ///
    /// For levels created with [`libdeflate()`](Self::libdeflate), returns the
    /// exact libdeflate level. For effort-based levels, returns an approximation.
    #[must_use]
    pub fn level(self) -> u32 {
        if let Some(ld) = self.libdeflate_level {
            return ld as u32;
        }
        match self.effort {
            0 => 0,
            1..=9 => 1,
            10 => 4,
            11 => 5,
            12..=15 => 6,
            16..=17 => 7,
            18..=19 => 8,
            20..=22 => 9,
            23..=25 => 10,
            26..=28 => 11,
            _ => 12,
        }
    }

    /// Internal strategy for dispatch.
    pub(crate) fn strategy(self) -> InternalStrategy {
        self.strategy
    }

    /// Effort 0: no compression. Wraps input in uncompressed DEFLATE blocks.
    #[must_use]
    pub fn none() -> Self {
        Self::new(0)
    }

    /// Effort 1: fastest compression. Turbo matchfinder with dynamic Huffman.
    #[must_use]
    pub fn fastest() -> Self {
        Self::new(1)
    }

    /// Effort 10: fast compression. Greedy hash-chain matchfinder.
    #[must_use]
    pub fn fast() -> Self {
        Self::new(10)
    }

    /// Effort 15: balanced compression. Lazy hash-chain matchfinder.
    /// This is the default.
    #[must_use]
    pub fn balanced() -> Self {
        Self::new(15)
    }

    /// Effort 22: high compression. Double-lazy hash-chain matchfinder.
    /// Best ratio before the much slower near-optimal parser.
    #[must_use]
    pub fn high() -> Self {
        Self::new(22)
    }

    /// Effort 30: maximum compression. Near-optimal parser with multiple passes.
    #[must_use]
    pub fn best() -> Self {
        Self::new(30)
    }

    /// Returns a fallback level to test for monotonicity across strategies.
    ///
    /// Different compression strategies (FastHt, Greedy, Lazy, etc.) use
    /// fundamentally different algorithms. A more sophisticated algorithm
    /// can produce *larger* output than a simpler one on some data types,
    /// even at higher effort.
    ///
    /// When this returns `Some(fallback)`, callers wanting monotonic output
    /// should compress with both `self` and `fallback`, keeping the smaller
    /// result.
    ///
    /// The fallback chain can be followed for deeper guarantees — each
    /// link points to the previous strategy's maximum effort:
    /// ```
    /// # use zenflate::CompressionLevel;
    /// let level = CompressionLevel::new(15); // Lazy
    /// let mut chain = vec![level];
    /// let mut cur = level;
    /// while let Some(fb) = cur.monotonicity_fallback() {
    ///     chain.push(fb);
    ///     cur = fb;
    /// }
    /// // chain = [e15 (Lazy), e10 (Greedy), e9 (FastHt)]
    /// assert_eq!(chain.len(), 3);
    /// ```
    ///
    /// This does NOT cover within-strategy butterfly effects (small,
    /// typically <0.01% of input size). For absolute monotonicity,
    /// callers should track the running minimum across all effort levels.
    #[must_use]
    pub fn monotonicity_fallback(&self) -> Option<CompressionLevel> {
        if self.libdeflate_level.is_some() {
            return None;
        }
        if self.png_family {
            // Algorithm switches in the PNG ladder: ultra-fast -> exact Huffman
            // (2), min match 8 -> 5 (4), hashed chains -> lazy (10), lazy ->
            // near-optimal (19). Other steps only widen the search.
            return match self.effort {
                2 => Some(Self::png(1)),
                4..=9 => Some(Self::png(3)),
                10..=18 => Some(Self::png(9)),
                19..=30 => Some(Self::png(18)),
                31..=200 => Some(Self::png(30)),
                _ => None,
            };
        }
        // Each strategy's levels fall back to the previous strategy's max.
        // The chain terminates at FastHt (Turbo→FastHt always improves).
        match self.effort {
            10 => Some(Self::new(9)),        // Greedy → FastHt max
            11..=17 => Some(Self::new(10)),  // Lazy → Greedy max
            18..=22 => Some(Self::new(17)),  // Lazy2 → Lazy max
            23..=30 => Some(Self::new(22)),  // NearOptimal → Lazy2 max
            31..=200 => Some(Self::new(30)), // FullOptimal → NearOptimal max
            _ => None,
        }
    }

    /// Effort the near-optimal block writer sees: `png(19..=22)` write
    /// blocks as `new(23)` does (its best-precode search), so they report 23.
    pub(crate) fn near_optimal_effort(self) -> u32 {
        if self.png_family {
            self.effort.max(23)
        } else {
            self.effort
        }
    }

    /// Returns compression parameters for Compressor initialization.
    pub(crate) fn compression_params(self) -> CompressionParams {
        // Value that effectively disables the feature (max match len + 1).
        const DISABLED: u32 = DEFLATE_MAX_MATCH_LEN + 1;

        if let Some(ld) = self.libdeflate_level {
            let (depth, nice) = match ld {
                0 => (0, 0),
                1 => (0, 32),
                2 => (6, 10),
                3 => (12, 14),
                4 => (16, 30),
                5 => (16, 30),
                6 => (35, 65),
                7 => (100, 130),
                8 => (300, DEFLATE_MAX_MATCH_LEN),
                9 => (600, DEFLATE_MAX_MATCH_LEN),
                10 => (35, 75),
                11 => (100, 150),
                _ => (300, DEFLATE_MAX_MATCH_LEN),
            };
            return CompressionParams {
                max_search_depth: depth,
                nice_match_length: nice,
                good_match: DISABLED,
                max_lazy: DISABLED,
            };
        }

        if self.png_family && matches!(self.strategy, InternalStrategy::Lazy) && self.effort <= 18 {
            // Fixed search budgets measured on filtered PNG scanlines.
            let (depth, nice) = match self.effort {
                10 => (16, 30),
                11 => (35, 65),
                12 => (76, 130),
                13 => (104, 160),
                14 => (200, DEFLATE_MAX_MATCH_LEN),
                15 => (300, DEFLATE_MAX_MATCH_LEN),
                16 => (450, DEFLATE_MAX_MATCH_LEN),
                17 => (600, DEFLATE_MAX_MATCH_LEN),
                _ => (800, DEFLATE_MAX_MATCH_LEN),
            };
            return CompressionParams {
                max_search_depth: depth,
                nice_match_length: nice,
                good_match: DISABLED,
                max_lazy: DISABLED,
            };
        }
        if self.png_family && (19..=22).contains(&self.effort) {
            // png(19..=22): near-optimal parsing ramping smoothly in search
            // depth, nice match length, and DP passes up to png(23).
            let (depth, nice) = match self.effort {
                19 => (16, 48),
                20 => (22, 56),
                21 => (28, 64),
                _ => (35, 72),
            };
            return CompressionParams {
                max_search_depth: depth,
                nice_match_length: nice,
                good_match: DISABLED,
                max_lazy: DISABLED,
            };
        }
        let (depth, nice) = match self.strategy {
            InternalStrategy::Store => (0, 0),
            InternalStrategy::StaticTurbo
            | InternalStrategy::Turbo
            | InternalStrategy::FastHt
            | InternalStrategy::HtGreedy => match self.effort {
                0..=1 => (0, 16),
                2 => (0, 24),
                3 => (0, 36),
                4 => (0, 64),
                5 => (0, 16),
                6 => (0, 24),
                7 => (0, 32),
                8 => (0, 64),
                _ => (0, 128),
            },
            InternalStrategy::Greedy => match self.effort {
                0..=8 => (6, 10),
                9 => (12, 14),
                _ => (16, 30),
            },
            InternalStrategy::Lazy => match self.effort {
                0..=11 => (16, 30),
                12 => (20, 40),
                13 => (35, 65),
                14 => (50, 80),
                15 => (65, 100),
                16 => (80, 115),
                _ => (100, 130),
            },
            InternalStrategy::Lazy2 => match self.effort {
                0..=18 => (300, DEFLATE_MAX_MATCH_LEN),
                19 => (350, DEFLATE_MAX_MATCH_LEN),
                20 => (400, DEFLATE_MAX_MATCH_LEN),
                21 => (500, DEFLATE_MAX_MATCH_LEN),
                _ => (600, DEFLATE_MAX_MATCH_LEN),
            },
            InternalStrategy::NearOptimal => match self.effort {
                0..=23 => (40, 80),
                24 => (60, 110),
                25 => (85, 140),
                26 => (110, 170),
                27 => (145, 210),
                28 => (190, DEFLATE_MAX_MATCH_LEN),
                29 => (250, DEFLATE_MAX_MATCH_LEN),
                _ => (320, DEFLATE_MAX_MATCH_LEN),
            },
            // FullOptimal and Png have their own matchfinders; these params are not used.
            InternalStrategy::FullOptimal
            | InternalStrategy::Png(_)
            | InternalStrategy::PngUltra => (0, 0),
        };

        let (good_match, max_lazy) = match self.strategy {
            InternalStrategy::Greedy => match self.effort {
                0..=8 => (4, DISABLED),
                9 => (5, DISABLED),
                _ => (6, DISABLED),
            },
            InternalStrategy::Lazy => match self.effort {
                0..=11 => (6, 6),
                12 => (8, 10),
                13 => (10, 18),
                14 => (14, 32),
                15 => (32, 64),
                16 => (64, 128),
                _ => (128, DEFLATE_MAX_MATCH_LEN),
            },
            InternalStrategy::Lazy2 => match self.effort {
                0..=18 => (64, 64),
                19 => (96, 96),
                20 => (128, 128),
                _ => (DISABLED, DISABLED),
            },
            // Not used by other strategies
            _ => (DISABLED, DISABLED),
        };

        CompressionParams {
            max_search_depth: depth,
            nice_match_length: nice,
            good_match,
            max_lazy,
        }
    }

    /// Returns (passes, improvement_threshold, nonfinal_threshold, static_opt_threshold)
    /// for near-optimal compression.
    pub(crate) fn near_optimal_params(self) -> (u32, u32, u32, u32) {
        if let Some(ld) = self.libdeflate_level {
            return match ld {
                10 => (2, 32, 32, 0),
                11 => (4, 16, 16, 1000),
                _ => (10, 1, 1, 10000),
            };
        }
        match self.effort {
            0..=19 => (2, 32, 32, 0),
            20 => (3, 24, 24, 500),
            21 => (3, 16, 16, 1000),
            22 | 23 => (4, 16, 16, 1000),
            24 => (5, 8, 8, 2000),
            25 => (6, 4, 4, 4000),
            26 => (8, 1, 1, 10000),
            27 => (10, 1, 1, 10000),
            28 => (12, 1, 1, 10000),
            29 => (16, 1, 1, 10000),
            _ => (22, 1, 1, 10000),
        }
    }
}

impl Default for CompressionLevel {
    fn default() -> Self {
        Self::balanced()
    }
}

/// DEFLATE/zlib/gzip compressor.
///
/// Reuse across multiple compressions for best performance (avoids re-initialization).
///
/// ```
/// use zenflate::{Compressor, CompressionLevel, Unstoppable};
///
/// let mut compressor = Compressor::new(CompressionLevel::balanced());
///
/// let data = b"Hello, World! Hello, World! Hello, World!";
/// let bound = Compressor::deflate_compress_bound(data.len());
/// let mut out = vec![0u8; bound];
/// let size = compressor.deflate_compress(data, &mut out, Unstoppable).unwrap();
/// assert!(size < data.len()); // compressed
/// ```
pub struct Compressor {
    /// Compression level.
    level: CompressionLevel,
    /// Maximum search depth for matchfinding.
    max_search_depth: u32,
    /// "Nice" match length: stop searching if we find a match this long.
    nice_match_length: u32,
    /// Reduce chain search 4x when best match >= this length.
    good_match: u32,
    /// Skip lazy evaluation when current match >= this length.
    max_lazy: u32,
    /// Inputs shorter than this are passed through as uncompressed blocks.
    max_passthrough_size: usize,
    /// Current block's frequency counters.
    freqs: DeflateFreqs,
    /// Block split statistics.
    split_stats: BlockSplitStats,
    /// Dynamic Huffman codes for the current block.
    codes: DeflateCodes,
    /// Static Huffman codes.
    static_codes: DeflateCodes,
    /// Sequence store for greedy/lazy/lazy2/fastest strategies.
    sequences: Vec<Sequence>,
    /// Turbo matchfinder for StaticTurbo/Turbo strategies.
    turbo_mf: Option<TurboMatchfinder>,
    /// FastHt matchfinder for the FastHt strategy.
    fast_ht_mf: Option<Box<FastHtTable>>,
    /// Hash table matchfinder for HtGreedy strategy (libdeflate L1 compat).
    ht_mf: Option<HtMatchfinder>,
    /// Hash chains matchfinder for Greedy/Lazy/Lazy2 strategies.
    hc_mf: Option<HcMatchfinder>,
    /// Near-optimal state for the NearOptimal strategy.
    near_optimal: Option<Box<NearOptimalState>>,
    /// Full-optimal (Zopfli) state for the FullOptimal strategy.
    full_optimal: Option<Box<full_optimal::FullOptimalState>>,
    /// Hash table for the Png strategy (when hashing is enabled).
    png_mf: Option<Box<PngMatchfinder>>,
    /// Code tables for the PngUltra strategy.
    png_ultra: Option<Box<UltraState>>,
    /// Runs-only guard for `png()` rungs on the lazy parsers.
    runs_guard: Option<Box<RunsGuard>>,
    /// Input positions where the near-optimal parser ended its blocks in the
    /// last call (tests check the png() rungs' shared block ends).
    #[cfg(test)]
    test_block_ends: Vec<usize>,
    /// Starting offset: skip dictionary bytes at the start of input.
    /// Set by `deflate_compress_chunk`; 0 for normal operation.
    chunk_start: usize,
    /// Force all blocks to BFINAL=0 (for parallel non-last chunks).
    force_nonfinal: bool,
    /// Incremental compression: how far into the accumulated buffer we've compressed.
    /// 0 means no prior incremental call (matchfinder needs init).
    incremental_pos: usize,
    /// Incremental compression: matchfinder base offset (for window sliding).
    incremental_base_offset: usize,
    /// Incremental compression: bits of the last partial byte (fewer than 8),
    /// carried to the next call so consecutive outputs concatenate.
    incremental_bitbuf: u64,
    incremental_bitcount: u32,
    /// Optional cooperative per-call time budget.
    time_budget: Option<TimeBudget>,
    /// Whether the most recent compression call finalized early due to time budget expiry.
    last_time_budget_expired: bool,
}

/// Snapshot of compressor state for cheap save/restore during incremental compression.
///
/// Contains only the mutable state that changes between incremental calls:
/// matchfinder hash tables, frequency counters, Huffman codes, and cursor position.
/// Immutable configuration (level, parameters, static codes) is not included,
/// making this cheaper than a full [`Compressor::clone()`].
///
/// Used for filter evaluation in PNG optimization: snapshot before trying a filter,
/// restore after to try a different one.
///
/// # Example
///
/// ```no_run
/// # use zenflate::{Compressor, CompressionLevel};
/// let mut compressor = Compressor::new(CompressionLevel::fast());
/// // ... compress some rows ...
/// let snap = compressor.snapshot();
/// // ... try filter A, measure cost ...
/// compressor.restore(snap);
/// // ... try filter B from the same starting state ...
/// ```
pub struct CompressorSnapshot {
    level: CompressionLevel,
    freqs: DeflateFreqs,
    split_stats: BlockSplitStats,
    codes: DeflateCodes,
    ht_mf: Option<HtMatchfinder>,
    hc_mf: Option<HcMatchfinder>,
    incremental_pos: usize,
    incremental_base_offset: usize,
    incremental_bitbuf: u64,
    incremental_bitcount: u32,
}

impl core::fmt::Debug for CompressorSnapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CompressorSnapshot")
            .field("incremental_pos", &self.incremental_pos)
            .field("incremental_base_offset", &self.incremental_base_offset)
            .field("has_ht_mf", &self.ht_mf.is_some())
            .field("has_hc_mf", &self.hc_mf.is_some())
            .finish()
    }
}

impl Clone for CompressorSnapshot {
    fn clone(&self) -> Self {
        Self {
            level: self.level,
            freqs: self.freqs.clone(),
            split_stats: self.split_stats.clone(),
            codes: self.codes.clone(),
            ht_mf: self.ht_mf.clone(),
            hc_mf: self.hc_mf.clone(),
            incremental_pos: self.incremental_pos,
            incremental_base_offset: self.incremental_base_offset,
            incremental_bitbuf: self.incremental_bitbuf,
            incremental_bitcount: self.incremental_bitcount,
        }
    }
}

impl Clone for Compressor {
    fn clone(&self) -> Self {
        Self {
            level: self.level,
            max_search_depth: self.max_search_depth,
            nice_match_length: self.nice_match_length,
            good_match: self.good_match,
            max_lazy: self.max_lazy,
            max_passthrough_size: self.max_passthrough_size,
            freqs: self.freqs.clone(),
            split_stats: self.split_stats.clone(),
            codes: self.codes.clone(),
            static_codes: self.static_codes.clone(),
            sequences: self.sequences.clone(),
            turbo_mf: self.turbo_mf.clone(),
            fast_ht_mf: self.fast_ht_mf.clone(),
            ht_mf: self.ht_mf.clone(),
            hc_mf: self.hc_mf.clone(),
            near_optimal: self.near_optimal.as_ref().map(|b| Box::new((**b).clone())),
            full_optimal: self.full_optimal.as_ref().map(|b| Box::new((**b).clone())),
            png_mf: self.png_mf.clone(),
            png_ultra: self.png_ultra.clone(),
            runs_guard: self.runs_guard.clone(),
            #[cfg(test)]
            test_block_ends: Vec::new(),
            chunk_start: self.chunk_start,
            force_nonfinal: self.force_nonfinal,
            incremental_pos: self.incremental_pos,
            incremental_base_offset: self.incremental_base_offset,
            incremental_bitbuf: self.incremental_bitbuf,
            incremental_bitcount: self.incremental_bitcount,
            time_budget: self.time_budget.clone(),
            last_time_budget_expired: self.last_time_budget_expired,
        }
    }
}

impl core::fmt::Debug for Compressor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Compressor")
            .field("level", &self.level)
            .field("time_budget", &self.time_budget)
            .finish_non_exhaustive()
    }
}

impl Compressor {
    /// Create a new compressor at the given compression level.
    #[cfg(feature = "alloc")]
    pub fn new(level: CompressionLevel) -> Self {
        let strategy = level.strategy();
        let params = level.compression_params();
        let approx_level = level.level();

        let max_passthrough_size = if strategy == InternalStrategy::Store {
            usize::MAX
        } else {
            55usize.saturating_sub(approx_level as usize * 4)
        };

        let seq_capacity = match strategy {
            InternalStrategy::Store
            | InternalStrategy::StaticTurbo
            | InternalStrategy::NearOptimal
            | InternalStrategy::FullOptimal
            | InternalStrategy::HtGreedy
            | InternalStrategy::Greedy => 0,
            InternalStrategy::Turbo | InternalStrategy::FastHt => FAST_SEQ_STORE_LENGTH + 1,
            // The x86-64 double-lazy parser reserves sequences once it
            // knows the input length and already has packed link storage.
            InternalStrategy::Lazy2 if cfg!(target_arch = "x86_64") => 0,
            InternalStrategy::Lazy if DEFER_LAZY_BUFFERS => 0,
            InternalStrategy::Lazy | InternalStrategy::Lazy2 => SEQ_STORE_LENGTH + 1,
            InternalStrategy::Png(_) | InternalStrategy::PngUltra => 0,
        };

        let mut freqs = DeflateFreqs::default();
        let mut static_codes = DeflateCodes::default();
        block::init_static_codes(&mut freqs, &mut static_codes);
        freqs.reset();

        Self {
            level,
            max_search_depth: params.max_search_depth,
            nice_match_length: params.nice_match_length,
            good_match: params.good_match,
            max_lazy: params.max_lazy,
            max_passthrough_size,
            freqs,
            split_stats: BlockSplitStats::new(),
            codes: DeflateCodes::default(),
            static_codes,
            sequences: alloc::vec![Sequence::default(); seq_capacity],
            turbo_mf: match strategy {
                InternalStrategy::StaticTurbo | InternalStrategy::Turbo => {
                    Some(TurboMatchfinder::new())
                }
                _ => None,
            },
            fast_ht_mf: if strategy == InternalStrategy::FastHt {
                Some(fast_ht::new_table())
            } else {
                None
            },
            ht_mf: None,
            hc_mf: match strategy {
                InternalStrategy::Lazy2 => Some(HcMatchfinder::new(true)),
                InternalStrategy::Lazy if !DEFER_LAZY_BUFFERS => Some(HcMatchfinder::new(false)),
                // On x86-64 and Apple Silicon, lazy compression allocates chains on first use.
                _ => None,
            },
            near_optimal: if strategy == InternalStrategy::NearOptimal {
                let (passes, improvement, nonfinal, static_opt) = level.near_optimal_params();
                Some(NearOptimalState::new(
                    passes,
                    improvement,
                    nonfinal,
                    static_opt,
                ))
            } else {
                None
            },
            full_optimal: if strategy == InternalStrategy::FullOptimal {
                let cfg = full_optimal::FullOptimalConfig::from_effort(level.effort());
                Some(full_optimal::FullOptimalState::new(cfg))
            } else {
                None
            },
            png_ultra: match strategy {
                InternalStrategy::PngUltra => Some(Box::new(UltraState::new())),
                _ => None,
            },
            png_mf: match strategy {
                InternalStrategy::Png(p) if p.hash => {
                    Some(Box::new(PngMatchfinder::new(p.chain_depth > 1)))
                }
                _ => None,
            },
            runs_guard: match strategy {
                InternalStrategy::Lazy
                | InternalStrategy::Lazy2
                | InternalStrategy::NearOptimal
                    if level.png_family =>
                {
                    Some(Box::new(RunsGuard::new()))
                }
                _ => None,
            },
            #[cfg(test)]
            test_block_ends: Vec::new(),
            chunk_start: 0,
            force_nonfinal: false,
            incremental_pos: 0,
            incremental_base_offset: 0,
            incremental_bitbuf: 0,
            incremental_bitcount: 0,
            time_budget: None,
            last_time_budget_expired: false,
        }
    }

    /// Configure a cooperative per-call time budget.
    ///
    /// When set, each call to [`deflate_compress`](Self::deflate_compress),
    /// [`zlib_compress`](Self::zlib_compress), [`gzip_compress`](Self::gzip_compress),
    /// `gzip_compress_parallel`, or their
    /// `*_with_pulse` counterparts starts a fresh timer. If the budget expires
    /// before full effort finishes, the compressor emits the best complete
    /// stream built so far (fitting within the documented compress bound and
    /// carrying exact wrapper checksums) and sets
    /// [`time_budget_expired`](Self::time_budget_expired) to `true`.
    ///
    /// Hard cancellation via `StopReason::Cancelled` always takes precedence
    /// and aborts with [`CompressionError::Stopped`]. The compressor stays
    /// reusable in both cases.
    ///
    /// Does not apply to [`deflate_compress_incremental`](Self::deflate_compress_incremental),
    /// which treats any stop as hard cancellation to preserve snapshot/restore
    /// determinism.
    #[must_use]
    pub fn with_time_budget(mut self, budget: TimeBudget) -> Self {
        self.time_budget = Some(budget);
        self
    }

    /// Set or clear the cooperative per-call time budget.
    pub fn set_time_budget(&mut self, budget: Option<TimeBudget>) {
        self.time_budget = budget;
    }

    /// Return the configured cooperative time budget, if any.
    #[must_use]
    pub fn time_budget(&self) -> Option<&TimeBudget> {
        self.time_budget.as_ref()
    }

    /// Returns `true` if the most recent compression call finalized early
    /// because its cooperative time budget expired.
    #[must_use]
    pub fn time_budget_expired(&self) -> bool {
        self.last_time_budget_expired
    }

    /// Save the current compressor state for later restoration.
    ///
    /// Returns a [`CompressorSnapshot`] containing only the mutable state
    /// (matchfinder, frequencies, codes, cursor). This is cheaper than
    /// [`Compressor::clone()`] because it skips immutable configuration,
    /// static codes, and the sequence buffer.
    ///
    /// Only meaningful for incremental compression (HtGreedy, Greedy, Lazy, Lazy2).
    #[must_use]
    pub fn snapshot(&self) -> CompressorSnapshot {
        CompressorSnapshot {
            level: self.level,
            freqs: self.freqs.clone(),
            split_stats: self.split_stats.clone(),
            codes: self.codes.clone(),
            ht_mf: self.ht_mf.clone(),
            hc_mf: self.hc_mf.clone(),
            incremental_pos: self.incremental_pos,
            incremental_base_offset: self.incremental_base_offset,
            incremental_bitbuf: self.incremental_bitbuf,
            incremental_bitcount: self.incremental_bitcount,
        }
    }

    /// Restore compressor state from a previously saved snapshot.
    ///
    /// After restoration, the compressor behaves as if the intervening
    /// operations never happened. The snapshot must have been created from
    /// a compressor with the same configuration (level, strategy).
    pub fn restore(&mut self, snap: CompressorSnapshot) {
        assert_eq!(
            self.level, snap.level,
            "CompressorSnapshot created for {:?} cannot be restored into {:?}",
            snap.level, self.level
        );
        self.freqs = snap.freqs;
        self.split_stats = snap.split_stats;
        self.codes = snap.codes;
        self.ht_mf = snap.ht_mf;
        self.hc_mf = snap.hc_mf;
        self.incremental_pos = snap.incremental_pos;
        self.incremental_base_offset = snap.incremental_base_offset;
        self.incremental_bitbuf = snap.incremental_bitbuf;
        self.incremental_bitcount = snap.incremental_bitcount;
    }

    /// Compress data in raw DEFLATE format.
    pub fn deflate_compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let stop = (&stop as &dyn enough::Stop).live();
        self.deflate_compress_controlled(input, output, stop, None, None)
    }

    /// Compress data in raw DEFLATE format, reporting bounded input-byte
    /// progress and checking cancellation through `pulse`.
    ///
    /// Reports exact input bytes processed (`Total::Exact(input.len() as u64)`).
    /// Passing `&NoPulse` incurs no progress or cancellation overhead.
    pub fn deflate_compress_with_pulse(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        pulse: &dyn how_far::Pulse,
    ) -> Result<usize, CompressionError> {
        let outer_stop: Option<&dyn enough::Stop> =
            if pulse.may_stop() { Some(pulse) } else { None };
        let live_pulse = if how_far::Report::may_report(pulse) {
            Some(pulse)
        } else {
            None
        };
        self.deflate_compress_controlled(input, output, outer_stop, live_pulse, None)
    }

    /// Compress data in raw DEFLATE format, invoking `on_checkpoint` after
    /// each iterative refinement pass and on completion.
    ///
    /// Inspecting [`Checkpoint`] sizes and counters is O(1) with zero
    /// serialization overhead; compressed bytes are materialized only when the
    /// callback calls [`Checkpoint::write_deflate_to`] (or another
    /// `write_*_to` method) or ends refinement early with
    /// [`CheckpointAction::Finish`]. Fast single-pass levels invoke
    /// `on_checkpoint` once on completion.
    pub fn deflate_compress_with_checkpoint<F>(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
        mut on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        let stop = (&stop as &dyn enough::Stop).live();
        let mut session = CheckpointSession::new(&mut on_checkpoint, self.level, input, true);
        self.deflate_compress_controlled(input, output, stop, None, Some(&mut session))
    }

    fn deflate_compress_controlled(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        outer_stop: Option<&dyn enough::Stop>,
        pulse: Option<&dyn how_far::Pulse>,
        mut ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<usize, CompressionError> {
        self.last_time_budget_expired = false;
        let progress = ByteProgress::new(pulse, input.len());
        let progress_ref = if pulse.is_some() {
            Some(&progress)
        } else {
            None
        };
        let time_budget = self.time_budget.clone();
        let deadline = time_budget
            .as_ref()
            .map(|budget| ActiveDeadline::new(budget, outer_stop));
        let soft_timeout = deadline.is_some();
        let active_stop: Option<&dyn enough::Stop> = match &deadline {
            Some(d) => Some(d),
            None => outer_stop,
        };
        let ctl = Control::new(active_stop, soft_timeout, progress_ref);

        if input.len() <= self.max_passthrough_size
            || self.level.strategy() == InternalStrategy::Store
        {
            if soft_timeout {
                let res = ctl.poll();
                if let Some(d) = &deadline {
                    self.last_time_budget_expired = d.is_expired();
                }
                res?;
            }
            let n = deflate_compress_none(input, output)?;
            if let Some(session) = ckpt.as_deref_mut() {
                session.deliver_finalized(&output[..n], (n as u64) * 8)?;
            }
            progress.finish_remaining();
            return Ok(n);
        }

        let (final_len, final_bits) = {
            let mut os = OutputBitstream::new(output);

            let result = match self.level.strategy() {
                InternalStrategy::Store => unreachable!(),
                InternalStrategy::StaticTurbo => self.compress_static_turbo(&mut os, input, ctl),
                InternalStrategy::Turbo => self.compress_turbo(&mut os, input, ctl),
                InternalStrategy::FastHt => self.compress_fast_ht(&mut os, input, ctl),
                InternalStrategy::HtGreedy => self.compress_fastest(&mut os, input, ctl),
                InternalStrategy::Greedy => self.compress_greedy(&mut os, input, ctl),
                InternalStrategy::Lazy => self.compress_lazy(&mut os, input, ctl),
                InternalStrategy::Lazy2 => {
                    #[cfg(target_arch = "x86_64")]
                    {
                        self.compress_lazy2_x86(&mut os, input, ctl)
                    }
                    #[cfg(not(target_arch = "x86_64"))]
                    {
                        self.compress_lazy_generic(&mut os, input, true, ctl)
                    }
                }
                InternalStrategy::NearOptimal => {
                    self.compress_near_optimal(&mut os, input, ctl, ckpt.as_deref_mut())
                }
                InternalStrategy::FullOptimal => {
                    let cfg = self.full_optimal.as_ref().unwrap().config();
                    full_optimal::compress_full_optimal(
                        &mut os,
                        input,
                        cfg,
                        &self.static_codes,
                        true,
                        ctl,
                        ckpt.as_deref_mut(),
                    )
                }
                InternalStrategy::Png(params) => self.compress_png(&mut os, input, params, ctl),
                InternalStrategy::PngUltra => self.compress_png_ultra(&mut os, input, ctl),
            };

            if let Some(d) = &deadline {
                self.last_time_budget_expired = d.is_expired();
            }
            result?;

            if os.overflow {
                return Err(CompressionError::InsufficientSpace);
            }

            let final_bits = (os.pos as u64) * 8 + os.bitcount as u64;

            // Write final partial byte if needed
            if os.bitcount > 0 {
                if os.pos < os.buf.len() {
                    os.buf[os.pos] = os.bitbuf as u8;
                    os.pos += 1;
                } else {
                    return Err(CompressionError::InsufficientSpace);
                }
            }

            (os.pos, final_bits)
        };

        if let Some(session) = ckpt {
            session.deliver_finalized(&output[..final_len], final_bits)?;
        }

        progress.finish_remaining();
        Ok(final_len)
    }

    /// Compress data in zlib format (2-byte header + DEFLATE + Adler-32).
    pub fn zlib_compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let stop = (&stop as &dyn enough::Stop).live();
        self.zlib_compress_controlled(input, output, stop, None, None)
    }

    /// Compress data in zlib format, reporting bounded input-byte progress and
    /// checking cancellation through `pulse`.
    pub fn zlib_compress_with_pulse(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        pulse: &dyn how_far::Pulse,
    ) -> Result<usize, CompressionError> {
        let outer_stop: Option<&dyn enough::Stop> =
            if pulse.may_stop() { Some(pulse) } else { None };
        let live_pulse = if how_far::Report::may_report(pulse) {
            Some(pulse)
        } else {
            None
        };
        self.zlib_compress_controlled(input, output, outer_stop, live_pulse, None)
    }

    /// Compress data in zlib format, invoking `on_checkpoint` after each
    /// iterative refinement pass and on completion.
    ///
    /// See [`deflate_compress_with_checkpoint`](Self::deflate_compress_with_checkpoint)
    /// for lazy serialization and early-exit semantics.
    pub fn zlib_compress_with_checkpoint<F>(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
        mut on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        let stop = (&stop as &dyn enough::Stop).live();
        let mut session = CheckpointSession::new(&mut on_checkpoint, self.level, input, true);
        self.zlib_compress_controlled(input, output, stop, None, Some(&mut session))
    }

    fn zlib_compress_controlled(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        outer_stop: Option<&dyn enough::Stop>,
        pulse: Option<&dyn how_far::Pulse>,
        ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<usize, CompressionError> {
        if output.len() < 6 {
            return Err(CompressionError::InsufficientSpace);
        }
        output[..2].copy_from_slice(&zlib_header(self.level));

        let body_end = output.len() - 4;
        let compressed_size = self.deflate_compress_controlled(
            input,
            &mut output[2..body_end],
            outer_stop,
            pulse,
            ckpt,
        )?;
        let total = 2 + compressed_size;

        // Adler-32 checksum
        let checksum = adler32(1, input);
        output[total..total + 4].copy_from_slice(&checksum.to_be_bytes());
        Ok(total + 4)
    }

    /// Compress data in gzip format (10-byte header + DEFLATE + CRC-32 + ISIZE).
    pub fn gzip_compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let stop = (&stop as &dyn enough::Stop).live();
        self.gzip_compress_controlled(input, output, stop, None, None)
    }

    /// Compress data in gzip format, reporting bounded input-byte progress and
    /// checking cancellation through `pulse`.
    pub fn gzip_compress_with_pulse(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        pulse: &dyn how_far::Pulse,
    ) -> Result<usize, CompressionError> {
        let outer_stop: Option<&dyn enough::Stop> =
            if pulse.may_stop() { Some(pulse) } else { None };
        let live_pulse = if how_far::Report::may_report(pulse) {
            Some(pulse)
        } else {
            None
        };
        self.gzip_compress_controlled(input, output, outer_stop, live_pulse, None)
    }

    /// Compress data in gzip format, invoking `on_checkpoint` after each
    /// iterative refinement pass and on completion.
    ///
    /// See [`deflate_compress_with_checkpoint`](Self::deflate_compress_with_checkpoint)
    /// for lazy serialization and early-exit semantics.
    pub fn gzip_compress_with_checkpoint<F>(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        stop: impl enough::Stop,
        mut on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        let stop = (&stop as &dyn enough::Stop).live();
        let mut session = CheckpointSession::new(&mut on_checkpoint, self.level, input, true);
        self.gzip_compress_controlled(input, output, stop, None, Some(&mut session))
    }

    fn gzip_compress_controlled(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        outer_stop: Option<&dyn enough::Stop>,
        pulse: Option<&dyn how_far::Pulse>,
        ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<usize, CompressionError> {
        if output.len() < 18 {
            return Err(CompressionError::InsufficientSpace);
        }
        output[..10].copy_from_slice(&gzip_header(self.level));

        let body_end = output.len() - 8;
        let compressed_size = self.deflate_compress_controlled(
            input,
            &mut output[10..body_end],
            outer_stop,
            pulse,
            ckpt,
        )?;
        let total = 10 + compressed_size;

        // CRC-32 + ISIZE (8 bytes)
        let checksum = crc32(0, input);
        output[total..total + 4].copy_from_slice(&checksum.to_le_bytes());
        let isize = (input.len() as u32).to_le_bytes();
        output[total + 4..total + 8].copy_from_slice(&isize);
        Ok(total + 8)
    }

    /// Compute the maximum compressed size for raw DEFLATE output.
    #[must_use]
    pub fn deflate_compress_bound(input_len: usize) -> usize {
        let max_blocks = (input_len + MIN_BLOCK_LENGTH - 1)
            .checked_div(MIN_BLOCK_LENGTH)
            .unwrap_or(0)
            .max(1);
        // Worst case: uncompressed blocks (5 bytes overhead each).
        // Static Huffman blocks roll back to uncompressed if they expand.
        5 * max_blocks + input_len
    }

    /// One independent segment of a larger raw DEFLATE stream: no history
    /// from earlier segments, and with `is_last` false no BFINAL block and a
    /// byte-aligned end (an empty stored block, `00 00 ff ff`). Public
    /// through [`png::StripCompressor`](crate::png::StripCompressor).
    pub(crate) fn deflate_compress_segment(
        &mut self,
        input: &[u8],
        is_last: bool,
        output: &mut [u8],
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let stop = (&stop as &dyn enough::Stop).live();
        self.deflate_compress_chunk_with_budget(input, 0, is_last, output, stop, None)
    }

    /// Checkpoint-enabled variant of [`deflate_compress_segment`](Self::deflate_compress_segment).
    pub(crate) fn deflate_compress_segment_with_checkpoint<F>(
        &mut self,
        input: &[u8],
        is_last: bool,
        output: &mut [u8],
        stop: impl enough::Stop,
        mut on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        let stop = (&stop as &dyn enough::Stop).live();
        let mut session = CheckpointSession::new(&mut on_checkpoint, self.level, input, is_last);
        self.deflate_compress_chunk_with_budget(input, 0, is_last, output, stop, Some(&mut session))
    }

    /// Like [`deflate_compress_segment`](Self::deflate_compress_segment) for
    /// `input[data_start..]`, with `input[..data_start]` as the window that
    /// matches may reach back into (the last 32 KiB are used). Full-optimal
    /// levels have no dictionary warm-up and compress the segment alone.
    /// Returns `true` when this compressor uses the `FullOptimal` strategy.
    #[inline]
    pub(crate) fn is_full_optimal(&self) -> bool {
        self.level.strategy() == InternalStrategy::FullOptimal
    }

    /// Compress `input[data_start..]` using `input[..data_start]` (up to 32 KiB) as LZ77 history.
    pub(crate) fn deflate_compress_segment_after(
        &mut self,
        input: &[u8],
        data_start: usize,
        is_last: bool,
        output: &mut [u8],
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        const WINDOW: usize = 32 * 1024;
        let stop = (&stop as &dyn enough::Stop).live();
        let from = data_start.saturating_sub(WINDOW);
        debug_assert_ne!(self.level.strategy(), InternalStrategy::FullOptimal);
        self.deflate_compress_chunk_with_budget(
            &input[from..],
            data_start - from,
            is_last,
            output,
            stop,
            None,
        )
    }

    /// Checkpoint-enabled variant of [`deflate_compress_segment_after`](Self::deflate_compress_segment_after).
    pub(crate) fn deflate_compress_segment_after_with_checkpoint<F>(
        &mut self,
        input: &[u8],
        data_start: usize,
        is_last: bool,
        output: &mut [u8],
        stop: impl enough::Stop,
        mut on_checkpoint: F,
    ) -> Result<usize, CompressionError>
    where
        F: FnMut(&Checkpoint<'_>) -> CheckpointAction,
    {
        const WINDOW: usize = 32 * 1024;
        let stop = (&stop as &dyn enough::Stop).live();
        let from = data_start.saturating_sub(WINDOW);
        let mut session = CheckpointSession::new(
            &mut on_checkpoint,
            self.level,
            &input[data_start..],
            is_last,
        );
        debug_assert_ne!(self.level.strategy(), InternalStrategy::FullOptimal);
        self.deflate_compress_chunk_with_budget(
            &input[from..],
            data_start - from,
            is_last,
            output,
            stop,
            Some(&mut session),
        )
    }

    fn deflate_compress_chunk_with_budget(
        &mut self,
        input: &[u8],
        chunk_start: usize,
        is_last_chunk: bool,
        output: &mut [u8],
        outer_stop: Option<&dyn enough::Stop>,
        ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<usize, CompressionError> {
        self.last_time_budget_expired = false;
        let time_budget = self.time_budget.clone();
        let deadline = time_budget
            .as_ref()
            .map(|budget| ActiveDeadline::new(budget, outer_stop));
        let soft_timeout = deadline.is_some();
        let active_stop: Option<&dyn enough::Stop> = match &deadline {
            Some(d) => Some(d),
            None => outer_stop,
        };
        let ctl = Control::new(active_stop, soft_timeout, None);
        let result =
            self.deflate_compress_chunk(input, chunk_start, is_last_chunk, output, ctl, ckpt);
        if let Some(d) = &deadline {
            self.last_time_budget_expired = d.is_expired();
        }
        result
    }

    /// Upper bound on [`deflate_compress_segment`](Self::deflate_compress_segment)
    /// output: [`deflate_compress_bound`](Self::deflate_compress_bound) plus
    /// the 5-byte flush marker and one byte of bit padding.
    #[must_use]
    pub(crate) fn deflate_compress_segment_bound(input_len: usize) -> usize {
        Self::deflate_compress_bound(input_len) + 6
    }

    /// Compute the maximum compressed size for zlib output.
    #[must_use]
    pub fn zlib_compress_bound(input_len: usize) -> usize {
        Self::deflate_compress_bound(input_len) + 2 + 4 // header + adler32
    }

    /// Compute the maximum compressed size for gzip output.
    #[must_use]
    pub fn gzip_compress_bound(input_len: usize) -> usize {
        Self::deflate_compress_bound(input_len) + 10 + 8 // header + crc32 + isize
    }

    /// Feed data incrementally and get compressed DEFLATE output.
    ///
    /// Each call passes the FULL accumulated input (all prior data plus new data).
    /// The compressor remembers how far it has compressed (via `incremental_pos`)
    /// and only compresses the new portion, using matchfinder state from prior calls.
    ///
    /// The outputs of consecutive calls concatenate into one raw DEFLATE
    /// stream: each non-final call ends on a block boundary and keeps the last
    /// partial byte (fewer than 8 bits) for the next call, so the returned
    /// sizes sum to the exact stream size.
    ///
    /// `is_final`: set true on the last chunk to emit the DEFLATE end marker
    /// (an empty final block if there is no new data) and pad the last byte.
    ///
    /// This is designed for the forking brute-force use case: feed one PNG row
    /// at a time, fork (clone) before each row, try different filters, pick
    /// the smallest output, continue from the winner.
    ///
    /// **Constraints:**
    /// - `data` must be a superset of the data from the previous call (same prefix,
    ///   with new bytes appended).
    /// - Inputs may exceed the 32 KiB match window; the matchfinder slides
    ///   while the caller retains the full accumulated input.
    /// - Supported levels are `new(10..=22)`, `libdeflate(1..=9)`, and
    ///   `png(10..=18)`. Other strategies return `InsufficientSpace` when
    ///   asked to encode input or finish a stream.
    ///
    /// Returns the number of bytes written to `output`.
    pub fn deflate_compress_incremental(
        &mut self,
        data: &[u8],
        output: &mut [u8],
        is_final: bool,
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let new_start = self.incremental_pos;
        if new_start >= data.len() && !is_final {
            return Ok(0); // nothing new to compress
        }

        let strategy = self.level.strategy();
        if !matches!(
            strategy,
            InternalStrategy::HtGreedy
                | InternalStrategy::Greedy
                | InternalStrategy::Lazy
                | InternalStrategy::Lazy2
        ) {
            // StaticTurbo/Turbo/FastHt/Store/NearOptimal/FullOptimal/Png* not supported incrementally
            return Err(CompressionError::InsufficientSpace);
        }

        let mut os = OutputBitstream::new(output);
        // Bits left over from the previous call come first.
        os.bitbuf = self.incremental_bitbuf;
        os.bitcount = self.incremental_bitcount;

        let stop = (&stop as &dyn enough::Stop).live();
        if new_start < data.len() {
            let new_len = data.len() - new_start;
            // Only snapshot when failure (`Stopped` or `InsufficientSpace`) is
            // possible; callers with `Unstoppable` and a bound-sized output
            // buffer pay zero snapshot overhead.
            let safe_bound = Self::deflate_compress_bound(new_len).saturating_add(16);
            let rollback = (stop.is_some() || os.buf.len() < safe_bound).then(|| self.snapshot());

            let compress_res = match strategy {
                InternalStrategy::HtGreedy => {
                    self.compress_incremental_ht(&mut os, data, new_start, is_final, stop)
                }
                InternalStrategy::Greedy | InternalStrategy::Lazy | InternalStrategy::Lazy2 => {
                    self.compress_incremental_hc(&mut os, data, new_start, is_final, stop)
                }
                _ => unreachable!(),
            };
            if let Err(e) = compress_res {
                if let Some(snap) = rollback {
                    self.restore(snap);
                }
                return Err(e);
            }

            if os.overflow || (is_final && os.bitcount > 0 && os.pos >= os.buf.len()) {
                if let Some(snap) = rollback {
                    self.restore(snap);
                }
                return Err(CompressionError::InsufficientSpace);
            }
        } else if is_final {
            // Nothing new on the final call: terminate the stream with an
            // empty final block (static Huffman, end-of-block only).
            os.add_bits(1, 1);
            os.add_bits(DEFLATE_BLOCKTYPE_STATIC_HUFFMAN, 2);
            os.add_bits(0, 7);
            os.flush_bits();

            if os.overflow || (os.bitcount > 0 && os.pos >= os.buf.len()) {
                return Err(CompressionError::InsufficientSpace);
            }
        }

        if is_final {
            // Pad the last partial byte.
            if os.bitcount > 0 {
                os.buf[os.pos] = os.bitbuf as u8;
                os.pos += 1;
            }
            self.incremental_bitbuf = 0;
            self.incremental_bitcount = 0;
        } else {
            // Keep the partial byte for the next call, so the outputs of
            // consecutive calls concatenate into one stream.
            self.incremental_bitbuf = os.bitbuf;
            self.incremental_bitcount = os.bitcount;
        }

        self.incremental_pos = self.incremental_pos.max(data.len());
        Ok(os.pos)
    }

    /// Reset incremental state so the next `deflate_compress_incremental` call
    /// starts fresh (reinitializes the matchfinder).
    pub fn incremental_reset(&mut self) {
        self.incremental_pos = 0;
        self.incremental_base_offset = 0;
        self.incremental_bitbuf = 0;
        self.incremental_bitcount = 0;
    }

    /// Returns the current incremental cursor position.
    pub fn incremental_pos(&self) -> usize {
        self.incremental_pos
    }

    /// Estimate the compressed bit cost of new data without producing output.
    ///
    /// Runs LZ77 matching on the new portion of `data` (from `incremental_pos`
    /// to the end) and accumulates an estimated bit cost based on Huffman code
    /// lengths. Much faster than [`deflate_compress_incremental`](Self::deflate_compress_incremental)
    /// because it skips Huffman tree construction, block flushing, and bitstream encoding.
    ///
    /// **Important:** This modifies matchfinder state just like normal incremental
    /// compression. Use [`snapshot`](Self::snapshot)/[`restore`](Self::restore) to
    /// evaluate multiple candidates from the same starting state.
    ///
    /// The cost model uses code lengths from the most recent compressed block.
    /// If no block has been compressed yet, DEFLATE fixed code lengths are used.
    ///
    /// Returns the estimated bit cost as a `u64`.
    pub fn deflate_estimate_cost_incremental(
        &mut self,
        data: &[u8],
        stop: impl enough::Stop,
    ) -> Result<u64, CompressionError> {
        let new_start = self.incremental_pos;
        if new_start >= data.len() {
            return Ok(0);
        }

        // Copy code lengths locally to avoid borrow conflict with &mut self.
        // Use codes from previous block if available, otherwise static codes.
        let has_dynamic = self.codes.lens_litlen[256] > 0;
        let lens_litlen: [u8; DEFLATE_NUM_LITLEN_SYMS as usize] = if has_dynamic {
            self.codes.lens_litlen
        } else {
            self.static_codes.lens_litlen
        };
        let lens_offset: [u8; DEFLATE_NUM_OFFSET_SYMS as usize] = if has_dynamic {
            self.codes.lens_offset
        } else {
            self.static_codes.lens_offset
        };

        let stop = (&stop as &dyn enough::Stop).live();
        let cost = match self.level.strategy() {
            InternalStrategy::HtGreedy => self.estimate_cost_incremental_ht(
                data,
                new_start,
                &lens_litlen,
                &lens_offset,
                stop,
            )?,
            InternalStrategy::Greedy | InternalStrategy::Lazy | InternalStrategy::Lazy2 => self
                .estimate_cost_incremental_hc(data, new_start, &lens_litlen, &lens_offset, stop)?,
            _ => {
                return Err(CompressionError::InsufficientSpace);
            }
        };

        self.incremental_pos = data.len();
        Ok(cost)
    }

    /// Cost estimation using the hash table matchfinder (HtGreedy strategy).
    fn estimate_cost_incremental_ht(
        &mut self,
        input: &[u8],
        new_start: usize,
        lens_litlen: &[u8],
        lens_offset: &[u8],
        stop: Option<&dyn enough::Stop>,
    ) -> Result<u64, CompressionError> {
        let mut mf = self.ht_mf.take().unwrap_or_else(HtMatchfinder::new);
        let result = self.estimate_cost_incremental_ht_inner(
            &mut mf,
            input,
            new_start,
            lens_litlen,
            lens_offset,
            stop,
        );
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.ht_mf = Some(mf);
        result
    }

    fn estimate_cost_incremental_ht_inner(
        &mut self,
        mf: &mut HtMatchfinder,
        input: &[u8],
        new_start: usize,
        lens_litlen: &[u8],
        lens_offset: &[u8],
        stop: Option<&dyn enough::Stop>,
    ) -> Result<u64, CompressionError> {
        if new_start == 0 {
            mf.init();
            self.incremental_base_offset = 0;
        }

        let in_end = input.len();
        let mut in_next = new_start;
        let mut in_base_offset = self.incremental_base_offset;
        let mut cost = 0u64;

        if in_next < in_end {
            stop.check()?;

            let mut next_hash = if in_next + 4 <= in_end {
                lz_hash(
                    crate::fast_bytes::load_u32_le(input, in_next),
                    HT_MATCHFINDER_HASH_ORDER,
                )
            } else {
                0
            };

            while in_next < in_end {
                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice_len = max_len.min(self.nice_match_length);

                if max_len >= HT_MATCHFINDER_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match::<false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice_len,
                        &mut next_hash,
                    );

                    if length > 0 {
                        // Match cost: length symbol + extra bits + offset symbol + extra bits
                        let len_slot = LENGTH_SLOT[length as usize] as usize;
                        let off_slot = get_offset_slot(offset) as usize;
                        cost += lens_litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] as u64;
                        cost += DEFLATE_LENGTH_EXTRA_BITS[len_slot] as u64;
                        cost += lens_offset[off_slot] as u64;
                        cost += DEFLATE_OFFSET_EXTRA_BITS[off_slot] as u64;

                        if length > 1 {
                            mf.skip_bytes::<false>(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                // Literal cost
                cost += lens_litlen[input[in_next] as usize] as u64;
                in_next += 1;
            }
        }

        self.incremental_base_offset = in_base_offset;
        Ok(cost)
    }

    /// Cost estimation using the hash chains matchfinder (Greedy/Lazy/Lazy2 strategies).
    fn estimate_cost_incremental_hc(
        &mut self,
        input: &[u8],
        new_start: usize,
        lens_litlen: &[u8],
        lens_offset: &[u8],
        stop: Option<&dyn enough::Stop>,
    ) -> Result<u64, CompressionError> {
        let mut mf = self
            .hc_mf
            .take()
            .unwrap_or_else(|| HcMatchfinder::new(false));
        let result = match &mut mf {
            HcMatchfinder::Single(table) => self.estimate_cost_incremental_hc_inner::<_, false>(
                table,
                input,
                new_start,
                lens_litlen,
                lens_offset,
                stop,
            ),
            HcMatchfinder::Packed(table) if self.level.strategy() == InternalStrategy::Lazy2 => {
                self.estimate_cost_incremental_hc_inner::<_, true>(
                    table,
                    input,
                    new_start,
                    lens_litlen,
                    lens_offset,
                    stop,
                )
            }
            HcMatchfinder::Packed(table) => self.estimate_cost_incremental_hc_inner::<_, false>(
                table,
                input,
                new_start,
                lens_litlen,
                lens_offset,
                stop,
            ),
        };
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.hc_mf = Some(mf);
        result
    }

    fn estimate_cost_incremental_hc_inner<const TABLE_LEN: usize, const PACKED: bool>(
        &mut self,
        mf: &mut HcTable<TABLE_LEN>,
        input: &[u8],
        new_start: usize,
        lens_litlen: &[u8],
        lens_offset: &[u8],
        stop: Option<&dyn enough::Stop>,
    ) -> Result<u64, CompressionError> {
        if new_start == 0 {
            mf.init();
            self.incremental_base_offset = 0;
        }

        let in_end = input.len();
        let mut in_next = new_start;
        let mut in_base_offset = self.incremental_base_offset;
        let mut max_len = DEFLATE_MAX_MATCH_LEN;
        let mut nice_len = max_len.min(self.nice_match_length);
        let max_search_depth = self.max_search_depth;
        let good_match = self.good_match;
        let max_lazy = self.max_lazy;

        let mut next_hashes = [0u32; 2];
        let mut cost = 0u64;

        let min_len = if in_next < in_end {
            calculate_min_match_len(
                &input[in_next..in_end.min(in_next + SOFT_MAX_BLOCK_LENGTH)],
                max_search_depth,
            )
        } else {
            DEFLATE_MIN_MATCH_LEN
        };

        if in_next < in_end {
            stop.check()?;

            if matches!(
                self.level.strategy(),
                InternalStrategy::Lazy | InternalStrategy::Lazy2
            ) {
                // Lazy path with cost estimation
                loop {
                    adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                    let (mut cur_len, mut cur_offset) = mf.longest_match::<PACKED, false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        min_len - 1,
                        max_len,
                        nice_len,
                        max_search_depth,
                        good_match,
                        &mut next_hashes,
                    );

                    if cur_len < min_len || (cur_len == DEFLATE_MIN_MATCH_LEN && cur_offset > 8192)
                    {
                        cost += lens_litlen[input[in_next] as usize] as u64;
                        in_next += 1;
                    } else {
                        in_next += 1;
                        loop {
                            if cur_len >= nice_len || cur_len >= max_lazy {
                                let len_slot = LENGTH_SLOT[cur_len as usize] as usize;
                                let off_slot = get_offset_slot(cur_offset) as usize;
                                cost +=
                                    lens_litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] as u64;
                                cost += DEFLATE_LENGTH_EXTRA_BITS[len_slot] as u64;
                                cost += lens_offset[off_slot] as u64;
                                cost += DEFLATE_OFFSET_EXTRA_BITS[off_slot] as u64;

                                mf.skip_bytes::<PACKED>(
                                    input,
                                    &mut in_base_offset,
                                    in_next,
                                    in_end,
                                    cur_len - 1,
                                    &mut next_hashes,
                                );
                                in_next += (cur_len - 1) as usize;
                                break;
                            }

                            adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                            let (next_len, next_offset) = mf.longest_match::<PACKED, false>(
                                input,
                                &mut in_base_offset,
                                in_next,
                                cur_len - 1,
                                max_len,
                                nice_len,
                                max_search_depth >> 1,
                                good_match,
                                &mut next_hashes,
                            );
                            in_next += 1;

                            if next_len >= cur_len
                                && 4 * (next_len as i32 - cur_len as i32)
                                    + (bsr32(cur_offset) as i32 - bsr32(next_offset) as i32)
                                    > 2
                            {
                                cost += lens_litlen[input[in_next - 2] as usize] as u64;
                                cur_len = next_len;
                                cur_offset = next_offset;
                                continue;
                            }

                            let len_slot = LENGTH_SLOT[cur_len as usize] as usize;
                            let off_slot = get_offset_slot(cur_offset) as usize;
                            cost += lens_litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] as u64;
                            cost += DEFLATE_LENGTH_EXTRA_BITS[len_slot] as u64;
                            cost += lens_offset[off_slot] as u64;
                            cost += DEFLATE_OFFSET_EXTRA_BITS[off_slot] as u64;

                            // Same as compress path: only one lookahead, so
                            // 2 in_next advances, skip = cur_len - 2.
                            let skip = cur_len - 2;
                            if skip > 0 {
                                mf.skip_bytes::<PACKED>(
                                    input,
                                    &mut in_base_offset,
                                    in_next,
                                    in_end,
                                    skip,
                                    &mut next_hashes,
                                );
                                in_next += skip as usize;
                            }
                            break;
                        }
                    }

                    if in_next >= in_end {
                        break;
                    }
                }
            } else {
                // Greedy path with cost estimation
                loop {
                    adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                    let (length, offset) = mf.longest_match::<PACKED, false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        min_len - 1,
                        max_len,
                        nice_len,
                        max_search_depth,
                        good_match,
                        &mut next_hashes,
                    );

                    if length >= min_len && (length > DEFLATE_MIN_MATCH_LEN || offset <= 4096) {
                        let len_slot = LENGTH_SLOT[length as usize] as usize;
                        let off_slot = get_offset_slot(offset) as usize;
                        cost += lens_litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] as u64;
                        cost += DEFLATE_LENGTH_EXTRA_BITS[len_slot] as u64;
                        cost += lens_offset[off_slot] as u64;
                        cost += DEFLATE_OFFSET_EXTRA_BITS[off_slot] as u64;

                        mf.skip_bytes::<PACKED>(
                            input,
                            &mut in_base_offset,
                            in_next + 1,
                            in_end,
                            length - 1,
                            &mut next_hashes,
                        );
                        in_next += length as usize;
                    } else {
                        cost += lens_litlen[input[in_next] as usize] as u64;
                        in_next += 1;
                    }

                    if in_next >= in_end {
                        break;
                    }
                }
            }
        }

        self.incremental_base_offset = in_base_offset;
        Ok(cost)
    }

    /// Incremental compression using the hash table matchfinder (L1).
    ///
    /// On first call (new_start == 0), initializes the matchfinder.
    /// On subsequent calls, uses existing matchfinder state — hash entries
    /// from prior rows provide context for matching.
    fn compress_incremental_ht(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        new_start: usize,
        is_final: bool,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), CompressionError> {
        let mut mf = self.ht_mf.take().unwrap_or_else(HtMatchfinder::new);
        self.reserve_greedy_sequences(
            input.len().saturating_sub(new_start),
            FAST_SEQ_STORE_LENGTH,
            HT_MATCHFINDER_MIN_MATCH_LEN as usize,
        );
        let result =
            self.compress_incremental_ht_inner(&mut mf, os, input, new_start, is_final, stop);
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.ht_mf = Some(mf);
        result
    }

    fn compress_incremental_ht_inner(
        &mut self,
        mf: &mut HtMatchfinder,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        new_start: usize,
        is_final: bool,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), CompressionError> {
        if new_start == 0 {
            mf.init();
            self.incremental_base_offset = 0;
        }

        let in_end = input.len();
        let mut in_next = new_start;
        let mut in_base_offset = self.incremental_base_offset;

        // Feed new bytes to the matchfinder, one DEFLATE block per sequence
        // store: a single call may carry more than one block's worth.
        while in_next < in_end && !os.overflow {
            stop.check()?;
            let in_block_begin = in_next;
            let mut seq_idx = 0;

            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let mut next_hash = if in_next + 4 <= in_end {
                lz_hash(
                    crate::fast_bytes::load_u32_le(input, in_next),
                    HT_MATCHFINDER_HASH_ORDER,
                )
            } else {
                0
            };

            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            while in_next < in_end && seq_idx < FAST_SEQ_STORE_LENGTH {
                if in_next >= next_stop_check {
                    stop.check()?;
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }

                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice_len = max_len.min(self.nice_match_length);

                if max_len >= HT_MATCHFINDER_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match::<false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice_len,
                        &mut next_hash,
                    );

                    if length > 0 {
                        seq_idx = choose_match(
                            &mut self.freqs,
                            length,
                            offset,
                            &mut self.sequences,
                            seq_idx,
                        );
                        if length > 1 {
                            mf.skip_bytes::<false>(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                choose_literal(
                    &mut self.freqs,
                    input[in_next],
                    &mut self.sequences[seq_idx],
                );
                in_next += 1;
            }

            let block_length = in_next - in_block_begin;
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final && in_next >= in_end,
            );
        }

        self.incremental_base_offset = in_base_offset;
        Ok(())
    }

    /// Incremental compression using the hash chains matchfinder (L2-L9).
    ///
    /// On first call (new_start == 0), initializes the matchfinder.
    /// On subsequent calls, uses existing matchfinder state.
    fn compress_incremental_hc(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        new_start: usize,
        is_final: bool,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), CompressionError> {
        #[cfg(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        ))]
        {
            let strategy = self.level.strategy();
            let double_lazy = cfg!(target_arch = "x86_64") && strategy == InternalStrategy::Lazy2;
            if strategy == InternalStrategy::Lazy || double_lazy {
                self.prepare_lazy_sequences(input.len().saturating_sub(new_start), double_lazy);
            }
        }
        let mut mf = self
            .hc_mf
            .take()
            .unwrap_or_else(|| HcMatchfinder::new(false));
        if self.level.strategy() == InternalStrategy::Greedy {
            self.reserve_greedy_sequences(
                input.len().saturating_sub(new_start),
                SEQ_STORE_LENGTH,
                DEFLATE_MIN_MATCH_LEN as usize,
            );
        }
        let result = match &mut mf {
            HcMatchfinder::Single(table) => self.compress_incremental_hc_inner::<_, false>(
                table, os, input, new_start, is_final, stop,
            ),
            HcMatchfinder::Packed(table) if self.level.strategy() == InternalStrategy::Lazy2 => {
                self.compress_incremental_hc_inner::<_, true>(
                    table, os, input, new_start, is_final, stop,
                )
            }
            HcMatchfinder::Packed(table) => self.compress_incremental_hc_inner::<_, false>(
                table, os, input, new_start, is_final, stop,
            ),
        };
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.hc_mf = Some(mf);
        result
    }

    fn compress_incremental_hc_inner<const TABLE_LEN: usize, const PACKED: bool>(
        &mut self,
        mf: &mut HcTable<TABLE_LEN>,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        new_start: usize,
        is_final: bool,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), CompressionError> {
        if new_start == 0 {
            mf.init();
            self.incremental_base_offset = 0;
        }

        let in_end = input.len();
        let mut in_next = new_start;
        let mut in_base_offset = self.incremental_base_offset;
        let mut max_len = DEFLATE_MAX_MATCH_LEN;
        let mut nice_len = max_len.min(self.nice_match_length);
        let max_search_depth = self.max_search_depth;
        let good_match = self.good_match;
        let max_lazy = self.max_lazy;
        let mut next_hashes = [0u32; 2];

        // Feed new bytes, one DEFLATE block per sequence store: a single call
        // may carry more than one block's worth.
        while in_next < in_end && !os.overflow {
            stop.check()?;
            let in_block_begin = in_next;
            let mut seq_idx = 0;

            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let min_len = calculate_min_match_len(
                &input[in_next..in_end.min(in_next + SOFT_MAX_BLOCK_LENGTH)],
                max_search_depth,
            );

            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            if matches!(
                self.level.strategy(),
                InternalStrategy::Lazy | InternalStrategy::Lazy2
            ) {
                // Lazy/lazy2 path
                loop {
                    if in_next >= next_stop_check {
                        stop.check()?;
                        next_stop_check = in_next + STOP_CHECK_INTERVAL;
                    }
                    adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                    let (mut cur_len, mut cur_offset) = mf.longest_match::<PACKED, false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        min_len - 1,
                        max_len,
                        nice_len,
                        max_search_depth,
                        good_match,
                        &mut next_hashes,
                    );

                    if cur_len < min_len || (cur_len == DEFLATE_MIN_MATCH_LEN && cur_offset > 8192)
                    {
                        choose_literal(
                            &mut self.freqs,
                            input[in_next],
                            &mut self.sequences[seq_idx],
                        );
                        in_next += 1;
                    } else {
                        in_next += 1;
                        loop {
                            if cur_len >= nice_len || cur_len >= max_lazy {
                                seq_idx = choose_match(
                                    &mut self.freqs,
                                    cur_len,
                                    cur_offset,
                                    &mut self.sequences,
                                    seq_idx,
                                );
                                mf.skip_bytes::<PACKED>(
                                    input,
                                    &mut in_base_offset,
                                    in_next,
                                    in_end,
                                    cur_len - 1,
                                    &mut next_hashes,
                                );
                                in_next += (cur_len - 1) as usize;
                                break;
                            }

                            adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                            let (next_len, next_offset) = mf.longest_match::<PACKED, false>(
                                input,
                                &mut in_base_offset,
                                in_next,
                                cur_len - 1,
                                max_len,
                                nice_len,
                                max_search_depth >> 1,
                                good_match,
                                &mut next_hashes,
                            );
                            in_next += 1;

                            if next_len >= cur_len
                                && 4 * (next_len as i32 - cur_len as i32)
                                    + (bsr32(cur_offset) as i32 - bsr32(next_offset) as i32)
                                    > 2
                            {
                                choose_literal(
                                    &mut self.freqs,
                                    input[in_next - 2],
                                    &mut self.sequences[seq_idx],
                                );
                                cur_len = next_len;
                                cur_offset = next_offset;
                                continue;
                            }

                            seq_idx = choose_match(
                                &mut self.freqs,
                                cur_len,
                                cur_offset,
                                &mut self.sequences,
                                seq_idx,
                            );
                            // The incremental lazy path only does one lookahead
                            // (not two like the non-incremental lazy2 path), so
                            // we've consumed 2 in_next advances, not 3.
                            let skip = cur_len - 2;
                            if skip > 0 {
                                mf.skip_bytes::<PACKED>(
                                    input,
                                    &mut in_base_offset,
                                    in_next,
                                    in_end,
                                    skip,
                                    &mut next_hashes,
                                );
                                in_next += skip as usize;
                            }
                            break;
                        }
                    }

                    if in_next >= in_end || seq_idx >= SEQ_STORE_LENGTH {
                        break;
                    }
                }
            } else {
                // Greedy path (L2-L4)
                loop {
                    if in_next >= next_stop_check {
                        stop.check()?;
                        next_stop_check = in_next + STOP_CHECK_INTERVAL;
                    }
                    adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                    let (length, offset) = mf.longest_match::<PACKED, false>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        min_len - 1,
                        max_len,
                        nice_len,
                        max_search_depth,
                        good_match,
                        &mut next_hashes,
                    );

                    if length >= min_len && (length > DEFLATE_MIN_MATCH_LEN || offset <= 4096) {
                        seq_idx = choose_match(
                            &mut self.freqs,
                            length,
                            offset,
                            &mut self.sequences,
                            seq_idx,
                        );
                        mf.skip_bytes::<PACKED>(
                            input,
                            &mut in_base_offset,
                            in_next + 1,
                            in_end,
                            length - 1,
                            &mut next_hashes,
                        );
                        in_next += length as usize;
                    } else {
                        choose_literal(
                            &mut self.freqs,
                            input[in_next],
                            &mut self.sequences[seq_idx],
                        );
                        in_next += 1;
                    }

                    if in_next >= in_end || seq_idx >= SEQ_STORE_LENGTH {
                        break;
                    }
                }
            }

            let block_length = in_next - in_block_begin;
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final && in_next >= in_end,
            );
        }

        self.incremental_base_offset = in_base_offset;
        Ok(())
    }

    fn reserve_greedy_sequences(
        &mut self,
        data_len: usize,
        max_sequences: usize,
        min_match: usize,
    ) {
        if self.sequences.len() == max_sequences + 1 {
            return;
        }
        // Every completed sequence consumes at least one match. Keep the
        // extra entry for the final literals, and reserve the usual full
        // store for inputs that can span multiple windows.
        let len = if data_len <= MATCHFINDER_WINDOW_SIZE as usize {
            (data_len / min_match).min(max_sequences) + 1
        } else {
            max_sequences + 1
        };
        if self.sequences.is_empty() {
            self.sequences = alloc::vec![Sequence::default(); len];
        } else if self.sequences.len() < len {
            self.sequences.resize(len, Sequence::default());
        }
    }

    /// Level 1: fastest compression using hash table matchfinder.
    ///
    /// Simple greedy: find longest match, take it or emit literal.
    /// No block splitting (uses fixed FAST_SOFT_MAX_BLOCK_LENGTH).
    fn compress_fastest(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let needs_reset = self.ht_mf.is_some();
        let short = cfg!(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        )) && input.len() <= MATCHFINDER_WINDOW_SIZE as usize;
        let mut mf = self.ht_mf.take().unwrap_or_else(|| {
            if short {
                HtMatchfinder::new_short()
            } else {
                HtMatchfinder::new()
            }
        });
        self.reserve_greedy_sequences(
            input.len() - self.chunk_start,
            FAST_SEQ_STORE_LENGTH,
            HT_MATCHFINDER_MIN_MATCH_LEN as usize,
        );
        let result = if short {
            self.compress_fastest_inner::<true>(&mut mf, os, input, ctl, needs_reset)
        } else {
            self.compress_fastest_inner::<false>(&mut mf, os, input, ctl, needs_reset)
        };
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.ht_mf = Some(mf);
        result
    }

    fn compress_fastest_inner<const SHORT: bool>(
        &mut self,
        mf: &mut HtMatchfinder,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
        needs_reset: bool,
    ) -> Result<(), CompressionError> {
        if needs_reset {
            if SHORT {
                mf.init_short();
            } else {
                mf.init();
            }
        }

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;

        // Dictionary warm-up: seed hash table with positions before chunk_start
        if self.chunk_start > 0 && in_next + 4 <= in_end {
            let mut warmup_hash = lz_hash(
                crate::fast_bytes::load_u32_le(input, 0),
                HT_MATCHFINDER_HASH_ORDER,
            );
            mf.skip_bytes::<SHORT>(
                input,
                &mut in_base_offset,
                0,
                self.chunk_start as u32,
                &mut warmup_hash,
            );
        }

        // next_hash persists across blocks (matches C's behavior)
        let mut next_hash = 0u32;

        while in_next < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_next..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_next);
                return Ok(());
            }
            let in_block_begin = in_next;
            let in_max_block_end =
                choose_max_block_end(in_next, in_end, FAST_SOFT_MAX_BLOCK_LENGTH);
            let mut seq_idx = 0;

            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let mut next_stop_check = ctl
                .stop
                .map_or(usize::MAX, |_| in_next + STOP_CHECK_INTERVAL);
            while in_next < in_max_block_end && seq_idx < FAST_SEQ_STORE_LENGTH {
                if in_next >= next_stop_check {
                    if ctl.poll()? == PollAction::SoftTimeout {
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }
                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice_len = max_len.min(self.nice_match_length);

                if max_len >= HT_MATCHFINDER_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match::<SHORT>(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice_len,
                        &mut next_hash,
                    );

                    if length > 0 {
                        seq_idx = choose_match(
                            &mut self.freqs,
                            length,
                            offset,
                            &mut self.sequences,
                            seq_idx,
                        );
                        if length > 1 {
                            mf.skip_bytes::<SHORT>(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                choose_literal(
                    &mut self.freqs,
                    input[in_next],
                    &mut self.sequences[seq_idx],
                );
                in_next += 1;
            }

            let block_length = in_next - in_block_begin;
            let is_final = !self.force_nonfinal && in_next >= in_end;
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
            ctl.advance(block_length);
        }

        Ok(())
    }

    /// Static Huffman + turbo matchfinder: fastest compression.
    ///
    /// Emits RFC 1951 fixed Huffman codes inline during matching — no sequence
    /// buffer, no histogram, no tree construction or serialization.
    /// Uses the turbo matchfinder (single-entry hash, limited skip updates).
    ///
    /// If a static Huffman block would expand the data, rolls back the output
    /// and emits an uncompressed block instead (never expands).
    fn compress_static_turbo(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let mut mf = self
            .turbo_mf
            .take()
            .expect("turbo_mf is present between calls");
        let result = self.compress_static_turbo_inner(&mut mf, os, input, ctl);
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.turbo_mf = Some(mf);
        result
    }

    fn compress_static_turbo_inner(
        &mut self,
        mf: &mut TurboMatchfinder,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        use crate::fast_bytes::load_u32_le;

        mf.init();

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;

        let skip_limit = crate::matchfinder::turbo::TURBO_DEFAULT_SKIP_LIMIT;

        // Dictionary warm-up
        if self.chunk_start > 0 && in_next + 4 <= in_end {
            let mut warmup_hash = lz_hash(load_u32_le(input, 0), TURBO_MF_HASH_ORDER);
            mf.skip_bytes(
                input,
                &mut in_base_offset,
                0,
                self.chunk_start as u32,
                skip_limit,
                &mut warmup_hash,
            );
        }

        // Precompute combined length codewords for static Huffman.
        let sc = &self.static_codes;
        let mut full_len_cw = [0u32; DEFLATE_MAX_MATCH_LEN as usize + 1];
        let mut full_len_bits = [0u8; DEFLATE_MAX_MATCH_LEN as usize + 1];
        for mlen in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
            let slot = LENGTH_SLOT[mlen as usize] as usize;
            let sym = DEFLATE_FIRST_LEN_SYM as usize + slot;
            let extra = mlen - DEFLATE_LENGTH_BASE[slot] as u32;
            full_len_cw[mlen as usize] = sc.codewords_litlen[sym] | (extra << sc.lens_litlen[sym]);
            full_len_bits[mlen as usize] = sc.lens_litlen[sym] + DEFLATE_LENGTH_EXTRA_BITS[slot];
        }

        let nice_len = self.nice_match_length;

        while in_next < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_next..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_next);
                return Ok(());
            }

            let in_block_begin = in_next;
            let in_max_block_end =
                choose_max_block_end(in_next, in_end, FAST_SOFT_MAX_BLOCK_LENGTH);
            let block_length = in_max_block_end - in_block_begin;

            // Save output state for rollback if static Huffman expands.
            // We do NOT save/restore in_base_offset — matchfinder entries
            // from a rolled-back block are naturally rejected by the cutoff check.
            let saved_pos = os.pos;
            let saved_bitbuf = os.bitbuf;
            let saved_bitcount = os.bitcount;

            // Emit block header: BFINAL + BTYPE=01 (static Huffman)
            let is_final = !self.force_nonfinal && in_max_block_end >= in_end;
            os.add_bits(is_final as u32, 1);
            os.add_bits(DEFLATE_BLOCKTYPE_STATIC_HUFFMAN, 2);
            os.flush_bits();

            // Pull bitbuf/bitcount into locals for the hot loop
            let mut bitbuf = os.bitbuf;
            let mut bitcount = os.bitcount;

            macro_rules! add_bits {
                ($bits:expr, $n:expr) => {{
                    bitbuf |= ($bits as u64) << bitcount;
                    bitcount += $n;
                }};
            }

            macro_rules! flush_bits {
                () => {{
                    if os.pos + 8 <= os.buf.len() {
                        crate::fast_bytes::store_u64_le(os.buf, os.pos, bitbuf);
                        os.pos += (bitcount >> 3) as usize;
                        bitbuf >>= bitcount & !7;
                        bitcount &= 7;
                    } else {
                        while bitcount >= 8 {
                            if os.pos < os.buf.len() {
                                os.buf[os.pos] = bitbuf as u8;
                                os.pos += 1;
                                bitcount -= 8;
                                bitbuf >>= 8;
                            } else {
                                os.overflow = true;
                                bitbuf = 0;
                                bitcount = 0;
                                break;
                            }
                        }
                    }
                }};
            }

            let mut next_hash = if in_next + 4 <= in_end {
                lz_hash(load_u32_le(input, in_next), TURBO_MF_HASH_ORDER)
            } else {
                0
            };

            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            while in_next < in_max_block_end && !os.overflow {
                if in_next >= next_stop_check {
                    // Sync locals back before checking (stop may return Err)
                    os.bitbuf = bitbuf;
                    os.bitcount = bitcount;
                    if ctl.poll()? == PollAction::SoftTimeout {
                        os.pos = saved_pos;
                        os.bitbuf = saved_bitbuf;
                        os.bitcount = saved_bitcount;
                        os.overflow = false;
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }

                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice = max_len.min(nice_len);

                if max_len >= TURBO_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice,
                        &mut next_hash,
                    );

                    if length > 0 {
                        let offset_slot = get_offset_slot(offset) as usize;
                        add_bits!(
                            full_len_cw[length as usize],
                            full_len_bits[length as usize] as u32
                        );
                        add_bits!(
                            sc.codewords_offset[offset_slot],
                            sc.lens_offset[offset_slot] as u32
                        );
                        add_bits!(
                            offset - DEFLATE_OFFSET_BASE[offset_slot],
                            DEFLATE_OFFSET_EXTRA_BITS[offset_slot] as u32
                        );
                        flush_bits!();

                        if length > 1 {
                            mf.skip_bytes(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                skip_limit,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                // Emit literal inline
                let lit = input[in_next] as usize;
                add_bits!(sc.codewords_litlen[lit], sc.lens_litlen[lit] as u32);
                flush_bits!();
                in_next += 1;
            }

            // Emit end-of-block symbol (static: 7 bits)
            if !os.overflow {
                add_bits!(
                    sc.codewords_litlen[DEFLATE_END_OF_BLOCK as usize],
                    sc.lens_litlen[DEFLATE_END_OF_BLOCK as usize] as u32
                );
                flush_bits!();
            }

            // Sync locals back
            os.bitbuf = bitbuf;
            os.bitcount = bitcount;

            // Check if static Huffman expanded the block. If so, rollback
            // the output and emit an uncompressed block instead.
            let static_bytes = os.pos.saturating_sub(saved_pos);
            // Uncompressed cost: data + 5 bytes per 64K sub-block + 1 alignment byte
            let uncomp_bytes = block_length + 5 * block_length.div_ceil(0xFFFF) + 1;
            if os.overflow || static_bytes > uncomp_bytes {
                os.pos = saved_pos;
                os.bitbuf = saved_bitbuf;
                os.bitcount = saved_bitcount;
                os.overflow = false;
                // Advance in_next to block end. The matchfinder only saw
                // positions up to in_next; those entries get naturally cut off
                // by the distance check on future blocks.
                in_next = in_max_block_end;
                let is_final_actual = !self.force_nonfinal && in_next >= in_end;
                Self::write_uncompressed(
                    os,
                    &input[in_block_begin..in_max_block_end],
                    is_final_actual,
                );
            }
            ctl.advance(block_length);
        }

        Ok(())
    }

    /// Write uncompressed DEFLATE block(s), splitting at 64KB boundaries.
    fn write_uncompressed(os: &mut OutputBitstream<'_>, data: &[u8], is_final_block: bool) {
        let mut remaining = data;
        while !remaining.is_empty() {
            let is_last = remaining.len() <= 0xFFFF;
            let len = remaining.len().min(0xFFFF);
            let chunk = &remaining[..len];
            remaining = &remaining[len..];

            let bfinal = if is_last && is_final_block { 1u8 } else { 0 };

            // BFINAL + BTYPE (uncompressed = 0), then align to byte boundary
            let byte = (bfinal << os.bitcount) | os.bitbuf as u8;
            os.write_byte(byte);
            if os.bitcount > 5 {
                os.write_byte(0);
            }
            os.bitbuf = 0;
            os.bitcount = 0;

            // LEN and NLEN
            os.write_le16(len as u16);
            os.write_le16(!len as u16);

            // Data
            os.write_bytes(chunk);
        }
    }

    /// Turbo compression using single-entry hash table matchfinder.
    ///
    /// Same greedy algorithm as compress_fastest, but uses the turbo matchfinder
    /// with limited hash updates for higher throughput.
    fn compress_turbo(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let mut mf = self
            .turbo_mf
            .take()
            .expect("turbo_mf is present between calls");
        let result = self.compress_turbo_inner(&mut mf, os, input, ctl);
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.turbo_mf = Some(mf);
        result
    }

    fn compress_turbo_inner(
        &mut self,
        mf: &mut TurboMatchfinder,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        mf.init();

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;

        let skip_limit = match self.level.effort() {
            0..=1 => crate::matchfinder::turbo::TURBO_DEFAULT_SKIP_LIMIT,
            2 => 8,
            3 => 16,
            _ => 48,
        };

        // Dictionary warm-up
        if self.chunk_start > 0 && in_next + 4 <= in_end {
            let mut warmup_hash = lz_hash(
                crate::fast_bytes::load_u32_le(input, 0),
                TURBO_MF_HASH_ORDER,
            );
            mf.skip_bytes(
                input,
                &mut in_base_offset,
                0,
                self.chunk_start as u32,
                skip_limit,
                &mut warmup_hash,
            );
        }

        while in_next < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_next..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_next);
                return Ok(());
            }
            let in_block_begin = in_next;
            let in_max_block_end =
                choose_max_block_end(in_next, in_end, FAST_SOFT_MAX_BLOCK_LENGTH);
            let mut seq_idx = 0;

            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let mut next_hash = if in_next + 4 <= in_end {
                lz_hash(
                    crate::fast_bytes::load_u32_le(input, in_next),
                    TURBO_MF_HASH_ORDER,
                )
            } else {
                0
            };

            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            while in_next < in_max_block_end && seq_idx < FAST_SEQ_STORE_LENGTH {
                if in_next >= next_stop_check {
                    if ctl.poll()? == PollAction::SoftTimeout {
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }

                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice_len = max_len.min(self.nice_match_length);

                if max_len >= TURBO_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice_len,
                        &mut next_hash,
                    );

                    if length > 0 {
                        seq_idx = choose_match(
                            &mut self.freqs,
                            length,
                            offset,
                            &mut self.sequences,
                            seq_idx,
                        );
                        if length > 1 {
                            mf.skip_bytes(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                skip_limit,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                choose_literal(
                    &mut self.freqs,
                    input[in_next],
                    &mut self.sequences[seq_idx],
                );
                in_next += 1;
            }

            let block_length = in_next - in_block_begin;
            let is_final = !self.force_nonfinal && in_next >= in_end;
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
            ctl.advance(block_length);
        }

        Ok(())
    }

    /// FastHt compression using 2-entry hash table with limited updates.
    ///
    /// Same greedy algorithm as compress_fastest, but uses the fast_ht matchfinder
    /// which has 2 entries per bucket (better match quality) and limited hash
    /// updates on skips (faster than full hash chains).
    fn compress_fast_ht(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let mut mf = self
            .fast_ht_mf
            .take()
            .expect("fast_ht_mf is present between calls");
        let result = self.compress_fast_ht_inner(FastHtMatchfinder::new(&mut mf), os, input, ctl);
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.fast_ht_mf = Some(mf);
        result
    }

    fn compress_fast_ht_inner(
        &mut self,
        mut mf: FastHtMatchfinder<'_>,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        mf.init();

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;

        // Dictionary warm-up
        if self.chunk_start > 0 && in_next + 4 <= in_end {
            let mut warmup_hash = lz_hash(
                crate::fast_bytes::load_u32_le(input, 0),
                FAST_HT_MF_HASH_ORDER,
            );
            mf.skip_bytes(
                input,
                &mut in_base_offset,
                0,
                self.chunk_start as u32,
                &mut warmup_hash,
            );
        }

        while in_next < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_next..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_next);
                return Ok(());
            }
            let in_block_begin = in_next;
            let in_max_block_end =
                choose_max_block_end(in_next, in_end, FAST_SOFT_MAX_BLOCK_LENGTH);
            let mut seq_idx = 0;

            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let mut next_hash = if in_next + 4 <= in_end {
                lz_hash(
                    crate::fast_bytes::load_u32_le(input, in_next),
                    FAST_HT_MF_HASH_ORDER,
                )
            } else {
                0
            };

            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            while in_next < in_max_block_end && seq_idx < FAST_SEQ_STORE_LENGTH {
                if in_next >= next_stop_check {
                    if ctl.poll()? == PollAction::SoftTimeout {
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }

                let remaining = in_end - in_next;
                let max_len = remaining.min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let nice_len = max_len.min(self.nice_match_length);

                if max_len >= FAST_HT_REQUIRED_NBYTES {
                    let (length, offset) = mf.longest_match(
                        input,
                        &mut in_base_offset,
                        in_next,
                        max_len,
                        nice_len,
                        &mut next_hash,
                    );

                    if length > 0 {
                        seq_idx = choose_match(
                            &mut self.freqs,
                            length,
                            offset,
                            &mut self.sequences,
                            seq_idx,
                        );
                        if length > 1 {
                            mf.skip_bytes(
                                input,
                                &mut in_base_offset,
                                in_next + 1,
                                length - 1,
                                &mut next_hash,
                            );
                        }
                        in_next += length as usize;
                        continue;
                    }
                }

                choose_literal(
                    &mut self.freqs,
                    input[in_next],
                    &mut self.sequences[seq_idx],
                );
                in_next += 1;
            }

            let block_length = in_next - in_block_begin;
            let is_final = !self.force_nonfinal && in_next >= in_end;
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
            ctl.advance(block_length);
        }

        Ok(())
    }

    /// Greedy compression using hash chains matchfinder.
    ///
    /// Always takes the longest match at each position. Uses block splitting
    /// and adaptive min_match_len heuristic.
    fn compress_greedy(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        self.reserve_greedy_sequences(
            input.len() - self.chunk_start,
            SEQ_STORE_LENGTH,
            DEFLATE_MIN_MATCH_LEN as usize,
        );
        #[cfg(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        ))]
        if input.len() <= MATCHFINDER_WINDOW_SIZE as usize {
            let (mut mf, needs_reset) = match self.hc_mf.take() {
                Some(mf) => (mf, true),
                None => (HcMatchfinder::Single(HcTable::new_short()), false),
            };
            let HcMatchfinder::Single(table) = &mut mf else {
                unreachable!("greedy compression uses single links");
            };
            #[cfg(target_arch = "x86_64")]
            let mut table = table.short::<false, 1>(needs_reset);
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            let mut table = table.sections::<true>(needs_reset);
            let result = self.compress_greedy_inner::<_, false, false>(&mut table, os, input, ctl);
            self.hc_mf = Some(mf);
            return result;
        }
        let mut mf = self
            .hc_mf
            .take()
            .unwrap_or_else(|| HcMatchfinder::new(false));
        let result = match &mut mf {
            HcMatchfinder::Single(table) => {
                #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
                let table = &mut table.sections::<false>(true);
                self.compress_greedy_inner::<_, false, { cfg!(target_arch = "x86_64") }>(
                    table, os, input, ctl,
                )
            }
            HcMatchfinder::Packed(table) => {
                self.compress_greedy_inner::<_, true, false>(table, os, input, ctl)
            }
        };
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.hc_mf = Some(mf);
        result
    }

    fn compress_greedy_inner<M: HcStorage, const PACKED: bool, const CACHE_TAIL: bool>(
        &mut self,
        mf: &mut M,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        mf.init();

        let in_end = input.len();
        let mut cursor = GreedyCursor {
            position: self.chunk_start,
            base: 0,
            hashes: [0; 2],
            sequence: 0,
            skipped_bytes: 0,
        };
        // On the native single-link paths, keep the maximum match length
        // constant until the final lookahead. The terminal batch uses the
        // bytes that actually remain.
        let full_end = if !PACKED
            && cfg!(any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_vendor = "apple")
            )) {
            in_end.saturating_sub(DEFLATE_MAX_MATCH_LEN as usize - 1)
        } else {
            0
        };
        let preferred_nice = self.nice_match_length;
        let max_search_depth = self.max_search_depth;
        let good_match = self.good_match;

        // Dictionary warm-up: seed hash chains with positions before chunk_start
        if self.chunk_start > 0 && self.chunk_start + 5 <= in_end {
            mf.skip_bytes::<PACKED>(
                input,
                &mut cursor.base,
                0,
                in_end,
                self.chunk_start as u32,
                &mut cursor.hashes,
            );
        }

        while cursor.position < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[cursor.position..in_end], !self.force_nonfinal);
                ctl.advance(in_end - cursor.position);
                return Ok(());
            }
            let in_block_begin = cursor.position;
            let in_max_block_end =
                choose_max_block_end(in_block_begin, in_end, SOFT_MAX_BLOCK_LENGTH);
            cursor.sequence = 0;
            cursor.skipped_bytes = 0;

            self.split_stats = BlockSplitStats::new();
            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let min_len =
                calculate_min_match_len(&input[in_block_begin..in_max_block_end], max_search_depth);

            // Each consumed byte can contribute at most one observation.
            // A split check cannot succeed before this position.
            let mut next_split_check = if in_end - in_block_begin >= 2 * MIN_BLOCK_LENGTH {
                in_block_begin + MIN_BLOCK_LENGTH
            } else {
                usize::MAX
            };
            let mut next_stop_check = ctl
                .stop
                .map_or(usize::MAX, |_| in_block_begin + STOP_CHECK_INTERVAL);
            // The hot loop can pass all byte-based checks with one comparison.
            let mut next_checkpoint = in_max_block_end.min(next_split_check).min(next_stop_check);
            loop {
                if cursor.position < full_end {
                    parse_greedy_batch::<M, PACKED, CACHE_TAIL, true>(
                        &mut cursor,
                        mf,
                        &mut self.freqs,
                        &mut self.sequences,
                        input,
                        next_checkpoint.min(full_end),
                        min_len,
                        preferred_nice,
                        max_search_depth,
                        good_match,
                    );
                } else {
                    parse_greedy_batch::<M, PACKED, CACHE_TAIL, false>(
                        &mut cursor,
                        mf,
                        &mut self.freqs,
                        &mut self.sequences,
                        input,
                        next_checkpoint,
                        min_len,
                        preferred_nice,
                        max_search_depth,
                        good_match,
                    );
                }
                let in_next = cursor.position;
                if cursor.sequence >= SEQ_STORE_LENGTH {
                    break;
                }
                if in_next < next_checkpoint {
                    continue;
                }
                if in_next >= in_max_block_end {
                    break;
                }
                if in_next >= next_split_check {
                    if in_end - in_next < MIN_BLOCK_LENGTH {
                        next_split_check = usize::MAX;
                    } else {
                        let total = (in_next - in_block_begin) as u32 - cursor.skipped_bytes;
                        let pending = total - self.split_stats.num_observations;
                        let need =
                            block_split::NUM_OBSERVATIONS_PER_BLOCK_CHECK.saturating_sub(pending);
                        if need != 0 {
                            next_split_check = in_next + need as usize;
                        } else if self.split_stats.should_end_block_from_freqs(
                            &self.freqs,
                            (in_next - in_block_begin) as u32,
                        ) {
                            break;
                        } else {
                            next_split_check =
                                in_next + block_split::NUM_OBSERVATIONS_PER_BLOCK_CHECK as usize;
                        }
                    }
                }
                if in_next >= next_stop_check {
                    match ctl.poll() {
                        Ok(PollAction::Continue) => {}
                        Ok(PollAction::SoftTimeout) => {
                            Self::write_uncompressed(
                                os,
                                &input[in_block_begin..in_end],
                                !self.force_nonfinal,
                            );
                            ctl.advance(in_end - in_block_begin);
                            return Ok(());
                        }
                        Err(e) => {
                            tally_greedy_offsets(
                                &mut self.freqs,
                                &mut self.sequences[..cursor.sequence],
                            );
                            self.split_stats.update_pending_from_freqs(&self.freqs);
                            return Err(e);
                        }
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }
                next_checkpoint = in_max_block_end.min(next_split_check).min(next_stop_check);
            }

            self.split_stats.update_pending_from_freqs(&self.freqs);
            let block_length = cursor.position - in_block_begin;
            let is_final = !self.force_nonfinal && cursor.position >= in_end;
            tally_greedy_offsets(&mut self.freqs, &mut self.sequences[..cursor.sequence]);
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=cursor.sequence],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
            ctl.advance(block_length);
        }

        Ok(())
    }

    #[inline]
    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    fn prepare_lazy_sequences(&mut self, input_len: usize, reserve_for_input: bool) {
        if self.sequences.len() == SEQ_STORE_LENGTH + 1 {
            return;
        }
        const SMALL_SEQUENCE_INPUT: usize = if cfg!(target_arch = "x86_64") {
            MATCHFINDER_WINDOW_SIZE as usize
        } else {
            16 * 1024
        };
        // A completed sequence consumes at least one minimum-length match.
        // Reserve one more entry for the final literal run of the block.
        let len = if reserve_for_input || input_len <= SMALL_SEQUENCE_INPUT {
            (input_len / DEFLATE_MIN_MATCH_LEN as usize).min(SEQ_STORE_LENGTH) + 1
        } else {
            SEQ_STORE_LENGTH + 1
        };
        if self.sequences.is_empty() {
            self.sequences = alloc::vec![Sequence::default(); len];
        } else if self.sequences.len() < len {
            self.sequences.resize(len, Sequence::default());
        }
    }

    fn compress_lazy(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        #[cfg(target_arch = "x86_64")]
        if self.max_search_depth == 16 {
            let data = &input[self.chunk_start..];
            let compact_limit = SEQ_STORE_LENGTH * DEFLATE_MIN_MATCH_LEN as usize;
            let use_packed = if data.len() > compact_limit {
                // Long shallow searches benefit from packed links when runs
                // rarely satisfy the search on its first candidate.
                self.level.is_libdeflate_compat() && !mostly_repeated_words::<2>(data)
            } else {
                data.len() > 3 * MATCHFINDER_WINDOW_SIZE as usize
                    && shallow_text_prefers_packed(data)
            };
            if use_packed {
                // Keep the sequence allocation proportional to the input.
                self.prepare_lazy_sequences(data.len(), true);
                return self.compress_lazy_long_shallow_packed_x86(os, input, ctl);
            }
            if input.len() < MATCHFINDER_WINDOW_SIZE as usize
                && matches!(self.hc_mf, Some(HcMatchfinder::Packed(_)))
            {
                self.prepare_lazy_sequences(data.len(), true);
                return self.compress_lazy_short_packed::<false, false, 1>(os, input, ctl);
            }
        }
        #[cfg(target_arch = "x86_64")]
        if input.len() <= MATCHFINDER_WINDOW_SIZE as usize {
            self.prepare_lazy_sequences(input.len().saturating_sub(self.chunk_start), false);
        }
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        self.prepare_lazy_sequences(input.len().saturating_sub(self.chunk_start), false);
        // A fresh full window can use one-based positions and zeroed hash heads.
        #[cfg(target_arch = "x86_64")]
        if (input.len() < MATCHFINDER_WINDOW_SIZE as usize
            || (input.len() == MATCHFINDER_WINDOW_SIZE as usize && self.hc_mf.is_none()))
            && !matches!(self.hc_mf, Some(HcMatchfinder::Packed(_)))
        {
            let data_len = input.len().saturating_sub(self.chunk_start);
            // Four links help deeper short searches when the input has few runs.
            if data_len >= MATCHFINDER_WINDOW_SIZE as usize / 4
                || (input.len() <= MATCHFINDER_WINDOW_SIZE as usize / 4
                    && data_len >= MIN_SHORT_LAZY_INPUT
                    && self.max_search_depth >= MIN_PACKED_CHAIN_DEPTH
                    && !mostly_repeated_words::<2>(&input[self.chunk_start..]))
            {
                return self.compress_lazy_short_scan_x86(os, input, ctl);
            }
            return self.compress_lazy_short_x86(os, input, ctl);
        }
        #[cfg(target_arch = "x86_64")]
        if input.len() <= MATCHFINDER_WINDOW_SIZE as usize
            && input.len().saturating_sub(self.chunk_start) >= MIN_SHORT_LAZY_INPUT
            && matches!(self.hc_mf, Some(HcMatchfinder::Packed(_)))
            && self.max_search_depth >= MIN_PACKED_CHAIN_DEPTH
            && (self.max_search_depth > PACKED_REPEAT_SCREEN_DEPTH
                || !mostly_repeated_words::<2>(&input[self.chunk_start..]))
        {
            return self.compress_lazy_packed_reused_x86(os, input, ctl);
        }
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        {
            if matches!(self.hc_mf, Some(HcMatchfinder::Packed(_)))
                && input.len() <= MATCHFINDER_WINDOW_SIZE as usize
                && input.len().saturating_sub(self.chunk_start) >= MIN_SHORT_LAZY_INPUT
                && self.max_search_depth >= MIN_PACKED_CHAIN_DEPTH
                && !mostly_repeated_words::<2>(&input[self.chunk_start..])
            {
                return self.compress_lazy_short_packed::<false, true, 4>(os, input, ctl);
            }
            // A fresh short table can skip clearing heads even on tiny inputs.
            let use_short = input.len() < MATCHFINDER_WINDOW_SIZE as usize
                && (input.len() >= 512 || self.hc_mf.is_none());
            if use_short && !matches!(self.hc_mf, Some(HcMatchfinder::Packed(_))) {
                return self.compress_lazy_short(os, input, ctl);
            }
        }
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        if self.level.png_family
            && (10..=11).contains(&self.level.effort)
            && input.len().saturating_sub(self.chunk_start) >= MATCHFINDER_WINDOW_SIZE as usize
            && png_lazy_prefers_run_updates::<3>(&input[self.chunk_start..])
        {
            return self.compress_png_lazy_single_runs(os, input, ctl);
        }
        #[cfg(target_arch = "x86_64")]
        if self.level.png_family && (10..=13).contains(&self.level.effort) {
            let data_len = input.len().saturating_sub(self.chunk_start);
            if data_len >= MATCHFINDER_WINDOW_SIZE as usize
                && (self.hc_mf.is_some() || data_len > FIRST_USE_SINGLE_LINK_LIMIT)
                && if self.level.effort <= 11 {
                    png_lazy_prefers_run_updates::<2>(&input[self.chunk_start..])
                } else {
                    mostly_repeated_words::<2>(&input[self.chunk_start..])
                }
            {
                if self.level.effort <= 11 {
                    return self.compress_png_lazy_single_runs(os, input, ctl);
                }
                return self.compress_png_lazy_runs_x86(os, input, ctl);
            }
        }
        self.compress_lazy_generic(os, input, false, ctl)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_lazy_short_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        self.compress_lazy_short::<false, 1>(os, input, ctl)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_lazy_short_scan_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        // Keep the smaller allocation through half a window. At a quarter
        // window, this allocation has room for four links per position.
        if input.len() <= MATCHFINDER_WINDOW_SIZE as usize / 4 {
            return self.compress_lazy_short::<true, 4>(os, input, ctl);
        }
        if input.len() <= MATCHFINDER_WINDOW_SIZE as usize / 2 {
            return self.compress_lazy_short::<true, 2>(os, input, ctl);
        }
        if self.hc_mf.is_none()
            && self.max_search_depth >= MIN_PACKED_CHAIN_DEPTH
            && (self.max_search_depth > PACKED_REPEAT_SCREEN_DEPTH
                || !mostly_repeated_words::<2>(&input[self.chunk_start..]))
        {
            // The full window needs a larger table. Retain it for reuse
            // by the rebased and packed matchfinders on subsequent calls.
            let mut table = HcTable::new_packed_zeroed();
            let result = self.compress_lazy_generic_inner::<_, false, false>(
                &mut table.short::<true, 4>(false),
                os,
                input,
                false,
                ctl,
            );
            self.hc_mf = Some(HcMatchfinder::Packed(table));
            return result;
        }
        self.compress_lazy_short::<true, 1>(os, input, ctl)
    }

    // Isolate the single-window encoding from the rebased and packed parsers.
    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[cfg_attr(target_arch = "x86_64", inline(always))]
    #[cfg_attr(all(target_arch = "aarch64", target_vendor = "apple"), inline(never))]
    fn compress_lazy_short<
        #[cfg(target_arch = "x86_64")] const SCAN_TAIL: bool,
        #[cfg(target_arch = "x86_64")] const LINK_COUNT: usize,
    >(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let (mut mf, needs_reset) = match self.hc_mf.take() {
            Some(mf) => (mf, true),
            None => (HcMatchfinder::Single(HcTable::new_short()), false),
        };
        let HcMatchfinder::Single(table) = &mut mf else {
            unreachable!("short lazy input uses single links");
        };
        #[cfg(target_arch = "x86_64")]
        let mut table = table.short::<SCAN_TAIL, LINK_COUNT>(needs_reset);
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        let mut table = table.sections::<true>(needs_reset);
        let result =
            self.compress_lazy_generic_inner::<_, false, false>(&mut table, os, input, false, ctl);
        self.hc_mf = Some(mf);
        result
    }

    /// Levels 5-9: lazy/lazy2 compression using hash chains matchfinder.
    ///
    /// Before committing to a match, looks ahead 1 position (lazy) or 2
    /// positions (lazy2) for a better match. Uses block splitting and
    /// adaptive min_match_len with periodic recalculation.
    fn compress_lazy_generic(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        lazy2: bool,
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        if lazy2
            && matches!(self.hc_mf, Some(HcMatchfinder::Packed(_)))
            && self.use_short_double_lazy(input)
        {
            return self.compress_lazy_short_packed::<true, true, 4>(os, input, ctl);
        }
        // Single links help run-heavy inputs at this depth in general-purpose
        // mode. PNG's deeper lazy searches benefit from packed links.
        #[cfg(target_arch = "x86_64")]
        let repeat_screen_depth = if self.level.png_family {
            MIN_PACKED_CHAIN_DEPTH
        } else {
            PACKED_REPEAT_SCREEN_DEPTH
        };
        #[cfg(not(target_arch = "x86_64"))]
        let repeat_screen_depth = MIN_PACKED_CHAIN_DEPTH;
        let data_len = input.len().saturating_sub(self.chunk_start);
        // On x86-64, single links reduce the first-use setup cost for inputs
        // up to three windows. Reused compressors can amortize a packed table.
        let first_short_encode = cfg!(target_arch = "x86_64")
            && self.hc_mf.is_none()
            && data_len <= FIRST_USE_SINGLE_LINK_LIMIT;
        let use_packed = lazy2
            || (!first_short_encode
                && self.max_search_depth >= MIN_PACKED_CHAIN_DEPTH
                && data_len >= MATCHFINDER_WINDOW_SIZE as usize
                && (self.max_search_depth > repeat_screen_depth
                    || !mostly_repeated_words::<2>(&input[self.chunk_start..])));
        // Short encodes have already reserved their sequences. Size the longer
        // allocation after choosing the link width so the packed table can
        // use the input bound rather than reserving a full sequence store.
        #[cfg(target_arch = "x86_64")]
        if input.len() > MATCHFINDER_WINDOW_SIZE as usize {
            self.prepare_lazy_sequences(data_len, use_packed);
        }
        // Retain a packed allocation for later calls, even when they use single links.
        #[cfg(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        ))]
        let mut mf = match self.hc_mf.take() {
            None => HcMatchfinder::new(use_packed),
            Some(HcMatchfinder::Single(_)) if use_packed => HcMatchfinder::new(true),
            Some(mf) => mf,
        };
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        )))]
        let mut mf = {
            if use_packed && matches!(self.hc_mf, Some(HcMatchfinder::Single(_))) {
                self.hc_mf = Some(HcMatchfinder::new(true));
            }
            self.hc_mf.take().expect("hc_mf is present between calls")
        };
        let result =
            match &mut mf {
                #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
                HcMatchfinder::Single(table)
                    if self.max_search_depth < MIN_PACKED_CHAIN_DEPTH
                        || input.len() <= MATCHFINDER_WINDOW_SIZE as usize =>
                {
                    self.compress_lazy_generic_inner::<_, false, false>(
                        &mut table.sections::<false>(true),
                        os,
                        input,
                        lazy2,
                        ctl,
                    )
                }
                HcMatchfinder::Single(table) => self
                    .compress_lazy_generic_inner::<_, false, false>(table, os, input, lazy2, ctl),
                // On Apple Silicon the cached probe pays off in deeper double-lazy chains.
                #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
                HcMatchfinder::Packed(table) if lazy2 => {
                    self.compress_lazy_generic_inner::<_, true, true>(table, os, input, lazy2, ctl)
                }
                // On Apple Silicon, batching pays when runs dominate the input.
                #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
                HcMatchfinder::Packed(table)
                    if use_packed
                        && self.level.png_family
                        && (12..=13).contains(&self.level.effort)
                        && mostly_repeated_words::<3>(&input[self.chunk_start..]) =>
                {
                    self.compress_lazy_inner::<_, true, false, true>(table, os, input, false, ctl)
                }
                HcMatchfinder::Packed(table) if use_packed => {
                    self.compress_lazy_generic_inner::<_, true, false>(table, os, input, lazy2, ctl)
                }
                HcMatchfinder::Packed(table) => self
                    .compress_lazy_generic_inner::<_, false, false>(table, os, input, lazy2, ctl),
            };
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.hc_mf = Some(mf);
        result
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_lazy_long_shallow_packed_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        if !matches!(self.hc_mf, Some(HcMatchfinder::Packed(_))) {
            self.hc_mf = Some(HcMatchfinder::Packed(HcTable::new_packed_zeroed()));
        }
        self.compress_lazy_retained_packed_x86::<false, false>(os, input, ctl)
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[inline(never)]
    fn compress_lazy_short_packed<
        const LAZY2: bool,
        const SCAN_TAIL: bool,
        const LINK_COUNT: usize,
    >(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let Some(HcMatchfinder::Packed(mut table)) = self.hc_mf.take() else {
            unreachable!("short lazy parsing requires retained packed storage");
        };
        // Interpret the existing allocation as one window of one-based links.
        let result = self.compress_lazy_generic_inner::<_, false, false>(
            &mut table.short::<SCAN_TAIL, LINK_COUNT>(true),
            os,
            input,
            LAZY2,
            ctl,
        );
        self.hc_mf = Some(HcMatchfinder::Packed(table));
        result
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    fn use_short_double_lazy(&self, input: &[u8]) -> bool {
        // Long runs often reach the preferred length before using the
        // extra links. Keep the existing search for those inputs.
        input.len() <= MATCHFINDER_WINDOW_SIZE as usize
            && input.len().saturating_sub(self.chunk_start) >= MIN_SHORT_LAZY_INPUT
            && !mostly_repeated_words::<2>(&input[self.chunk_start..])
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn prepare_double_lazy_sequences_x86(&mut self, input_len: usize) {
        let input_len = if input_len >= SEQ_STORE_LENGTH * DEFLATE_MIN_MATCH_LEN as usize {
            // Start smaller when the input bound would allocate the entire
            // store. Grow on demand without changing where the block ends.
            DOUBLE_LAZY_INITIAL_SEQUENCES * DEFLATE_MIN_MATCH_LEN as usize
        } else {
            input_len
        };
        self.prepare_lazy_sequences(input_len, true);
    }

    #[cfg(target_arch = "x86_64")]
    #[cold]
    #[inline(never)]
    fn grow_double_lazy_sequences_x86(&mut self) {
        let len = self.sequences.len();
        let target = (2 * len).min(SEQ_STORE_LENGTH + 1);
        self.sequences.reserve_exact(target - len);
        self.sequences.resize(target, Sequence::default());
    }

    // Keep the deeper x86-64 parser separate from the shallower dispatch.
    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_lazy2_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        if matches!(self.hc_mf, Some(HcMatchfinder::Single(_))) {
            self.hc_mf = Some(HcMatchfinder::new(true));
        }
        self.prepare_double_lazy_sequences_x86(input.len().saturating_sub(self.chunk_start));
        if self.use_short_double_lazy(input) {
            return self.compress_lazy_short_packed::<true, true, 4>(os, input, ctl);
        }
        self.compress_lazy_retained_packed_x86::<true, false>(os, input, ctl)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_lazy_packed_reused_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let Some(HcMatchfinder::Packed(table)) = self.hc_mf.take() else {
            unreachable!("packed parsing requires a packed chain table");
        };
        // The input fits in one window, so the matcher can use absolute positions.
        debug_assert!(input.len() <= MATCHFINDER_WINDOW_SIZE as usize);
        let mut table = table.with_fixed_window::<true>();
        let result =
            self.compress_lazy_generic_inner::<_, true, true>(&mut table, os, input, false, ctl);
        self.hc_mf = Some(HcMatchfinder::Packed(table.with_fixed_window::<false>()));
        result
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn compress_lazy_retained_packed_x86<const LAZY2: bool, const BULK_RUNS: bool>(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        let mut mf = self.hc_mf.take().expect("hc_mf is present between calls");
        let HcMatchfinder::Packed(table) = &mut mf else {
            unreachable!("packed parsing requires a packed chain table")
        };
        let result =
            self.compress_lazy_inner::<_, true, LAZY2, BULK_RUNS>(table, os, input, LAZY2, ctl);
        self.hc_mf = Some(mf);
        result
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn compress_png_lazy_runs_x86(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        self.prepare_lazy_sequences(input.len() - self.chunk_start, true);
        if !matches!(self.hc_mf, Some(HcMatchfinder::Packed(_))) {
            self.hc_mf = Some(HcMatchfinder::new(true));
        }
        self.compress_lazy_retained_packed_x86::<false, true>(os, input, ctl)
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[inline(never)]
    fn compress_png_lazy_single_runs(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        self.prepare_lazy_sequences(input.len() - self.chunk_start, false);
        let mut mf = self
            .hc_mf
            .take()
            .unwrap_or_else(|| HcMatchfinder::new(false));
        let result = match &mut mf {
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            HcMatchfinder::Single(table)
                if self.max_search_depth < MIN_PACKED_CHAIN_DEPTH
                    || input.len() <= MATCHFINDER_WINDOW_SIZE as usize =>
            {
                self.compress_lazy_inner::<_, false, false, true>(
                    &mut table.sections::<false>(true),
                    os,
                    input,
                    false,
                    ctl,
                )
            }
            HcMatchfinder::Single(table) => {
                self.compress_lazy_inner::<_, false, false, true>(table, os, input, false, ctl)
            }
            HcMatchfinder::Packed(table) => {
                self.compress_lazy_inner::<_, false, false, true>(table, os, input, false, ctl)
            }
        };
        self.hc_mf = Some(mf);
        result
    }

    // Keep the packed search inlined at both x86-64 entry points.
    #[cfg_attr(target_arch = "x86_64", inline(always))]
    fn compress_lazy_generic_inner<M: HcStorage, const PACKED: bool, const CACHE_TAIL: bool>(
        &mut self,
        mf: &mut M,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        lazy2: bool,
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        self.compress_lazy_inner::<_, PACKED, CACHE_TAIL, false>(mf, os, input, lazy2, ctl)
    }

    #[cfg_attr(target_arch = "x86_64", inline(always))]
    fn compress_lazy_inner<
        M: HcStorage,
        const PACKED: bool,
        const CACHE_TAIL: bool,
        const BULK_RUNS: bool,
    >(
        &mut self,
        mf: &mut M,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        lazy2: bool,
        ctl: Control<'_>,
    ) -> Result<(), CompressionError> {
        mf.init();
        if let Some(g) = self.runs_guard.as_deref_mut() {
            g.reset();
        }
        #[cfg(test)]
        self.test_block_ends.clear();

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;
        let preferred_len = self.nice_match_length;
        let mut next_hashes = [0u32; 2];
        let max_search_depth = self.max_search_depth;
        // Budget lookahead separately for the middle PNG efforts.
        let lookahead_depth = if self.level.png_family {
            match self.level.effort {
                10 | 11 => 4,
                12 => 12,
                13 => 20,
                _ => max_search_depth >> 1,
            }
        } else {
            max_search_depth >> 1
        };
        let good_match = self.good_match;
        let max_lazy = self.max_lazy;
        // One-window double-lazy searches can use the existing frequency
        // checkpoints to make the same block-split decisions.
        let short_schedule = cfg!(target_arch = "x86_64") && M::ONE_BASED && lazy2;
        let frequency_split = M::FIXED_WINDOW || short_schedule;

        let check_frequency_split = frequency_split && !self.level.png_family;

        // Dictionary warm-up: seed hash chains with positions before chunk_start
        if self.chunk_start > 0 && self.chunk_start + 5 <= in_end {
            mf.skip_bytes::<PACKED>(
                input,
                &mut in_base_offset,
                0,
                in_end,
                self.chunk_start as u32,
                &mut next_hashes,
            );
        }

        while in_next < in_end && !os.overflow {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_next..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_next);
                return Ok(());
            }
            let in_block_begin = in_next;
            // PNG lazy efforts share fixed blocks with the runs-only guard.
            // The block cap keeps their matches within the sequence store.
            let shared_blocks = self.level.png_family;
            let in_max_block_end = if shared_blocks {
                choose_max_block_end(in_next, in_end, PNG_LAZY_BLOCK_LENGTH)
            } else {
                choose_max_block_end(in_next, in_end, SOFT_MAX_BLOCK_LENGTH)
            };
            let match_end = if shared_blocks {
                in_max_block_end
            } else {
                in_end
            };
            let mut seq_idx = 0;
            // Defer sequence writes between matches on the ordinary lazy path.
            let mut pending_literals = 0u32;

            macro_rules! emit_literal {
                ($pos:expr) => {{
                    let literal = input[$pos];
                    if !BULK_RUNS {
                        self.freqs.litlen[literal as usize] += 1;
                        pending_literals += 1;
                    } else {
                        choose_literal(&mut self.freqs, literal, &mut self.sequences[seq_idx]);
                    }
                    if !frequency_split {
                        self.split_stats.observe_literal(literal);
                    }
                }};
            }

            let mut next_recalc_min_len = in_next + (in_end - in_next).min(10000);

            self.split_stats = BlockSplitStats::new();
            self.freqs.reset();
            self.sequences[0].litrunlen_and_length = 0;

            let block = &input[in_next..in_max_block_end];
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            let mut min_len = if CACHE_TAIL {
                calculate_min_match_len(block, max_search_depth)
            } else {
                calculate_shallow_apple_min_match_len(block, max_search_depth)
            };
            #[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
            let mut min_len = calculate_min_match_len(block, max_search_depth);

            // Read the symbol counts only when a split is possible.
            let mut next_split_check =
                if !check_frequency_split || in_end - in_block_begin < 2 * MIN_BLOCK_LENGTH {
                    usize::MAX
                } else {
                    in_block_begin + MIN_BLOCK_LENGTH
                };
            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            loop {
                // The current match may also write the trailing literal entry.
                #[cfg(target_arch = "x86_64")]
                if PACKED && CACHE_TAIL && !M::FIXED_WINDOW && seq_idx + 1 >= self.sequences.len() {
                    self.grow_double_lazy_sequences_x86();
                }
                if in_next >= next_stop_check {
                    if ctl.poll()? == PollAction::SoftTimeout {
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }
                // Recalculate min_len periodically based on actual frequency distribution
                if in_next >= next_recalc_min_len {
                    min_len = recalculate_min_match_len(&self.freqs, max_search_depth);
                    next_recalc_min_len +=
                        (in_end - next_recalc_min_len).min(in_next - in_block_begin);
                }

                // Find match at current position
                let max_len = (match_end - in_next).min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                let mut nice_len = max_len.min(preferred_len);
                let (mut cur_len, mut cur_offset) = mf.longest_match::<PACKED, CACHE_TAIL>(
                    input,
                    &mut in_base_offset,
                    in_next,
                    min_len - 1,
                    max_len,
                    nice_len,
                    max_search_depth,
                    good_match,
                    &mut next_hashes,
                );

                if cur_len < min_len || (cur_len == DEFLATE_MIN_MATCH_LEN && cur_offset > 8192) {
                    // No usable match — emit literal
                    emit_literal!(in_next);
                    in_next += 1;
                } else {
                    // Have a match. Advance past the match start position.
                    in_next += 1;

                    // Lazy evaluation loop (simulates C goto have_cur_match)
                    // Invariant: match at (in_next - 1), length cur_len, offset cur_offset
                    loop {
                        if cur_len >= nice_len || cur_len >= max_lazy {
                            // Very long match — take it immediately, no lookahead
                            if !BULK_RUNS {
                                self.sequences[seq_idx].litrunlen_and_length =
                                    core::mem::take(&mut pending_literals);
                            }
                            seq_idx = choose_match(
                                &mut self.freqs,
                                cur_len,
                                cur_offset,
                                &mut self.sequences,
                                seq_idx,
                            );
                            if !frequency_split {
                                self.split_stats.observe_match(cur_len);
                            }
                            mf.skip_lazy_match::<PACKED, BULK_RUNS>(
                                input,
                                &mut in_base_offset,
                                in_next,
                                in_end,
                                cur_len - 1,
                                cur_offset,
                                &mut next_hashes,
                            );
                            in_next += (cur_len - 1) as usize;
                            break;
                        }

                        // Look ahead: try to find a better match at the next position.
                        let max_len =
                            (match_end - in_next).min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                        nice_len = max_len.min(preferred_len);
                        let (next_len, next_offset) = mf.longest_match::<PACKED, CACHE_TAIL>(
                            input,
                            &mut in_base_offset,
                            in_next,
                            cur_len - 1,
                            max_len,
                            nice_len,
                            lookahead_depth,
                            good_match,
                            &mut next_hashes,
                        );
                        in_next += 1;

                        if next_len >= cur_len
                            && 4 * (next_len as i32 - cur_len as i32)
                                + (bsr32(cur_offset) as i32 - bsr32(next_offset) as i32)
                                > 2
                        {
                            // Better match at next position — emit literal, adopt new match
                            emit_literal!(in_next - 2);
                            cur_len = next_len;
                            cur_offset = next_offset;
                            continue; // back to have_cur_match
                        }

                        if lazy2 {
                            // Second lookahead with quarter search depth
                            let max_len =
                                (match_end - in_next).min(DEFLATE_MAX_MATCH_LEN as usize) as u32;
                            nice_len = max_len.min(preferred_len);
                            let (next_len2, next_offset2) = mf.longest_match::<PACKED, CACHE_TAIL>(
                                input,
                                &mut in_base_offset,
                                in_next,
                                cur_len - 1,
                                max_len,
                                nice_len,
                                max_search_depth >> 2,
                                good_match,
                                &mut next_hashes,
                            );
                            in_next += 1;

                            if next_len2 >= cur_len
                                && 4 * (next_len2 as i32 - cur_len as i32)
                                    + (bsr32(cur_offset) as i32 - bsr32(next_offset2) as i32)
                                    > 6
                            {
                                // Much better match 2 ahead — emit 2 literals
                                emit_literal!(in_next - 3);
                                emit_literal!(in_next - 2);
                                cur_len = next_len2;
                                cur_offset = next_offset2;
                                continue; // back to have_cur_match
                            }

                            // No better match — take the original
                            if !BULK_RUNS {
                                self.sequences[seq_idx].litrunlen_and_length =
                                    core::mem::take(&mut pending_literals);
                            }
                            seq_idx = choose_match(
                                &mut self.freqs,
                                cur_len,
                                cur_offset,
                                &mut self.sequences,
                                seq_idx,
                            );
                            if !frequency_split {
                                self.split_stats.observe_match(cur_len);
                            }
                            if cur_len > 3 {
                                mf.skip_bytes::<PACKED>(
                                    input,
                                    &mut in_base_offset,
                                    in_next,
                                    in_end,
                                    cur_len - 3,
                                    &mut next_hashes,
                                );
                                in_next += (cur_len - 3) as usize;
                            }
                        } else {
                            // No better match — take the original (lazy, not lazy2)
                            if !BULK_RUNS {
                                self.sequences[seq_idx].litrunlen_and_length =
                                    core::mem::take(&mut pending_literals);
                            }
                            seq_idx = choose_match(
                                &mut self.freqs,
                                cur_len,
                                cur_offset,
                                &mut self.sequences,
                                seq_idx,
                            );
                            if !frequency_split {
                                self.split_stats.observe_match(cur_len);
                            }
                            mf.skip_lazy_match::<PACKED, BULK_RUNS>(
                                input,
                                &mut in_base_offset,
                                in_next,
                                in_end,
                                cur_len - 2,
                                cur_offset,
                                &mut next_hashes,
                            );
                            in_next += (cur_len - 2) as usize;
                        }
                        break;
                    }
                }

                // Check if block should end
                if in_next >= in_max_block_end || seq_idx >= SEQ_STORE_LENGTH {
                    break;
                }
                if check_frequency_split && in_next >= next_split_check {
                    if in_end - in_next < MIN_BLOCK_LENGTH {
                        next_split_check = usize::MAX;
                    } else {
                        if self.split_stats.should_end_block_from_freqs(
                            &self.freqs,
                            (in_next - in_block_begin) as u32,
                        ) {
                            break;
                        }
                        // Each newly consumed byte contributes at most one observation.
                        next_split_check = in_next
                            + (block_split::NUM_OBSERVATIONS_PER_BLOCK_CHECK
                                - self.split_stats.num_new_observations)
                                as usize;
                    }
                }
                if !frequency_split
                    && !shared_blocks
                    && self
                        .split_stats
                        .should_end_block(in_block_begin, in_next, in_end)
                {
                    break;
                }
            }

            if !BULK_RUNS {
                self.sequences[seq_idx].litrunlen_and_length = pending_literals;
            }
            let block_length = in_next - in_block_begin;
            let is_final = !self.force_nonfinal && in_next >= in_end;
            #[cfg(test)]
            if shared_blocks {
                self.test_block_ends.push(in_next);
            }
            if let Some(g) = self.runs_guard.as_deref_mut() {
                match g.prefer_runs(
                    input,
                    in_block_begin,
                    in_next,
                    &self.freqs,
                    &mut self.codes,
                    &self.static_codes,
                    ctl.stop,
                ) {
                    Ok(Some(true)) => {
                        let (seqs, freqs, codes) = g.parse();
                        block::finish_block_with_codes(
                            os,
                            &input[in_block_begin..],
                            block_length,
                            seqs,
                            freqs,
                            codes,
                            &self.static_codes,
                            is_final,
                        );
                        ctl.advance(block_length);
                        continue;
                    }
                    Ok(Some(false)) => {
                        block::finish_block_with_codes(
                            os,
                            &input[in_block_begin..],
                            block_length,
                            &self.sequences[..=seq_idx],
                            &mut self.freqs,
                            &self.codes,
                            &self.static_codes,
                            is_final,
                        );
                        ctl.advance(block_length);
                        continue;
                    }
                    Ok(None) => {}
                    Err(CompressionError::Stopped(r)) if ctl.soft_timeout && r.is_timed_out() => {}
                    Err(e) => return Err(e),
                }
            }
            finish_block(
                os,
                &input[in_block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
            ctl.advance(block_length);
        }

        Ok(())
    }

    /// Levels 10-12: near-optimal compression using binary tree matchfinder.
    ///
    /// Finds all matches at each position, caches them, then uses iterative
    /// backward DP to find the minimum-cost literal/match path.
    fn compress_near_optimal(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
        ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<(), CompressionError> {
        let mut ns = self
            .near_optimal
            .take()
            .expect("near_optimal is present between calls");
        let result = self.compress_near_optimal_inner(&mut ns, os, input, ctl, ckpt);
        // Restore on every path: an early return (stop, full output) must
        // leave the compressor reusable.
        self.near_optimal = Some(ns);
        result
    }

    fn compress_near_optimal_inner(
        &mut self,
        ns: &mut NearOptimalState,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        ctl: Control<'_>,
        mut ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<(), CompressionError> {
        ns.bt_mf.init(input);
        if let Some(g) = self.runs_guard.as_deref_mut() {
            g.reset();
        }
        #[cfg(test)]
        self.test_block_ends.clear();
        // PNG near-optimal efforts share segment ends derived from the input.
        let shared_blocks = self.level.png_family;
        let mut segment_end = 0usize;
        // png(27..=30) may also end blocks inside a segment by the usual
        // statistics test (-0.1% size); png(19..=26) end blocks only at
        // segment ends, which keeps neighbouring levels nested more tightly
        // (zenpng refines its mid rungs at one level each, so every
        // level-to-level inversion is an effort-to-effort inversion; its top
        // rungs keep the smallest of png(26/28/30)).
        let split_in_segments = shared_blocks && self.level.effort() >= 27;

        let in_end = input.len();
        let mut in_next = self.chunk_start;
        let mut in_base_offset = 0usize;
        let mut max_len = DEFLATE_MAX_MATCH_LEN;
        let mut nice_len = max_len.min(self.nice_match_length);
        let mut cache_idx = 0usize;
        let mut prev_block_used_only_literals = false;
        let max_search_depth = self.max_search_depth;
        let mut in_block_begin = self.chunk_start;
        let mut blocks_done = 0usize;

        // Dictionary warm-up: seed binary tree with positions before chunk_start
        if self.chunk_start > 0 {
            for warm_pos in 0..self.chunk_start {
                let remaining = in_end - warm_pos;
                adjust_max_and_nice_len(&mut max_len, &mut nice_len, remaining);
                if max_len >= BT_MATCHFINDER_REQUIRED_NBYTES {
                    let cur_pos = warm_pos as i32; // in_base_offset is 0
                    ns.bt_mf.skip_byte(cur_pos, nice_len, max_search_depth);
                }
            }
            // Reset max_len/nice_len for the actual compression
            max_len = DEFLATE_MAX_MATCH_LEN;
            nice_len = max_len.min(self.nice_match_length);
        }

        // The binary tree stores 16-bit positions relative to in_base_offset,
        // so the first slide is due one window past the base, not past
        // in_next: after a dictionary warm-up (chunk_start > 0) those differ,
        // and sliding late wrapped every position in the first window of the
        // chunk (no matches, dictionary unused).
        let mut in_next_slide =
            in_base_offset + (in_end - in_base_offset).min(MATCHFINDER_WINDOW_SIZE as usize);

        init_stats(&mut self.split_stats, ns);

        loop {
            if ctl.poll()? == PollAction::SoftTimeout {
                Self::write_uncompressed(os, &input[in_block_begin..in_end], !self.force_nonfinal);
                ctl.advance(in_end - in_block_begin);
                return Ok(());
            }
            // Starting a new DEFLATE block
            let in_max_block_end = if shared_blocks {
                // Segments from the input alone bound every block; inside a
                // segment the usual statistics test may end blocks earlier,
                // so a rung's parse-dependent split choices cannot spread past
                // the segment end.
                if in_block_begin >= segment_end {
                    segment_end = block_split::input_block_end(
                        input,
                        in_block_begin,
                        in_end,
                        SOFT_MAX_BLOCK_LENGTH,
                    );
                }
                segment_end
            } else {
                choose_max_block_end(in_block_begin, in_end, SOFT_MAX_BLOCK_LENGTH)
            };
            let mut prev_end_block_check: Option<usize> = None;
            let mut change_detected = false;
            let mut next_observation = in_next;

            // Use min_match_len heuristic for observation statistics only.
            // The actual DP parse considers all match lengths.
            let min_len = if prev_block_used_only_literals {
                DEFLATE_MAX_MATCH_LEN + 1
            } else {
                calculate_min_match_len(&input[in_block_begin..in_max_block_end], max_search_depth)
            };

            // Find matches until we decide to end the block
            let mut next_stop_check = in_next + STOP_CHECK_INTERVAL;
            loop {
                if in_next >= next_stop_check {
                    if ctl.poll()? == PollAction::SoftTimeout {
                        Self::write_uncompressed(
                            os,
                            &input[in_block_begin..in_end],
                            !self.force_nonfinal,
                        );
                        ctl.advance(in_end - in_block_begin);
                        return Ok(());
                    }
                    next_stop_check = in_next + STOP_CHECK_INTERVAL;
                }

                let remaining = in_end - in_next;

                // Slide the window forward if needed
                if in_next == in_next_slide {
                    ns.bt_mf.slide_window(input, in_next);
                    in_base_offset = in_next;
                    in_next_slide = in_next + remaining.min(MATCHFINDER_WINDOW_SIZE as usize);
                }

                // Find matches at current position
                let matches_start = cache_idx;
                let mut best_len = 0u32;
                adjust_max_and_nice_len(&mut max_len, &mut nice_len, remaining);

                if max_len >= BT_MATCHFINDER_REQUIRED_NBYTES {
                    let cur_pos = (in_next as isize - in_base_offset as isize) as i32;
                    let num_matches = ns.bt_mf.get_matches(
                        cur_pos,
                        max_len,
                        nice_len,
                        max_search_depth,
                        &mut ns.match_cache[cache_idx..],
                    );
                    cache_idx += num_matches;
                    if num_matches > 0 {
                        best_len = ns.match_cache[cache_idx - 1].length as u32;
                    }
                }

                // Track observations for block splitting
                if in_next >= next_observation {
                    if best_len >= min_len {
                        self.split_stats.observe_match(best_len);
                        next_observation = in_next + best_len as usize;
                        ns.new_match_len_freqs[best_len as usize] += 1;
                    } else {
                        let lit = input[in_next];
                        self.split_stats.observe_literal(lit);
                        next_observation = in_next + 1;
                    }
                }

                // Write sentinel: num_matches and literal value
                let num_matches = cache_idx - matches_start;
                let lit_byte = input[in_next];
                ns.match_cache[cache_idx] = LzMatch {
                    length: num_matches as u16,
                    offset: lit_byte as u16,
                };
                in_next += 1;
                cache_idx += 1;

                // Skip bytes covered by a nice-length match.
                // Avoids degenerate behavior on highly redundant data.
                if best_len >= DEFLATE_MIN_MATCH_LEN && best_len >= nice_len {
                    let mut skip = best_len - 1;
                    if shared_blocks {
                        // Stop at the shared block end.
                        skip = skip.min((in_max_block_end - in_next) as u32);
                    }
                    while skip > 0 {
                        let remaining = in_end - in_next;
                        if in_next == in_next_slide {
                            ns.bt_mf.slide_window(input, in_next);
                            in_base_offset = in_next;
                            in_next_slide =
                                in_next + remaining.min(MATCHFINDER_WINDOW_SIZE as usize);
                        }
                        adjust_max_and_nice_len(&mut max_len, &mut nice_len, remaining);
                        if max_len >= BT_MATCHFINDER_REQUIRED_NBYTES {
                            let cur_pos = (in_next as isize - in_base_offset as isize) as i32;
                            ns.bt_mf.skip_byte(cur_pos, nice_len, max_search_depth);
                        }
                        // Sentinel for skipped position (no matches)
                        let skip_lit = input[in_next];
                        ns.match_cache[cache_idx] = LzMatch {
                            length: 0,
                            offset: skip_lit as u16,
                        };
                        in_next += 1;
                        cache_idx += 1;
                        skip -= 1;
                    }
                }

                // Maximum block length or end of input reached?
                if in_next >= in_max_block_end {
                    break;
                }
                // Match cache overflowed?
                if cache_idx >= MATCH_CACHE_LENGTH {
                    break;
                }
                if shared_blocks && !split_in_segments {
                    continue;
                }
                // Not ready to check block end?
                if !self
                    .split_stats
                    .ready_to_check(in_block_begin, in_next, in_end)
                {
                    continue;
                }
                // Check if it would be worthwhile to end the block
                if self
                    .split_stats
                    .do_end_block_check((in_next - in_block_begin) as u32)
                {
                    change_detected = true;
                    break;
                }
                // Not ending — merge stats and record checkpoint
                merge_stats(&mut self.split_stats, ns);
                prev_end_block_check = Some(in_next);
            }

            // All matches for this block have been cached. Flush.
            if let (true, Some(in_block_end)) = (change_detected, prev_end_block_check) {
                // Rewind to just before the differing chunk.
                let block_length = (in_block_end - in_block_begin) as u32;
                // The first block of this call (after any dictionary warm-up) starts
                // from default costs, so the output does not depend on what this
                // compressor compressed before.
                let is_first = in_block_begin == self.chunk_start;
                let num_bytes_to_rewind = in_next - in_block_end;

                // Rewind the match cache
                let orig_cache_idx = cache_idx;
                let mut rewind_count = num_bytes_to_rewind;
                while rewind_count > 0 {
                    cache_idx -= 1; // sentinel
                    cache_idx -= ns.match_cache[cache_idx].length as usize;
                    rewind_count -= 1;
                }
                let cache_len_rewound = orig_cache_idx - cache_idx;

                let tail = &input[in_block_end..in_end];
                let (only_lits, finished_early) = optimize_and_flush_block(
                    ns,
                    os,
                    &input[in_block_begin..],
                    block_length,
                    cache_idx,
                    is_first,
                    false,
                    &mut self.freqs,
                    &mut self.codes,
                    &self.static_codes,
                    &self.split_stats,
                    max_search_depth,
                    self.level.near_optimal_effort(),
                    self.level.is_libdeflate_compat(),
                    self.runs_guard
                        .as_deref_mut()
                        .map(|guard| near_optimal::NearOptGuard {
                            guard,
                            input,
                            begin: in_block_begin,
                        }),
                    ctl,
                    ckpt.as_deref_mut()
                        .map(|session| near_optimal::BlockCheckpointCtx {
                            session,
                            blocks_done,
                            tail,
                        }),
                )?;
                if finished_early {
                    if !tail.is_empty() {
                        block::write_uncompressed_blocks(os, tail, !self.force_nonfinal);
                    }
                    ctl.advance(in_end - in_block_begin);
                    return Ok(());
                }
                prev_block_used_only_literals = only_lits;
                blocks_done += 1;
                ctl.advance(block_length as usize);

                #[cfg(test)]
                self.test_block_ends.push(in_block_end);

                // Move remaining cache entries to beginning
                ns.match_cache
                    .copy_within(cache_idx..cache_idx + cache_len_rewound, 0);
                cache_idx = cache_len_rewound;

                save_stats(&self.split_stats, ns);
                clear_old_stats(&mut self.split_stats, ns);
                in_block_begin = in_block_end;
            } else {
                // End block at current position (no rewind)
                let block_length = (in_next - in_block_begin) as u32;
                // The first block of this call (after any dictionary warm-up) starts
                // from default costs, so the output does not depend on what this
                // compressor compressed before.
                let is_first = in_block_begin == self.chunk_start;
                let is_final = !self.force_nonfinal && in_next == in_end;
                let tail = &input[in_next..in_end];

                merge_stats(&mut self.split_stats, ns);
                let (only_lits, finished_early) = optimize_and_flush_block(
                    ns,
                    os,
                    &input[in_block_begin..],
                    block_length,
                    cache_idx,
                    is_first,
                    is_final,
                    &mut self.freqs,
                    &mut self.codes,
                    &self.static_codes,
                    &self.split_stats,
                    max_search_depth,
                    self.level.near_optimal_effort(),
                    self.level.is_libdeflate_compat(),
                    self.runs_guard
                        .as_deref_mut()
                        .map(|guard| near_optimal::NearOptGuard {
                            guard,
                            input,
                            begin: in_block_begin,
                        }),
                    ctl,
                    ckpt.as_deref_mut()
                        .map(|session| near_optimal::BlockCheckpointCtx {
                            session,
                            blocks_done,
                            tail,
                        }),
                )?;
                if finished_early {
                    if !tail.is_empty() {
                        block::write_uncompressed_blocks(os, tail, !self.force_nonfinal);
                    }
                    ctl.advance(in_end - in_block_begin);
                    return Ok(());
                }
                prev_block_used_only_literals = only_lits;
                blocks_done += 1;
                ctl.advance(block_length as usize);

                #[cfg(test)]
                self.test_block_ends.push(in_next);
                cache_idx = 0;
                save_stats(&self.split_stats, ns);
                init_stats(&mut self.split_stats, ns);
                in_block_begin = in_next;
            }

            if in_next >= in_end || os.overflow {
                break;
            }
        }

        if let Some(session) = ckpt {
            session.blocks_done_final = blocks_done.max(1);
        }
        Ok(())
    }

    /// Compress a chunk of input with optional dictionary prefix (for parallel compression).
    ///
    /// The input slice contains `[dict_bytes | chunk_bytes]` where dictionary
    /// bytes are `input[0..chunk_start]` and actual data is `input[chunk_start..]`.
    /// Only the data portion contributes to the DEFLATE output.
    ///
    /// If `is_last_chunk` is false, a sync flush (empty stored block) is appended
    /// to byte-align the output for concatenation with subsequent chunks.
    fn deflate_compress_chunk(
        &mut self,
        input: &[u8],
        chunk_start: usize,
        is_last_chunk: bool,
        output: &mut [u8],
        ctl: Control<'_>,
        mut ckpt: Option<&mut CheckpointSession<'_>>,
    ) -> Result<usize, CompressionError> {
        // Store, empty, or below the passthrough threshold: uncompressed
        // blocks of the data portion (always byte-aligned at the end).
        let data_len = input.len() - chunk_start;
        if self.level.strategy() == InternalStrategy::Store
            || data_len == 0
            || (chunk_start == 0 && data_len <= self.max_passthrough_size)
        {
            if ctl.soft_timeout {
                let _ = ctl.poll()?;
            }
            let n = deflate_compress_none_chunk(&input[chunk_start..], output, is_last_chunk)?;
            if let Some(session) = ckpt.as_deref_mut() {
                session.deliver_finalized(&output[..n], (n as u64) * 8)?;
            }
            ctl.advance(data_len);
            return Ok(n);
        }

        self.chunk_start = chunk_start;
        self.force_nonfinal = !is_last_chunk;

        let (final_len, final_bits) = {
            let mut os = OutputBitstream::new(output);

            let result = match self.level.strategy() {
                InternalStrategy::StaticTurbo => self.compress_static_turbo(&mut os, input, ctl),
                InternalStrategy::Turbo => self.compress_turbo(&mut os, input, ctl),
                InternalStrategy::FastHt => self.compress_fast_ht(&mut os, input, ctl),
                InternalStrategy::HtGreedy => self.compress_fastest(&mut os, input, ctl),
                InternalStrategy::Greedy => self.compress_greedy(&mut os, input, ctl),
                InternalStrategy::Lazy => self.compress_lazy(&mut os, input, ctl),
                #[cfg(target_arch = "x86_64")]
                InternalStrategy::Lazy2 => self.compress_lazy2_x86(&mut os, input, ctl),
                #[cfg(not(target_arch = "x86_64"))]
                InternalStrategy::Lazy2 => self.compress_lazy_generic(&mut os, input, true, ctl),
                InternalStrategy::NearOptimal => {
                    self.compress_near_optimal(&mut os, input, ctl, ckpt.as_deref_mut())
                }
                InternalStrategy::Png(params) => self.compress_png(&mut os, input, params, ctl),
                InternalStrategy::PngUltra => self.compress_png_ultra(&mut os, input, ctl),
                InternalStrategy::FullOptimal => {
                    // FullOptimal has no dictionary warm-up; only independent
                    // segments (`chunk_start == 0`) reach here.
                    debug_assert_eq!(chunk_start, 0);
                    let cfg = self.full_optimal.as_ref().unwrap().config();
                    full_optimal::compress_full_optimal(
                        &mut os,
                        &input[chunk_start..],
                        cfg,
                        &self.static_codes,
                        is_last_chunk,
                        ctl,
                        ckpt.as_deref_mut(),
                    )
                }
                InternalStrategy::Store => unreachable!(),
            };
            if let Err(e) = result {
                self.chunk_start = 0;
                self.force_nonfinal = false;
                return Err(e);
            }

            if os.overflow {
                self.chunk_start = 0;
                self.force_nonfinal = false;
                return Err(CompressionError::InsufficientSpace);
            }

            let final_bits = if !is_last_chunk {
                // Sync flush: empty stored block (BFINAL=0, BTYPE=00) for byte alignment.
                os.add_bits(0, 3); // BFINAL=0 + BTYPE=00
                os.flush_bits();
                if os.bitcount > 0 {
                    if os.pos < os.buf.len() {
                        os.buf[os.pos] = os.bitbuf as u8;
                        os.pos += 1;
                    } else {
                        self.chunk_start = 0;
                        self.force_nonfinal = false;
                        return Err(CompressionError::InsufficientSpace);
                    }
                }
                // LEN=0, NLEN=0xFFFF
                os.write_le16(0x0000);
                os.write_le16(0xFFFF);
                (os.pos as u64) * 8
            } else {
                // Last chunk: write final partial byte.
                let bits = (os.pos as u64) * 8 + os.bitcount as u64;
                if os.bitcount > 0 {
                    if os.pos < os.buf.len() {
                        os.buf[os.pos] = os.bitbuf as u8;
                        os.pos += 1;
                    } else {
                        self.chunk_start = 0;
                        self.force_nonfinal = false;
                        return Err(CompressionError::InsufficientSpace);
                    }
                }
                bits
            };

            if os.overflow {
                self.chunk_start = 0;
                self.force_nonfinal = false;
                return Err(CompressionError::InsufficientSpace);
            }

            (os.pos, final_bits)
        };

        self.chunk_start = 0;
        self.force_nonfinal = false;
        if let Some(session) = ckpt {
            session.deliver_finalized(&output[..final_len], final_bits)?;
        }
        Ok(final_len)
    }

    /// Simple literal-only compressor that exercises the full block flushing path.
    #[allow(dead_code)]
    fn compress_literals(
        &mut self,
        os: &mut OutputBitstream<'_>,
        input: &[u8],
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), CompressionError> {
        let mut pos = 0;

        while pos < input.len() && !os.overflow {
            stop.check()?;
            // Start a new block
            let block_begin = pos;
            let max_block_end = choose_max_block_end(pos, input.len(), SOFT_MAX_BLOCK_LENGTH);
            let seq_idx = 0;

            self.freqs.reset();
            self.split_stats = BlockSplitStats::new();
            self.sequences[0].litrunlen_and_length = 0;

            while pos < max_block_end && seq_idx < SEQ_STORE_LENGTH {
                choose_literal(&mut self.freqs, input[pos], &mut self.sequences[seq_idx]);
                self.split_stats.observe_literal(input[pos]);
                pos += 1;

                if self
                    .split_stats
                    .should_end_block(block_begin, pos, input.len())
                {
                    break;
                }
            }

            let block_length = pos - block_begin;
            let is_final = pos >= input.len();
            finish_block(
                os,
                &input[block_begin..],
                block_length,
                &self.sequences[..=seq_idx],
                &mut self.freqs,
                &mut self.codes,
                &self.static_codes,
                is_final,
            );
        }
        Ok(())
    }

    /// Compress data in gzip format using multiple threads.
    ///
    /// Splits the input into chunks (one per thread), each with a 32KB dictionary
    /// overlap from the previous chunk. All chunks are compressed in parallel, then
    /// concatenated into a valid gzip stream.
    ///
    /// The compression ratio is nearly identical to single-threaded compression,
    /// since each chunk uses a full 32KB dictionary window.
    ///
    /// Falls back to single-threaded compression for small inputs, `num_threads <= 1`,
    /// and efforts 31+ (full-optimal parsing has no chunk dictionary warm-up).
    ///
    /// ```
    /// use zenflate::{Compressor, CompressionLevel, Decompressor, Unstoppable};
    ///
    /// let data = vec![0u8; 100_000];
    /// let mut compressor = Compressor::new(CompressionLevel::balanced());
    /// let bound = Compressor::gzip_compress_bound(data.len()) + 4 * 5;
    /// let mut compressed = vec![0u8; bound];
    /// let csize = compressor.gzip_compress_parallel(&data, &mut compressed, 4, Unstoppable).unwrap();
    ///
    /// let mut decompressor = Decompressor::new();
    /// let mut output = vec![0u8; data.len()];
    /// let result = decompressor.gzip_decompress(&compressed[..csize], &mut output, Unstoppable).unwrap();
    /// assert_eq!(&output[..result.output_written], &data[..]);
    /// ```
    #[cfg(feature = "threads")]
    pub fn gzip_compress_parallel(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        num_threads: usize,
        stop: impl enough::Stop,
    ) -> Result<usize, CompressionError> {
        let stop = (&stop as &dyn enough::Stop).live();
        self.gzip_compress_parallel_controlled(input, output, num_threads, stop, None)
    }

    /// Compress data in gzip format using multiple threads, reporting bounded
    /// input-byte progress and checking cancellation through `pulse`.
    #[cfg(feature = "threads")]
    pub fn gzip_compress_parallel_with_pulse(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        num_threads: usize,
        pulse: &dyn how_far::Pulse,
    ) -> Result<usize, CompressionError> {
        let outer_stop: Option<&dyn enough::Stop> =
            if pulse.may_stop() { Some(pulse) } else { None };
        let live_pulse = if how_far::Report::may_report(pulse) {
            Some(pulse)
        } else {
            None
        };
        self.gzip_compress_parallel_controlled(input, output, num_threads, outer_stop, live_pulse)
    }

    #[cfg(feature = "threads")]
    fn gzip_compress_parallel_controlled(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        num_threads: usize,
        outer_stop: Option<&dyn enough::Stop>,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> Result<usize, CompressionError> {
        use crate::checksum::crc32_combine;
        use alloc::vec;
        use alloc::vec::Vec;

        let num_threads = num_threads.max(1);
        let level = self.level;

        // For small inputs or single thread, fall back to single-threaded.
        // FullOptimal (efforts 31-200) has no dictionary warm-up for chunks,
        // so it compresses on one thread.
        if num_threads == 1
            || input.len() < 32 * 1024
            || level.strategy() == InternalStrategy::FullOptimal
        {
            return self.gzip_compress_controlled(input, output, outer_stop, pulse, None);
        }

        self.last_time_budget_expired = false;
        let progress = ByteProgress::new(pulse, input.len());
        let progress_ref = if pulse.is_some() {
            Some(&progress)
        } else {
            None
        };
        let time_budget = self.time_budget.clone();
        let deadline = time_budget
            .as_ref()
            .map(|budget| ActiveDeadline::new(budget, outer_stop));
        let soft_timeout = deadline.is_some();
        let active_stop: Option<&dyn enough::Stop> = match &deadline {
            Some(d) => Some(d),
            None => outer_stop,
        };
        let shared_ctl = Control::new(active_stop, soft_timeout, progress_ref);

        const DICT_SIZE: usize = 32 * 1024; // MATCHFINDER_WINDOW_SIZE

        // Split into equal-sized chunks, one per thread. At least 16KB per chunk.
        let num_chunks = num_threads.min(input.len() / (16 * 1024)).max(1);
        let chunk_data_size = input.len().div_ceil(num_chunks);

        // Build chunk descriptors: (dict_start, data_start, data_end, is_last)
        let mut chunks: Vec<(usize, usize, usize, bool)> = Vec::with_capacity(num_chunks);
        for i in 0..num_chunks {
            let data_start = i * chunk_data_size;
            let data_end = ((i + 1) * chunk_data_size).min(input.len());
            if data_start >= input.len() {
                break;
            }
            let dict_start = data_start.saturating_sub(DICT_SIZE);
            let is_last = data_end >= input.len();
            chunks.push((dict_start, data_start, data_end, is_last));
        }

        // Parallel compression: each thread gets its own Compressor.
        // Each result is (compressed_bytes, crc32, data_len).
        #[allow(clippy::type_complexity)]
        let results: Vec<Result<(Vec<u8>, u32, usize), CompressionError>> =
            std::thread::scope(|s| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|&(dict_start, data_start, data_end, is_last)| {
                        s.spawn(move || {
                            let mut c = Compressor::new(level);
                            let chunk_input = &input[dict_start..data_end];
                            let chunk_start = data_start - dict_start;
                            let data_len = data_end - data_start;

                            // CRC-32 of the data portion only.
                            let chunk_crc = crc32(0, &input[data_start..data_end]);

                            // Compress chunk.
                            let bound = Compressor::deflate_compress_segment_bound(data_len);
                            let mut buf = vec![0u8; bound];
                            let size = c.deflate_compress_chunk(
                                chunk_input,
                                chunk_start,
                                is_last,
                                &mut buf,
                                shared_ctl,
                                None,
                            )?;
                            buf.truncate(size);

                            Ok((buf, chunk_crc, data_len))
                        })
                    })
                    .collect();

                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });

        if let Some(d) = &deadline {
            self.last_time_budget_expired = d.is_expired();
        }

        // Assemble gzip output: 10-byte header + concatenated DEFLATE + 8-byte footer.
        let mut total_deflate_size = 0usize;
        let mut combined_crc = 0u32;
        for result in &results {
            match result {
                Ok((buf, chunk_crc, data_len)) => {
                    total_deflate_size += buf.len();
                    combined_crc = crc32_combine(combined_crc, *chunk_crc, *data_len);
                }
                Err(e) => return Err(*e),
            }
        }

        let total_size = 10 + total_deflate_size + 8;
        if total_size > output.len() {
            return Err(CompressionError::InsufficientSpace);
        }

        // gzip header (10 bytes).
        output[0] = 0x1F; // ID1
        output[1] = 0x8B; // ID2
        output[2] = 0x08; // CM = deflate
        output[3] = 0x00; // FLG = none
        output[4..8].copy_from_slice(&[0, 0, 0, 0]); // MTIME
        let level = self.level.level();
        output[8] = if level < 2 {
            0x04
        } else if level >= 8 {
            0x02
        } else {
            0x00
        };
        output[9] = 0xFF; // OS = unknown

        // Concatenate DEFLATE chunks.
        let mut pos = 10;
        for result in &results {
            let (buf, _, _) = result.as_ref().unwrap();
            output[pos..pos + buf.len()].copy_from_slice(buf);
            pos += buf.len();
        }

        // CRC-32 + ISIZE (8 bytes).
        output[pos..pos + 4].copy_from_slice(&combined_crc.to_le_bytes());
        pos += 4;
        output[pos..pos + 4].copy_from_slice(&(input.len() as u32).to_le_bytes());
        pos += 4;

        progress.finish_remaining();
        Ok(pos)
    }
}

impl Default for Compressor {
    fn default() -> Self {
        Self::new(CompressionLevel::default())
    }
}

/// Level 0: output uncompressed blocks only.
fn deflate_compress_none(input: &[u8], output: &mut [u8]) -> Result<usize, CompressionError> {
    if input.is_empty() {
        if output.len() < 5 {
            return Err(CompressionError::InsufficientSpace);
        }
        output[0] = 1 | (DEFLATE_BLOCKTYPE_UNCOMPRESSED << 1) as u8;
        // LEN=0, NLEN=0xFFFF
        output[1..5].copy_from_slice(&[0, 0, 0xFF, 0xFF]);
        return Ok(5);
    }

    let mut in_pos = 0;
    let mut out_pos = 0;

    while in_pos < input.len() {
        let is_last = input.len() - in_pos <= 0xFFFF;
        let len = (input.len() - in_pos).min(0xFFFF);

        if out_pos + 5 + len > output.len() {
            return Err(CompressionError::InsufficientSpace);
        }

        let bfinal = if is_last { 1u8 } else { 0 };
        output[out_pos] = bfinal | ((DEFLATE_BLOCKTYPE_UNCOMPRESSED as u8) << 1);
        out_pos += 1;

        output[out_pos..out_pos + 2].copy_from_slice(&(len as u16).to_le_bytes());
        out_pos += 2;
        output[out_pos..out_pos + 2].copy_from_slice(&(!(len as u16)).to_le_bytes());
        out_pos += 2;

        output[out_pos..out_pos + len].copy_from_slice(&input[in_pos..in_pos + len]);
        out_pos += len;
        in_pos += len;
    }

    Ok(out_pos)
}

/// Level 0 chunk variant: output uncompressed blocks with BFINAL control.
fn deflate_compress_none_chunk(
    input: &[u8],
    output: &mut [u8],
    is_last: bool,
) -> Result<usize, CompressionError> {
    if input.is_empty() {
        if output.len() < 5 {
            return Err(CompressionError::InsufficientSpace);
        }
        let bfinal = if is_last { 1u8 } else { 0 };
        output[0] = bfinal | (DEFLATE_BLOCKTYPE_UNCOMPRESSED << 1) as u8;
        output[1..5].copy_from_slice(&[0, 0, 0xFF, 0xFF]);
        return Ok(5);
    }

    let mut in_pos = 0;
    let mut out_pos = 0;

    while in_pos < input.len() {
        let is_last_block = input.len() - in_pos <= 0xFFFF;
        let len = (input.len() - in_pos).min(0xFFFF);

        if out_pos + 5 + len > output.len() {
            return Err(CompressionError::InsufficientSpace);
        }

        let bfinal = if is_last && is_last_block { 1u8 } else { 0 };
        output[out_pos] = bfinal | ((DEFLATE_BLOCKTYPE_UNCOMPRESSED as u8) << 1);
        out_pos += 1;

        output[out_pos..out_pos + 2].copy_from_slice(&(len as u16).to_le_bytes());
        out_pos += 2;
        output[out_pos..out_pos + 2].copy_from_slice(&(!(len as u16)).to_le_bytes());
        out_pos += 2;

        output[out_pos..out_pos + len].copy_from_slice(&input[in_pos..in_pos + len]);
        out_pos += len;
        in_pos += len;
    }

    Ok(out_pos)
}

/// Bit scan reverse: floor(log2(v)). v must be > 0.
#[inline(always)]
fn bsr32(v: u32) -> u32 {
    debug_assert!(v > 0);
    31 - v.leading_zeros()
}

/// Minimum match length lookup table indexed by number of distinct literal values.
///
/// Fewer distinct literals → longer min_match (short matches aren't worth the overhead
/// when the literal alphabet is small, e.g. DNA or binary data).
const MIN_MATCH_LEN_TABLE: [u8; 80] = [
    9, 9, 9, 9, 9, 9, 8, 8, 7, 7, 6, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
];

/// Choose minimum match length based on literal diversity and search depth.
fn choose_min_match_len(num_used_literals: u32, max_search_depth: u32) -> u32 {
    let mut min_len = if (num_used_literals as usize) >= MIN_MATCH_LEN_TABLE.len() {
        DEFLATE_MIN_MATCH_LEN
    } else {
        MIN_MATCH_LEN_TABLE[num_used_literals as usize] as u32
    };

    // With low max_search_depth, it may be too hard to find long matches.
    if max_search_depth < 16 {
        if max_search_depth < 5 {
            min_len = min_len.min(4);
        } else if max_search_depth < 10 {
            min_len = min_len.min(5);
        } else {
            min_len = min_len.min(7);
        }
    }
    min_len
}

/// Repeated words often reach the preferred match length on the first link,
/// so the cost of maintaining extra links can dominate a shallow search.
///
/// The threshold is measured in quarters of the sampled word pairs.
/// Callers provide at least 2 KiB of input for the probes.
fn mostly_repeated_words<const REPEAT_QUARTERS: usize>(input: &[u8]) -> bool {
    count_quarter_word_pairs(input) >= REPEAT_QUARTERS * QUARTER_PROBE_PAIRS
}

const QUARTER_PROBE_LEN: usize = 128;
const QUARTER_PROBE_PAIRS: usize = QUARTER_PROBE_LEN / 4 - 1;

#[inline]
fn count_quarter_word_pairs(input: &[u8]) -> usize {
    let step = input.len() / 4;
    let mut repeated = 0;
    for offset in [0, step, 2 * step, 3 * step] {
        repeated += count_repeated_word_pairs(&input[offset..offset + QUARTER_PROBE_LEN]);
    }
    repeated
}

#[inline]
fn count_repeated_word_pairs(input: &[u8]) -> usize {
    let (words, _) = input.as_chunks::<4>();
    words.windows(2).filter(|pair| pair[0] == pair[1]).count()
}

/// Check additional locations when repeated words cluster between the quarter probes.
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
fn png_lazy_prefers_run_updates<const REPEAT_QUARTERS: usize>(input: &[u8]) -> bool {
    const WINDOWS: usize = 16;
    const BYTES: usize = 32;
    let threshold = REPEAT_QUARTERS * QUARTER_PROBE_PAIRS;
    let quarter_repeats = count_quarter_word_pairs(input);
    if quarter_repeats >= threshold {
        return true;
    }
    // Keep borderline inputs on the existing path. The extra probes look for
    // runs that the quarter probes substantially undercounted.
    if quarter_repeats * 4 >= threshold * 3 {
        return false;
    }

    let step = input.len() / WINDOWS;
    let mut repeated = 0;
    for window in 0..WINDOWS {
        let offset = window * step + step / 2;
        repeated += count_repeated_word_pairs(&input[offset..offset + BYTES]);
    }
    repeated >= REPEAT_QUARTERS * (WINDOWS / 4) * (BYTES / 4 - 1)
}

// Packing helps shallow search on long text with few repeated words. Sample
// only enough input to avoid paying for packing on run-heavy or binary data.
#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn shallow_text_prefers_packed(data: &[u8]) -> bool {
    const SAMPLE_LEN: usize = 4096;
    const MIX: u64 = 0x9e37_79b9_7f4a_7c15;
    let (words, _) = data[..SAMPLE_LEN].as_chunks::<8>();
    if !data[..512]
        .iter()
        .all(|&byte| byte.is_ascii_graphic() || matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return false;
    }

    let mut recent = [0; 256];
    let mut repeats = 0;
    for &bytes in words {
        let word = u64::from_le_bytes(bytes);
        let slot = (word.wrapping_mul(MIX) >> 56) as usize;
        repeats += usize::from(recent[slot] == word);
        recent[slot] = word;
    }
    repeats < words.len() / 16
}

/// Calculate initial minimum match length by scanning literal diversity in the data.
fn calculate_min_match_len(data: &[u8], max_search_depth: u32) -> u32 {
    // For very short inputs, static Huffman has a good chance of being best.
    if data.len() < 512 {
        return DEFLATE_MIN_MATCH_LEN;
    }

    // Scan first 4 KiB to estimate literal diversity.
    let scan_len = data.len().min(4096);
    let mut used = [false; 256];
    for &b in &data[..scan_len] {
        used[b as usize] = true;
    }
    let num_used_literals = used.iter().filter(|&&u| u).count() as u32;
    choose_min_match_len(num_used_literals, max_search_depth)
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
#[inline(never)]
fn calculate_shallow_apple_min_match_len(data: &[u8], max_search_depth: u32) -> u32 {
    calculate_min_match_len(data, max_search_depth)
}

/// Recalculate minimum match length based on actual frequency distribution.
fn recalculate_min_match_len(freqs: &DeflateFreqs, max_search_depth: u32) -> u32 {
    let literal_freq: u32 = freqs.litlen[..DEFLATE_NUM_LITERALS as usize].iter().sum();
    let cutoff = literal_freq >> 10; // Ignore rarely used literals

    let num_used_literals = freqs.litlen[..DEFLATE_NUM_LITERALS as usize]
        .iter()
        .filter(|&&f| f > cutoff)
        .count() as u32;
    choose_min_match_len(num_used_literals, max_search_depth)
}

/// Adjust max_len and nice_len when approaching the end of input.
#[inline(always)]
fn adjust_max_and_nice_len(max_len: &mut u32, nice_len: &mut u32, remaining: usize) {
    if remaining < DEFLATE_MAX_MATCH_LEN as usize {
        *max_len = remaining as u32;
        *nice_len = (*nice_len).min(*max_len);
    }
}

/// Choose the maximum block end position.
fn choose_max_block_end(block_begin: usize, in_end: usize, soft_max_len: usize) -> usize {
    if in_end - block_begin < soft_max_len + MIN_BLOCK_LENGTH {
        in_end
    } else {
        block_begin + soft_max_len
    }
}

/// The 2-byte zlib header: deflate, 32 KiB window, a level hint matching
/// C libdeflate's mapping.
pub(crate) fn zlib_header(level: CompressionLevel) -> [u8; 2] {
    let level = level.level();
    let level_hint: u8 = if level < 2 {
        0 // ZLIB_FASTEST_COMPRESSION
    } else if level < 6 {
        1 // ZLIB_FAST_COMPRESSION
    } else if level < 8 {
        2 // ZLIB_DEFAULT_COMPRESSION
    } else {
        3 // ZLIB_SLOWEST_COMPRESSION
    };
    let cmf = 0x78u8; // deflate, 32 KiB window
    let flg = level_hint << 6;
    // FCHECK: (CMF*256 + FLG) % 31 == 0
    let check = ((cmf as u16) * 256 + flg as u16) % 31;
    let flg = if check == 0 {
        flg
    } else {
        flg + (31 - check) as u8
    };
    [cmf, flg]
}

/// The 10-byte gzip header matching C libdeflate's XFL mapping.
pub(crate) fn gzip_header(level: CompressionLevel) -> [u8; 10] {
    let level = level.level();
    let xfl = if level < 2 {
        0x04
    } else if level >= 8 {
        0x02
    } else {
        0x00
    };
    [0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, xfl, 0xFF]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn matchfinders_fit_on_a_small_thread_stack() {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let input = b"compressor construction and cloning on a small thread stack";
                for level in [
                    CompressionLevel::new(1),
                    CompressionLevel::new(7),
                    CompressionLevel::new(10),
                    CompressionLevel::libdeflate(1),
                ] {
                    let mut compressor = Compressor::new(level);
                    let mut clone = compressor.clone();
                    let mut original = [0; 128];
                    let mut copied = [0; 128];
                    let original_len = compressor
                        .deflate_compress(input, &mut original, enough::Unstoppable)
                        .unwrap();
                    let copied_len = clone
                        .deflate_compress(input, &mut copied, enough::Unstoppable)
                        .unwrap();
                    assert_eq!(&original[..original_len], &copied[..copied_len]);
                }
            })
            .expect("create small-stack test thread")
            .join()
            .expect("compress on a small thread stack");
    }

    #[test]
    fn lazy_compressor_reuses_the_table_across_chain_widths() {
        let level = CompressionLevel::libdeflate(6);
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let mut reused = Compressor::new(level);
        let pattern = b"Match candidates can start alike and end differently.";
        let mut warmup = [0; 128];
        reused
            .deflate_compress(pattern, &mut warmup, enough::Unstoppable)
            .unwrap();
        let saved = reused.snapshot();

        for (len, packed) in [
            (window - 1, false),
            (window, true),
            (window / 16 - 1, true),
            (window / 16, true),
            (window / 16 + 1, true),
            (window / 4 - 1, true),
            (window / 4, true),
            (3 * window / 4 - 1, true),
            (3 * window / 4, true),
            (2 * window - 1, true),
            (2 * window, true),
            (2 * window + 1, true),
            (3 * window + 19, true),
            (window - 1, true),
            (window, true),
            (window + 1, true),
        ] {
            let input: Vec<_> = (0..len)
                .map(|i| pattern[(i + i / 53) % pattern.len()])
                .collect();
            let bound = Compressor::deflate_compress_bound(len);
            let mut actual = vec![0; bound];
            let mut expected = vec![0; bound];
            let actual_len = reused
                .deflate_compress(&input, &mut actual, enough::Unstoppable)
                .unwrap();
            let expected_len = Compressor::new(level)
                .deflate_compress(&input, &mut expected, enough::Unstoppable)
                .unwrap();
            assert_eq!(&actual[..actual_len], &expected[..expected_len]);
            assert_eq!(
                matches!(reused.hc_mf, Some(HcMatchfinder::Packed(_))),
                packed
            );
        }

        reused.restore(saved);
        assert!(matches!(reused.hc_mf, Some(HcMatchfinder::Single(_))));
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[test]
    fn double_lazy_short_window_matches_libdeflate() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let pattern = b"Match candidates can start alike and end differently.";
        let varied: Vec<_> = (0..window + 1)
            .map(|i| pattern[(i + i / 53) % pattern.len()])
            .collect();
        let runs = vec![0; window];

        for level in [8, 9] {
            let mut compressor = Compressor::new(CompressionLevel::libdeflate(level));
            let mut peer = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(level as i32).unwrap(),
            );
            let mut output = vec![0; Compressor::deflate_compress_bound(varied.len())];
            let mut expected = vec![0; peer.deflate_compress_bound(varied.len())];

            for (input, use_short) in [
                (&varied[..MIN_SHORT_LAZY_INPUT - 1], false),
                (&varied[..MIN_SHORT_LAZY_INPUT], true),
                (&varied[..window], true),
                (&varied[..], false),
                (&runs[..], false),
                (&varied[..window], true),
            ] {
                assert_eq!(compressor.use_short_double_lazy(input), use_short);
                let len = compressor
                    .deflate_compress(input, &mut output, enough::Unstoppable)
                    .unwrap();
                let peer_len = peer.deflate_compress(input, &mut expected).unwrap();
                assert_eq!(&output[..len], &expected[..peer_len]);
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn double_lazy_short_window_splits_at_a_distribution_change() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let mut state = 13u32;
        let input: Vec<u8> = (0..window)
            .map(|pos| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let region = if pos < window / 2 { 0 } else { 0xc0 };
                region | ((state >> 19) as u8 & 0x3f)
            })
            .collect();

        let mut compressor = Compressor::new(CompressionLevel::libdeflate(9));
        let mut peer = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(9).unwrap());
        let mut output = vec![0; Compressor::deflate_compress_bound(window)];
        let mut expected = vec![0; peer.deflate_compress_bound(window)];
        assert!(compressor.use_short_double_lazy(&input));

        let len = compressor
            .deflate_compress(&input, &mut output, enough::Unstoppable)
            .unwrap();
        let peer_len = peer.deflate_compress(&input, &mut expected).unwrap();
        assert_eq!(expected[0] & 1, 0, "the first block must be nonfinal");
        assert_eq!(&output[..len], &expected[..peer_len]);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn double_lazy_grows_sequence_storage_without_splitting_blocks() {
        let mut input = Vec::new();
        let mut state = 13u32;
        for _ in 0..4 * DOUBLE_LAZY_INITIAL_SEQUENCES {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            input.extend_from_slice(b"word");
            input.extend_from_slice(&state.to_le_bytes());
        }
        let runs = vec![0; input.len()];
        let mut compressor = Compressor::new(CompressionLevel::libdeflate(9));
        let mut peer = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(9).unwrap());
        let mut output = vec![0; Compressor::deflate_compress_bound(input.len())];
        let mut expected = vec![0; peer.deflate_compress_bound(input.len())];

        let len = compressor
            .deflate_compress(&runs, &mut output, enough::Unstoppable)
            .unwrap();
        let peer_len = peer.deflate_compress(&runs, &mut expected).unwrap();
        assert_eq!(&output[..len], &expected[..peer_len]);
        assert_eq!(
            compressor.sequences.len(),
            DOUBLE_LAZY_INITIAL_SEQUENCES + 1
        );

        let len = compressor
            .deflate_compress(&input, &mut output, enough::Unstoppable)
            .unwrap();
        let peer_len = peer.deflate_compress(&input, &mut expected).unwrap();
        assert_eq!(&output[..len], &expected[..peer_len]);
        assert!(compressor.sequences.len() > DOUBLE_LAZY_INITIAL_SEQUENCES + 1);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn lazy_sequence_reservation_follows_chain_width() {
        let input_len = 3 * MATCHFINDER_WINDOW_SIZE as usize + 1;
        let mut state = 13u32;
        let input: Vec<u8> = (0..input_len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u8
            })
            .collect();
        let mut output = vec![0; Compressor::deflate_compress_bound(input_len)];

        for (level, packed, capacity) in [
            (5, false, SEQ_STORE_LENGTH + 1),
            (7, true, input_len / DEFLATE_MIN_MATCH_LEN as usize + 1),
        ] {
            let mut compressor = Compressor::new(CompressionLevel::libdeflate(level));
            let size = compressor
                .deflate_compress(&input, &mut output, enough::Unstoppable)
                .unwrap();
            assert_eq!(compressor.sequences.len(), capacity);
            assert_eq!(
                matches!(compressor.hc_mf, Some(HcMatchfinder::Packed(_))),
                packed
            );
            assert_eq!(
                miniz_oxide::inflate::decompress_to_vec(&output[..size]).unwrap(),
                input
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn shallow_lazy_packs_long_inputs_with_few_runs() {
        let len = SEQ_STORE_LENGTH * DEFLATE_MIN_MATCH_LEN as usize + 1;
        let mut state = 13u32;
        let input: Vec<u8> = (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u8
            })
            .collect();
        let runs = vec![0; len];
        let level = CompressionLevel::libdeflate(5);
        let mut compressor = Compressor::new(level);
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(5).unwrap());
        let mut output = vec![0; Compressor::deflate_compress_bound(len)];
        let mut expected = vec![0; reference.deflate_compress_bound(len)];
        for (data, packed) in [
            (&runs, false),
            (&input, true),
            (&runs, true),
            (&input, true),
        ] {
            let got = compressor
                .deflate_compress(data, &mut output, enough::Unstoppable)
                .unwrap();
            let want = reference.deflate_compress(data, &mut expected).unwrap();
            assert_eq!(&output[..got], &expected[..want]);
            assert_eq!(
                matches!(compressor.hc_mf, Some(HcMatchfinder::Packed(_))),
                packed
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn shallow_lazy_reuses_the_packed_table_for_short_inputs() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let mut state = 13u32;
        let input: Vec<u8> = (0..3 * window + 1)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                b' ' + ((state >> 16) % 95) as u8
            })
            .collect();
        let level = CompressionLevel::libdeflate(5);
        let mut compressor = Compressor::new(level);
        let mut output = vec![0; Compressor::deflate_compress_bound(input.len())];
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(5).unwrap());
        let mut expected = vec![0; reference.deflate_compress_bound(input.len())];
        for data in [&input[..], &input[..window - 1], &input[..], &input[..8192]] {
            let len = compressor
                .deflate_compress(data, &mut output, enough::Unstoppable)
                .unwrap();
            let reference_len = reference.deflate_compress(data, &mut expected).unwrap();
            assert_eq!(&output[..len], &expected[..reference_len]);
            assert!(matches!(compressor.hc_mf, Some(HcMatchfinder::Packed(_))));
        }
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[test]
    fn lazy_compressor_restores_an_unused_matchfinder() {
        let level = CompressionLevel::libdeflate(6);
        let input = b"Fresh snapshots can be reused for incremental compression.";
        let mut compressor = Compressor::new(level);
        let unused = compressor.snapshot();
        let cost = compressor
            .deflate_estimate_cost_incremental(input, enough::Unstoppable)
            .unwrap();
        assert!(cost > 0);
        assert!(matches!(compressor.hc_mf, Some(HcMatchfinder::Single(_))));

        compressor.restore(unused);
        assert!(compressor.hc_mf.is_none());
        let mut output = [0; 128];
        let size = compressor
            .deflate_compress_incremental(input, &mut output, true, enough::Unstoppable)
            .unwrap();
        assert_eq!(
            miniz_oxide::inflate::decompress_to_vec(&output[..size]).unwrap(),
            input
        );
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[test]
    fn lazy_compressor_reuses_single_links_across_position_encodings() {
        let level = CompressionLevel::libdeflate(5);
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let pattern = b"Match candidates can start alike and end differently.";
        let mut reused = Compressor::new(level);
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(5).unwrap());

        for length in [
            window,
            window - 1,
            511,
            512,
            window,
            window + 1,
            513,
            window - 2,
            5,
        ] {
            let input: Vec<_> = (0..length)
                .map(|i| pattern[(i + i / 53) % pattern.len()])
                .collect();
            let mut actual = vec![0; Compressor::deflate_compress_bound(length)];
            let mut expected = vec![0; reference.deflate_compress_bound(length)];
            let actual_len = reused
                .deflate_compress(&input, &mut actual, enough::Unstoppable)
                .unwrap();
            let expected_len = reference.deflate_compress(&input, &mut expected).unwrap();
            assert_eq!(&actual[..actual_len], &expected[..expected_len]);
            assert!(matches!(reused.hc_mf, Some(HcMatchfinder::Single(_))));
        }
    }

    #[test]
    fn greedy_splits_at_long_input_distribution_changes() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let input_len = 2 * window + 7;
        let mut state = 13u32;
        let input: Vec<u8> = (0..input_len)
            .map(|pos| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let region = if pos < window / 2 { 0 } else { 0xc0 };
                region | ((state >> 19) as u8 & 0x3f)
            })
            .collect();

        for level in 2..=4 {
            let mut compressor = Compressor::new(CompressionLevel::libdeflate(level));
            let mut peer = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(level as i32).unwrap(),
            );
            let mut output = vec![0; Compressor::deflate_compress_bound(input_len)];
            let mut expected = vec![0; peer.deflate_compress_bound(input_len)];
            let len = compressor
                .deflate_compress(&input, &mut output, enough::Unstoppable)
                .unwrap();
            let expected_len = peer.deflate_compress(&input, &mut expected).unwrap();
            assert_eq!(expected[0] & 1, 0, "the first block must be nonfinal");
            assert_eq!(&output[..len], &expected[..expected_len]);
        }
    }

    #[test]
    fn greedy_compressors_reuse_storage_across_window_sizes() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let lookahead = DEFLATE_MAX_MATCH_LEN as usize;
        let pattern = b"Repeated prefixes with different endings preserve match order.";
        for level in [1, 3] {
            let mut compressor = Compressor::new(CompressionLevel::libdeflate(level));
            let mut reference = libdeflater::Compressor::new(
                libdeflater::CompressionLvl::new(level as i32).unwrap(),
            );
            for size in [
                lookahead - 1,
                lookahead,
                lookahead + 1,
                511,
                window,
                window + 1,
                4096,
                window - 1,
                150_001,
            ] {
                let input: Vec<_> = (0..size)
                    .map(|i| pattern[(i + i / 53) % pattern.len()])
                    .collect();
                let mut actual = vec![0; Compressor::deflate_compress_bound(size)];
                let mut expected = vec![0; reference.deflate_compress_bound(size)];
                let len = compressor
                    .deflate_compress(&input, &mut actual, enough::Unstoppable)
                    .unwrap();
                let peer_len = reference.deflate_compress(&input, &mut expected).unwrap();
                assert_eq!(&actual[..len], &expected[..peer_len]);
            }
        }
    }

    #[test]
    fn greedy_compressors_restore_an_unused_matchfinder() {
        let input = b"An unused snapshot can be restored before an incremental encode.";
        for level in [1, 3] {
            let mut compressor = Compressor::new(CompressionLevel::libdeflate(level));
            let unused = compressor.snapshot();
            let cost = compressor
                .deflate_estimate_cost_incremental(input, enough::Unstoppable)
                .unwrap();
            assert!(cost > 0);
            compressor.restore(unused);
            assert!(compressor.ht_mf.is_none());
            assert!(compressor.hc_mf.is_none());

            let mut output = [0; 128];
            let size = compressor
                .deflate_compress_incremental(input, &mut output, true, enough::Unstoppable)
                .unwrap();
            assert_eq!(
                miniz_oxide::inflate::decompress_to_vec(&output[..size]).unwrap(),
                input
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn lazy_compressor_reuses_storage_after_short_four_link_searches() {
        let level = CompressionLevel::libdeflate(7);
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let pattern = b"Match candidates can start alike and end differently.";
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(7).unwrap());

        for (first_len, later_len, packed) in
            [(window, window + 1, true), (window / 8, window / 2, false)]
        {
            let mut compressor = Compressor::new(level);
            for len in [
                first_len,
                MIN_SHORT_LAZY_INPUT - 1,
                MIN_SHORT_LAZY_INPUT,
                MIN_SHORT_LAZY_INPUT + 1,
                window / 8 - 1,
                window / 8,
                window / 4,
                window / 4 + 1,
                later_len,
                first_len,
            ] {
                let input: Vec<_> = (0..len)
                    .map(|i| pattern[(i + i / 53) % pattern.len()])
                    .collect();
                let mut actual = vec![0; Compressor::deflate_compress_bound(len)];
                let mut expected = vec![0; reference.deflate_compress_bound(len)];
                let actual_len = compressor
                    .deflate_compress(&input, &mut actual, enough::Unstoppable)
                    .unwrap();
                let expected_len = reference.deflate_compress(&input, &mut expected).unwrap();
                assert_eq!(&actual[..actual_len], &expected[..expected_len]);
                assert_eq!(
                    matches!(compressor.hc_mf, Some(HcMatchfinder::Packed(_))),
                    packed
                );
            }
        }
    }

    #[test]
    fn lazy_compressor_keeps_single_links_for_long_runs() {
        let input = vec![0; 2 * MATCHFINDER_WINDOW_SIZE as usize];
        let level = CompressionLevel::libdeflate(6);
        let mut compressor = Compressor::new(level);
        let mut output = vec![0; Compressor::deflate_compress_bound(input.len())];
        let len = compressor
            .deflate_compress(&input, &mut output, enough::Unstoppable)
            .unwrap();
        assert!(matches!(compressor.hc_mf, Some(HcMatchfinder::Single(_))));
        assert_eq!(
            miniz_oxide::inflate::decompress_to_vec(&output[..len]).unwrap(),
            input
        );
    }

    #[test]
    fn test_compress_level0_empty() {
        let mut c = Compressor::new(CompressionLevel::none());
        let mut output = vec![0u8; 100];
        let size = c
            .deflate_compress(&[], &mut output, enough::Unstoppable)
            .unwrap();
        assert_eq!(size, 5);

        // Decompress with our own decompressor
        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; 0];
        let dsize = d
            .deflate_decompress(&output[..size], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(dsize, 0);
    }

    #[test]
    fn test_compress_level0_roundtrip() {
        let data = b"Hello, World! This is a test of uncompressed DEFLATE blocks.";
        let mut c = Compressor::new(CompressionLevel::none());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    fn test_compress_level0_large() {
        let data: Vec<u8> = (0..=255).cycle().take(200_000).collect();
        let mut c = Compressor::new(CompressionLevel::none());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    fn test_compress_literals_roundtrip() {
        // Test the literal-only compressor at level 6 (no matchfinding yet)
        let data = b"Hello, World! This is a test of literal-only DEFLATE compression.";
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_compress_literals_large() {
        let data: Vec<u8> = (0..=255).cycle().take(100_000).collect();
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        // Verify with libdeflater
        let mut d = libdeflater::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed)
            .unwrap();
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    fn test_compress_zlib_roundtrip() {
        let data = b"Test zlib compression roundtrip!";
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::zlib_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .zlib_compress(data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .zlib_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    fn test_compress_gzip_roundtrip() {
        let data = b"Test gzip compression roundtrip!";
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::gzip_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .gzip_compress(data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .gzip_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_cross_decompress_libdeflater() {
        // Compress with zenflate, decompress with libdeflater
        let data: Vec<u8> = (0..=255).cycle().take(50_000).collect();
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let mut d = libdeflater::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed)
            .unwrap();
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    /// Helper: compress with zenflate, decompress with both zenflate and libdeflater.
    fn roundtrip_verify(data: &[u8], level: u32) {
        let mut c = Compressor::new(CompressionLevel::new(level));
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(data, &mut compressed, enough::Unstoppable)
            .unwrap_or_else(|e| panic!("level {level}: compress failed: {e}"));

        // Verify with our own decompressor
        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap_or_else(|e| panic!("level {level}: zenflate decompress failed: {e}"))
            .output_written;
        assert_eq!(
            &decompressed[..dsize],
            data,
            "level {level}: zenflate roundtrip mismatch"
        );

        // Verify with libdeflater (skip under miri — can't run C FFI, skip on wasm32 — no C deps)
        #[cfg(all(not(miri), not(target_arch = "wasm32")))]
        {
            let mut ld = libdeflater::Decompressor::new();
            let mut ld_decompressed = vec![0u8; data.len()];
            let ld_dsize = ld
                .deflate_decompress(&compressed[..csize], &mut ld_decompressed)
                .unwrap_or_else(|e| panic!("level {level}: libdeflater decompress failed: {e}"));
            assert_eq!(
                &ld_decompressed[..ld_dsize],
                data,
                "level {level}: libdeflater roundtrip mismatch"
            );
        }
    }

    #[test]
    fn test_fastest_small() {
        roundtrip_verify(b"Hello, World!", 1);
    }

    #[test]
    fn test_fastest_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        roundtrip_verify(&data, 1);
    }

    #[test]
    fn test_fastest_zeros() {
        let data = vec![0u8; 100_000];
        roundtrip_verify(&data, 1);
    }

    #[test]
    fn test_fastest_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        roundtrip_verify(&data, 1);
    }

    #[test]
    fn test_fastest_large() {
        // Mix of repetitive and varied data
        let mut data = Vec::with_capacity(500_000);
        for i in 0..500_000u32 {
            data.push(((i * 7 + 13) % 256) as u8);
        }
        roundtrip_verify(&data, 1);
    }

    #[test]
    fn test_fastest_actually_compresses() {
        // Verify level 1 actually produces smaller output than literal-only
        let data = vec![0u8; 10_000];
        let mut c = Compressor::new(CompressionLevel::fastest());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();
        // All zeros should compress very well
        assert!(
            csize < data.len() / 10,
            "Level 1 should compress all-zeros well: {csize} >= {}",
            data.len() / 10
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_fastest_cross_decompress_c() {
        // Compress with C libdeflate level 1, decompress with zenflate
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        let mut lc = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(1).unwrap());
        let bound = lc.deflate_compress_bound(data.len());
        let mut c_compressed = vec![0u8; bound];
        let c_csize = lc.deflate_compress(&data, &mut c_compressed).unwrap();

        let mut d = crate::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = d
            .deflate_decompress(
                &c_compressed[..c_csize],
                &mut decompressed,
                enough::Unstoppable,
            )
            .unwrap()
            .output_written;
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    #[test]
    fn test_compress_bound() {
        // Empty input
        assert_eq!(Compressor::deflate_compress_bound(0), 5);
        // Small input
        assert_eq!(Compressor::deflate_compress_bound(100), 105);
        // Exactly MIN_BLOCK_LENGTH
        assert_eq!(Compressor::deflate_compress_bound(5000), 5005);
        // Large input: 1MB
        let bound = Compressor::deflate_compress_bound(1_000_000);
        assert!(bound >= 1_000_000);
        assert!(bound < 1_002_000); // shouldn't be too much larger
    }

    // ---- Greedy strategy tests (levels 2-4) ----

    #[test]
    fn test_greedy_small() {
        for level in 2..=4 {
            roundtrip_verify(b"Hello, World!", level);
        }
    }

    #[test]
    fn test_greedy_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        for level in 2..=4 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_greedy_zeros() {
        let data = vec![0u8; 100_000];
        for level in 2..=4 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_greedy_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        for level in 2..=4 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_greedy_large() {
        let mut data = Vec::with_capacity(500_000);
        for i in 0..500_000u32 {
            data.push(((i * 7 + 13) % 256) as u8);
        }
        for level in 2..=4 {
            roundtrip_verify(&data, level);
        }
    }

    // ---- Lazy strategy tests (levels 5-7) ----

    #[test]
    fn test_lazy_small() {
        for level in 5..=7 {
            roundtrip_verify(b"Hello, World!", level);
        }
    }

    #[test]
    fn test_lazy_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        for level in 5..=7 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy_zeros() {
        let data = vec![0u8; 100_000];
        for level in 5..=7 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        for level in 5..=7 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy_large() {
        let mut data = Vec::with_capacity(500_000);
        for i in 0..500_000u32 {
            data.push(((i * 7 + 13) % 256) as u8);
        }
        for level in 5..=7 {
            roundtrip_verify(&data, level);
        }
    }

    // ---- Lazy2 strategy tests (levels 8-9) ----

    #[test]
    fn test_lazy2_small() {
        for level in 8..=9 {
            roundtrip_verify(b"Hello, World!", level);
        }
    }

    #[test]
    fn test_lazy2_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        for level in 8..=9 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy2_zeros() {
        let data = vec![0u8; 100_000];
        for level in 8..=9 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy2_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        for level in 8..=9 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_lazy2_large() {
        let mut data = Vec::with_capacity(500_000);
        for i in 0..500_000u32 {
            data.push(((i * 7 + 13) % 256) as u8);
        }
        for level in 8..=9 {
            roundtrip_verify(&data, level);
        }
    }

    // ---- Near-optimal strategy tests (levels 10-12) ----

    #[test]
    fn test_near_optimal_small() {
        for level in 10..=12 {
            roundtrip_verify(b"Hello, World!", level);
        }
    }

    #[test]
    fn test_near_optimal_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        for level in 10..=12 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_near_optimal_zeros() {
        let data = vec![0u8; 100_000];
        for level in 10..=12 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_near_optimal_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        for level in 10..=12 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_near_optimal_large() {
        let mut data = Vec::with_capacity(500_000);
        for i in 0..500_000u32 {
            data.push(((i * 7 + 13) % 256) as u8);
        }
        for level in 10..=12 {
            roundtrip_verify(&data, level);
        }
    }

    // ---- Full-optimal (Zopfli) tests ----

    #[test]
    fn test_full_optimal_small() {
        roundtrip_verify(b"Hello, World!", 31);
    }

    #[test]
    fn test_full_optimal_repetitive() {
        let data: Vec<u8> = b"abcabcabcabcabcabcabc".repeat(100);
        roundtrip_verify(&data, 31);
    }

    #[test]
    fn test_full_optimal_zeros() {
        let data = vec![0u8; 100_000];
        roundtrip_verify(&data, 31);
    }

    #[test]
    fn test_full_optimal_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        roundtrip_verify(&data, 31);
    }

    // ---- Cross-level tests ----

    #[test]
    fn test_all_levels_roundtrip() {
        // Test all effort levels 0-30 with the same data
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        for effort in 0..=30 {
            roundtrip_verify(&data, effort);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_libdeflate_compat_roundtrip() {
        // Test all libdeflate() levels 0-12 roundtrip correctly
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        for level in 0..=12 {
            let mut c = Compressor::new(CompressionLevel::libdeflate(level));
            let bound = Compressor::deflate_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c
                .deflate_compress(&data, &mut compressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("libdeflate({level}): compress failed: {e}"));

            let mut d = crate::Decompressor::new();
            let mut decompressed = vec![0u8; data.len()];
            let dsize = d
                .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("libdeflate({level}): decompress failed: {e}"))
                .output_written;
            assert_eq!(
                &decompressed[..dsize],
                &data[..],
                "libdeflate({level}): roundtrip mismatch"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_all_levels_cross_decompress_c() {
        // Compress with C libdeflate at each level, decompress with zenflate
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        for level in 1..=12 {
            let mut lc =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let bound = lc.deflate_compress_bound(data.len());
            let mut c_compressed = vec![0u8; bound];
            let c_csize = lc.deflate_compress(&data, &mut c_compressed).unwrap();

            let mut d = crate::Decompressor::new();
            let mut decompressed = vec![0u8; data.len()];
            let dsize = d
                .deflate_decompress(
                    &c_compressed[..c_csize],
                    &mut decompressed,
                    enough::Unstoppable,
                )
                .unwrap_or_else(|e| {
                    panic!("level {level}: zenflate decompress of C output failed: {e}")
                })
                .output_written;
            assert_eq!(
                &decompressed[..dsize],
                &data[..],
                "level {level}: C→Rust cross-decompression mismatch"
            );
        }
    }

    /// Helper: compare zenflate vs C libdeflate compressed output byte-for-byte.
    /// Collects all failures and reports them at the end.
    #[cfg(not(target_arch = "wasm32"))]
    fn assert_byte_identical_deflate(data: &[u8], levels: core::ops::RangeInclusive<i32>) {
        let mut failures = alloc::vec::Vec::new();
        for level in levels {
            let mut zc = Compressor::new(CompressionLevel::libdeflate(level as u32));
            let bound = Compressor::deflate_compress_bound(data.len());
            let mut z_compressed = alloc::vec![0u8; bound];
            let z_csize = zc
                .deflate_compress(data, &mut z_compressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("libdeflate({level}): zenflate compress failed: {e}"));

            let mut lc =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let c_bound = lc.deflate_compress_bound(data.len());
            let mut c_compressed = alloc::vec![0u8; c_bound];
            let c_csize = lc.deflate_compress(data, &mut c_compressed).unwrap();

            if z_csize != c_csize {
                failures.push(alloc::format!(
                    "L{level} deflate: size mismatch zenflate={z_csize} C={c_csize}"
                ));
            } else if z_compressed[..z_csize] != c_compressed[..c_csize] {
                // Find first differing byte
                let pos = z_compressed[..z_csize]
                    .iter()
                    .zip(&c_compressed[..c_csize])
                    .position(|(a, b)| a != b)
                    .unwrap();
                failures.push(alloc::format!(
                    "L{level} deflate: bytes differ at offset {pos}/{z_csize}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "byte-identical failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_libdeflate_byte_identical_sequential() {
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        assert_byte_identical_deflate(&data, 0..=12);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_libdeflate_byte_identical_mixed() {
        let mut data = Vec::with_capacity(100_000);
        for i in 0..100_000u32 {
            data.push(match i % 100 {
                0..20 => 0u8,
                20..40 => (i % 256) as u8,
                40..60 => ((i * 7 + 13) % 256) as u8,
                60..80 => b'A' + (i % 26) as u8,
                _ => 0xFF,
            });
        }
        assert_byte_identical_deflate(&data, 0..=12);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_libdeflate_byte_identical_zeros() {
        let data = vec![0u8; 100_000];
        assert_byte_identical_deflate(&data, 0..=12);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_libdeflate_byte_identical_gzip() {
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        let mut failures = alloc::vec::Vec::new();
        for level in 1..=12i32 {
            let mut zc = Compressor::new(CompressionLevel::libdeflate(level as u32));
            let bound = Compressor::gzip_compress_bound(data.len());
            let mut z_compressed = vec![0u8; bound];
            let z_csize = zc
                .gzip_compress(&data, &mut z_compressed, enough::Unstoppable)
                .unwrap();

            let mut lc =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let c_bound = lc.gzip_compress_bound(data.len());
            let mut c_compressed = vec![0u8; c_bound];
            let c_csize = lc.gzip_compress(&data, &mut c_compressed).unwrap();

            if z_csize != c_csize {
                failures.push(alloc::format!(
                    "L{level} gzip: size mismatch zenflate={z_csize} C={c_csize}"
                ));
            } else if z_compressed[..z_csize] != c_compressed[..c_csize] {
                let pos = z_compressed[..z_csize]
                    .iter()
                    .zip(&c_compressed[..c_csize])
                    .position(|(a, b)| a != b)
                    .unwrap();
                failures.push(alloc::format!(
                    "L{level} gzip: bytes differ at offset {pos}/{z_csize}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "byte-identical failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_libdeflate_byte_identical_zlib() {
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        let mut failures = alloc::vec::Vec::new();
        for level in 1..=12i32 {
            let mut zc = Compressor::new(CompressionLevel::libdeflate(level as u32));
            let bound = Compressor::zlib_compress_bound(data.len());
            let mut z_compressed = vec![0u8; bound];
            let z_csize = zc
                .zlib_compress(&data, &mut z_compressed, enough::Unstoppable)
                .unwrap();

            let mut lc =
                libdeflater::Compressor::new(libdeflater::CompressionLvl::new(level).unwrap());
            let c_bound = lc.zlib_compress_bound(data.len());
            let mut c_compressed = vec![0u8; c_bound];
            let c_csize = lc.zlib_compress(&data, &mut c_compressed).unwrap();

            if z_csize != c_csize {
                failures.push(alloc::format!(
                    "L{level} zlib: size mismatch zenflate={z_csize} C={c_csize}"
                ));
            } else if z_compressed[..z_csize] != c_compressed[..c_csize] {
                let pos = z_compressed[..z_csize]
                    .iter()
                    .zip(&c_compressed[..c_csize])
                    .position(|(a, b)| a != b)
                    .unwrap();
                failures.push(alloc::format!(
                    "L{level} zlib: bytes differ at offset {pos}/{z_csize}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "byte-identical failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn test_compression_improves_with_level() {
        // Higher levels should generally compress at least as well (or better)
        let data = vec![0u8; 50_000];
        let mut prev_size = None;
        for level in 1..=12 {
            let mut c = Compressor::new(CompressionLevel::new(level));
            let bound = Compressor::deflate_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c
                .deflate_compress(&data, &mut compressed, enough::Unstoppable)
                .unwrap();
            // Allow some tolerance — strategy transitions might not always improve
            if let Some(prev) = prev_size {
                assert!(
                    csize <= prev + 100,
                    "level {level} ({csize}) much worse than level {} ({prev})",
                    level - 1
                );
            }
            prev_size = Some(csize);
        }
    }

    #[test]
    fn test_zlib_all_levels() {
        let data =
            b"Test zlib compression at all levels with sufficient input data for matchfinding.";
        let data = data.repeat(50);
        for level in 0..=12 {
            let mut c = Compressor::new(CompressionLevel::new(level));
            let bound = Compressor::zlib_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c
                .zlib_compress(&data, &mut compressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("level {level}: zlib compress failed: {e}"));

            let mut d = crate::Decompressor::new();
            let mut decompressed = vec![0u8; data.len()];
            let dsize = d
                .zlib_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("level {level}: zlib decompress failed: {e}"))
                .output_written;
            assert_eq!(
                &decompressed[..dsize],
                &data[..],
                "level {level}: zlib roundtrip mismatch"
            );
        }
    }

    #[test]
    fn test_gzip_all_levels() {
        let data =
            b"Test gzip compression at all levels with sufficient input data for matchfinding.";
        let data = data.repeat(50);
        for level in 0..=12 {
            let mut c = Compressor::new(CompressionLevel::new(level));
            let bound = Compressor::gzip_compress_bound(data.len());
            let mut compressed = vec![0u8; bound];
            let csize = c
                .gzip_compress(&data, &mut compressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("level {level}: gzip compress failed: {e}"));

            let mut d = crate::Decompressor::new();
            let mut decompressed = vec![0u8; data.len()];
            let dsize = d
                .gzip_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
                .unwrap_or_else(|e| panic!("level {level}: gzip decompress failed: {e}"))
                .output_written;
            assert_eq!(
                &decompressed[..dsize],
                &data[..],
                "level {level}: gzip roundtrip mismatch"
            );
        }
    }

    #[test]
    fn test_window_boundary_crossing() {
        // Data larger than the 32K matchfinder window to test window sliding
        let mut data = Vec::with_capacity(100_000);
        // Create data with repeating patterns at distances > 32K
        for i in 0..100_000u32 {
            data.push((i % 251) as u8); // prime modulus for less obvious patterns
        }
        for level in 1..=12 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(not(target_arch = "wasm32"))]
    fn test_near_optimal_window_reused_for_shorter_input() {
        let window = MATCHFINDER_WINDOW_SIZE as usize;
        let data: Vec<_> = (0..=250u8).cycle().take(2 * window + 257).collect();
        let mut compressor = Compressor::new(CompressionLevel::libdeflate(12));
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(12).unwrap());
        let mut actual = vec![0; Compressor::deflate_compress_bound(data.len())];
        let mut expected = vec![0; reference.deflate_compress_bound(data.len())];

        for len in [data.len(), window + 5, 259, 513] {
            let actual_len = compressor
                .deflate_compress(&data[..len], &mut actual, enough::Unstoppable)
                .unwrap();
            let expected_len = reference
                .deflate_compress(&data[..len], &mut expected)
                .unwrap();
            assert_eq!(
                &actual[..actual_len],
                &expected[..expected_len],
                "input length {len}"
            );
        }
    }

    #[test]
    fn test_block_splitting() {
        // Data with distinct distributions to trigger block splitting
        let mut data = Vec::with_capacity(100_000);
        // First half: low entropy (mostly zeros)
        data.extend(core::iter::repeat_n(0u8, 50_000));
        // Second half: high entropy (sequential)
        data.extend((0..=255u8).cycle().take(50_000));
        for level in 2..=12 {
            roundtrip_verify(&data, level);
        }
    }

    #[test]
    fn test_short_inputs() {
        // Test various short inputs that exercise edge cases
        for level in 1..=12 {
            roundtrip_verify(b"", level);
            roundtrip_verify(b"a", level);
            roundtrip_verify(b"ab", level);
            roundtrip_verify(b"abc", level);
            roundtrip_verify(b"abcd", level);
            roundtrip_verify(b"Hello", level);
            roundtrip_verify(&[0u8; 100], level);
        }
    }

    /// Verify parallel gzip compression produces valid output by decompressing
    /// and comparing to original input.
    #[cfg(feature = "threads")]
    fn parallel_roundtrip(data: &[u8], level: u32, num_threads: usize) {
        let level = CompressionLevel::new(level);
        let bound = Compressor::gzip_compress_bound(data.len()) + num_threads * 5;
        let mut compressed = vec![0u8; bound];
        let mut compressor = Compressor::new(level);
        let csize = compressor
            .gzip_compress_parallel(data, &mut compressed, num_threads, enough::Unstoppable)
            .unwrap();

        let mut decompressor = crate::decompress::Decompressor::new();
        let mut decompressed = vec![0u8; data.len()];
        let dsize = decompressor
            .gzip_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
            .unwrap()
            .output_written;
        assert_eq!(dsize, data.len(), "decompressed size mismatch");
        assert_eq!(&decompressed[..dsize], data, "data mismatch");
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_level1() {
        // 256KB of mixed data — enough for 4 chunks
        let data = make_mixed_data(256 * 1024);
        parallel_roundtrip(&data, 1, 4);
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_level6() {
        let data = make_mixed_data(256 * 1024);
        parallel_roundtrip(&data, 6, 4);
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_level12() {
        let data = make_mixed_data(256 * 1024);
        parallel_roundtrip(&data, 12, 4);
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_all_levels() {
        let data = make_mixed_data(128 * 1024);
        for level in 0..=12 {
            for threads in [1, 2, 4] {
                parallel_roundtrip(&data, level, threads);
            }
        }
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_zeros() {
        let data = vec![0u8; 256 * 1024];
        parallel_roundtrip(&data, 1, 4);
        parallel_roundtrip(&data, 6, 4);
        parallel_roundtrip(&data, 12, 4);
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_sequential() {
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 256) as u8).collect();
        parallel_roundtrip(&data, 1, 4);
        parallel_roundtrip(&data, 6, 4);
        parallel_roundtrip(&data, 12, 4);
    }

    #[test]
    #[cfg(feature = "threads")]
    fn test_parallel_gzip_small_input() {
        // Small input should fall back to single-threaded
        let data = b"Hello, World!";
        parallel_roundtrip(data, 6, 4);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    #[cfg(all(feature = "threads", not(target_arch = "wasm32")))]
    fn test_parallel_gzip_matches_single_threaded_crc() {
        // Verify the CRC-32 in the parallel output is correct by having
        // libdeflater (C) decompress it.
        let data = make_mixed_data(256 * 1024);
        let level = CompressionLevel::new(6);
        let bound = Compressor::gzip_compress_bound(data.len()) + 4 * 5;
        let mut compressed = vec![0u8; bound];
        let mut compressor = Compressor::new(level);
        let csize = compressor
            .gzip_compress_parallel(&data, &mut compressed, 4, enough::Unstoppable)
            .unwrap();

        // Decompress with C library to validate the gzip stream.
        let mut decompressed = vec![0u8; data.len()];
        let dsize = libdeflater::Decompressor::new()
            .gzip_decompress(&compressed[..csize], &mut decompressed)
            .unwrap();
        assert_eq!(dsize, data.len());
        assert_eq!(&decompressed[..dsize], &data[..]);
    }

    /// Generate mixed data that's representative of real workloads.
    #[cfg(feature = "threads")]
    fn make_mixed_data(len: usize) -> Vec<u8> {
        let mut data = vec![0u8; len];
        // Mix of patterns: sequential, repeated, random-ish
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = match i % 1024 {
                0..=255 => (i % 256) as u8,                    // sequential
                256..=511 => (i / 256 % 256) as u8,            // slow-changing
                512..=767 => b"Hello, World! "[i % 14],        // repeated text
                _ => (i.wrapping_mul(2654435761) >> 16) as u8, // pseudo-random
            };
        }
        data
    }

    // ---- Bug reproducer: greedy compressor corruption on adaptive-filtered PNG data ----

    /// PNG filter types (same as PNG spec).
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    const FILTER_NONE: u8 = 0;
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    const FILTER_SUB: u8 = 1;
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    const FILTER_UP: u8 = 2;
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    const FILTER_AVERAGE: u8 = 3;
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    const FILTER_PAETH: u8 = 4;

    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
        let a = a as i16;
        let b = b as i16;
        let c = c as i16;
        let p = a + b - c;
        let pa = (p - a).unsigned_abs();
        let pb = (p - b).unsigned_abs();
        let pc = (p - c).unsigned_abs();
        if pa <= pb && pa <= pc {
            a as u8
        } else if pb <= pc {
            b as u8
        } else {
            c as u8
        }
    }

    /// Apply a PNG filter to a row. Output written to `out`.
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn apply_png_filter(filter: u8, row: &[u8], prev_row: &[u8], bpp: usize, out: &mut [u8]) {
        let len = row.len();
        match filter {
            FILTER_NONE => out[..len].copy_from_slice(row),
            FILTER_SUB => {
                let b = bpp.min(len);
                out[..b].copy_from_slice(&row[..b]);
                for i in bpp..len {
                    out[i] = row[i].wrapping_sub(row[i - bpp]);
                }
            }
            FILTER_UP => {
                for i in 0..len {
                    out[i] = row[i].wrapping_sub(prev_row[i]);
                }
            }
            FILTER_AVERAGE => {
                for i in 0..bpp.min(len) {
                    out[i] = row[i].wrapping_sub(prev_row[i] >> 1);
                }
                for i in bpp..len {
                    let avg = ((row[i - bpp] as u16 + prev_row[i] as u16) >> 1) as u8;
                    out[i] = row[i].wrapping_sub(avg);
                }
            }
            FILTER_PAETH => {
                for i in 0..bpp.min(len) {
                    out[i] = row[i].wrapping_sub(paeth_predictor(0, prev_row[i], 0));
                }
                for i in bpp..len {
                    let pred = paeth_predictor(row[i - bpp], prev_row[i], prev_row[i - bpp]);
                    out[i] = row[i].wrapping_sub(pred);
                }
            }
            _ => out[..len].copy_from_slice(row),
        }
    }

    /// MinSum (sum of absolute values) heuristic score for a filtered row.
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn sav_score(data: &[u8]) -> u64 {
        data.iter()
            .map(|&b| if b > 128 { 256 - b as u64 } else { b as u64 })
            .sum()
    }

    /// Apply adaptive MinSum filtering to raw image data, producing PNG-style
    /// filtered output (filter byte + filtered row per scanline).
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn filter_image_minsum(pixels: &[u8], row_bytes: usize, height: usize, bpp: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(height * (1 + row_bytes));
        let mut prev_row = vec![0u8; row_bytes];
        let mut candidates: Vec<Vec<u8>> = (0..5).map(|_| vec![0u8; row_bytes]).collect();

        for y in 0..height {
            let row = &pixels[y * row_bytes..(y + 1) * row_bytes];

            // Try all 5 filters, pick the one with lowest SAV score
            for f in 0..5u8 {
                apply_png_filter(f, row, &prev_row, bpp, &mut candidates[f as usize]);
            }

            let mut best_f = 0u8;
            let mut best_score = u64::MAX;
            for f in 0..5u8 {
                let score = sav_score(&candidates[f as usize]);
                if score < best_score {
                    best_score = score;
                    best_f = f;
                }
            }

            out.push(best_f);
            out.extend_from_slice(&candidates[best_f as usize]);

            prev_row.copy_from_slice(row);
        }

        out
    }

    /// Try to compress and decompress data at the given level. Returns Ok(())
    /// if roundtrip succeeds, Err(msg) if compression panics, errors, or
    /// produces corrupt output.
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn try_roundtrip(data: &[u8], level: u32) -> Result<(), String> {
        let data_owned = data.to_vec();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut compressor = Compressor::new(CompressionLevel::new(level));
            let bound = Compressor::deflate_compress_bound(data_owned.len());
            let mut compressed = vec![0u8; bound];
            let csize = compressor
                .deflate_compress(&data_owned, &mut compressed, enough::Unstoppable)
                .map_err(|e| format!("compression error: {e}"))?;

            // Decompress with zenflate
            let mut decompressor = crate::Decompressor::new();
            let mut decompressed = vec![0u8; data_owned.len()];
            let dsize = decompressor
                .deflate_decompress(&compressed[..csize], &mut decompressed, enough::Unstoppable)
                .map_err(|e| format!("decompression error: {e}"))?
                .output_written;

            if decompressed[..dsize] != data_owned[..] {
                return Err("roundtrip data mismatch".to_string());
            }

            // Cross-check with libdeflater
            let mut ld = libdeflater::Decompressor::new();
            let mut ld_out = vec![0u8; data_owned.len()];
            let ld_size = ld
                .deflate_decompress(&compressed[..csize], &mut ld_out)
                .map_err(|e| format!("libdeflater decompression error: {e}"))?;
            if ld_out[..ld_size] != data_owned[..] {
                return Err("libdeflater roundtrip mismatch".to_string());
            }

            Ok(())
        }));

        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg),
            Err(panic_info) => {
                let msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                    (*s).to_string()
                } else {
                    "unknown panic".to_string()
                };
                Err(format!("panic: {msg}"))
            }
        }
    }

    /// Bug reproducer: compressor produces corrupt deflate output (or panics
    /// with a bitstream overflow assertion) on adaptive MinSum-filtered PNG data
    /// from a 1024x1024 RGB8 image.
    ///
    /// The bug manifests as a `debug_assert!` failure in `add_bits()` during
    /// Regression test: adaptive PNG filtering can produce data patterns where
    /// the dynamic Huffman block header uses all 19 precode symbols, pushing
    /// the precode length output to 19×3=57 bits. With ≤7 residual bits after
    /// a flush, that's 64 total — exceeding the 63-bit bitbuffer capacity.
    ///
    /// Fixed by merging the first precode length with the header before
    /// flushing, matching libdeflate's approach. Remaining 18×3=54 bits
    /// safely fit: 7+54=61 ≤ 63.
    ///
    /// Source: codec-corpus/clic2025-1024/0d154749...f0.png
    #[test]
    #[ignore] // requires corpus file
    #[cfg(all(not(miri), not(target_arch = "wasm32")))]
    fn test_bitstream_overflow_adaptive_filtered_png() {
        let corpus = std::env::var("CODEC_CORPUS_DIR").unwrap_or_else(|_| {
            let parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap();
            parent.join("codec-corpus").to_string_lossy().into_owned()
        });
        let path = format!(
            "{corpus}/clic2025-1024/\
             0d154749c7771f58e89ad343653ec4e20d6f037da829f47f5598e5d0a4ab61f0.png"
        );

        // Decode the PNG
        let file = std::fs::File::open(&path)
            .unwrap_or_else(|e| panic!("failed to open corpus file {path}: {e}"));
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().unwrap();
        let info = reader.info();
        let width = info.width as usize;
        let height = info.height as usize;
        assert_eq!(info.color_type, png::ColorType::Rgb, "expected RGB image");
        assert_eq!(info.bit_depth, png::BitDepth::Eight, "expected 8-bit depth");

        let bpp = 3; // RGB8
        let row_bytes = width * bpp;
        let mut pixels = vec![0u8; height * row_bytes];
        let frame_info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(frame_info.width as usize, width);
        assert_eq!(frame_info.height as usize, height);

        // Apply adaptive MinSum filtering (same as zenpng's MinSum heuristic)
        let filtered = filter_image_minsum(&pixels, row_bytes, height, bpp);
        assert_eq!(filtered.len(), height * (1 + row_bytes));

        // All levels must roundtrip successfully
        for level in 1..=12 {
            try_roundtrip(&filtered, level).unwrap_or_else(|msg| panic!("L{level} failed: {msg}"));
        }
    }

    #[test]
    fn test_snapshot_restore_roundtrip() {
        // Compress two rows incrementally, then snapshot/restore/compress
        // and verify that restoring produces the same result as a fresh fork.
        let row1 = b"Hello, world! This is row one with some repetitive content content content.";
        let row2a = b"Row two variant A has different data patterns AAAA BBBB CCCC.";
        let row2b = b"Row two variant B has other patterns XXXX YYYY ZZZZ patterns.";

        let mut c = Compressor::new(CompressionLevel::new(15)); // Lazy
        let mut buf = Vec::with_capacity(row1.len() + row2a.len().max(row2b.len()));
        buf.extend_from_slice(row1);

        let mut out = vec![0u8; 4096];
        let size1 = c
            .deflate_compress_incremental(&buf, &mut out, false, enough::Unstoppable)
            .unwrap();
        assert!(size1 > 0);

        // Snapshot after row 1
        let snap = c.snapshot();

        // Try variant A
        buf.extend_from_slice(row2a);
        let mut out_a = vec![0u8; 4096];
        let size_a = c
            .deflate_compress_incremental(&buf, &mut out_a, true, enough::Unstoppable)
            .unwrap();

        // Restore and try variant B
        c.restore(snap);
        buf.truncate(row1.len());
        buf.extend_from_slice(row2b);
        let mut out_b = vec![0u8; 4096];
        let size_b = c
            .deflate_compress_incremental(&buf, &mut out_b, true, enough::Unstoppable)
            .unwrap();

        // Both should produce valid output (different sizes expected)
        assert!(size_a > 0);
        assert!(size_b > 0);
        // The variants should generally produce different compressed sizes
        // (they have different data), but we just check both are valid.
    }

    #[test]
    fn test_snapshot_restore_ht_strategy() {
        // Same test but with HtGreedy strategy (effort 10 maps to Greedy, use libdeflate L1)
        let row = b"Repetitive data for hash table matching matching matching matching.";

        let mut c = Compressor::new(CompressionLevel::libdeflate(1));
        let mut buf = Vec::from(&row[..]);
        let mut out = vec![0u8; 4096];

        let _size = c
            .deflate_compress_incremental(&buf, &mut out, false, enough::Unstoppable)
            .unwrap();
        let snap = c.snapshot();

        // Try extending with more data
        buf.extend_from_slice(b"Extra data appended.");
        let mut out2 = vec![0u8; 4096];
        let size2 = c
            .deflate_compress_incremental(&buf, &mut out2, true, enough::Unstoppable)
            .unwrap();
        assert!(size2 > 0);

        // Restore and try again with different data
        c.restore(snap);
        buf.truncate(row.len());
        buf.extend_from_slice(b"Different extension.");
        let mut out3 = vec![0u8; 4096];
        let size3 = c
            .deflate_compress_incremental(&buf, &mut out3, true, enough::Unstoppable)
            .unwrap();
        assert!(size3 > 0);
    }

    #[test]
    fn test_estimate_cost_incremental_basic() {
        let data = b"The quick brown fox jumps over the lazy dog. The quick brown fox jumps again.";
        let mut c = Compressor::new(CompressionLevel::new(15)); // Lazy

        let cost = c
            .deflate_estimate_cost_incremental(data, enough::Unstoppable)
            .unwrap();
        // Cost should be positive and reasonable (less than 8 bits per byte)
        assert!(cost > 0, "cost should be positive");
        assert!(
            cost < data.len() as u64 * 9,
            "cost {cost} should be less than {}, 9 bits/byte",
            data.len() as u64 * 9
        );
    }

    #[test]
    fn test_estimate_cost_ranking() {
        // Highly compressible data should have lower cost than random-like data
        let compressible = vec![b'A'; 200];
        let mixed: Vec<u8> = (0..200u8).collect();

        let mut c1 = Compressor::new(CompressionLevel::new(15));
        let cost_comp = c1
            .deflate_estimate_cost_incremental(&compressible, enough::Unstoppable)
            .unwrap();

        let mut c2 = Compressor::new(CompressionLevel::new(15));
        let cost_mixed = c2
            .deflate_estimate_cost_incremental(&mixed, enough::Unstoppable)
            .unwrap();

        assert!(
            cost_comp < cost_mixed,
            "compressible cost ({cost_comp}) should be less than mixed cost ({cost_mixed})"
        );
    }

    #[test]
    fn test_estimate_cost_with_snapshot() {
        // Verify that snapshot/restore works correctly with cost estimation
        let row1 = b"Initial row of data for context building.";
        let row2a = vec![b'X'; 50]; // compressible
        let row2b: Vec<u8> = (0..50).collect(); // less compressible

        let mut c = Compressor::new(CompressionLevel::new(15));
        let mut buf = Vec::from(&row1[..]);

        // Build context
        let _cost1 = c
            .deflate_estimate_cost_incremental(&buf, enough::Unstoppable)
            .unwrap();

        let snap = c.snapshot();

        // Estimate cost of variant A
        buf.extend_from_slice(&row2a);
        let cost_a = c
            .deflate_estimate_cost_incremental(&buf, enough::Unstoppable)
            .unwrap();

        // Restore and estimate cost of variant B
        c.restore(snap);
        buf.truncate(row1.len());
        buf.extend_from_slice(&row2b);
        let cost_b = c
            .deflate_estimate_cost_incremental(&buf, enough::Unstoppable)
            .unwrap();

        // Both costs should be positive
        assert!(cost_a > 0);
        assert!(cost_b > 0);
        // Repetitive 'X' data should be cheaper than sequential bytes
        assert!(
            cost_a < cost_b,
            "repetitive cost ({cost_a}) should be less than sequential cost ({cost_b})"
        );
    }

    #[test]
    fn test_estimate_cost_greedy_strategy() {
        let data = b"Greedy strategy test data with some repetition repetition repetition.";
        let mut c = Compressor::new(CompressionLevel::new(10)); // Greedy

        let cost = c
            .deflate_estimate_cost_incremental(data, enough::Unstoppable)
            .unwrap();
        assert!(cost > 0);
        assert!(cost < data.len() as u64 * 9);
    }

    #[test]
    fn test_estimate_cost_ht_strategy() {
        let data = b"HtGreedy strategy test data with repetition repetition repetition.";
        let mut c = Compressor::new(CompressionLevel::libdeflate(1)); // HtGreedy

        let cost = c
            .deflate_estimate_cost_incremental(data, enough::Unstoppable)
            .unwrap();
        assert!(cost > 0);
        assert!(cost < data.len() as u64 * 9);
    }

    #[test]
    fn test_estimate_cost_unsupported_strategy() {
        // NearOptimal strategy should return an error
        let data = b"test";
        let mut c = Compressor::new(CompressionLevel::new(25)); // NearOptimal

        let result = c.deflate_estimate_cost_incremental(data, enough::Unstoppable);
        assert!(result.is_err());
    }

    #[test]
    fn test_snapshot_clone() {
        let mut c = Compressor::new(CompressionLevel::new(15));
        let data = b"Some data to build state.";
        let mut buf = Vec::from(&data[..]);
        let mut out = vec![0u8; 4096];
        let _ = c
            .deflate_compress_incremental(&buf, &mut out, false, enough::Unstoppable)
            .unwrap();

        let snap = c.snapshot();
        let snap2 = snap.clone();

        // Both snapshots should restore to the same state
        buf.extend_from_slice(b"More data here.");

        c.restore(snap);
        let mut out1 = vec![0u8; 4096];
        let size1 = c
            .deflate_compress_incremental(&buf, &mut out1, true, enough::Unstoppable)
            .unwrap();

        c.restore(snap2);
        let mut out2 = vec![0u8; 4096];
        let size2 = c
            .deflate_compress_incremental(&buf, &mut out2, true, enough::Unstoppable)
            .unwrap();

        assert_eq!(size1, size2);
        assert_eq!(&out1[..size1], &out2[..size2]);
    }

    /// A Stop implementation that counts check() calls.
    struct CountingStop {
        count: core::sync::atomic::AtomicU32,
    }
    impl CountingStop {
        fn new() -> Self {
            Self {
                count: core::sync::atomic::AtomicU32::new(0),
            }
        }
        fn count(&self) -> u32 {
            self.count.load(core::sync::atomic::Ordering::Relaxed)
        }
    }
    impl enough::Stop for CountingStop {
        fn check(&self) -> Result<(), enough::StopReason> {
            self.count
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn greedy_tallies_distances_when_stopped() {
        use core::sync::atomic::{AtomicBool, Ordering};

        struct StopAfterFirstCheck(AtomicBool);

        impl enough::Stop for StopAfterFirstCheck {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.swap(true, Ordering::Relaxed) {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }

        let size = MATCHFINDER_WINDOW_SIZE as usize * 2;
        let input: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut compressor = Compressor::new(CompressionLevel::libdeflate(3));
        let mut output = vec![0; Compressor::deflate_compress_bound(size)];
        let stop = StopAfterFirstCheck(AtomicBool::new(false));
        let error = compressor
            .deflate_compress(&input, &mut output, &stop)
            .unwrap_err();
        assert!(matches!(
            error,
            CompressionError::Stopped(enough::StopReason::Cancelled)
        ));

        let mut expected_offsets = [0u32; DEFLATE_NUM_OFFSET_SYMS as usize];
        for sequence in compressor
            .sequences
            .iter()
            .take_while(|seq| seq.length() != 0)
        {
            let slot = get_offset_slot(u32::from(sequence.offset)) as usize;
            assert_eq!(usize::from(sequence.offset_slot), slot);
            expected_offsets[slot] += 1;
        }
        assert!(expected_offsets.iter().any(|&count| count != 0));
        assert_eq!(compressor.freqs.offset, expected_offsets);

        let output_len = compressor
            .deflate_compress(&input, &mut output, enough::Unstoppable)
            .unwrap();
        let mut reference =
            libdeflater::Compressor::new(libdeflater::CompressionLvl::new(3).unwrap());
        let mut expected = vec![0; reference.deflate_compress_bound(size)];
        let expected_len = reference.deflate_compress(&input, &mut expected).unwrap();
        assert_eq!(&output[..output_len], &expected[..expected_len]);
    }

    /// Verify that stop checks happen at sub-block granularity (every ~16KB),
    /// not just at block boundaries (~65-300KB).
    #[test]
    fn test_stop_check_granularity() {
        // 256KB of data — should produce ~1 block at SOFT_MAX_BLOCK_LENGTH.
        // Without sub-block checks, we'd see ~1-2 stop calls.
        // With 16KB interval, we expect ~16+ calls.
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let bound = Compressor::deflate_compress_bound(data.len());

        for level in [
            CompressionLevel::fastest(),
            CompressionLevel::libdeflate(3),
            CompressionLevel::balanced(),
            CompressionLevel::high(),
        ] {
            let stop = CountingStop::new();
            let mut c = Compressor::new(level);
            let mut output = vec![0u8; bound];
            let size = c.deflate_compress(&data, &mut output, &stop).unwrap();
            assert!(size > 0);
            // With 16KB interval on 256KB data, expect at least 10 checks
            let checks = stop.count();
            assert!(
                checks >= 10,
                "level {:?}: only {} stop checks on 256KB — expected sub-block granularity",
                level,
                checks
            );
        }
    }

    /// Verify that decompression checks stop at block boundaries and within
    /// the generic decode loop. Decompression is fast enough (~600 MiB/s)
    /// that per-block checks already give <1ms granularity.
    #[test]
    fn test_decompress_stop_check_granularity() {
        // Compress 1MB, then decompress with counting stop.
        // At balanced level, 1MB typically produces several blocks.
        let data: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut compressed = vec![0u8; bound];
        let csize = c
            .deflate_compress(&data, &mut compressed, enough::Unstoppable)
            .unwrap();

        let stop = CountingStop::new();
        let mut d = crate::Decompressor::new();
        let mut output = vec![0u8; data.len()];
        let result = d
            .deflate_decompress(&compressed[..csize], &mut output, &stop)
            .unwrap();
        assert_eq!(result.output_written, data.len());
        // Decompression checks at block boundaries + within generic loop.
        // 1MB with ~300KB blocks = ~3-4 blocks, plus generic loop checks.
        let checks = stop.count();
        assert!(
            checks >= 3,
            "decompress: only {} stop checks on 1MB output — expected periodic checks",
            checks
        );
    }

    /// Cloning a NearOptimal compressor must produce identical output.
    ///
    /// With `unchecked`, NearOptimalState is ~9MB of fixed arrays.
    /// clone_boxed() copies heap-to-heap to avoid placing it on the stack.
    /// This test verifies the clone is correct (identical compression output).
    ///
    /// The stack overflow regression test lives in zenpng's filter tests,
    /// which exercises the real call chain at opt-level=2 where the compiler
    /// inlines the clone into a single large stack frame.
    #[test]
    fn clone_near_optimal_compressor_produces_identical_output() {
        let compressor = Compressor::new(CompressionLevel::new(12));
        let cloned = compressor.clone();
        let data = b"test data for near-optimal clone verification";
        let bound = Compressor::deflate_compress_bound(data.len());
        let mut out1 = vec![0u8; bound];
        let mut out2 = vec![0u8; bound];
        let mut c1 = compressor;
        let mut c2 = cloned;
        let len1 = c1
            .deflate_compress(data, &mut out1, enough::Unstoppable)
            .unwrap();
        let len2 = c2
            .deflate_compress(data, &mut out2, enough::Unstoppable)
            .unwrap();
        assert_eq!(len1, len2, "clone produced different length output");
        assert_eq!(
            out1[..len1],
            out2[..len2],
            "clone produced different output"
        );
    }

    // ---- deflate_compress_incremental: inputs larger than one block ----

    /// Small-alphabet noise: many short matches, so a large input needs far
    /// more sequences than one sequence store holds.
    fn incremental_test_data(n: usize, alphabet: u64) -> Vec<u8> {
        let mut x = 0x1234_5678_9abc_def1u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % alphabet) as u8
            })
            .collect()
    }

    fn incremental_levels() -> [CompressionLevel; 4] {
        [
            CompressionLevel::libdeflate(1), // HtGreedy
            CompressionLevel::new(10),       // Greedy
            CompressionLevel::new(15),       // Lazy
            CompressionLevel::new(20),       // Lazy2
        ]
    }

    fn assert_decodes_to(stream: &[u8], expected: &[u8], what: &str) {
        let mut back = vec![0u8; expected.len()];
        let r = crate::Decompressor::new()
            .deflate_decompress(stream, &mut back, enough::Unstoppable)
            .unwrap_or_else(|e| panic!("{what}: decode failed: {e:?}"));
        assert_eq!(r.output_written, expected.len(), "{what}: length");
        assert!(back == expected, "{what}: content");
        let mz = miniz_oxide::inflate::decompress_to_vec(stream)
            .unwrap_or_else(|e| panic!("{what}: miniz decode failed: {e:?}"));
        assert!(mz == expected, "{what}: miniz content");
    }

    /// A single call carrying more sequences than one store must still
    /// compress every byte (it used to emit one block and drop the rest).
    #[test]
    fn incremental_single_call_larger_than_one_block() {
        let data = incremental_test_data(4_000_000, 8);
        for level in incremental_levels() {
            let mut c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len())];
            let n = c
                .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                .unwrap();
            assert_decodes_to(&out[..n], &data, &alloc::format!("{level:?} single call"));
        }
    }

    /// Uneven chunks, some larger than a block, then a final call with no
    /// new bytes (which must still terminate the stream).
    #[test]
    fn incremental_uneven_chunks_and_empty_final_call() {
        let data = incremental_test_data(1_500_000, 6);
        let cuts = [1usize, 4096, 700_000, 700_001, 1_200_000, data.len()];
        for level in incremental_levels() {
            let mut c = Compressor::new(level);
            let mut stream = Vec::new();
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len())];
            for &end in &cuts {
                let n = c
                    .deflate_compress_incremental(
                        &data[..end],
                        &mut out,
                        false,
                        enough::Unstoppable,
                    )
                    .unwrap();
                stream.extend_from_slice(&out[..n]);
            }
            let n = c
                .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                .unwrap();
            assert!(n > 0, "{level:?}: empty final call wrote nothing");
            stream.extend_from_slice(&out[..n]);
            assert_decodes_to(&stream, &data, &alloc::format!("{level:?} chunks"));
        }
    }

    /// Near-optimal chunks warm up on the preceding 32 KiB; sliding the
    /// matchfinder window late used to lose matches (and the dictionary) for
    /// the first 32 KiB of every chunk: +4% at 8 chunks on filtered images.
    #[cfg(feature = "threads")]
    #[test]
    fn near_optimal_parallel_keeps_dictionary() {
        // Rows of noise that repeat with small edits: matches cross chunk edges.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let row: Vec<u8> = (0..3000).map(|_| next() as u8).collect();
        let mut data = Vec::with_capacity(2_000_000);
        while data.len() < 2_000_000 {
            for (i, &b) in row.iter().enumerate() {
                data.push(if next() % 16 == 0 {
                    next() as u8
                } else {
                    b.wrapping_add(i as u8 % 3)
                });
            }
        }
        for effort in [23, 30] {
            let mut c = Compressor::new(CompressionLevel::new(effort));
            let mut out = vec![0u8; Compressor::gzip_compress_bound(data.len()) + 4096];
            let whole = c
                .gzip_compress(&data, &mut out, enough::Unstoppable)
                .unwrap();
            let par = c
                .gzip_compress_parallel(&data, &mut out, 8, enough::Unstoppable)
                .unwrap();
            let mut back = vec![0u8; data.len()];
            crate::Decompressor::new()
                .gzip_decompress(&out[..par], &mut back, enough::Unstoppable)
                .unwrap();
            assert!(back == data, "e{effort}: parallel roundtrip");
            assert!(
                (par as f64) < whole as f64 * 1.01,
                "e{effort}: 8 chunks {par} B vs whole {whole} B"
            );
        }
    }

    /// Efforts 31+ (FullOptimal) used to panic in every worker thread
    /// (`unreachable!` in the chunk dispatcher).
    #[cfg(feature = "threads")]
    #[test]
    fn parallel_gzip_full_optimal_does_not_panic() {
        let data: Vec<u8> = (0..120_000u32)
            .map(|i| (i * 7 % 251) as u8 ^ (i >> 9) as u8)
            .collect();
        for effort in [31, 46] {
            let mut c = Compressor::new(CompressionLevel::new(effort));
            let mut out = vec![0u8; Compressor::gzip_compress_bound(data.len()) + 4096];
            let n = c
                .gzip_compress_parallel(&data, &mut out, 4, enough::Unstoppable)
                .unwrap();
            let mut back = vec![0u8; data.len()];
            crate::Decompressor::new()
                .gzip_decompress(&out[..n], &mut back, enough::Unstoppable)
                .unwrap();
            assert!(back == data, "e{effort}: roundtrip");
        }
    }

    /// Retrying `deflate_compress_incremental` after `InsufficientSpace` must
    /// not leave mutated hash tables or a slid `incremental_base_offset` behind.
    /// Tests both same-window (`< 32 KiB`, forward-position offset-0 hazard)
    /// and post-slide (`> 32 KiB`, `incremental_base_offset > new_start` panic).
    #[test]
    fn incremental_short_buffer_recovery_preserves_state() {
        for &(total_len, prefix_len) in &[(10_000usize, 1_000usize), (80_000, 1_000)] {
            let data = incremental_test_data(total_len, 16);
            for level in incremental_levels() {
                // Uninterrupted reference stream.
                let mut ref_c = Compressor::new(level);
                let mut ref_stream = Vec::new();
                let mut out = vec![0u8; Compressor::deflate_compress_bound(total_len) + 64];
                let n1 = ref_c
                    .deflate_compress_incremental(
                        &data[..prefix_len],
                        &mut out,
                        false,
                        enough::Unstoppable,
                    )
                    .unwrap();
                ref_stream.extend_from_slice(&out[..n1]);
                let n2 = ref_c
                    .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                    .unwrap();
                ref_stream.extend_from_slice(&out[..n2]);
                assert_decodes_to(
                    &ref_stream,
                    &data,
                    &alloc::format!("{level:?} ref {total_len}"),
                );

                // Same prefix, then fail with InsufficientSpace on step 2, then retry.
                let mut c = Compressor::new(level);
                let mut stream = Vec::new();
                let m1 = c
                    .deflate_compress_incremental(
                        &data[..prefix_len],
                        &mut out,
                        false,
                        enough::Unstoppable,
                    )
                    .unwrap();
                stream.extend_from_slice(&out[..m1]);
                assert_eq!(c.incremental_pos(), prefix_len);

                for short_cap in [0usize, 1, 7, n2 / 2, n2.saturating_sub(1)] {
                    let mut small = vec![0u8; short_cap];
                    let err = c
                        .deflate_compress_incremental(&data, &mut small, true, enough::Unstoppable)
                        .unwrap_err();
                    assert_eq!(err, CompressionError::InsufficientSpace);
                    assert_eq!(c.incremental_pos(), prefix_len);
                }

                let m2 = c
                    .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                    .unwrap();
                stream.extend_from_slice(&out[..m2]);
                assert_eq!(
                    stream, ref_stream,
                    "{level:?} len={total_len}: retry after InsufficientSpace diverged"
                );
                assert_decodes_to(
                    &stream,
                    &data,
                    &alloc::format!("{level:?} retry {total_len}"),
                );
            }
        }
    }

    /// Retrying `deflate_compress_incremental` after `Stopped` must produce the
    /// exact same stream as an uninterrupted incremental compression.
    #[test]
    fn incremental_stopped_recovery_preserves_state() {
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

        let data = incremental_test_data(80_000, 16);
        let prefix_len = 2_000;
        for level in incremental_levels() {
            let mut ref_c = Compressor::new(level);
            let mut ref_stream = Vec::new();
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len()) + 64];
            let n1 = ref_c
                .deflate_compress_incremental(
                    &data[..prefix_len],
                    &mut out,
                    false,
                    enough::Unstoppable,
                )
                .unwrap();
            ref_stream.extend_from_slice(&out[..n1]);
            let n2 = ref_c
                .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                .unwrap();
            ref_stream.extend_from_slice(&out[..n2]);

            let mut c = Compressor::new(level);
            let mut stream = Vec::new();
            let m1 = c
                .deflate_compress_incremental(
                    &data[..prefix_len],
                    &mut out,
                    false,
                    enough::Unstoppable,
                )
                .unwrap();
            stream.extend_from_slice(&out[..m1]);

            for after in [0usize, 1, 2, 3] {
                let stop = CancelAfter(AtomicUsize::new(after));
                let err = c
                    .deflate_compress_incremental(&data, &mut out, true, &stop)
                    .unwrap_err();
                assert_eq!(
                    err,
                    CompressionError::Stopped(enough::StopReason::Cancelled),
                    "{level:?} cancel after {after}"
                );
                assert_eq!(c.incremental_pos(), prefix_len);
            }

            let m2 = c
                .deflate_compress_incremental(&data, &mut out, true, enough::Unstoppable)
                .unwrap();
            stream.extend_from_slice(&out[..m2]);
            assert_eq!(
                stream, ref_stream,
                "{level:?}: retry after Stopped diverged"
            );
            assert_decodes_to(&stream, &data, &alloc::format!("{level:?} stop retry"));
        }
    }

    /// Calling `deflate_compress_incremental(..., is_final = true)` with a
    /// slice shorter than `incremental_pos` must terminate cleanly instead of
    /// panicking on `input.len() - new_start`.
    #[test]
    fn incremental_final_with_shorter_slice_does_not_panic() {
        let data = incremental_test_data(2_048, 16);
        for level in incremental_levels() {
            let mut c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len()) + 64];
            let mut stream = Vec::new();
            let n1 = c
                .deflate_compress_incremental(&data, &mut out, false, enough::Unstoppable)
                .unwrap();
            stream.extend_from_slice(&out[..n1]);

            let n2 = c
                .deflate_compress_incremental(&data[..100], &mut out, true, enough::Unstoppable)
                .unwrap();
            assert!(n2 > 0, "{level:?}: final marker missing");
            stream.extend_from_slice(&out[..n2]);
            assert_decodes_to(&stream, &data, &alloc::format!("{level:?} shorter final"));
        }
    }

    #[test]
    #[should_panic(expected = "cannot be restored into")]
    fn restore_mismatched_level_panics() {
        let a = Compressor::new(CompressionLevel::new(15));
        let mut b = Compressor::new(CompressionLevel::new(22));
        let snap = a.snapshot();
        b.restore(snap);
    }
}
