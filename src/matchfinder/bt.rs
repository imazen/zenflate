//! Binary Trees (bt) matchfinder for near-optimal compression.
//!
//! Ported from libdeflate's `bt_matchfinder.h`.
//!
//! Uses a hash table of binary trees where each bucket contains sequences
//! whose first 4 bytes share the same hash code. Each tree is sorted
//! lexicographically: left children are lesser, right children are greater.
//!
//! At each byte position, a new node is created, the tree is traversed to
//! find matches and re-rooted at the new node. Compared to hash chains,
//! the binary tree finds more matches per step (ideally log(n) vs n)
//! but requires nearly twice as much memory.

#[cfg(not(feature = "std"))]
use alloc::boxed::Box;

use super::lz_extend;
use super::{
    MATCHFINDER_INITVAL, MATCHFINDER_WINDOW_SIZE, boxed_array, lz_hash, matchfinder_init,
    matchfinder_rebase,
};

/// Hash order for length 3 matches.
const BT_MATCHFINDER_HASH3_ORDER: u32 = 16;

/// Number of ways per hash3 bucket.
const BT_MATCHFINDER_HASH3_WAYS: usize = 2;

/// Hash order for length 4+ matches (binary tree roots).
const BT_MATCHFINDER_HASH4_ORDER: u32 = 16;

/// Number of hash3 buckets.
const BT_HASH3_SIZE: usize = 1 << BT_MATCHFINDER_HASH3_ORDER;

/// Number of hash4 buckets.
const BT_HASH4_SIZE: usize = 1 << BT_MATCHFINDER_HASH4_ORDER;

/// Minimum bytes remaining required for get_matches() / skip_byte().
pub(crate) const BT_MATCHFINDER_REQUIRED_NBYTES: u32 = 5;

/// Window mask for child table indexing.
const WINDOW_SIZE: usize = MATCHFINDER_WINDOW_SIZE as usize;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
// Round the lookahead to a power of two for bounded byte indexes.
const INPUT_LOOKAHEAD: usize = 512;
const _: () = assert!((crate::constants::DEFLATE_MAX_MATCH_LEN as usize) < INPUT_LOOKAHEAD);
const INPUT_WINDOW_SIZE: usize = 2 * WINDOW_SIZE + INPUT_LOOKAHEAD;

// Fixed-size boxed arrays: with masked indices the lookups need no bounds
// checks.
type BtHash3Tab = Box<[[i16; BT_MATCHFINDER_HASH3_WAYS]; BT_HASH3_SIZE]>;
type BtHash4Tab = Box<[i16; BT_HASH4_SIZE]>;
type BtChildTab = Box<[i16; 2 * MATCHFINDER_WINDOW_SIZE as usize]>;

/// A boxed array of `N` entries, all `MATCHFINDER_INITVAL`, built on the heap.
fn boxed_table<const N: usize>() -> Box<[i16; N]> {
    let v: Box<[i16]> = alloc::vec![MATCHFINDER_INITVAL; N].into_boxed_slice();
    match v.try_into() {
        Ok(b) => b,
        Err(_) => unreachable!("length is N"),
    }
}

/// A match found by the bt_matchfinder.
#[derive(Clone, Copy, Default)]
pub(crate) struct LzMatch {
    /// Number of bytes matched.
    pub length: u16,
    /// Offset back from the current position.
    pub offset: u16,
}

/// Binary tree matchfinder for near-optimal compression (levels 10-12).
///
/// Tables are fixed-size boxed arrays (one heap allocation each), so masked
/// indices need no bounds checks.
///
#[derive(Clone)]
pub(crate) struct BtMatchfinder {
    /// Hash table for length 3 matches (2-way). Each bucket holds the two latest positions.
    hash3_tab: BtHash3Tab,
    /// Hash table containing roots of binary trees for length 4+ matches.
    hash4_tab: BtHash4Tab,
    /// Child node references: left child at [2*(pos & WINDOW_MASK)],
    /// right child at [2*(pos & WINDOW_MASK) + 1].
    child_tab: BtChildTab,
    /// The preceding window and the current window, followed by lookahead.
    input_window: Box<[u8; INPUT_WINDOW_SIZE]>,
    /// Prefix and 4-byte hash bucket preloaded for the next position.
    next_word: u32,
    next_hash4: usize,
    next_root: i16,
}

impl BtMatchfinder {
    pub fn new() -> Self {
        Self {
            hash3_tab: boxed_array([MATCHFINDER_INITVAL; BT_MATCHFINDER_HASH3_WAYS]),
            hash4_tab: boxed_table(),
            child_tab: boxed_table(),
            input_window: boxed_array(0),
            next_word: 0,
            next_hash4: 0,
            next_root: MATCHFINDER_INITVAL,
        }
    }

