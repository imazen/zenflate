//! Hash Table (ht) matchfinder for the fastest compression level.
//!
//! Ported from libdeflate's `ht_matchfinder.h`.
//!
//! Stores hash chains inline in the hash table (2 entries per bucket).
//! Optimized for speed over compression ratio. Does not support length-3 matches.

use super::{
    MATCHFINDER_WINDOW_SIZE, boxed_array, lz_extend, lz_hash, matchfinder_init, matchfinder_rebase,
};

/// Hash table order (log2 of number of buckets).
const HT_MATCHFINDER_HASH_ORDER: u32 = 15;

/// Number of entries per hash bucket.
const HT_MATCHFINDER_BUCKET_SIZE: usize = 2;

/// Minimum match length for the ht_matchfinder.
#[allow(dead_code)]
pub(crate) const HT_MATCHFINDER_MIN_MATCH_LEN: u32 = 4;

/// Minimum value of max_len for longest_match().
pub(crate) const HT_MATCHFINDER_REQUIRED_NBYTES: u32 = 5;

/// Number of buckets in the hash table.
const HT_NUM_BUCKETS: usize = 1 << HT_MATCHFINDER_HASH_ORDER;

/// Hash Table matchfinder: 32K buckets × 2 entries (i16 positions).
#[derive(Clone)]
pub(crate) struct HtMatchfinder {
    hash_tab: alloc::boxed::Box<[[i16; HT_MATCHFINDER_BUCKET_SIZE]; HT_NUM_BUCKETS]>,
}

impl HtMatchfinder {
    /// Create and initialize a new HtMatchfinder.
    pub fn new() -> Self {
        Self {
            hash_tab: boxed_array([super::MATCHFINDER_INITVAL; HT_MATCHFINDER_BUCKET_SIZE]),
        }
    }

    /// Initialize a single-window table with zero as the missing-position marker.
    pub(crate) fn new_short() -> Self {
        Self {
            hash_tab: boxed_array([0; 2]),
        }
    }

    /// Clear the table before reusing it with one-based positions.
    pub(crate) fn init_short(&mut self) {
        self.hash_tab.fill([0; 2]);
    }

    /// Initialize (reset) the matchfinder.
    pub fn init(&mut self) {
        matchfinder_init(self.hash_tab.as_flattened_mut());
    }

    /// Slide the window by MATCHFINDER_WINDOW_SIZE.
    fn slide_window(&mut self) {
        matchfinder_rebase(self.hash_tab.as_flattened_mut());
    }

