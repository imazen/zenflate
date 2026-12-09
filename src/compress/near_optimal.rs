//! Near-optimal DEFLATE compression (levels 10-12).
//!
//! Originally ported from libdeflate's near-optimal parsing code in
//! `deflate_compress.c`. Extended with diversified cost model initialization,
//! inter-block cost blending, and multi-pass Huffman refinement.
//!
//! Uses a binary tree matchfinder to find all matches at each position,
//! caches them, then runs iterative backward DP to find the minimum-cost
//! literal/match path. Multiple optimization passes refine the cost model
//! from the resulting Huffman codes.

#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};

use crate::constants::*;
use crate::matchfinder::bt::{BtMatchfinder, LzMatch};

use super::bitstream::OutputBitstream;
use super::block::{
    BlockOutput, DeflateCodes, DeflateFreqs, EXTRA_PRECODE_BITS, LENGTH_SLOT,
    apply_segment_trailer_bits, compute_precode_items, exact_dynamic_block_bits,
    finish_block_with_codes, flush_block, flush_block_best, flushed_block_bits_exact,
    make_huffman_codes, make_huffman_codes_best_with_scratch, uncompressed_tail_bits,
};
use super::block_split::{BlockSplitStats, MIN_BLOCK_LENGTH, NUM_OBSERVATION_TYPES};
use super::checkpoint::{CheckpointKind, CheckpointSession};
use super::huffman::{make_huffman_code, optimize_huffman_for_rle};
use super::katajainen::HuffmanScratch;
use super::png_mode::{RunsGuard, encoded_bits};
use super::sequences::Sequence;
use super::{SOFT_MAX_BLOCK_LENGTH, choose_min_match_len};

// ---- Constants ----

/// Fixed-point scaling for costs (16 = 4 fractional bits).
const BIT_COST: u32 = 16;

/// Cost assigned to symbols with no statistics (literal).
const LITERAL_NOSTAT_BITS: u32 = 13;

/// Cost assigned to symbols with no statistics (length).
const LENGTH_NOSTAT_BITS: u32 = 13;

/// Cost assigned to symbols with no statistics (offset).
const OFFSET_NOSTAT_BITS: u32 = 10;

/// Maximum match cache length.
pub(crate) const MATCH_CACHE_LENGTH: usize = SOFT_MAX_BLOCK_LENGTH * 5;

/// Maximum matches per position (one per possible length: 3..=258).
const MAX_MATCHES_PER_POS: usize =
    DEFLATE_MAX_MATCH_LEN as usize - DEFLATE_MIN_MATCH_LEN as usize + 1;

/// Maximum block length for near-optimal parsing.
const MAX_BLOCK_LENGTH: usize = {
    let a = SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH - 1;
    let b = SOFT_MAX_BLOCK_LENGTH + 1 + DEFLATE_MAX_MATCH_LEN as usize;
    if a > b { a } else { b }
};

/// Bit shift for the offset in an optimum item.
pub(crate) const OPTIMUM_OFFSET_SHIFT: u32 = 9;

/// Mask for the length in an optimum item.
pub(crate) const OPTIMUM_LEN_MASK: u32 = (1 << OPTIMUM_OFFSET_SHIFT) - 1;

/// Total match cache allocation size.
const MATCH_CACHE_ALLOC_SIZE: usize =
    MATCH_CACHE_LENGTH + MAX_MATCHES_PER_POS + DEFLATE_MAX_MATCH_LEN as usize - 1;

const MIN_MATCH: usize = DEFLATE_MIN_MATCH_LEN as usize;
const DP_AHEAD: usize = DEFLATE_MAX_MATCH_LEN as usize + 1;
const _: () = assert!(DP_AHEAD - MIN_MATCH == 1 << u8::BITS);

/// Include seven trailing lanes so an eight-lane load can start at any
/// match length. The reduction masks out lanes beyond the requested range.
const COST_VECTOR_PADDING: usize = 7;
const COST_WINDOW: usize = DP_AHEAD - MIN_MATCH + COST_VECTOR_PADDING;

/// Allocate room past the largest block for one full lookahead window.
const SUFFIX_COSTS_SIZE: usize = MAX_BLOCK_LENGTH + 1 + DP_AHEAD + COST_VECTOR_PADDING;

/// Size of the full offset-to-slot table: indexed by a `u16` offset, so the
/// DP's lookups need no bounds checks (offsets above 32768 never occur).
const OFFSET_SLOT_FULL_SIZE: usize = 1 << 16;

/// Size of the match length frequency tables.
const MATCH_LEN_FREQ_SIZE: usize = DEFLATE_MAX_MATCH_LEN as usize + 1;

type MatchCacheTab = Vec<LzMatch>;
type OffsetSlotFullTab = Vec<u8>;
type MatchLenFreqTab = Vec<u32>;

// ---- Data structures ----

/// Cost model for the near-optimal parser.
///
/// Costs are in BIT_COST units (fixed-point with 4 fractional bits).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DeflateCosts {
    /// Cost to output each possible literal (0..255).
    pub literal: [u32; DEFLATE_NUM_LITERALS as usize],
    /// Cost to output each possible match length (0..258, only 3..258 used).
    pub length: [u32; DEFLATE_MAX_MATCH_LEN as usize + 1],
    /// Cost to output a match offset of each possible offset slot (0..29).
    pub offset_slot: [u32; DEFLATE_NUM_OFFSET_SYMS as usize],
}

impl Default for DeflateCosts {
    fn default() -> Self {
        Self {
            literal: [0; DEFLATE_NUM_LITERALS as usize],
            length: [0; DEFLATE_MAX_MATCH_LEN as usize + 1],
            offset_slot: [0; DEFLATE_NUM_OFFSET_SYMS as usize],
        }
    }
}

/// Marsaglia multiply-with-carry RNG for diversification.
///
/// Simple, fast PRNG used to perturb cost models when the optimization
/// loop gets stuck in a local minimum. Not cryptographic.
#[derive(Clone, Copy)]
struct MwcRng {
    z: u32,
    w: u32,
}

impl MwcRng {
    fn new(seed: u32) -> Self {
        Self {
            z: seed.wrapping_add(362436069),
            w: seed.wrapping_mul(521288629).wrapping_add(1),
        }
    }

    /// Generate a pseudo-random u32.
    fn next_u32(&mut self) -> u32 {
        self.z = 36969u32
            .wrapping_mul(self.z & 0xFFFF)
            .wrapping_add(self.z >> 16);
        self.w = 18000u32
            .wrapping_mul(self.w & 0xFFFF)
            .wrapping_add(self.w >> 16);
        (self.z << 16).wrapping_add(self.w)
    }
}

/// All near-optimal-specific state, separate from the main Compressor.
///
/// Large per-block tables are heap-backed Vecs in both feature configurations;
/// the binary tree matchfinder owns boxed fixed-size arrays. The safe DP loop
/// borrows fixed-size views into its tables. `unchecked` changes access patterns,
/// not this storage layout.
#[derive(Clone)]
pub(crate) struct NearOptimalState {
    /// Binary tree matchfinder.
    pub bt_mf: BtMatchfinder,
    /// Cached matches for the current block.
    pub match_cache: MatchCacheTab,
    /// Optimum nodes for the DP graph.
    /// Previous winning parse, using the same layout as `path_work`.
    saved_path: Vec<u32>,
    /// Holds suffix costs during the backwards walk and items after the walk.
    /// The items start at `DP_AHEAD`.
    path_work: Vec<u32>,
    /// Current cost model.
    pub costs: DeflateCosts,
    /// Saved cost model (from the best optimization pass).
    pub costs_saved: DeflateCosts,
    /// Full offset-to-slot mapping table.
    pub offset_slot_full: OffsetSlotFullTab,
    /// Literal/match statistics saved from previous block.
    pub prev_observations: [u32; NUM_OBSERVATION_TYPES],
    /// Total observations from previous block.
    pub prev_num_observations: u32,
    /// Approximate match length frequencies (new, not yet merged).
    pub new_match_len_freqs: MatchLenFreqTab,
    /// Approximate match length frequencies (merged).
    pub match_len_freqs: MatchLenFreqTab,
    /// Maximum optimization passes per block.
    pub max_optim_passes: u32,
    /// Minimum cost improvement to continue optimizing.
    pub min_improvement_to_continue: u32,
    /// Minimum savings to use a non-final pass's path.
    pub min_bits_to_use_nonfinal_path: u32,
    /// Maximum block length to consider static Huffman optimization.
    pub max_len_to_optimize_static_block: u32,
    /// Reusable Katajainen scratch buffers for exact precode and Huffman scoring.
    pub huff_scratch: HuffmanScratch,
}