    /// Initialize (reset) the matchfinder for a new input buffer.
    /// Only hash tables are reset; child_tab entries are written before read.
    pub fn init(&mut self, input: &[u8]) {
        self.copy_window(input, 0);
        matchfinder_init(self.hash3_tab.as_flattened_mut());
        matchfinder_init(&mut self.hash4_tab[..]);
        // The first position of a new input uses the zero hash.
        self.next_word = 0;
        self.next_hash4 = 0;
        self.next_root = MATCHFINDER_INITVAL;
    }

    /// Slide the window by MATCHFINDER_WINDOW_SIZE.
    /// Rebase the match positions and copy the bytes for the new window.
    pub fn slide_window(&mut self, input: &[u8], base: usize) {
        self.copy_window(input, base);
        matchfinder_rebase(self.hash3_tab.as_flattened_mut());
        matchfinder_rebase(&mut self.hash4_tab[..]);
        matchfinder_rebase(&mut self.child_tab[..]);
        // The cached root represents an entry in the rebased hash table.
        self.next_root = self.next_root.saturating_add(i16::MIN);
    }

    fn copy_window(&mut self, input: &[u8], base: usize) {
        let start = base.saturating_sub(WINDOW_SIZE);
        let window_start = WINDOW_SIZE.saturating_sub(base);
        let len = (input.len() - start).min(INPUT_WINDOW_SIZE - window_start);
        // The caller bounds match lengths and hash lookahead by the real
        // input end. The unused space before and after this copy is unread.
        self.input_window[window_start..window_start + len]
            .copy_from_slice(&input[start..start + len]);
    }

    #[inline(always)]
    fn input_index(pos: i32) -> usize {
        // Negative positions refer to bytes in the preceding window.
        (pos as u16).wrapping_add(WINDOW_SIZE as u16) as usize
    }

    #[inline(always)]
    fn left_child_idx(node: i32) -> usize {
        2 * (node as usize & WINDOW_MASK)
    }

    #[inline(always)]
    fn right_child_idx(node: i32) -> usize {
        2 * (node as usize & WINDOW_MASK) + 1
    }

    /// Get matches at the current position.
    ///
    /// `cur_pos` is the position relative to the window base.
    /// `max_len` must be >= BT_MATCHFINDER_REQUIRED_NBYTES.
    /// `nice_len` is the "nice" length: stop if we find a match this long.
    ///
    /// Returns the number of matches written to `matches`.
    /// Matches are sorted by strictly increasing length.
    #[inline(always)]
    pub fn get_matches(
        &mut self,
        cur_pos: i32,
        max_len: u32,
        nice_len: u32,
        max_search_depth: u32,
        matches: &mut [LzMatch],
    ) -> usize {
        self.advance_one_byte::<true>(cur_pos, max_len, nice_len, max_search_depth, matches)
    }

    /// Skip one byte: maintain the tree structure without recording matches.
    #[inline(always)]
    pub fn skip_byte(&mut self, cur_pos: i32, nice_len: u32, max_search_depth: u32) {
        self.advance_one_byte::<false>(
            cur_pos,
            nice_len, // max_len = nice_len for skip (matches C behavior)
            nice_len,
            max_search_depth,
            &mut [],
        );
    }