    /// Find the longest match at position `in_next` within the input buffer.
    ///
    /// `in_base_offset` is the current base offset into the input (adjusted after window slides).
    /// `in_next` is the absolute position in the input we're matching at.
    /// `max_len` must be at least HT_MATCHFINDER_REQUIRED_NBYTES and must fit
    /// in the input starting at `in_next`.
    /// `nice_len` is the "nice" length — stop searching if we find a match this long.
    /// `next_hash` is the precomputed hash for the next position (updated on return).
    ///
    /// Returns `(best_len, offset)` where `best_len` is 0 if no match found,
    /// and `offset` is the match offset (distance back).
    #[inline(always)]
    pub fn longest_match<const SHORT: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        max_len: u32,
        nice_len: u32,
        next_hash: &mut u32,
    ) -> (u32, u32) {
        use crate::fast_bytes::load_u32_le;

        debug_assert!(max_len >= HT_MATCHFINDER_REQUIRED_NBYTES);
        debug_assert!(max_len as usize <= input.len() - in_next);

        let mut cur_pos = (in_next - *in_base_offset) as i32;

        // Slide window if we've reached the boundary
        if !SHORT && cur_pos as u32 >= MATCHFINDER_WINDOW_SIZE {
            self.slide_window();
            *in_base_offset += MATCHFINDER_WINDOW_SIZE as usize;
            cur_pos -= MATCHFINDER_WINDOW_SIZE as i32;
        }

        let in_base = *in_base_offset;
        // A one-window search stores position + 1. It never rebases, and
        // the required lookahead keeps stored positions within positive i16.
        let cutoff = if SHORT {
            0
        } else {
            cur_pos - MATCHFINDER_WINDOW_SIZE as i32
        };
        let local_base = if SHORT { -1 } else { in_base as isize };

        let hash = *next_hash as usize & (HT_NUM_BUCKETS - 1);

        // The required lookahead covers the next four-byte hash word.
        *next_hash = lz_hash(load_u32_le(input, in_next + 1), HT_MATCHFINDER_HASH_ORDER);

        // Load 4 bytes at current position for quick comparison
        let seq = load_u32_le(input, in_next);

        // BUCKET_SIZE == 2 hand-unrolled path (matches C code)
        let cur_node = self.hash_tab[hash][0] as i32;
        self.hash_tab[hash][0] = (cur_pos + i32::from(SHORT)) as i16;

        if cur_node <= cutoff {
            return (0, 0);
        }

        let match_pos = (local_base + cur_node as isize) as usize;
        let matchptr_seq = load_u32_le(input, match_pos);

        let to_insert = cur_node as i16;
        let cur_node2 = self.hash_tab[hash][1] as i32;
        self.hash_tab[hash][1] = to_insert;

        let mut best_len = 0u32;
        let mut best_offset = 0u32;

        if matchptr_seq == seq {
            best_len = lz_extend(&input[in_next..], &input[match_pos..], 4, max_len);
            best_offset = (in_next - match_pos) as u32;

            if cur_node2 <= cutoff || best_len >= nice_len {
                return (best_len, best_offset);
            }

            let match_pos2 = (local_base + cur_node2 as isize) as usize;
            let matchptr2_seq = load_u32_le(input, match_pos2);

            // Check second entry: must match first 4 bytes AND the bytes at best_len-3
            if matchptr2_seq == seq && best_len >= 4 {
                let tail_off = (best_len - 3) as usize;
                let s_tail = load_u32_le(input, in_next + tail_off);
                let m_tail = load_u32_le(input, match_pos2 + tail_off);
                if s_tail == m_tail {
                    let len2 = lz_extend(&input[in_next..], &input[match_pos2..], 4, max_len);
                    if len2 > best_len {
                        best_len = len2;
                        best_offset = (in_next - match_pos2) as u32;
                    }
                }
            }
        } else {
            if cur_node2 <= cutoff {
                return (0, 0);
            }
            let match_pos2 = (local_base + cur_node2 as isize) as usize;
            let matchptr2_seq = load_u32_le(input, match_pos2);
            if matchptr2_seq == seq {
                best_len = lz_extend(&input[in_next..], &input[match_pos2..], 4, max_len);
                best_offset = (in_next - match_pos2) as u32;
            }
        }

        (best_len, best_offset)
    }

    /// Skip `count` bytes in the matchfinder (update hash table without finding matches).
    #[inline(always)]
    pub fn skip_bytes<const SHORT: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        count: u32,
        next_hash: &mut u32,
    ) {
        if count == 0 {
            return;
        }

        let in_end = input.len();
        if (count + HT_MATCHFINDER_REQUIRED_NBYTES) as usize > in_end - in_next {
            return;
        }

        let mut cur_pos = (in_next - *in_base_offset) as i32;

        if !SHORT && (cur_pos + count as i32 - 1) >= MATCHFINDER_WINDOW_SIZE as i32 {
            self.slide_window();
            *in_base_offset += MATCHFINDER_WINDOW_SIZE as usize;
            cur_pos -= MATCHFINDER_WINDOW_SIZE as i32;
        }

        let mut hash = *next_hash as usize & (HT_NUM_BUCKETS - 1);
        let words = &input[in_next + 1..in_next + count as usize + 4];
        for word in words.windows(4) {
            let bucket = &mut self.hash_tab[hash];
            *bucket = [(cur_pos + i32::from(SHORT)) as i16, bucket[0]];
            cur_pos += 1;
            hash = lz_hash(
                u32::from_le_bytes(word.try_into().unwrap()),
                HT_MATCHFINDER_HASH_ORDER,
            ) as usize;
        }

        *next_hash = hash as u32;
    }
}