impl NearOptimalState {
    /// Create a new NearOptimalState with the given parameters.
    pub fn new(
        max_optim_passes: u32,
        min_improvement_to_continue: u32,
        min_bits_to_use_nonfinal_path: u32,
        max_len_to_optimize_static_block: u32,
    ) -> Box<Self> {
        let mut s = Box::new(Self {
            bt_mf: BtMatchfinder::new(),
            match_cache: alloc::vec![LzMatch::default(); MATCH_CACHE_ALLOC_SIZE],
            saved_path: alloc::vec![0; SUFFIX_COSTS_SIZE],
            path_work: alloc::vec![0; SUFFIX_COSTS_SIZE],
            costs: DeflateCosts::default(),
            costs_saved: DeflateCosts::default(),
            offset_slot_full: alloc::vec![0u8; OFFSET_SLOT_FULL_SIZE],
            prev_observations: [0; NUM_OBSERVATION_TYPES],
            prev_num_observations: 0,
            new_match_len_freqs: alloc::vec![0u32; MATCH_LEN_FREQ_SIZE],
            match_len_freqs: alloc::vec![0u32; MATCH_LEN_FREQ_SIZE],
            max_optim_passes,
            min_improvement_to_continue,
            min_bits_to_use_nonfinal_path,
            max_len_to_optimize_static_block,
            huff_scratch: HuffmanScratch::new(),
        });
        init_offset_slot_full(&mut s.offset_slot_full);
        s
    }
}

// ---- Offset slot full table ----

/// Build the full offset-to-slot mapping table.
fn init_offset_slot_full(table: &mut [u8]) {
    for slot in 0..30usize {
        let base = DEFLATE_OFFSET_BASE[slot] as usize;
        let count = 1usize << DEFLATE_OFFSET_EXTRA_BITS[slot];
        for j in 0..count {
            if base + j < table.len() {
                table[base + j] = slot as u8;
            }
        }
    }
}

// ---- Cost model functions ----

/// Default litlen cost lookup table.
///
/// Three entries for different match probability estimates:
/// - Index 0: match_prob ~0.25 (few matches)
/// - Index 1: match_prob ~0.5 (neutral)
/// - Index 2: match_prob ~0.75 (many matches)
///
/// Each entry maps num_used_literals (0..=256) to a literal cost and
/// provides a length symbol cost, both in BIT_COST units.
struct DefaultLitlenCosts {
    used_lits_to_lit_cost: [u8; 257],
    len_sym_cost: u8,
}

#[rustfmt::skip]
static DEFAULT_LITLEN_COSTS: [DefaultLitlenCosts; 3] = [
    // match_prob = 0.25 (few matches)
    DefaultLitlenCosts {
        used_lits_to_lit_cost: [
            6, 6, 22, 32, 38, 43, 48, 51, 54, 57, 59, 61, 64, 65, 67, 69,
            70, 72, 73, 74, 75, 76, 77, 79, 80, 80, 81, 82, 83, 84, 85, 85,
            86, 87, 88, 88, 89, 89, 90, 91, 91, 92, 92, 93, 93, 94, 95, 95,
            96, 96, 96, 97, 97, 98, 98, 99, 99, 99, 100, 100, 101, 101, 101, 102,
            102, 102, 103, 103, 104, 104, 104, 105, 105, 105, 105, 106, 106, 106, 107, 107,
            107, 108, 108, 108, 108, 109, 109, 109, 109, 110, 110, 110, 111, 111, 111, 111,
            112, 112, 112, 112, 112, 113, 113, 113, 113, 114, 114, 114, 114, 114, 115, 115,
            115, 115, 115, 116, 116, 116, 116, 116, 117, 117, 117, 117, 117, 118, 118, 118,
            118, 118, 118, 119, 119, 119, 119, 119, 120, 120, 120, 120, 120, 120, 121, 121,
            121, 121, 121, 121, 121, 122, 122, 122, 122, 122, 122, 123, 123, 123, 123, 123,
            123, 123, 124, 124, 124, 124, 124, 124, 124, 125, 125, 125, 125, 125, 125, 125,
            125, 126, 126, 126, 126, 126, 126, 126, 127, 127, 127, 127, 127, 127, 127, 127,
            128, 128, 128, 128, 128, 128, 128, 128, 128, 129, 129, 129, 129, 129, 129, 129,
            129, 129, 130, 130, 130, 130, 130, 130, 130, 130, 130, 131, 131, 131, 131, 131,
            131, 131, 131, 131, 131, 132, 132, 132, 132, 132, 132, 132, 132, 132, 132, 133,
            133, 133, 133, 133, 133, 133, 133, 133, 133, 134, 134, 134, 134, 134, 134, 134,
            134,
        ],
        len_sym_cost: 109,
    },
    // match_prob = 0.5 (neutral)
    DefaultLitlenCosts {
        used_lits_to_lit_cost: [
            16, 16, 32, 41, 48, 53, 57, 60, 64, 66, 69, 71, 73, 75, 76, 78,
            80, 81, 82, 83, 85, 86, 87, 88, 89, 90, 91, 92, 92, 93, 94, 95,
            96, 96, 97, 98, 98, 99, 99, 100, 101, 101, 102, 102, 103, 103, 104, 104,
            105, 105, 106, 106, 107, 107, 108, 108, 108, 109, 109, 110, 110, 110, 111, 111,
            112, 112, 112, 113, 113, 113, 114, 114, 114, 115, 115, 115, 115, 116, 116, 116,
            117, 117, 117, 118, 118, 118, 118, 119, 119, 119, 119, 120, 120, 120, 120, 121,
            121, 121, 121, 122, 122, 122, 122, 122, 123, 123, 123, 123, 124, 124, 124, 124,
            124, 125, 125, 125, 125, 125, 126, 126, 126, 126, 126, 127, 127, 127, 127, 127,
            128, 128, 128, 128, 128, 128, 129, 129, 129, 129, 129, 129, 130, 130, 130, 130,
            130, 130, 131, 131, 131, 131, 131, 131, 131, 132, 132, 132, 132, 132, 132, 133,
            133, 133, 133, 133, 133, 133, 134, 134, 134, 134, 134, 134, 134, 134, 135, 135,
            135, 135, 135, 135, 135, 135, 136, 136, 136, 136, 136, 136, 136, 136, 137, 137,
            137, 137, 137, 137, 137, 137, 138, 138, 138, 138, 138, 138, 138, 138, 138, 139,
            139, 139, 139, 139, 139, 139, 139, 139, 140, 140, 140, 140, 140, 140, 140, 140,
            140, 141, 141, 141, 141, 141, 141, 141, 141, 141, 141, 142, 142, 142, 142, 142,
            142, 142, 142, 142, 142, 142, 143, 143, 143, 143, 143, 143, 143, 143, 143, 143,
            144,
        ],
        len_sym_cost: 93,
    },
    // match_prob = 0.75 (many matches)
    DefaultLitlenCosts {
        used_lits_to_lit_cost: [
            32, 32, 48, 57, 64, 69, 73, 76, 80, 82, 85, 87, 89, 91, 92, 94,
            96, 97, 98, 99, 101, 102, 103, 104, 105, 106, 107, 108, 108, 109, 110, 111,
            112, 112, 113, 114, 114, 115, 115, 116, 117, 117, 118, 118, 119, 119, 120, 120,
            121, 121, 122, 122, 123, 123, 124, 124, 124, 125, 125, 126, 126, 126, 127, 127,
            128, 128, 128, 129, 129, 129, 130, 130, 130, 131, 131, 131, 131, 132, 132, 132,
            133, 133, 133, 134, 134, 134, 134, 135, 135, 135, 135, 136, 136, 136, 136, 137,
            137, 137, 137, 138, 138, 138, 138, 138, 139, 139, 139, 139, 140, 140, 140, 140,
            140, 141, 141, 141, 141, 141, 142, 142, 142, 142, 142, 143, 143, 143, 143, 143,
            144, 144, 144, 144, 144, 144, 145, 145, 145, 145, 145, 145, 146, 146, 146, 146,
            146, 146, 147, 147, 147, 147, 147, 147, 147, 148, 148, 148, 148, 148, 148, 149,
            149, 149, 149, 149, 149, 149, 150, 150, 150, 150, 150, 150, 150, 150, 151, 151,
            151, 151, 151, 151, 151, 151, 152, 152, 152, 152, 152, 152, 152, 152, 153, 153,
            153, 153, 153, 153, 153, 153, 154, 154, 154, 154, 154, 154, 154, 154, 154, 155,
            155, 155, 155, 155, 155, 155, 155, 155, 156, 156, 156, 156, 156, 156, 156, 156,
            156, 157, 157, 157, 157, 157, 157, 157, 157, 157, 157, 158, 158, 158, 158, 158,
            158, 158, 158, 158, 158, 158, 159, 159, 159, 159, 159, 159, 159, 159, 159, 159,
            160,
        ],
        len_sym_cost: 84,
    },
];