    /// Core method: advance one byte, optionally recording matches.
    ///
    /// When RECORD_MATCHES=true, finds all matches and writes them to `matches`.
    /// When RECORD_MATCHES=false, only maintains tree structure (skip).
    #[inline(always)]
    fn advance_one_byte<const RECORD_MATCHES: bool>(
        &mut self,
        cur_pos: i32,
        max_len: u32,
        nice_len: u32,
        max_search_depth: u32,
        matches: &mut [LzMatch],
    ) -> usize {
        use crate::fast_bytes::load_u32_le;

        let input = self.input_window.as_ref();
        let in_next = Self::input_index(cur_pos);
        let max_len = max_len.min(crate::constants::DEFLATE_MAX_MATCH_LEN);
        let mut depth_remaining = max_search_depth;
        let cutoff = cur_pos - MATCHFINDER_WINDOW_SIZE as i32;
        let mut match_count = 0usize;
        let mut best_len = 3u32;

        let seq3 = self.next_word & 0xFFFFFF;
        let hash3 = lz_hash(seq3, BT_MATCHFINDER_HASH3_ORDER) as usize;
        let bucket = &mut self.hash3_tab[hash3];
        let [near, far] = *bucket;
        *bucket = [cur_pos as i16, near];
        let mut cur_node = i32::from(self.next_root);
        // Insert before reading the next root because adjacent prefixes
        // can hash to the same bucket.
        self.hash4_tab[self.next_hash4] = cur_pos as i16;

        let next_word = load_u32_le(input, in_next + 1);
        let next_hash4 = lz_hash(next_word, BT_MATCHFINDER_HASH4_ORDER) as usize;
        self.next_word = next_word;
        self.next_hash4 = next_hash4;
        self.next_root = self.hash4_tab[next_hash4];

        let cur_node_0 = i32::from(near);
        let cur_node_1 = i32::from(far);

        if RECORD_MATCHES && cur_node_0 > cutoff {
            let match0_pos = Self::input_index(cur_node_0);
            if seq3 == load_u32_le(input, match0_pos) & 0xFFFFFF {
                matches[match_count] = LzMatch {
                    length: 3,
                    offset: (in_next - match0_pos) as u16,
                };
                match_count += 1;
            } else if cur_node_1 > cutoff {
                let match1_pos = Self::input_index(cur_node_1);
                if seq3 == load_u32_le(input, match1_pos) & 0xFFFFFF {
                    matches[match_count] = LzMatch {
                        length: 3,
                        offset: (in_next - match1_pos) as u16,
                    };
                    match_count += 1;
                }
            }
        }

        let mut pending_lt_idx = Self::left_child_idx(cur_pos);
        let mut pending_gt_idx = Self::right_child_idx(cur_pos);

        if cur_node <= cutoff {
            self.child_tab[pending_lt_idx] = MATCHFINDER_INITVAL;
            self.child_tab[pending_gt_idx] = MATCHFINDER_INITVAL;
            return match_count;
        }

        let mut best_lt_len = 0u32;
        let mut best_gt_len = 0u32;
        let mut len = 0u32;

        // A 16-bit position leaves room for the fixed lookahead view.
        let cur = input[in_next..].first_chunk::<INPUT_LOOKAHEAD>().unwrap();
        loop {
            let match_pos = Self::input_index(cur_node);
            let cand = input[match_pos..].first_chunk::<INPUT_LOOKAHEAD>().unwrap();

            if cand[len as usize & (INPUT_LOOKAHEAD - 1)]
                == cur[len as usize & (INPUT_LOOKAHEAD - 1)]
            {
                len = extend_match(cur, cand, len + 1, max_len);
                if !RECORD_MATCHES || len > best_len {
                    if RECORD_MATCHES {
                        best_len = len;
                        matches[match_count] = LzMatch {
                            length: len as u16,
                            offset: (in_next - match_pos) as u16,
                        };
                        match_count += 1;
                    }
                    if len >= nice_len {
                        self.child_tab[pending_lt_idx] =
                            self.child_tab[Self::left_child_idx(cur_node)];
                        self.child_tab[pending_gt_idx] =
                            self.child_tab[Self::right_child_idx(cur_node)];
                        return match_count;
                    }
                }
            }

            if cand[len as usize & (INPUT_LOOKAHEAD - 1)]
                < cur[len as usize & (INPUT_LOOKAHEAD - 1)]
            {
                self.child_tab[pending_lt_idx] = cur_node as i16;
                pending_lt_idx = Self::right_child_idx(cur_node);
                cur_node = self.child_tab[pending_lt_idx] as i32;
                best_lt_len = len;
                if best_gt_len < len {
                    len = best_gt_len;
                }
            } else {
                self.child_tab[pending_gt_idx] = cur_node as i16;
                pending_gt_idx = Self::left_child_idx(cur_node);
                cur_node = self.child_tab[pending_gt_idx] as i32;
                best_gt_len = len;
                if best_lt_len < len {
                    len = best_lt_len;
                }
            }

            depth_remaining -= 1;
            if cur_node <= cutoff || depth_remaining == 0 {
                self.child_tab[pending_lt_idx] = MATCHFINDER_INITVAL;
                self.child_tab[pending_gt_idx] = MATCHFINDER_INITVAL;
                return match_count;
            }
        }
    }
}

/// Extend the known-equal prefix. The initial four words share one range
/// check so short matches exit without stepping through the extension loop.
#[inline(always)]
fn extend_match(cur: &[u8], cand: &[u8], start_len: u32, max_len: u32) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if start_len + 32 <= max_len {
        use crate::fast_bytes::load_u64_le;

        let start = start_len as usize;
        let cur_prefix = &cur[start..start + 32];
        let cand_prefix = &cand[start..start + 32];
        for offset in [0, 8, 16, 24] {
            let xor = load_u64_le(cur_prefix, offset) ^ load_u64_le(cand_prefix, offset);
            if xor != 0 {
                return start_len + offset as u32 + (xor.trailing_zeros() >> 3);
            }
        }
        return lz_extend(cur, cand, start_len + 32, max_len);
    }

    lz_extend(cur, cand, start_len, max_len)
}