/// Choose default literal and length symbol costs based on data characteristics.
fn choose_default_litlen_costs(
    freqs: &DeflateFreqs,
    match_len_freqs: &[u32],
    max_search_depth: u32,
    block_length: u32,
) -> (u32, u32) {
    // Count distinct literals from the all-literals parse of this block.
    let cutoff = block_length >> 11;
    let mut num_used_literals = 0u32;
    for &f in &freqs.litlen[..DEFLATE_NUM_LITERALS as usize] {
        if f > cutoff {
            num_used_literals += 1;
        }
    }
    if num_used_literals == 0 {
        num_used_literals = 1;
    }

    // Estimate match vs literal frequency
    let mut match_freq = 0u32;
    let mut literal_freq = block_length;
    let min_len = choose_min_match_len(num_used_literals, max_search_depth);
    for (i, &freq) in match_len_freqs.iter().enumerate().skip(min_len as usize) {
        match_freq += freq;
        literal_freq = literal_freq.saturating_sub(i as u32 * freq);
    }

    let table_idx = if match_freq > literal_freq {
        2 // many matches
    } else if match_freq * 4 > literal_freq {
        1 // neutral
    } else {
        0 // few matches
    };

    let lit_cost =
        DEFAULT_LITLEN_COSTS[table_idx].used_lits_to_lit_cost[num_used_literals as usize] as u32;
    let len_sym_cost = DEFAULT_LITLEN_COSTS[table_idx].len_sym_cost as u32;
    (lit_cost, len_sym_cost)
}

/// Cost for a given match length using default costs.
#[inline(always)]
fn default_length_cost(len: u32, len_sym_cost: u32) -> u32 {
    let slot = LENGTH_SLOT[len as usize] as usize;
    let extra = DEFLATE_LENGTH_EXTRA_BITS[slot] as u32;
    len_sym_cost + extra * BIT_COST
}

/// Cost for a given offset slot using default costs.
#[inline(always)]
fn default_offset_slot_cost(slot: usize) -> u32 {
    let extra = DEFLATE_OFFSET_EXTRA_BITS[slot] as u32;
    // Assume all offset symbols equally probable: -log2(1/30) * BIT_COST
    let offset_sym_cost = 4 * BIT_COST + (907 * BIT_COST) / 1000;
    offset_sym_cost + extra * BIT_COST
}

/// Set all costs to default values.
fn set_default_costs(costs: &mut DeflateCosts, lit_cost: u32, len_sym_cost: u32) {
    costs.literal.fill(lit_cost);
    for i in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
        costs.length[i as usize] = default_length_cost(i, len_sym_cost);
    }
    for (i, slot) in costs.offset_slot.iter_mut().enumerate().take(30) {
        *slot = default_offset_slot_cost(i);
    }
}

/// Blend a cost toward a default value based on change_amount.
#[inline(always)]
fn adjust_cost(cost: &mut u32, default_cost: u32, change_amount: i32) {
    *cost = match change_amount {
        0 => (default_cost + 3 * *cost) / 4,
        1 => (default_cost + *cost) / 2,
        2 => (5 * default_cost + 3 * *cost) / 8,
        _ => (3 * default_cost + *cost) / 4,
    };
}

/// Adjust all costs toward default values.
fn adjust_costs_impl(
    costs: &mut DeflateCosts,
    lit_cost: u32,
    len_sym_cost: u32,
    change_amount: i32,
) {
    for c in costs.literal.iter_mut() {
        adjust_cost(c, lit_cost, change_amount);
    }
    for i in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
        adjust_cost(
            &mut costs.length[i as usize],
            default_length_cost(i, len_sym_cost),
            change_amount,
        );
    }
    for (i, slot) in costs.offset_slot.iter_mut().enumerate().take(30) {
        adjust_cost(slot, default_offset_slot_cost(i), change_amount);
    }
}

/// Adjust costs based on how different the current block is from the previous.
fn adjust_costs(
    costs: &mut DeflateCosts,
    prev_observations: &[u32],
    prev_num_observations: u32,
    split_stats: &BlockSplitStats,
    lit_cost: u32,
    len_sym_cost: u32,
) {
    let mut total_delta = 0u64;
    for (po, so) in prev_observations[..NUM_OBSERVATION_TYPES]
        .iter()
        .zip(&split_stats.observations[..NUM_OBSERVATION_TYPES])
    {
        let prev = *po as u64 * split_stats.num_observations as u64;
        let cur = *so as u64 * prev_num_observations as u64;
        total_delta += prev.abs_diff(cur);
    }
    let cutoff = prev_num_observations as u64 * split_stats.num_observations as u64 * 200 / 512;

    if total_delta > 3 * cutoff {
        set_default_costs(costs, lit_cost, len_sym_cost);
    } else if 4 * total_delta > 9 * cutoff {
        adjust_costs_impl(costs, lit_cost, len_sym_cost, 3);
    } else if 2 * total_delta > 3 * cutoff {
        adjust_costs_impl(costs, lit_cost, len_sym_cost, 2);
    } else if 2 * total_delta > cutoff {
        adjust_costs_impl(costs, lit_cost, len_sym_cost, 1);
    } else {
        adjust_costs_impl(costs, lit_cost, len_sym_cost, 0);
    }
}

/// Set initial costs for a block.
fn set_initial_costs(
    ns: &mut NearOptimalState,
    freqs: &DeflateFreqs,
    split_stats: &BlockSplitStats,
    max_search_depth: u32,
    block_length: u32,
    is_first_block: bool,
) {
    let (lit_cost, len_sym_cost) =
        choose_default_litlen_costs(freqs, &ns.match_len_freqs, max_search_depth, block_length);
    if is_first_block {
        set_default_costs(&mut ns.costs, lit_cost, len_sym_cost);
    } else {
        adjust_costs(
            &mut ns.costs,
            &ns.prev_observations,
            ns.prev_num_observations,
            split_stats,
            lit_cost,
            len_sym_cost,
        );
    }
}

/// Set costs from actual Huffman code lengths.
pub(crate) fn set_costs_from_codes(costs: &mut DeflateCosts, codes: &DeflateCodes) {
    // Literals
    for i in 0..DEFLATE_NUM_LITERALS as usize {
        let bits = if codes.lens_litlen[i] != 0 {
            codes.lens_litlen[i] as u32
        } else {
            LITERAL_NOSTAT_BITS
        };
        costs.literal[i] = bits * BIT_COST;
    }
    // Lengths
    for i in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
        let slot = LENGTH_SLOT[i as usize] as usize;
        let sym = DEFLATE_FIRST_LEN_SYM as usize + slot;
        let bits = if codes.lens_litlen[sym] != 0 {
            codes.lens_litlen[sym] as u32
        } else {
            LENGTH_NOSTAT_BITS
        };
        costs.length[i as usize] = (bits + DEFLATE_LENGTH_EXTRA_BITS[slot] as u32) * BIT_COST;
    }
    // Offset slots
    for (i, (&extra, &len)) in DEFLATE_OFFSET_EXTRA_BITS[..30]
        .iter()
        .zip(&codes.lens_offset[..30])
        .enumerate()
    {
        let bits = if len != 0 {
            len as u32
        } else {
            OFFSET_NOSTAT_BITS
        };
        costs.offset_slot[i] = (bits + extra as u32) * BIT_COST;
    }
}

// ---- Path finding ----

/// Walk the optimum path and tally symbol frequencies.
fn tally_item_list(
    items: &[u32],
    block_length: u32,
    offset_slot_full: &[u8],
    freqs: &mut DeflateFreqs,
) {
    let mut cur_idx = 0usize;
    let end = block_length as usize;
    while cur_idx < end {
        let length = items[cur_idx] & OPTIMUM_LEN_MASK;
        let offset = items[cur_idx] >> OPTIMUM_OFFSET_SHIFT;
        if length == 1 {
            freqs.litlen[offset as usize] += 1;
        } else {
            let len_slot = LENGTH_SLOT[length as usize] as usize;
            freqs.litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] += 1;
            freqs.offset[offset_slot_full[offset as usize] as usize] += 1;
        }
        cur_idx += length as usize;
    }
    freqs.litlen[DEFLATE_END_OF_BLOCK as usize] += 1;
}

/// Set up all-literals encoding: reset freqs, count literals, build codes.
fn choose_all_literals(
    block_begin: &[u8],
    block_length: u32,
    freqs: &mut DeflateFreqs,
    codes: &mut DeflateCodes,
) {
    freqs.reset();
    for &b in &block_begin[..block_length as usize] {
        freqs.litlen[b as usize] += 1;
    }
    freqs.litlen[DEFLATE_END_OF_BLOCK as usize] += 1;
    make_huffman_codes(freqs, codes);
}

/// Compute the true dynamic block cost matching C libdeflate's exact precode
/// builder (`make_huffman_code`), used in `libdeflate_compat` mode to guarantee
/// 100% byte-identical output with C libdeflate levels 10..=12.
fn compute_true_cost_libdeflate(freqs: &DeflateFreqs, codes: &DeflateCodes) -> u32 {
    let mut cost = 0u32;

    // Count active symbols
    let mut num_litlen_syms = DEFLATE_NUM_LITLEN_SYMS as usize;
    while num_litlen_syms > 257 && codes.lens_litlen[num_litlen_syms - 1] == 0 {
        num_litlen_syms -= 1;
    }
    let mut num_offset_syms = DEFLATE_NUM_OFFSET_SYMS as usize;
    while num_offset_syms > 1 && codes.lens_offset[num_offset_syms - 1] == 0 {
        num_offset_syms -= 1;
    }

    // Build combined lens array for precode
    let total_lens = num_litlen_syms + num_offset_syms;
    let mut combined_lens = [0u8; (DEFLATE_NUM_LITLEN_SYMS + DEFLATE_NUM_OFFSET_SYMS) as usize];
    combined_lens[..num_litlen_syms].copy_from_slice(&codes.lens_litlen[..num_litlen_syms]);
    combined_lens[num_litlen_syms..num_litlen_syms + num_offset_syms]
        .copy_from_slice(&codes.lens_offset[..num_offset_syms]);

    // Compute precode with default flags
    let mut precode_freqs = [0u32; DEFLATE_NUM_PRECODE_SYMS as usize];
    let mut precode_items = [0u32; (DEFLATE_NUM_LITLEN_SYMS + DEFLATE_NUM_OFFSET_SYMS) as usize];
    compute_precode_items(
        &combined_lens[..total_lens],
        &mut precode_freqs,
        &mut precode_items,
    );

    let mut precode_lens = [0u8; DEFLATE_NUM_PRECODE_SYMS as usize];
    let mut precode_codewords = [0u32; DEFLATE_NUM_PRECODE_SYMS as usize];
    make_huffman_code(
        DEFLATE_NUM_PRECODE_SYMS as usize,
        DEFLATE_MAX_PRE_CODEWORD_LEN,
        &precode_freqs,
        &mut precode_lens,
        &mut precode_codewords,
    );
    let _ = precode_codewords;

    let mut num_explicit_lens = DEFLATE_NUM_PRECODE_SYMS as usize;
    while num_explicit_lens > 4
        && precode_lens[DEFLATE_PRECODE_LENS_PERMUTATION[num_explicit_lens - 1] as usize] == 0
    {
        num_explicit_lens -= 1;
    }

    cost += 5 + 5 + 4 + 3 * num_explicit_lens as u32;
    for sym in 0..DEFLATE_NUM_PRECODE_SYMS as usize {
        cost += precode_freqs[sym] * (precode_lens[sym] as u32 + EXTRA_PRECODE_BITS[sym] as u32);
    }

    // Literal cost
    for sym in 0..DEFLATE_FIRST_LEN_SYM as usize {
        cost += freqs.litlen[sym] * codes.lens_litlen[sym] as u32;
    }

    // Length symbol cost
    for (i, &extra) in DEFLATE_LENGTH_EXTRA_BITS.iter().enumerate() {
        let sym = DEFLATE_FIRST_LEN_SYM as usize + i;
        cost += freqs.litlen[sym] * (codes.lens_litlen[sym] as u32 + extra as u32);
    }

    // Offset symbol cost
    for (sym, &extra) in DEFLATE_OFFSET_EXTRA_BITS[..30].iter().enumerate() {
        cost += freqs.offset[sym] * (codes.lens_offset[sym] as u32 + extra as u32);
    }

    cost
}

/// Find the minimum-cost path, rebuild its codes, and return the modeled cost.
#[allow(clippy::too_many_arguments)]
fn find_min_cost_path(
    suffix_costs: &mut [u32],
    costs: &DeflateCosts,
    offset_slots: &[u8],
    block_length: u32,
    match_cache: &[LzMatch],
    cache_end: usize,
    freqs: &mut DeflateFreqs,
    codes: &mut DeflateCodes,
) -> u32 {
    let slots: &[u8; OFFSET_SLOT_FULL_SIZE] = offset_slots.try_into().unwrap();
    let cost = packed_min_cost_path(
        suffix_costs,
        block_length as usize,
        costs,
        slots,
        &match_cache[..cache_end],
    );
    freqs.reset();
    tally_item_list(&suffix_costs[DP_AHEAD..], block_length, offset_slots, freqs);
    make_huffman_codes(freqs, codes);
    cost
}

/// The packed path-cost representation is based on libdeflate 1.27.
/// Suffix costs store the low 23 bits of the absolute cost, shifted by nine.
/// Each length cost includes the low bits encoding its own length, so an
/// unsigned minimum selects the lowest cost and breaks ties by length.
///
/// Whenever the relative cost reaches the threshold, shift the comparison
/// base toward it. Walking at most one match span as literals keeps every
/// reachable suffix above the new base. The sentinel past the end is above
/// this same bound, so an overshooting match can never win.
fn packed_min_cost_path(
    suffix_costs: &mut [u32],
    end: usize,
    costs: &DeflateCosts,
    offset_slots: &[u8; OFFSET_SLOT_FULL_SIZE],
    match_cache: &[LzMatch],
) -> u32 {
    #[cfg(feature = "simd")]
    {
        use archmage::prelude::*;
        attuned!(path_impl(
            suffix_costs,
            end,
            costs,
            offset_slots,
            match_cache
        ))
    }
    #[cfg(not(feature = "simd"))]
    path(
        suffix_costs,
        end,
        costs,
        offset_slots,
        match_cache,
        scalar_min,
    )
}

#[cfg(any(test, not(feature = "simd")))]
#[inline(always)]
fn scalar_min(
    length_costs: &[u32; COST_WINDOW],
    suffix: &[u32; COST_WINDOW],
    start: usize,
    count: usize,
) -> u32 {
    let end = start + count;
    length_costs[start..end]
        .iter()
        .zip(&suffix[start..end])
        .fold(u32::MAX, |best, (&len_cost, &tail_cost)| {
            best.min(len_cost.wrapping_add(tail_cost))
        })
}

#[cfg(feature = "simd")]
#[archmage::attune(_*_t, define(u32x8))]
fn path_impl(
    token: Token,
    suffix_costs: &mut [u32],
    end: usize,
    costs: &DeflateCosts,
    offset_slots: &[u8; OFFSET_SLOT_FULL_SIZE],
    match_cache: &[LzMatch],
) -> u32 {
    path(
        suffix_costs,
        end,
        costs,
        offset_slots,
        match_cache,
        |length_costs, suffix, start, count| {
            // A valid vector start is one of 256 lengths. Both arrays
            // include seven extra entries for an unaligned load.
            let load = |offset: usize| {
                let i = (start + offset) as u8 as usize;
                let len = u32x8::load_t(token, length_costs[i..].first_chunk::<8>().unwrap());
                let tail = u32x8::load_t(token, suffix[i..].first_chunk::<8>().unwrap());
                len + tail
            };
            let mut best = load(0);
            if count <= 8 {
                #[repr(align(64))]
                struct TailMasks([u32; 15]);
                static MASKS: TailMasks = TailMasks([
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    u32::MAX,
                    u32::MAX,
                    u32::MAX,
                    u32::MAX,
                    u32::MAX,
                    u32::MAX,
                    u32::MAX,
                ]);
                best |= u32x8::load_t(token, MASKS.0[8 - count..].first_chunk::<8>().unwrap());
            } else {
                // Overlap the final vector to end on the last valid length.
                let last = count - 8;
                let mut i = 8;
                while i < last {
                    best = best.min(load(i));
                    i += 8;
                }
                best = best.min(load(last));
            }
            best.to_array().into_iter().min().unwrap()
        },
    )
}

#[inline(always)]
fn path(
    suffix_costs: &mut [u32],
    end: usize,
    costs: &DeflateCosts,
    offset_slots: &[u8; OFFSET_SLOT_FULL_SIZE],
    mut match_cache: &[LzMatch],
    min_score: impl Fn(&[u32; COST_WINDOW], &[u32; COST_WINDOW], usize, usize) -> u32,
) -> u32 {
    const MAX_LITERAL_COST: u32 = BIT_COST * DEFLATE_MAX_CODEWORD_LEN;
    const REBASE_MARGIN: u32 = DEFLATE_MAX_MATCH_LEN * MAX_LITERAL_COST;
    const REBASE_THRESHOLD: u32 = 1 << 22;
    const UNREACHABLE: u32 = (REBASE_THRESHOLD / 2) << OPTIMUM_OFFSET_SHIFT;

    suffix_costs[end] = 0;
    suffix_costs[end + 1..end + DP_AHEAD + COST_VECTOR_PADDING].fill(UNREACHABLE);
    let mut length_costs = [0; COST_WINDOW];
    for (i, (&cost, packed)) in costs.length[MIN_MATCH..]
        .iter()
        .zip(&mut length_costs)
        .enumerate()
    {
        *packed = (cost << OPTIMUM_OFFSET_SHIFT) | (i + MIN_MATCH) as u32;
    }

    let mut base_cost = 0;
    let mut best_cost = 0;
    for pos in (0..end).rev() {
        let (record, matches) = match_cache.split_last().unwrap();
        match_cache = matches;
        let literal = u32::from(record.offset as u8);
        best_cost += costs.literal[literal as usize];
        let mut best_item = (literal << OPTIMUM_OFFSET_SHIFT) | 1;

        let count = record.length as usize;
        if count != 0 {
            let (remaining, matches) = matches.split_at(matches.len() - count);
            match_cache = remaining;
            let suffix = suffix_costs[pos + MIN_MATCH..]
                .first_chunk::<COST_WINDOW>()
                .unwrap();
            let mut start = 0;
            for m in matches {
                let slot =
                    offset_slots[m.offset as usize] as usize % DEFLATE_NUM_OFFSET_SYMS as usize;
                let distance_cost = costs.offset_slot[slot];
                debug_assert!((MIN_MATCH..DP_AHEAD).contains(&usize::from(m.length)));
                let end = usize::from(m.length) + 1 - MIN_MATCH;
                let score = min_score(&length_costs, suffix, start, end - start);
                let match_cost = (score >> OPTIMUM_OFFSET_SHIFT) + distance_cost;
                if match_cost < best_cost {
                    best_cost = match_cost;
                    best_item =
                        (u32::from(m.offset) << OPTIMUM_OFFSET_SHIFT) | (score & OPTIMUM_LEN_MASK);
                }
                start = end;
            }
        }

        suffix_costs[pos] = (base_cost + best_cost) << OPTIMUM_OFFSET_SHIFT;
        // The next iteration moves left. This slot is beyond the longest
        // match at the current position, so no remaining match uses its cost.
        suffix_costs[pos + DP_AHEAD] = best_item;
        if best_cost >= REBASE_THRESHOLD {
            let delta = best_cost - REBASE_MARGIN;
            base_cost += delta;
            best_cost = REBASE_MARGIN;
            let shifted_delta = delta << OPTIMUM_OFFSET_SHIFT;
            for length_cost in &mut length_costs {
                *length_cost = length_cost.wrapping_sub(shifted_delta);
            }
        }
    }
    base_cost + best_cost
}

// ---- Block optimization ----

/// The runs-only guard for the near-optimal `png()` rungs: before a block is
/// written, its runs-only parse replaces it when that is smaller (see
/// [`RunsGuard`]).
pub(crate) struct NearOptGuard<'a> {
    pub(crate) guard: &'a mut RunsGuard,
    /// The whole input; the block is `input[begin..begin + block_length]`.
    pub(crate) input: &'a [u8],
    pub(crate) begin: usize,
}

impl NearOptGuard<'_> {
    /// Write the block runs-only if that beats the parse in `freqs`/`codes`
    /// (end-of-block counted); returns whether it did.
    fn flush_if_runs_win(
        &mut self,
        os: &mut OutputBitstream<'_>,
        block_length: u32,
        freqs: &DeflateFreqs,
        codes: &DeflateCodes,
        static_codes: &DeflateCodes,
        is_final_block: bool,
    ) -> bool {
        let begin = self.begin;
        let end = begin + block_length as usize;
        let main_bits = encoded_bits(freqs, codes, static_codes);
        // The caller checks the stop token per block; this parse is bounded
        // by one block.
        let runs_win = self
            .guard
            .runs_beat(self.input, begin, end, main_bits, static_codes, None);
        if !matches!(runs_win, Ok(true)) {
            return false;
        }
        let (seqs, runs_freqs, runs_codes) = self.guard.parse();
        finish_block_with_codes(
            os,
            &self.input[begin..],
            block_length as usize,
            seqs,
            runs_freqs,
            runs_codes,
            static_codes,
            is_final_block,
        );
        true
    }
}

/// Per-block checkpoint context threaded into near-optimal refinement.
pub(crate) struct BlockCheckpointCtx<'a, 'cb> {
    pub session: &'a mut CheckpointSession<'cb>,
    pub blocks_done: usize,
    pub tail: &'a [u8],
}

#[allow(clippy::too_many_arguments)]
fn deliver_near_opt_pass(
    ctx: &mut BlockCheckpointCtx<'_, '_>,
    os: &mut OutputBitstream<'_>,
    block_begin: &[u8],
    block_length: u32,
    saved_path: &[u32],
    offset_slot_full: &[u8],
    best_freqs: &DeflateFreqs,
    best_codes: &DeflateCodes,
    static_codes: &DeflateCodes,
    use_best_precode: bool,
    best_flushed_bits: u64,
) -> Result<bool, crate::CompressionError> {
    let prefix_bits = (os.pos as u64) * 8 + os.bitcount as u64;
    let after_block_bits = prefix_bits + best_flushed_bits;
    let tail_bits = uncompressed_tail_bits(ctx.tail.len(), (after_block_bits & 7) as u32);
    let total_bits =
        apply_segment_trailer_bits(after_block_bits + tail_bits, ctx.session.is_last_segment);
    let deflate_bytes = total_bits.div_ceil(8) as usize;
    let exact_bits = ctx.tail.is_empty().then_some(total_bits);
    let blocks_total = if ctx.tail.is_empty() {
        ctx.blocks_done + 1
    } else {
        ctx.blocks_done + 1 + ctx.tail.len().div_ceil(SOFT_MAX_BLOCK_LENGTH)
    };
    let kind = CheckpointKind::NearOptimal {
        prefix_bytes: &os.buf[..os.pos],
        prefix_bitbuf: os.bitbuf,
        prefix_bitcount: os.bitcount,
        block_begin,
        block_length: block_length as usize,
        items: saved_path,
        offset_slot_full,
        freqs: best_freqs,
        codes: best_codes,
        static_codes,
        use_best_precode,
        tail: ctx.tail,
    };
    let finished = ctx.session.deliver(
        kind,
        total_bits,
        exact_bits,
        deflate_bytes,
        true,
        ctx.blocks_done,
        blocks_total,
    )?;
    if finished {
        let early_final = ctx.session.is_last_segment && ctx.tail.is_empty();
        let block_output = BlockOutput::Optimum {
            items: saved_path,
            block_length: block_length as usize,
            offset_slot_full,
        };
        if use_best_precode {
            flush_block_best(
                os,
                block_begin,
                block_length as usize,
                block_output,
                best_freqs,
                best_codes,
                static_codes,
                early_final,
            );
        } else {
            flush_block(
                os,
                block_begin,
                block_length as usize,
                block_output,
                best_freqs,
                best_codes,
                static_codes,
                early_final,
            );
        }
    }
    Ok(finished)
}

/// Optimize and flush a near-optimal block.
///
/// Runs multiple optimization passes, considers literal-only and static blocks,
/// then flushes using the best approach.
///
/// Returns `(used_only_literals, finished_by_checkpoint)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn optimize_and_flush_block(
    ns: &mut NearOptimalState,
    os: &mut OutputBitstream<'_>,
    block_begin: &[u8],
    block_length: u32,
    cache_end: usize,
    is_first_block: bool,
    is_final_block: bool,
    freqs: &mut DeflateFreqs,
    codes: &mut DeflateCodes,
    static_codes: &DeflateCodes,
    split_stats: &BlockSplitStats,
    max_search_depth: u32,
    effort: u32,
    libdeflate_compat: bool,
    guard: Option<NearOptGuard<'_>>,
    ctl: super::budget::Control<'_>,
    ckpt_ctx: Option<BlockCheckpointCtx<'_, '_>>,
) -> Result<(bool, bool), crate::CompressionError> {
    if libdeflate_compat {
        let only_lits = optimize_and_flush_block_libdeflate(
            ns,
            os,
            block_begin,
            block_length,
            cache_end,
            is_first_block,
            is_final_block,
            freqs,
            codes,
            static_codes,
            split_stats,
            max_search_depth,
            ctl,
        )?;
        return Ok((only_lits, false));
    }

    optimize_and_flush_block_native(
        ns,
        os,
        block_begin,
        block_length,
        cache_end,
        is_first_block,
        is_final_block,
        freqs,
        codes,
        static_codes,
        split_stats,
        max_search_depth,
        effort,
        guard,
        ctl,
        ckpt_ctx,
    )
}

/// Byte-identical C libdeflate near-optimal block optimizer (`libdeflate(10..=12)`).
#[allow(clippy::too_many_arguments)]
fn optimize_and_flush_block_libdeflate(
    ns: &mut NearOptimalState,
    os: &mut OutputBitstream<'_>,
    block_begin: &[u8],
    block_length: u32,
    cache_end: usize,
    is_first_block: bool,
    is_final_block: bool,
    freqs: &mut DeflateFreqs,
    codes: &mut DeflateCodes,
    static_codes: &DeflateCodes,
    split_stats: &BlockSplitStats,
    max_search_depth: u32,
    ctl: super::budget::Control<'_>,
) -> Result<bool, crate::CompressionError> {
    let mut num_passes_remaining = ns.max_optim_passes;
    let mut best_true_cost = u32::MAX;

    choose_all_literals(block_begin, block_length, freqs, codes);
    let only_lits_cost = compute_true_cost_libdeflate(freqs, codes);

    if ctl.poll()? == super::budget::PollAction::SoftTimeout {
        set_costs_from_codes(&mut ns.costs, codes);
        let seq = Sequence {
            litrunlen_and_length: block_length,
            offset: 0,
            offset_slot: 0,
        };
        flush_block(
            os,
            block_begin,
            block_length as usize,
            BlockOutput::Sequences(&[seq]),
            freqs,
            codes,
            static_codes,
            is_final_block,
        );
        return Ok(true);
    }

    set_initial_costs(
        ns,
        freqs,
        split_stats,
        max_search_depth,
        block_length,
        is_first_block,
    );

    let mut static_cost = u32::MAX;
    if block_length <= ns.max_len_to_optimize_static_block {
        ns.costs_saved = ns.costs.clone();
        set_costs_from_codes(&mut ns.costs, static_codes);
        static_cost = find_min_cost_path(
            &mut ns.path_work,
            &ns.costs,
            &ns.offset_slot_full,
            block_length,
            &ns.match_cache,
            cache_end,
            freqs,
            codes,
        ) / BIT_COST;
        static_cost += 7;
        ns.costs = ns.costs_saved.clone();
    }

    let mut saved_path_available = false;
    let mut true_cost;
    let mut timed_out = false;
    loop {
        find_min_cost_path(
            &mut ns.path_work,
            &ns.costs,
            &ns.offset_slot_full,
            block_length,
            &ns.match_cache,
            cache_end,
            freqs,
            codes,
        );

        true_cost = compute_true_cost_libdeflate(freqs, codes);

        if true_cost + ns.min_improvement_to_continue > best_true_cost {
            break;
        }

        best_true_cost = true_cost;
        ns.costs_saved = ns.costs.clone();
        set_costs_from_codes(&mut ns.costs, codes);

        num_passes_remaining -= 1;
        if num_passes_remaining == 0 || ns.costs == ns.costs_saved {
            saved_path_available = false;
            break;
        }
        if ctl.poll()? == super::budget::PollAction::SoftTimeout {
            timed_out = true;
            saved_path_available = false;
            break;
        }

        core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
        saved_path_available = true;
    }

    if only_lits_cost.min(static_cost) < best_true_cost {
        if only_lits_cost < static_cost {
            choose_all_literals(block_begin, block_length, freqs, codes);
            set_costs_from_codes(&mut ns.costs, codes);
            let seq = Sequence {
                litrunlen_and_length: block_length,
                offset: 0,
                offset_slot: 0,
            };
            flush_block(
                os,
                block_begin,
                block_length as usize,
                BlockOutput::Sequences(&[seq]),
                freqs,
                codes,
                static_codes,
                is_final_block,
            );
            return Ok(true);
        } else {
            set_costs_from_codes(&mut ns.costs, static_codes);
            find_min_cost_path(
                &mut ns.path_work,
                &ns.costs,
                &ns.offset_slot_full,
                block_length,
                &ns.match_cache,
                cache_end,
                freqs,
                codes,
            );
        }
    } else if true_cost >= best_true_cost + ns.min_bits_to_use_nonfinal_path
        || (timed_out && true_cost > best_true_cost)
    {
        ns.costs = ns.costs_saved.clone();
        if saved_path_available {
            core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
            freqs.reset();
            tally_item_list(
                &ns.path_work[DP_AHEAD..],
                block_length,
                &ns.offset_slot_full,
                freqs,
            );
            make_huffman_codes(freqs, codes);
        } else {
            find_min_cost_path(
                &mut ns.path_work,
                &ns.costs,
                &ns.offset_slot_full,
                block_length,
                &ns.match_cache,
                cache_end,
                freqs,
                codes,
            );
        }
        set_costs_from_codes(&mut ns.costs, codes);
    }

    flush_block(
        os,
        block_begin,
        block_length as usize,
        BlockOutput::Optimum {
            items: &ns.path_work[DP_AHEAD..],
            block_length: block_length as usize,
            offset_slot_full: &ns.offset_slot_full,
        },
        freqs,
        codes,
        static_codes,
        is_final_block,
    );

    Ok(false)
}

/// Native multi-trajectory near-optimal block optimizer (`new(23..=30)` and
/// `png(19..=30)`):
///
/// - **Phase A**: clean unblended fixed-point convergence scored with exact
///   precode bit cost (`exact_dynamic_block_bits`), retaining the strictly best
///   parse `(saved_path, best_freqs, best_codes, costs_saved)` on every pass.
/// - **Phase B** (`effort >= 27`): RLE-smoothed restart from `best_freqs` plus
///   `1` (`effort == 29`) or `2` (`effort >= 30`) deterministic `MwcRng`
///   diversified restarts from `costs_saved`, adopting only strict improvements.
/// - **Phase C**: direct restore of the winning parse without redundant DP,
///   exact-scored multi-strategy Huffman refinement (`effort >= 26`), optional
///   runs-only guard, and best-precode flush.
#[allow(clippy::too_many_arguments)]
fn optimize_and_flush_block_native(
    ns: &mut NearOptimalState,
    os: &mut OutputBitstream<'_>,
    block_begin: &[u8],
    block_length: u32,
    cache_end: usize,
    is_first_block: bool,
    is_final_block: bool,
    freqs: &mut DeflateFreqs,
    codes: &mut DeflateCodes,
    static_codes: &DeflateCodes,
    split_stats: &BlockSplitStats,
    max_search_depth: u32,
    effort: u32,
    mut guard: Option<NearOptGuard<'_>>,
    ctl: super::budget::Control<'_>,
    mut ckpt_ctx: Option<BlockCheckpointCtx<'_, '_>>,
) -> Result<(bool, bool), crate::CompressionError> {
    let use_best_precode = effort >= 23;
    let max_passes = ns.max_optim_passes;

    // Consider all-literals encoding
    choose_all_literals(block_begin, block_length, freqs, codes);
    let only_lits_cost = exact_dynamic_block_bits(
        freqs,
        &codes.lens_litlen,
        &codes.lens_offset,
        use_best_precode,
        &mut ns.huff_scratch,
    );

    if ctl.poll()? == super::budget::PollAction::SoftTimeout {
        set_costs_from_codes(&mut ns.costs, codes);
        let seq = Sequence {
            litrunlen_and_length: block_length,
            offset: 0,
            offset_slot: 0,
        };
        flush_block(
            os,
            block_begin,
            block_length as usize,
            BlockOutput::Sequences(&[seq]),
            freqs,
            codes,
            static_codes,
            is_final_block,
        );
        return Ok((true, false));
    }

    // Use the literal counts before the static trial overwrites them.
    set_initial_costs(
        ns,
        freqs,
        split_stats,
        max_search_depth,
        block_length,
        is_first_block,
    );

    // Consider static Huffman for small blocks (including 3-bit block header)
    let mut static_cost = u32::MAX;
    if block_length <= ns.max_len_to_optimize_static_block {
        ns.costs_saved = ns.costs.clone();
        set_costs_from_codes(&mut ns.costs, static_codes);
        static_cost = 3
            + find_min_cost_path(
                &mut ns.path_work,
                &ns.costs,
                &ns.offset_slot_full,
                block_length,
                &ns.match_cache,
                cache_end,
                freqs,
                codes,
            ) / BIT_COST
            + 7;
        ns.costs = ns.costs_saved.clone();
    }

    let mut best_true_cost = u32::MAX;
    let mut best_flushed_bits = 0u64;
    let mut best_freqs = DeflateFreqs::default();
    let mut best_codes = DeflateCodes::default();
    let mut passes_used = 0u32;
    let mut timed_out = false;

    // ---- Phase A: clean unblended fixed-point convergence ----
    loop {
        passes_used += 1;
        find_min_cost_path(
            &mut ns.path_work,
            &ns.costs,
            &ns.offset_slot_full,
            block_length,
            &ns.match_cache,
            cache_end,
            freqs,
            codes,
        );
        let true_cost = exact_dynamic_block_bits(
            freqs,
            &codes.lens_litlen,
            &codes.lens_offset,
            use_best_precode,
            &mut ns.huff_scratch,
        );

        let prev_best = best_true_cost;
        let improved = true_cost < best_true_cost;
        if improved {
            best_true_cost = true_cost;
            core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
            best_freqs = freqs.clone();
            best_codes = codes.clone();
            ns.costs_saved = ns.costs.clone();
        }

        if !os.overflow
            && let Some(ctx) = ckpt_ctx.as_mut()
        {
            if improved {
                best_flushed_bits = flushed_block_bits_exact(
                    &best_freqs,
                    &best_codes,
                    static_codes,
                    block_length as usize,
                    os.bitcount,
                    use_best_precode,
                    &mut ns.huff_scratch,
                );
            }
            if deliver_near_opt_pass(
                ctx,
                os,
                block_begin,
                block_length,
                &ns.saved_path[DP_AHEAD..],
                &ns.offset_slot_full,
                &best_freqs,
                &best_codes,
                static_codes,
                use_best_precode,
                best_flushed_bits,
            )? {
                return Ok((false, true));
            }
        }

        if !improved
            || (prev_best != u32::MAX
                && prev_best.saturating_sub(true_cost) < ns.min_improvement_to_continue)
        {
            break;
        }

        let prev_pass_costs = ns.costs.clone();
        set_costs_from_codes(&mut ns.costs, codes);

        if passes_used >= max_passes || ns.costs == prev_pass_costs {
            break;
        }
        if ctl.poll()? == super::budget::PollAction::SoftTimeout {
            timed_out = true;
            break;
        }
    }

    // ---- Phase B: bounded restarts (RLE-smoothed + diversified) ----
    if !timed_out && effort >= 27 && passes_used < max_passes {
        // B1: RLE-smoothed restart from best_freqs (up to 2 passes)
        if ctl.poll()? == super::budget::PollAction::SoftTimeout {
            timed_out = true;
        } else {
            let mut rle_freqs = best_freqs.clone();
            optimize_huffman_for_rle(&mut rle_freqs.litlen);
            optimize_huffman_for_rle(&mut rle_freqs.offset);
            let mut rle_codes = DeflateCodes::default();
            make_huffman_codes(&rle_freqs, &mut rle_codes);
            set_costs_from_codes(&mut ns.costs, &rle_codes);

            for step in 0..2u32 {
                if passes_used >= max_passes {
                    break;
                }
                passes_used += 1;
                find_min_cost_path(
                    &mut ns.path_work,
                    &ns.costs,
                    &ns.offset_slot_full,
                    block_length,
                    &ns.match_cache,
                    cache_end,
                    freqs,
                    codes,
                );
                let true_cost = exact_dynamic_block_bits(
                    freqs,
                    &codes.lens_litlen,
                    &codes.lens_offset,
                    use_best_precode,
                    &mut ns.huff_scratch,
                );
                let improved = true_cost < best_true_cost;
                if improved {
                    best_true_cost = true_cost;
                    core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
                    best_freqs = freqs.clone();
                    best_codes = codes.clone();
                    ns.costs_saved = ns.costs.clone();
                }
                if !os.overflow
                    && let Some(ctx) = ckpt_ctx.as_mut()
                {
                    if improved {
                        best_flushed_bits = flushed_block_bits_exact(
                            &best_freqs,
                            &best_codes,
                            static_codes,
                            block_length as usize,
                            os.bitcount,
                            use_best_precode,
                            &mut ns.huff_scratch,
                        );
                    }
                    if deliver_near_opt_pass(
                        ctx,
                        os,
                        block_begin,
                        block_length,
                        &ns.saved_path[DP_AHEAD..],
                        &ns.offset_slot_full,
                        &best_freqs,
                        &best_codes,
                        static_codes,
                        use_best_precode,
                        best_flushed_bits,
                    )? {
                        return Ok((false, true));
                    }
                }
                if step == 0 && passes_used < max_passes {
                    let prev_pass_costs = ns.costs.clone();
                    set_costs_from_codes(&mut ns.costs, codes);
                    if ns.costs == prev_pass_costs {
                        break;
                    }
                    if ctl.poll()? == super::budget::PollAction::SoftTimeout {
                        timed_out = true;
                        break;
                    }
                }
            }
        }

        // B2: Deterministic MwcRng diversified restarts from best cost model
        let num_restarts = if effort >= 30 {
            2u32
        } else if effort >= 29 {
            1u32
        } else {
            0u32
        };
        if !timed_out && num_restarts > 0 && passes_used < max_passes {
            let mut rng = MwcRng::new(block_length.wrapping_mul(0x9E37_79B9));
            for _ in 0..num_restarts {
                if timed_out || passes_used >= max_passes {
                    break;
                }
                if ctl.poll()? == super::budget::PollAction::SoftTimeout {
                    timed_out = true;
                    break;
                }

                let saved = ns.costs_saved.clone();
                ns.costs = saved.clone();
                for lit in ns
                    .costs
                    .literal
                    .iter_mut()
                    .take(DEFLATE_NUM_LITERALS as usize)
                {
                    if rng.next_u32().is_multiple_of(3) {
                        let other = rng.next_u32() as usize % DEFLATE_NUM_LITERALS as usize;
                        *lit = saved.literal[other];
                    }
                }
                for len in ns
                    .costs
                    .length
                    .iter_mut()
                    .take(DEFLATE_MAX_MATCH_LEN as usize + 1)
                    .skip(DEFLATE_MIN_MATCH_LEN as usize)
                {
                    if rng.next_u32().is_multiple_of(3) {
                        let other = DEFLATE_MIN_MATCH_LEN as usize
                            + rng.next_u32() as usize
                                % (DEFLATE_MAX_MATCH_LEN - DEFLATE_MIN_MATCH_LEN + 1) as usize;
                        *len = saved.length[other];
                    }
                }

                for step in 0..2u32 {
                    if passes_used >= max_passes {
                        break;
                    }
                    passes_used += 1;
                    find_min_cost_path(
                        &mut ns.path_work,
                        &ns.costs,
                        &ns.offset_slot_full,
                        block_length,
                        &ns.match_cache,
                        cache_end,
                        freqs,
                        codes,
                    );
                    let true_cost = exact_dynamic_block_bits(
                        freqs,
                        &codes.lens_litlen,
                        &codes.lens_offset,
                        use_best_precode,
                        &mut ns.huff_scratch,
                    );
                    let improved = true_cost < best_true_cost;
                    if improved {
                        best_true_cost = true_cost;
                        core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
                        best_freqs = freqs.clone();
                        best_codes = codes.clone();
                        ns.costs_saved = ns.costs.clone();
                    }
                    if !os.overflow
                        && let Some(ctx) = ckpt_ctx.as_mut()
                    {
                        if improved {
                            best_flushed_bits = flushed_block_bits_exact(
                                &best_freqs,
                                &best_codes,
                                static_codes,
                                block_length as usize,
                                os.bitcount,
                                use_best_precode,
                                &mut ns.huff_scratch,
                            );
                        }
                        if deliver_near_opt_pass(
                            ctx,
                            os,
                            block_begin,
                            block_length,
                            &ns.saved_path[DP_AHEAD..],
                            &ns.offset_slot_full,
                            &best_freqs,
                            &best_codes,
                            static_codes,
                            use_best_precode,
                            best_flushed_bits,
                        )? {
                            return Ok((false, true));
                        }
                    }
                    if step == 0 && passes_used < max_passes {
                        let prev_pass_costs = ns.costs.clone();
                        set_costs_from_codes(&mut ns.costs, codes);
                        if ns.costs == prev_pass_costs {
                            break;
                        }
                        if ctl.poll()? == super::budget::PollAction::SoftTimeout {
                            timed_out = true;
                            break;
                        }
                    }
                }
            }
        }
    }

    // ---- Phase C: restore winning parse, refine Huffman codes, flush ----
    if only_lits_cost.min(static_cost) < best_true_cost {
        if only_lits_cost < static_cost {
            choose_all_literals(block_begin, block_length, freqs, codes);
            set_costs_from_codes(&mut ns.costs, codes);
            if !timed_out
                && let Some(g) = guard.as_mut()
                && g.flush_if_runs_win(os, block_length, freqs, codes, static_codes, is_final_block)
            {
                return Ok((false, false));
            }

            let seq = Sequence {
                litrunlen_and_length: block_length,
                offset: 0,
                offset_slot: 0,
            };
            let flush_fn = if use_best_precode && !timed_out {
                flush_block_best
            } else {
                flush_block
            };
            flush_fn(
                os,
                block_begin,
                block_length as usize,
                BlockOutput::Sequences(&[seq]),
                freqs,
                codes,
                static_codes,
                is_final_block,
            );
            return Ok((true, false));
        } else {
            // Static block is best — recompute with static costs
            set_costs_from_codes(&mut ns.costs, static_codes);
            find_min_cost_path(
                &mut ns.path_work,
                &ns.costs,
                &ns.offset_slot_full,
                block_length,
                &ns.match_cache,
                cache_end,
                freqs,
                codes,
            );
        }
    } else {
        // Restore strictly best parse directly without redundant DP
        core::mem::swap(&mut ns.path_work, &mut ns.saved_path);
        *freqs = best_freqs;
        *codes = best_codes;
        set_costs_from_codes(&mut ns.costs, codes);
    }

    // Exact-scored multi-strategy Huffman code refinement (effort >= 26):
    // Seeded with `codes` so it can only improve total block cost.
    if effort >= 26 && !timed_out {
        make_huffman_codes_best_with_scratch(freqs, codes, &mut ns.huff_scratch);
    }
    if !timed_out
        && let Some(g) = guard.as_mut()
        && g.flush_if_runs_win(os, block_length, freqs, codes, static_codes, is_final_block)
    {
        return Ok((false, false));
    }

    let flush_fn = if use_best_precode && !timed_out {
        flush_block_best
    } else {
        flush_block
    };
    flush_fn(
        os,
        block_begin,
        block_length as usize,
        BlockOutput::Optimum {
            items: &ns.path_work[DP_AHEAD..],
            block_length: block_length as usize,
            offset_slot_full: &ns.offset_slot_full,
        },
        freqs,
        codes,
        static_codes,
        is_final_block,
    );

    Ok((false, false))
}

// ---- Statistics helpers ----

/// Initialize stats for a new compression run.
pub(crate) fn init_stats(split_stats: &mut BlockSplitStats, ns: &mut NearOptimalState) {
    *split_stats = BlockSplitStats::new();
    ns.new_match_len_freqs.fill(0);
    ns.match_len_freqs.fill(0);
}

/// Merge new stats into accumulated stats.
pub(crate) fn merge_stats(split_stats: &mut BlockSplitStats, ns: &mut NearOptimalState) {
    split_stats.merge_new_observations();
    for i in 0..ns.match_len_freqs.len() {
        ns.match_len_freqs[i] += ns.new_match_len_freqs[i];
        ns.new_match_len_freqs[i] = 0;
    }
}

/// Save current stats as "previous" for next block.
pub(crate) fn save_stats(split_stats: &BlockSplitStats, ns: &mut NearOptimalState) {
    for i in 0..NUM_OBSERVATION_TYPES {
        ns.prev_observations[i] = split_stats.observations[i];
    }
    ns.prev_num_observations = split_stats.num_observations;
}

/// Clear old stats, keeping only new (for partial block reset).
pub(crate) fn clear_old_stats(split_stats: &mut BlockSplitStats, ns: &mut NearOptimalState) {
    split_stats.observations.fill(0);
    split_stats.num_observations = 0;
    ns.match_len_freqs.fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_path_preserves_ties_and_block_end_across_cost_wrap() {
        let block_length = 72_000;
        let match_positions = [20, 34_900, 54_647];
        let mut suffix_costs = alloc::vec![0; block_length + DP_AHEAD + COST_VECTOR_PADDING];
        let mut cache = alloc::vec::Vec::with_capacity(block_length + match_positions.len() + 1);
        let mut costs = DeflateCosts::default();
        let common_literal = b'a';
        let literal_cost = DEFLATE_MAX_CODEWORD_LEN * BIT_COST;
        costs.literal.fill(literal_cost);
        costs.literal[common_literal as usize] = BIT_COST;
        costs.offset_slot.fill(BIT_COST);
        for (length, cost) in costs.length.iter_mut().enumerate().skip(MIN_MATCH) {
            // Every available length has the same cost when the rest of the
            // positions in its span would be literals.
            *cost = (length - MIN_MATCH) as u32 * BIT_COST;
        }

        for position in 0..block_length {
            let has_match = match_positions.contains(&position) || position == block_length - 2;
            if has_match {
                cache.push(LzMatch {
                    length: 14,
                    offset: 1,
                });
            }
            let literal = if match_positions
                .iter()
                .any(|&start| (start..start + 14).contains(&position))
            {
                common_literal
            } else {
                b'z'
            };
            cache.push(LzMatch {
                length: u16::from(has_match),
                offset: u16::from(literal),
            });
        }

        let offset_slots = crate::matchfinder::boxed_array::<_, OFFSET_SLOT_FULL_SIZE>(0);
        let cost = packed_min_cost_path(
            &mut suffix_costs,
            block_length,
            &costs,
            &offset_slots,
            &cache,
        );
        let items = &suffix_costs[DP_AHEAD..];
        let expensive_literals = block_length - 14 * match_positions.len();
        let cheap_literals = (14 - MIN_MATCH) * match_positions.len();
        assert_eq!(
            cost,
            expensive_literals as u32 * literal_cost
                + (cheap_literals + match_positions.len()) as u32 * BIT_COST
        );
        for position in match_positions {
            assert_eq!(
                items[position],
                (1 << OPTIMUM_OFFSET_SHIFT) | MIN_MATCH as u32
            );
        }
        assert_eq!(items[block_length - 2] & OPTIMUM_LEN_MASK, 1);
    }

    #[cfg(feature = "simd")]
    #[test]
    fn vector_reduction_matches_scalar_at_all_match_lengths() {
        let block_length = 640;
        let mut costs = DeflateCosts::default();
        for (i, cost) in costs.literal.iter_mut().enumerate() {
            *cost = 160 + (i % 67) as u32;
        }
        for (i, cost) in costs.length.iter_mut().enumerate() {
            *cost = 32 + (i * 37 % 179) as u32;
        }
        for (i, cost) in costs.offset_slot.iter_mut().enumerate() {
            *cost = 16 + (i * 3) as u32;
        }

        let mut cache = alloc::vec::Vec::with_capacity(block_length * 3);
        for pos in 0..block_length {
            let first = (MIN_MATCH + pos % (DP_AHEAD - MIN_MATCH)) as u16;
            let second = (first + 1 + (pos % 17) as u16).min(DEFLATE_MAX_MATCH_LEN as u16);
            cache.push(LzMatch {
                length: first,
                offset: 1,
            });
            if second > first {
                cache.push(LzMatch {
                    length: second,
                    offset: 7,
                });
            }
            cache.push(LzMatch {
                length: 1 + u16::from(second > first),
                offset: (pos % 256) as u16,
            });
        }

        let mut slots = crate::matchfinder::boxed_array::<_, OFFSET_SLOT_FULL_SIZE>(0);
        init_offset_slot_full(&mut slots[..]);
        let mut suffix_costs = alloc::vec![0; block_length + DP_AHEAD + COST_VECTOR_PADDING];
        let expected_cost = path(
            &mut suffix_costs,
            block_length,
            &costs,
            &slots,
            &cache,
            scalar_min,
        );
        let expected = suffix_costs[DP_AHEAD..DP_AHEAD + block_length].to_vec();
        let actual_cost =
            packed_min_cost_path(&mut suffix_costs, block_length, &costs, &slots, &cache);
        assert_eq!(actual_cost, expected_cost);
        assert_eq!(
            &suffix_costs[DP_AHEAD..DP_AHEAD + block_length],
            &expected[..]
        );
    }

    #[test]
    fn path_items_reuse_expired_suffix_costs() {
        let len = DP_AHEAD - 1;
        let mut work = alloc::vec![0; 2 * len + 4 + DP_AHEAD + COST_VECTOR_PADDING];
        let slots = crate::matchfinder::boxed_array::<_, OFFSET_SLOT_FULL_SIZE>(0);
        let mut costs = DeflateCosts::default();
        costs.literal.fill(32);
        costs.length.fill(2000);
        costs.length[len] = 6;
        costs.offset_slot.fill(16);

        for size in [2 * len + 4, 16, len + 1] {
            let mut cache = alloc::vec::Vec::with_capacity(size * 2);
            for _ in 0..size {
                cache.push(LzMatch {
                    length: len as u16,
                    offset: 1,
                });
                cache.push(LzMatch {
                    length: 1,
                    offset: u16::from(b'a'),
                });
            }

            let cost = packed_min_cost_path(&mut work, size, &costs, &slots, &cache);
            let matches = size / len;
            let literals = size % len;
            assert_eq!(cost, (matches * 22 + literals * 32) as u32);

            let items = &work[DP_AHEAD..DP_AHEAD + size];
            let literal = (u32::from(b'a') << OPTIMUM_OFFSET_SHIFT) | 1;
            assert!(items[..literals].iter().all(|&item| item == literal));
            for start in (literals..size).step_by(len) {
                assert_eq!(items[start], (1 << OPTIMUM_OFFSET_SHIFT) | len as u32);
            }
        }
    }
}
