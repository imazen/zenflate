//! Hash Chains (hc) matchfinder for greedy, lazy, and lazy2 compression.
//!
//! Ported from libdeflate's `hc_matchfinder.h`.
//!
//! Uses a separate hash table for length-3 matches (`hash3_tab`, 32K entries)
//! and a hash table of linked lists for length-4+ matches (`hash4_tab`, 64K entries).
//! The chain has one slot per window position. Deep searches use four earlier
//! positions per slot to reduce dependent loads during traversal.

use super::{
    MATCHFINDER_WINDOW_SIZE, boxed_array, lz_extend, lz_hash, matchfinder_init, matchfinder_rebase,
};

/// Hash order for length 3 matches.
const HC_MATCHFINDER_HASH3_ORDER: u32 = 15;

/// Hash order for length 4+ matches.
pub(crate) const HC_MATCHFINDER_HASH4_ORDER: u32 = 16;

/// Try one 16-byte load after the four-byte prefix has matched.
#[inline(always)]
fn extend_first_chain_match(current: &[u8], candidate: &[u8], max_len: u32) -> u32 {
    let from = if max_len >= 20 {
        let source = u128::from_le_bytes(current[4..20].try_into().unwrap());
        let previous = u128::from_le_bytes(candidate[4..20].try_into().unwrap());
        let difference = source ^ previous;
        if difference != 0 {
            return 4 + difference.trailing_zeros() / 8;
        }
        20
    } else {
        4
    };
    lz_extend(current, candidate, from, max_len)
}

/// Number of entries in hash3_tab.
const HC_HASH3_SIZE: usize = 1 << HC_MATCHFINDER_HASH3_ORDER;

/// Number of entries in hash4_tab.
const HC_HASH4_SIZE: usize = 1 << HC_MATCHFINDER_HASH4_ORDER;

// Keep hash heads and chain links in a single allocation.
const HASH4_START: usize = HC_HASH3_SIZE;
const NEXT_START: usize = HASH4_START + HC_HASH4_SIZE;
const WINDOW_LEN: usize = MATCHFINDER_WINDOW_SIZE as usize;
const WINDOW_MASK: usize = WINDOW_LEN - 1;
const SINGLE_TABLE_LEN: usize = NEXT_START + WINDOW_LEN;
const PACKED_TABLE_LEN: usize = NEXT_START + 4 * WINDOW_LEN;

// Copy the packed predecessors as one word on Apple Silicon. The underlying
// signed slots keep the layout used by the saturating window rebase.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
mod link {
    pub(super) type Group = u64;

    #[inline(always)]
    pub(super) fn word(nodes: Group) -> u64 {
        nodes
    }

    #[inline(always)]
    pub(super) fn oldest(nodes: Group) -> i16 {
        (nodes >> 48) as i16
    }

    #[inline(always)]
    pub(super) fn load(entry: &[i16; 4]) -> u64 {
        let bytes = entry.map(i16::to_le_bytes);
        u64::from_le_bytes(bytes.as_flattened().try_into().unwrap())
    }

    #[inline(always)]
    pub(super) fn prepend(
        entries: &mut [[i16; 4]],
        pos: usize,
        previous_pos: usize,
        node: i16,
    ) -> Group {
        let previous = load(&entries[previous_pos]);
        let bytes = ((previous << 16) | u64::from(node as u16)).to_le_bytes();
        let (links, _) = bytes.as_chunks::<2>();
        entries[pos] = core::array::from_fn(|i| i16::from_le_bytes(links[i]));
        previous
    }
}

#[cfg(not(any(
    all(feature = "simd", target_arch = "x86_64", target_feature = "sse2"),
    all(target_arch = "aarch64", target_vendor = "apple")
)))]
mod link {
    pub(super) type Group = [i16; 4];

    #[inline(always)]
    pub(super) fn word(nodes: Group) -> u64 {
        let [a, b, c, d] = nodes.map(|node| u64::from(node as u16));
        a | b << 16 | c << 32 | d << 48
    }

    #[inline(always)]
    pub(super) fn oldest(nodes: Group) -> i16 {
        nodes[3]
    }

    #[inline(always)]
    pub(super) fn load(entry: &[i16; 4]) -> u64 {
        word(*entry)
    }

    #[inline(always)]
    pub(super) fn prepend(
        entries: &mut [[i16; 4]],
        pos: usize,
        previous_pos: usize,
        node: i16,
    ) -> Group {
        let previous = entries[previous_pos];
        entries[pos] = [node, previous[0], previous[1], previous[2]];
        previous
    }
}

// On x86-64, load and update the four signed positions as one word.
// The table layout still supports the saturating SIMD window rebase.
#[cfg(all(feature = "simd", target_arch = "x86_64", target_feature = "sse2"))]
mod link {
    use archmage::{SimdToken, X64V1Token};

    pub(super) type Group = u64;

    #[inline(always)]
    pub(super) fn word(nodes: Group) -> u64 {
        nodes
    }

    #[inline(always)]
    pub(super) fn oldest(nodes: Group) -> i16 {
        (nodes >> 48) as i16
    }

    #[archmage::attune]
    fn load_v1_t(_token: X64V1Token, entry: &[i16; 4]) -> u64 {
        use archmage::intrinsics::x86_64::{_mm_cvtsi128_si64, _mm_loadu_si64};
        _mm_cvtsi128_si64(_mm_loadu_si64(entry)) as u64
    }

    #[archmage::attune]
    fn store_v1_t(_token: X64V1Token, entry: &mut [i16; 4], value: u64) {
        use archmage::intrinsics::x86_64::{_mm_cvtsi64_si128, _mm_storeu_si64};
        _mm_storeu_si64(entry, _mm_cvtsi64_si128(value as i64));
    }

    #[inline(always)]
    fn scalar_word(entry: &[i16; 4]) -> u64 {
        let [a, b, c, d] = entry.map(|node| u64::from(node as u16));
        a | b << 16 | c << 32 | d << 48
    }

    #[inline(always)]
    pub(super) fn load(entry: &[i16; 4]) -> u64 {
        match X64V1Token::summon() {
            Some(token) => load_v1_t(token, entry),
            None => scalar_word(entry),
        }
    }

    #[inline(always)]
    pub(super) fn prepend(
        entries: &mut [[i16; 4]],
        pos: usize,
        previous_pos: usize,
        node: i16,
    ) -> Group {
        if let Some(token) = X64V1Token::summon() {
            let previous = load_v1_t(token, &entries[previous_pos]);
            store_v1_t(
                token,
                &mut entries[pos],
                (previous << 16) | u64::from(node as u16),
            );
            previous
        } else {
            let previous = entries[previous_pos];
            entries[pos] = [node, previous[0], previous[1], previous[2]];
            scalar_word(&previous)
        }
    }
}

#[derive(Default)]
pub(crate) struct Chain {
    nodes: u64,
    next: u64,
    remaining: usize,
}

impl Chain {
    #[inline(always)]
    fn start(&mut self, links: &[[i16; 4]], nodes: link::Group) {
        self.nodes = link::word(nodes);
        // Load the next group through this group's oldest position while
        // match comparisons consume the current group from registers.
        self.next = Self::load(links, link::oldest(nodes));
        self.remaining = 4;
    }

    #[inline(always)]
    fn load(links: &[[i16; 4]], node: i16) -> u64 {
        link::load(&links[node as usize & WINDOW_MASK])
    }

    #[inline(always)]
    fn advance(&mut self, links: &[[i16; 4]]) -> i32 {
        let node = self.nodes as i16;
        self.remaining -= 1;
        if self.remaining == 0 {
            self.nodes = self.next;
            self.next = Self::load(links, (self.nodes >> 48) as i16);
            self.remaining = 4;
        } else {
            self.nodes >>= 16;
        }
        i32::from(node)
    }
}

#[derive(Clone)]
pub(crate) enum HcMatchfinder {
    Single(HcTable<SINGLE_TABLE_LEN>),
    Packed(HcTable<PACKED_TABLE_LEN>),
}

impl HcMatchfinder {
    pub(crate) fn new(packed: bool) -> Self {
        if packed {
            Self::Packed(HcTable::new())
        } else {
            Self::Single(HcTable::new())
        }
    }
}

/// Hash-chains matchfinder for the chosen chain width.
#[derive(Clone)]
// A fixed-window table stores zero-based positions and never rebases.
pub(crate) struct HcTable<const TABLE_LEN: usize, const FIXED_WINDOW: bool = false> {
    tables: alloc::boxed::Box<[i16; TABLE_LEN]>,
}

impl<const TABLE_LEN: usize> HcTable<TABLE_LEN> {
    fn new() -> Self {
        Self {
            tables: boxed_array(super::MATCHFINDER_INITVAL),
        }
    }
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
impl HcTable<SINGLE_TABLE_LEN> {
    /// Construct storage with the one-based parser's empty hash heads.
    pub(crate) fn new_short() -> Self {
        Self {
            tables: boxed_array(0),
        }
    }
}

#[cfg(target_arch = "x86_64")]
impl HcTable<PACKED_TABLE_LEN> {
    /// Construct packed storage before its parser initializes the hash heads.
    pub(crate) fn new_packed_zeroed() -> Self {
        Self {
            tables: boxed_array(0),
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
impl HcTable<SINGLE_TABLE_LEN> {
    /// Borrow disjoint slices. `needs_reset` may be false for a fresh short table.
    #[inline]
    pub(crate) fn sections<const SHORT: bool>(
        &mut self,
        needs_reset: bool,
    ) -> HcSections<'_, SHORT> {
        let (hash3, rest) = self
            .tables
            .split_first_chunk_mut::<HC_HASH3_SIZE>()
            .unwrap();
        let (hash4, links) = rest.split_first_chunk_mut::<HC_HASH4_SIZE>().unwrap();
        HcSections {
            hash3,
            hash4,
            links: links.try_into().unwrap(),
            needs_reset,
        }
    }
}

/// Single-window storage with zero as the missing link and one-based positions.
///
/// The matcher writes each reachable link before reading it, including after
/// switching back to the rebased representation on a later compression.
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
pub(crate) struct HcShort<
    'a,
    const TABLE_LEN: usize,
    const SCAN_TAIL: bool,
    const LINK_COUNT: usize,
> {
    tables: &'a mut [i16; TABLE_LEN],
    needs_reset: bool,
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
impl<const TABLE_LEN: usize> HcTable<TABLE_LEN> {
    /// `needs_reset` is false only for a fresh zeroed table.
    pub(crate) fn short<const SCAN_TAIL: bool, const LINK_COUNT: usize>(
        &mut self,
        needs_reset: bool,
    ) -> HcShort<'_, TABLE_LEN, SCAN_TAIL, LINK_COUNT> {
        HcShort {
            tables: &mut self.tables,
            needs_reset,
        }
    }
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
impl<const TABLE_LEN: usize, const SCAN_TAIL: bool, const LINK_COUNT: usize>
    HcShort<'_, TABLE_LEN, SCAN_TAIL, LINK_COUNT>
{
    // A packed table fits up to four links per position in a full window.
    // The single table fits two links for half a window or four for a quarter.
    const LINK_MASK: usize = if TABLE_LEN - NEXT_START >= LINK_COUNT * WINDOW_LEN {
        WINDOW_MASK
    } else {
        WINDOW_LEN / LINK_COUNT - 1
    };
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_vendor = "apple")
))]
impl<const TABLE_LEN: usize, const SCAN_TAIL: bool, const LINK_COUNT: usize> HcStorage
    for HcShort<'_, TABLE_LEN, SCAN_TAIL, LINK_COUNT>
{
    const ONE_BASED: bool = true;
    const FIXED_WINDOW: bool = cfg!(target_arch = "aarch64");
    const SCAN_TAIL: bool = SCAN_TAIL;
    const SHORT_LINK_COUNT: usize = LINK_COUNT;

    #[inline(always)]
    fn init(&mut self) {
        if self.needs_reset {
            self.tables[..NEXT_START].fill(0);
        }
        if LINK_COUNT > 1 {
            // Slot zero serves as the empty predecessor. Positions that
            // could wrap to this slot are too late to enter the hash chain.
            self.tables[NEXT_START..NEXT_START + LINK_COUNT].fill(0);
        }
        self.needs_reset = true;
    }

    #[inline(always)]
    fn slide_window<const PACKED: bool>(&mut self) {
        unreachable!("a single window cannot slide");
    }

    #[inline(always)]
    fn head3(&self, hash: usize) -> i16 {
        self.tables[hash]
    }

    #[inline(always)]
    fn head4(&self, hash: usize) -> i16 {
        self.tables[HASH4_START + hash]
    }

    #[inline(always)]
    fn head3_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.tables[hash]
    }

    #[inline(always)]
    fn head4_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.tables[HASH4_START + hash]
    }

    #[inline(always)]
    fn packed_links(&self) -> &[[i16; 4]] {
        self.tables[NEXT_START..].as_chunks().0
    }

    #[inline(always)]
    fn links_mut(&mut self) -> &mut [i16] {
        &mut self.tables[NEXT_START..]
    }

    #[inline(always)]
    fn single_link(&self, index: usize) -> i16 {
        if LINK_COUNT > 1 {
            self.tables[NEXT_START + LINK_COUNT * (index & Self::LINK_MASK)]
        } else {
            self.tables[NEXT_START + index]
        }
    }

    #[inline(always)]
    fn short_link_word(&self, index: usize) -> u64 {
        if LINK_COUNT == 4 {
            let entries = self.tables[NEXT_START..].as_chunks::<4>().0;
            let [a, b, c, d] = entries[index & Self::LINK_MASK].map(|node| u64::from(node as u16));
            a | b << 16 | c << 32 | d << 48
        } else {
            let [next, after_next] =
                self.tables[NEXT_START..].as_chunks::<2>().0[index & Self::LINK_MASK];
            u64::from(next as u16) | (u64::from(after_next as u16) << 16)
        }
    }

    #[inline(always)]
    fn write_single_link(&mut self, index: usize, root: i16) {
        if LINK_COUNT == 4 {
            let links = self.tables[NEXT_START..].as_chunks_mut::<4>().0;
            let [a, b, c, _] = links[Self::read_pos(root) as usize & Self::LINK_MASK];
            links[index & Self::LINK_MASK] = [root, a, b, c];
        } else if LINK_COUNT == 2 {
            let older = self.single_link(Self::read_pos(root) as usize);
            let links = self.tables[NEXT_START..].as_chunks_mut::<2>().0;
            links[index & Self::LINK_MASK] = [root, older];
        } else {
            self.tables[NEXT_START + index] = root;
        }
    }

    #[inline(always)]
    fn single_link_mut(&mut self, index: usize) -> &mut i16 {
        &mut self.tables[NEXT_START + index]
    }
}

#[cfg(target_arch = "x86_64")]
impl<const TABLE_LEN: usize, const FIXED_WINDOW: bool> HcTable<TABLE_LEN, FIXED_WINDOW> {
    /// Reuse the allocation for a search bounded by one DEFLATE window.
    /// The parser resets the hash heads before using the view.
    pub(crate) fn with_fixed_window<const FIXED: bool>(self) -> HcTable<TABLE_LEN, FIXED> {
        HcTable {
            tables: self.tables,
        }
    }
}

impl<const TABLE_LEN: usize, const FIXED_WINDOW: bool> HcStorage
    for HcTable<TABLE_LEN, FIXED_WINDOW>
{
    const FIXED_WINDOW: bool = FIXED_WINDOW;
    #[inline(always)]
    fn init(&mut self) {
        matchfinder_init(&mut self.tables[..NEXT_START]);
    }

    #[inline(always)]
    fn slide_window<const PACKED: bool>(&mut self) {
        if PACKED {
            matchfinder_rebase(&mut self.tables[..]);
        } else {
            matchfinder_rebase(&mut self.tables[..SINGLE_TABLE_LEN]);
        }
    }

    #[inline(always)]
    fn head3(&self, hash: usize) -> i16 {
        self.tables[hash]
    }

    #[inline(always)]
    fn head4(&self, hash: usize) -> i16 {
        self.tables[HASH4_START + hash]
    }

    #[inline(always)]
    fn head3_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.tables[hash]
    }

    #[inline(always)]
    fn head4_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.tables[HASH4_START + hash]
    }

    #[inline(always)]
    fn packed_links(&self) -> &[[i16; 4]] {
        self.tables[NEXT_START..].as_chunks().0
    }

    #[inline(always)]
    fn links_mut(&mut self) -> &mut [i16] {
        &mut self.tables[NEXT_START..]
    }

    #[inline(always)]
    fn single_link(&self, index: usize) -> i16 {
        self.tables[NEXT_START + index]
    }

    #[inline(always)]
    fn single_link_mut(&mut self, index: usize) -> &mut i16 {
        &mut self.tables[NEXT_START + index]
    }
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(crate) struct HcSections<'a, const SHORT: bool> {
    hash3: &'a mut [i16; HC_HASH3_SIZE],
    hash4: &'a mut [i16; HC_HASH4_SIZE],
    links: &'a mut [i16; WINDOW_LEN],
    needs_reset: bool,
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
impl<const SHORT: bool> HcStorage for HcSections<'_, SHORT> {
    const ONE_BASED: bool = SHORT;

    #[inline(always)]
    fn init(&mut self) {
        if SHORT {
            if self.needs_reset {
                self.hash3.fill(0);
                self.hash4.fill(0);
            }
            self.needs_reset = true;
        } else {
            matchfinder_init(&mut self.hash3[..]);
            matchfinder_init(&mut self.hash4[..]);
        }
    }

    #[inline(always)]
    fn slide_window<const PACKED: bool>(&mut self) {
        if SHORT {
            unreachable!("a single window cannot slide");
        }
        matchfinder_rebase(&mut self.hash3[..]);
        matchfinder_rebase(&mut self.hash4[..]);
        matchfinder_rebase(&mut self.links[..]);
    }

    #[inline(always)]
    fn head3(&self, hash: usize) -> i16 {
        self.hash3[hash]
    }

    #[inline(always)]
    fn head4(&self, hash: usize) -> i16 {
        self.hash4[hash]
    }

    #[inline(always)]
    fn head3_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.hash3[hash]
    }

    #[inline(always)]
    fn head4_mut(&mut self, hash: usize) -> &mut i16 {
        &mut self.hash4[hash]
    }

    #[inline(always)]
    fn packed_links(&self) -> &[[i16; 4]] {
        unreachable!("short searches use single links")
    }

    #[inline(always)]
    fn links_mut(&mut self) -> &mut [i16] {
        &mut self.links[..]
    }

    #[inline(always)]
    fn single_link(&self, index: usize) -> i16 {
        self.links[index]
    }

    #[inline(always)]
    fn single_link_mut(&mut self, index: usize) -> &mut i16 {
        &mut self.links[index]
    }
}

pub(crate) trait HcStorage {
    const ONE_BASED: bool = false;
    const FIXED_WINDOW: bool = false;
    const SCAN_TAIL: bool = false;
    const SHORT_LINK_COUNT: usize = 1;

    #[inline(always)]
    fn short_link_word(&self, _index: usize) -> u64 {
        unreachable!("short link groups require one-window storage")
    }

    #[inline(always)]
    fn write_single_link(&mut self, index: usize, root: i16) {
        *self.single_link_mut(index) = root;
    }

    #[inline(always)]
    fn stored_pos(pos: u32) -> i16 {
        if Self::ONE_BASED {
            (pos + 1) as i16
        } else {
            pos as i16
        }
    }

    // The upper position fits in u16 even at the signed 32 KiB boundary.
    #[inline(always)]
    fn read_pos(pos: i16) -> i32 {
        if Self::ONE_BASED {
            i32::from(pos as u16)
        } else {
            i32::from(pos)
        }
    }

    #[inline(always)]
    fn absolute_pos(in_base: usize, pos: i32) -> usize {
        if Self::ONE_BASED {
            // The search rejected the zero sentinel before indexing input.
            (pos as usize).wrapping_sub(1)
        } else if Self::FIXED_WINDOW {
            pos as usize
        } else {
            (in_base as isize + pos as isize) as usize
        }
    }

    /// Reset the hash heads. Each reachable link is written before use.
    fn init(&mut self);
    fn slide_window<const PACKED: bool>(&mut self);
    fn head3(&self, hash: usize) -> i16;
    fn head4(&self, hash: usize) -> i16;
    fn head3_mut(&mut self, hash: usize) -> &mut i16;
    fn head4_mut(&mut self, hash: usize) -> &mut i16;

    fn packed_links(&self) -> &[[i16; 4]];
    fn links_mut(&mut self) -> &mut [i16];
    fn single_link(&self, index: usize) -> i16;
    fn single_link_mut(&mut self, index: usize) -> &mut i16;

    #[inline(always)]
    fn prepend_packed(&mut self, pos: u32, node: i16) -> link::Group {
        let links = self.links_mut().as_chunks_mut::<4>().0;
        // Slots can alias after an old head expires. Read before replacing it.
        link::prepend(
            links,
            pos as usize & WINDOW_MASK,
            node as usize & WINDOW_MASK,
            node,
        )
    }

    #[inline(always)]
    fn next_node<const PACKED: bool>(&self, node: i32, chain: &mut Chain) -> i32 {
        if PACKED {
            chain.advance(self.packed_links())
        } else {
            Self::read_pos(self.single_link(node as usize & WINDOW_MASK))
        }
    }

    /// Find the longest match longer than `best_len` bytes.
    ///
    /// `best_len` is the minimum length to beat (0 for greedy, or a previously
    /// found match length for lazy evaluation). Returns `(new_best_len, offset)`
    /// where `new_best_len` may equal `best_len` if no better match was found,
    /// and `offset` is the match distance (only valid if `new_best_len > 0`).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn longest_match<const PACKED: bool, const CACHE_TAIL: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        best_len: u32,
        max_len: u32,
        nice_len: u32,
        max_search_depth: u32,
        good_match: u32,
        next_hashes: &mut [u32; 2],
    ) -> (u32, u32) {
        use crate::fast_bytes::load_u32_le;

        let wide_first_probe = CACHE_TAIL && !PACKED && !Self::FIXED_WINDOW && !Self::ONE_BASED;
        let mut best_len = best_len;
        let mut best_offset = 0u32;
        let mut depth_remaining = max_search_depth;

        let mut cur_pos = if Self::FIXED_WINDOW {
            in_next as u32
        } else {
            (in_next - *in_base_offset) as u32
        };

        if !Self::FIXED_WINDOW && cur_pos >= MATCHFINDER_WINDOW_SIZE {
            self.slide_window::<PACKED>();
            *in_base_offset += MATCHFINDER_WINDOW_SIZE as usize;
            cur_pos -= MATCHFINDER_WINDOW_SIZE;
        }

        let in_base = if Self::FIXED_WINDOW {
            0
        } else {
            *in_base_offset
        };
        let cutoff = if Self::ONE_BASED {
            0
        } else if Self::FIXED_WINDOW {
            // With no older window, only the initial negative entries are invalid.
            -1
        } else {
            cur_pos as i32 - MATCHFINDER_WINDOW_SIZE as i32
        };

        // Masked so the table lookups need no bounds checks.
        let hash3 = next_hashes[0] as usize & (HC_HASH3_SIZE - 1);
        let hash4 = next_hashes[1] as usize & (HC_HASH4_SIZE - 1);

        let cur_node3 = Self::read_pos(self.head3(hash3));
        let mut cur_node4 = Self::read_pos(self.head4(hash4));

        let stored_pos = Self::stored_pos(cur_pos);

        // Update hash3: replace singleton
        *self.head3_mut(hash3) = stored_pos;
        // Update hash4: prepend to chain
        *self.head4_mut(hash4) = stored_pos;
        let link = if PACKED {
            self.prepend_packed(cur_pos, cur_node4 as i16)
        } else {
            let index = if Self::ONE_BASED {
                stored_pos as u16 as usize
            } else {
                cur_pos as usize
            };
            self.write_single_link(index & WINDOW_MASK, cur_node4 as i16);
            link::Group::default()
        };

        // Precompute next hashes
        if in_next + 5 <= input.len() {
            let next_seq = load_u32_le(input, in_next + 1);
            next_hashes[0] = lz_hash(next_seq & 0xFFFFFF, HC_MATCHFINDER_HASH3_ORDER);
            next_hashes[1] = lz_hash(next_seq, HC_MATCHFINDER_HASH4_ORDER);
        }

        // Need at least 5 bytes for match searching (hash tables already updated above)
        if max_len < 5 {
            return (best_len, best_offset);
        }

        let mut chain = Chain::default();
        if best_len < 4 {
            // No length 4+ match yet. Check length 3, then search chain for length 4.

            // Heuristic: if hash3 has nothing in-window, skip everything.
            // hash3 is broader (fewer bits), so if it's empty, hash4 is unlikely
            // to have useful matches either.
            if cur_node3 <= cutoff {
                return (best_len, best_offset);
            }

            let seq4 = load_u32_le(input, in_next);

            // Check for a length 3 match (hash3 is a singleton, not a chain)
            if best_len < 3 {
                let match_pos = Self::absolute_pos(in_base, cur_node3);
                let match_seq = load_u32_le(input, match_pos);
                if (match_seq & 0xFFFFFF) == (seq4 & 0xFFFFFF) {
                    best_len = 3;
                    best_offset = (in_next - match_pos) as u32;
                }
            }

            // Search hash4 chain for first length 4+ match
            if cur_node4 <= cutoff {
                return (best_len, best_offset);
            }

            if PACKED {
                chain.start(self.packed_links(), link);
            }
            loop {
                let match_pos = Self::absolute_pos(in_base, cur_node4);
                let match_seq = load_u32_le(input, match_pos);

                if match_seq == seq4 {
                    // Found length 4+ match — extend it
                    best_len = if wide_first_probe {
                        extend_first_chain_match(&input[in_next..], &input[match_pos..], max_len)
                    } else {
                        lz_extend(&input[in_next..], &input[match_pos..], 4, max_len)
                    };
                    best_offset = (in_next - match_pos) as u32;
                    if best_len >= nice_len {
                        return (best_len, best_offset);
                    }
                    if best_len >= good_match {
                        depth_remaining = (depth_remaining >> 2).max(1);
                    }
                    cur_node4 = self.next_node::<PACKED>(cur_node4, &mut chain);
                    if cur_node4 <= cutoff || {
                        depth_remaining -= 1;
                        depth_remaining == 0
                    } {
                        return (best_len, best_offset);
                    }
                    break; // Fall through to length 5+ search
                }

                cur_node4 = self.next_node::<PACKED>(cur_node4, &mut chain);
                if cur_node4 <= cutoff || {
                    depth_remaining -= 1;
                    depth_remaining == 0
                } {
                    return (best_len, best_offset);
                }
            }
        } else {
            // Already have length 4+ from a previous call (lazy evaluation)
            if cur_node4 <= cutoff || best_len >= nice_len {
                return (best_len, best_offset);
            }
            if PACKED {
                chain.start(self.packed_links(), link);
            }
        }

        // Search chain for matches longer than best_len. Candidates lie
        // before in_next, so each has max_len bytes of input after it.
        let cur = &input[in_next..in_next + max_len as usize];
        let s_head = load_u32_le(cur, 0);
        // The probe word changes only after finding a longer match.
        let short_tail = Self::ONE_BASED
            && cfg!(any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_vendor = "apple")
            ));
        // Packed lazy searches can reuse the current tail word and only
        // bounds-check the candidate bytes needed for its comparison.
        let checked_packed = PACKED
            && !CACHE_TAIL
            && cfg!(any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_vendor = "apple")
            ));
        let cache_tail = CACHE_TAIL || short_tail || checked_packed;
        let mut cached_off = (best_len - 3) as usize;
        let mut cached_tail = if cache_tail {
            load_u32_le(cur, cached_off)
        } else {
            0
        };
        // On x86-64, reuse the candidate tail address base until the best length grows.
        let cache_base = (CACHE_TAIL || checked_packed) && cfg!(target_arch = "x86_64");
        // In a rebased search with a cached tail, the candidate slice starts at the
        // oldest allowed position. The tail load also checks the window cutoff.
        #[cfg(target_arch = "x86_64")]
        let live_probe = cache_base && (PACKED || !Self::ONE_BASED) && !Self::FIXED_WINDOW;
        let (probe_window, probe_origin) = if cache_base && Self::FIXED_WINDOW {
            (input, 0)
        } else if cache_base {
            // Include the preceding window so all valid signed positions
            // can address the candidate bytes with a bounded index.
            let start = in_base.saturating_sub(WINDOW_LEN);
            #[cfg(target_arch = "x86_64")]
            let start = if live_probe {
                in_next.saturating_sub(WINDOW_LEN - 1)
            } else {
                start
            };
            let origin = (in_base - start) as i32;
            (&input[start..in_next + max_len as usize], origin)
        } else {
            (&[][..], 0)
        };
        let mut tail_base = probe_origin + cached_off as i32;
        #[cfg(target_arch = "x86_64")]
        let mut live = if live_probe {
            &probe_window[cached_off..]
        } else {
            &[][..]
        };
        // Offset the probe once per tail word. Rebasing on Apple Silicon can
        // leave negative positions, so include the preceding window.
        let scan_packed_tail =
            checked_packed && cfg!(all(target_arch = "aarch64", target_vendor = "apple"));
        let packed_anchor = if scan_packed_tail {
            in_base.saturating_sub(WINDOW_LEN)
        } else {
            0
        };
        let packed_origin = (in_base - packed_anchor) as i32;
        let mut shifted_probe = if short_tail {
            // The short table stores positions with a bias of one.
            &input[cached_off - 1..]
        } else if scan_packed_tail {
            &input[packed_anchor + cached_off..]
        } else {
            &[][..]
        };
        let scan_short_tail = Self::SCAN_TAIL && short_tail && !PACKED;
        loop {
            // Check several nearby predecessors from one entry. Charge each
            // rejection separately to preserve the original search depth.
            let following = if scan_packed_tail || (scan_short_tail && Self::SHORT_LINK_COUNT == 4)
            {
                'search: loop {
                    let links = if scan_packed_tail {
                        link::load(&self.packed_links()[cur_node4 as usize & WINDOW_MASK])
                    } else {
                        self.short_link_word(cur_node4 as usize)
                    };
                    for shift in [0, 16, 32, 48] {
                        let previous = Self::read_pos((links >> shift) as i16);
                        let pos = if scan_packed_tail {
                            packed_origin.wrapping_add(cur_node4) as u32 as usize
                        } else {
                            cur_node4 as usize
                        };
                        if load_u32_le(shifted_probe, pos) == cached_tail {
                            break 'search previous;
                        }
                        cur_node4 = previous;
                        if cur_node4 <= cutoff || {
                            depth_remaining -= 1;
                            depth_remaining == 0
                        } {
                            return (best_len, best_offset);
                        }
                    }
                }
            } else if scan_short_tail && Self::SHORT_LINK_COUNT == 2 {
                loop {
                    let pair = self.short_link_word(cur_node4 as usize);
                    let first = (pair & 0xFFFF) as i32;
                    if load_u32_le(shifted_probe, cur_node4 as usize) == cached_tail {
                        break first;
                    }
                    cur_node4 = first;
                    if cur_node4 <= cutoff || {
                        depth_remaining -= 1;
                        depth_remaining == 0
                    } {
                        return (best_len, best_offset);
                    }
                    let second = (pair >> 16) as u16 as i32;
                    if load_u32_le(shifted_probe, cur_node4 as usize) == cached_tail {
                        break second;
                    }
                    cur_node4 = second;
                    if cur_node4 <= cutoff || {
                        depth_remaining -= 1;
                        depth_remaining == 0
                    } {
                        return (best_len, best_offset);
                    }
                }
            } else {
                0
            };
            // Keep the current tail word live through consecutive rejections.
            if scan_short_tail && Self::SHORT_LINK_COUNT == 1 {
                while load_u32_le(shifted_probe, cur_node4 as usize) != cached_tail {
                    cur_node4 = self.next_node::<PACKED>(cur_node4, &mut chain);
                    if cur_node4 <= cutoff || {
                        depth_remaining -= 1;
                        depth_remaining == 0
                    } {
                        return (best_len, best_offset);
                    }
                }
            }
            let candidate_tail = if cache_base {
                tail_base.wrapping_add(cur_node4) as u32 as usize
            } else {
                0
            };
            let match_pos = Self::absolute_pos(in_base, cur_node4);
            let cand = if cache_tail {
                &[][..]
            } else {
                &input[match_pos..match_pos + max_len as usize]
            };

            // Quick rejection: check last 4 bytes and first 4 bytes
            let tail_off = if cache_tail {
                cached_off
            } else {
                (best_len - 3) as usize
            };
            let m_tail = if scan_short_tail || scan_packed_tail {
                cached_tail
            } else if cache_base {
                #[cfg(target_arch = "x86_64")]
                let tail = if live_probe {
                    // An expired link yields an index outside the slice, which
                    // contains at most one window and the current lookahead.
                    let index = (cur_node4 + probe_origin) as u32 as usize;
                    let Some(bytes) = live.get(index..index + 4) else {
                        return (best_len, best_offset);
                    };
                    u32::from_le_bytes(bytes.try_into().unwrap())
                } else {
                    load_u32_le(probe_window, candidate_tail)
                };
                #[cfg(not(target_arch = "x86_64"))]
                let tail = load_u32_le(probe_window, candidate_tail);
                tail
            } else if short_tail {
                load_u32_le(shifted_probe, cur_node4 as usize)
            } else if checked_packed {
                let Some(tail) = input
                    .get(match_pos + cached_off..)
                    .and_then(<[u8]>::first_chunk::<4>)
                else {
                    return (best_len, best_offset);
                };
                u32::from_le_bytes(*tail)
            } else if CACHE_TAIL {
                load_u32_le(input, match_pos + tail_off)
            } else {
                load_u32_le(cand, tail_off)
            };
            let s_tail = if cache_tail {
                cached_tail
            } else {
                load_u32_le(cur, tail_off)
            };

            if m_tail == s_tail {
                let m_head = if cache_tail {
                    load_u32_le(input, match_pos)
                } else {
                    load_u32_le(cand, 0)
                };
                if m_head == s_head {
                    let len = if cfg!(target_arch = "x86_64")
                        || (CACHE_TAIL
                            && cfg!(all(target_arch = "aarch64", target_vendor = "apple")))
                    {
                        // For lengths up to seven, the checked words cover
                        // the entire prefix through best_len.
                        let checked = if best_len <= 7 { best_len + 1 } else { 4 };
                        lz_extend(
                            cur,
                            if cache_tail {
                                &input[match_pos..]
                            } else {
                                cand
                            },
                            checked,
                            max_len,
                        )
                    } else {
                        lz_extend(&input[in_next..], &input[match_pos..], 4, max_len)
                    };
                    if len > best_len {
                        best_len = len;
                        best_offset = (in_next - match_pos) as u32;
                        if best_len >= nice_len {
                            return (best_len, best_offset);
                        }
                        if cache_tail {
                            cached_off = (best_len - 3) as usize;
                            cached_tail = load_u32_le(cur, cached_off);
                            tail_base = probe_origin + cached_off as i32;
                            if short_tail {
                                shifted_probe = &input[cached_off - 1..];
                            } else if scan_packed_tail {
                                shifted_probe = &input[packed_anchor + cached_off..];
                            }
                            #[cfg(target_arch = "x86_64")]
                            if live_probe {
                                live = &probe_window[cached_off..];
                            }
                        }
                        if best_len >= good_match {
                            depth_remaining = (depth_remaining >> 2).max(1);
                        }
                    }
                }
            }

            cur_node4 = if scan_packed_tail || (scan_short_tail && Self::SHORT_LINK_COUNT > 1) {
                following
            } else {
                self.next_node::<PACKED>(cur_node4, &mut chain)
            };
            let expired = cur_node4 <= cutoff;
            #[cfg(target_arch = "x86_64")]
            let expired = !live_probe && expired;
            if expired || {
                depth_remaining -= 1;
                depth_remaining == 0
            } {
                return (best_len, best_offset);
            }
        }
    }

    /// Index the bytes covered by an accepted lazy match.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn skip_lazy_match<const PACKED: bool, const BULK_RUNS: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        in_end: usize,
        count: u32,
        distance: u32,
        next_hashes: &mut [u32; 2],
    ) {
        #[cfg(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        ))]
        if BULK_RUNS && distance == 1 && count >= 48 {
            self.skip_run::<PACKED>(input, in_base_offset, in_next, in_end, count, next_hashes);
            return;
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_vendor = "apple")
        )))]
        let _ = distance;
        if cfg!(target_arch = "x86_64") && PACKED && count == 1 {
            self.skip_bytes::<PACKED>(input, in_base_offset, in_next, in_end, 1, next_hashes);
        } else {
            self.skip_bytes::<PACKED>(input, in_base_offset, in_next, in_end, count, next_hashes);
        }
    }

    /// Insert a skip inside an already verified distance-one match.
    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[cfg_attr(target_arch = "x86_64", inline)]
    #[cfg_attr(target_arch = "aarch64", inline(never))]
    fn skip_run<const PACKED: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        in_end: usize,
        count: u32,
        next_hashes: &mut [u32; 2],
    ) {
        use crate::fast_bytes::load_u32_le;

        debug_assert!(count >= 48 && !Self::ONE_BASED);
        let cur = if Self::FIXED_WINDOW {
            in_next
        } else {
            in_next - *in_base_offset
        };
        // The final three positions can see beyond the proven run.
        let repeated = count as usize - 3;
        let end = cur + repeated;
        if count as usize + 5 > in_end - in_next || end > WINDOW_LEN {
            self.skip_bytes::<PACKED>(input, in_base_offset, in_next, in_end, count, next_hashes);
            return;
        }

        let [hash3, hash4] = next_hashes.map(|hash| hash as usize);
        if PACKED {
            let mut head = self.head4(hash4);
            // Only the first four links can point to positions before this batch.
            for pos in cur..cur + 4 {
                self.prepend_packed(pos as u32, head);
                head = pos as i16;
            }
            let links = &mut self.links_mut().as_chunks_mut::<4>().0[cur + 4..end];
            #[cfg(target_arch = "x86_64")]
            {
                // Consecutive pairs advance every predecessor by two.
                let (pairs, last) = links.as_flattened_mut().as_chunks_mut::<8>();
                let pos = (cur + 4) as i16;
                let mut preceding = [
                    pos - 1,
                    pos - 2,
                    pos - 3,
                    pos - 4,
                    pos,
                    pos - 1,
                    pos - 2,
                    pos - 3,
                ];
                for pair in pairs {
                    *pair = preceding;
                    // After the last pair, unused lanes can cross the signed limit.
                    preceding = preceding.map(|slot| slot.wrapping_add(2));
                }
                last.copy_from_slice(&preceding[..last.len()]);
            }
            #[cfg(target_arch = "aarch64")]
            for (index, link) in links.iter_mut().enumerate() {
                let pos = (cur + 4 + index) as i16;
                *link = [pos - 1, pos - 2, pos - 3, pos - 4];
            }
        } else {
            let previous = self.head4(hash4);
            let links = &mut self.links_mut()[cur..end];
            let (first, rest) = links.split_first_mut().unwrap();
            *first = previous;
            for (i, link) in rest.iter_mut().enumerate() {
                *link = (cur + i) as i16;
            }
        }
        *self.head3_mut(hash3) = (end - 1) as i16;
        *self.head4_mut(hash4) = (end - 1) as i16;

        let next = in_next + repeated;
        let word = load_u32_le(input, next);
        *next_hashes = [
            lz_hash(word & 0xFFFFFF, HC_MATCHFINDER_HASH3_ORDER),
            lz_hash(word, HC_MATCHFINDER_HASH4_ORDER),
        ];
        self.skip_bytes::<PACKED>(input, in_base_offset, next, in_end, 3, next_hashes);
    }

    /// Skip `count` bytes, updating hash tables without searching for matches.
    #[inline(always)]
    fn skip_bytes<const PACKED: bool>(
        &mut self,
        input: &[u8],
        in_base_offset: &mut usize,
        in_next: usize,
        in_end: usize,
        count: u32,
        next_hashes: &mut [u32; 2],
    ) {
        if count as usize + 5 > in_end - in_next {
            return;
        }

        let mut cur_pos = if Self::FIXED_WINDOW {
            in_next as u32
        } else {
            (in_next - *in_base_offset) as u32
        };
        let mut hash3 = next_hashes[0] as usize & (HC_HASH3_SIZE - 1);
        let mut hash4 = next_hashes[1] as usize & (HC_HASH4_SIZE - 1);
        let mut pos = in_next;
        let mut remaining = count;

        while remaining != 0 {
            if !Self::FIXED_WINDOW && cur_pos >= MATCHFINDER_WINDOW_SIZE {
                self.slide_window::<PACKED>();
                *in_base_offset += MATCHFINDER_WINDOW_SIZE as usize;
                cur_pos -= MATCHFINDER_WINDOW_SIZE;
            }
            // The input and position bounds hold for a whole window segment.
            let batch = if Self::FIXED_WINDOW {
                remaining
            } else {
                remaining.min(MATCHFINDER_WINDOW_SIZE - cur_pos)
            } as usize;
            let words = &input[pos + 1..pos + batch + 4];
            for word in words.windows(4) {
                let stored_pos = Self::stored_pos(cur_pos);
                *self.head3_mut(hash3) = stored_pos;
                let root = self.head4(hash4);
                if PACKED {
                    self.prepend_packed(cur_pos, root);
                } else {
                    let index = if Self::ONE_BASED {
                        stored_pos as u16 as usize
                    } else {
                        cur_pos as usize
                    };
                    self.write_single_link(index & WINDOW_MASK, root);
                }
                *self.head4_mut(hash4) = stored_pos;
                let next_seq = u32::from_le_bytes(word.try_into().unwrap());
                hash3 = lz_hash(next_seq & 0xFFFFFF, HC_MATCHFINDER_HASH3_ORDER) as usize;
                hash4 = lz_hash(next_seq, HC_MATCHFINDER_HASH4_ORDER) as usize;
                cur_pos += 1;
            }
            pos += batch;
            remaining -= batch as u32;
        }

        next_hashes[0] = hash3 as u32;
        next_hashes[1] = hash4 as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_across_window_updates_the_same_links_as_single_steps() {
        check_skip_across_window::<SINGLE_TABLE_LEN, false>();
        check_skip_across_window::<PACKED_TABLE_LEN, true>();
    }

    fn check_skip_across_window<const TABLE_LEN: usize, const PACKED: bool>() {
        let input: alloc::vec::Vec<_> = (0..WINDOW_LEN + 519)
            .map(|pos| {
                if pos % 97 < 83 {
                    (pos % 16) as u8
                } else {
                    pos as u8
                }
            })
            .collect();
        let mut batched = HcTable::<TABLE_LEN>::new();
        let mut stepped = HcTable::<TABLE_LEN>::new();
        let mut batch_base = 0;
        let mut step_base = 0;
        let mut batch_hashes = [0; 2];
        let mut step_hashes = [0; 2];

        let mut pos = 0;
        for end in [1, 83, WINDOW_LEN - 23, WINDOW_LEN + 57, input.len() - 5] {
            batched.skip_bytes::<PACKED>(
                &input,
                &mut batch_base,
                pos,
                input.len(),
                (end - pos) as u32,
                &mut batch_hashes,
            );
            for step in pos..end {
                stepped.skip_bytes::<PACKED>(
                    &input,
                    &mut step_base,
                    step,
                    input.len(),
                    1,
                    &mut step_hashes,
                );
            }
            assert_eq!(batch_base, step_base);
            assert_eq!(batch_hashes, step_hashes);
            assert!(
                batched.tables == stepped.tables,
                "links differ after byte {end}"
            );
            pos = end;
        }
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[test]
    fn packed_run_skip_matches_normal_hash_and_link_updates() {
        check_run_skip_matches_normal_updates::<PACKED_TABLE_LEN, true>();
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    #[test]
    fn single_run_skip_matches_normal_hash_and_link_updates() {
        check_run_skip_matches_normal_updates::<SINGLE_TABLE_LEN, false>();
        check_run_skip_matches_normal_updates::<PACKED_TABLE_LEN, false>();
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_vendor = "apple")
    ))]
    fn check_run_skip_matches_normal_updates<const TABLE_LEN: usize, const PACKED: bool>() {
        for (start, count, tail) in [
            (1, 48, 8),
            (123, 231, 8),
            (WINDOW_LEN - 48, 48, 8),
            (WINDOW_LEN - 45, 48, 8),
            (WINDOW_LEN - 24, 97, 8),
            (WINDOW_LEN + 211, 92, 8),
            (WINDOW_LEN + 231, 48, 4),
        ] {
            let end = start + count as usize;
            let mut input: alloc::vec::Vec<_> =
                (0..end + tail).map(|pos| (pos % 251) as u8).collect();
            input[start - 1..end].fill(b'x');

            let mut batched = HcTable::<TABLE_LEN>::new();
            let mut batch_base = 0;
            let mut batch_hashes = [0; 2];
            batched.skip_bytes::<PACKED>(
                &input,
                &mut batch_base,
                0,
                input.len(),
                start as u32,
                &mut batch_hashes,
            );
            let mut regular = batched.clone();
            let mut regular_base = batch_base;
            let mut regular_hashes = batch_hashes;

            batched.skip_run::<PACKED>(
                &input,
                &mut batch_base,
                start,
                input.len(),
                count,
                &mut batch_hashes,
            );
            regular.skip_bytes::<PACKED>(
                &input,
                &mut regular_base,
                start,
                input.len(),
                count,
                &mut regular_hashes,
            );

            assert_eq!(batch_base, regular_base);
            assert_eq!(batch_hashes, regular_hashes);
            assert!(
                batched.tables == regular.tables,
                "links differ for {start}+{count}, packed={PACKED}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn packed_tail_probe_stops_at_an_expired_link() {
        check_tail_probe_stops_at_an_expired_link::<PACKED_TABLE_LEN, true, true>();
        check_tail_probe_stops_at_an_expired_link::<PACKED_TABLE_LEN, true, false>();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn single_tail_probe_stops_at_an_expired_link() {
        check_tail_probe_stops_at_an_expired_link::<SINGLE_TABLE_LEN, false, true>();
    }

    #[cfg(target_arch = "x86_64")]
    fn check_tail_probe_stops_at_an_expired_link<
        const LEN: usize,
        const PACKED: bool,
        const CACHE_TAIL: bool,
    >() {
        for window_start in [0, WINDOW_LEN] {
            let pos = window_start + WINDOW_LEN - 1;
            let mut input = alloc::vec![17; pos + 32];
            input[window_start..window_start + 8].fill(0);
            let mut table = HcTable::<LEN>::new();
            let mut base = window_start;

            // Link the first candidate into the bucket. Its own predecessor
            // is the sentinel, whose tail can appear equal after truncation.
            table.longest_match::<PACKED, CACHE_TAIL>(
                &input,
                &mut base,
                window_start,
                4,
                32,
                32,
                16,
                16,
                &mut [0; 2],
            );
            assert_eq!(
                table.longest_match::<PACKED, CACHE_TAIL>(
                    &input,
                    &mut base,
                    pos,
                    4,
                    32,
                    32,
                    16,
                    16,
                    &mut [0; 2],
                ),
                (4, 0)
            );
        }
    }

    #[test]
    fn packed_links_match_single_links_across_window_slides() {
        let mut single = HcTable::<SINGLE_TABLE_LEN>::new();
        let mut packed = HcTable::<PACKED_TABLE_LEN>::new();

        // Reuse both tables. Old chain slots remain after the hash heads reset.
        for phase in [0, 23] {
            let mut input = alloc::vec::Vec::new();
            for i in 0..(3 * WINDOW_LEN / 16) {
                input.extend_from_slice(b"prefix: abc abc ");
                input.push(((i + phase) % 113) as u8);
                if i % 37 == 0 {
                    input.extend_from_slice(b"different tail");
                }
            }

            single.init();
            packed.init();
            let mut single_base = 0;
            let mut packed_base = 0;
            let mut single_hashes = [0; 2];
            let mut packed_hashes = [0; 2];
            let mut pos = 0;
            while input.len() - pos >= 5 {
                if pos != 0 && pos % 109 == 0 && input.len() - pos >= 16 {
                    single.skip_bytes::<false>(
                        &input,
                        &mut single_base,
                        pos,
                        input.len(),
                        11,
                        &mut single_hashes,
                    );
                    packed.skip_bytes::<true>(
                        &input,
                        &mut packed_base,
                        pos,
                        input.len(),
                        11,
                        &mut packed_hashes,
                    );
                    pos += 11;
                } else {
                    let max_len = (input.len() - pos).min(258) as u32;
                    let nice_len = max_len.min(65);
                    let best_len = match pos % 17 {
                        0..=3 => max_len.min(4 + (pos % 17) as u32),
                        4 => max_len.min(12),
                        _ => 0,
                    };
                    let single_match = single.longest_match::<false, false>(
                        &input,
                        &mut single_base,
                        pos,
                        best_len,
                        max_len,
                        nice_len,
                        75,
                        32,
                        &mut single_hashes,
                    );
                    let packed_match = packed.longest_match::<true, false>(
                        &input,
                        &mut packed_base,
                        pos,
                        best_len,
                        max_len,
                        nice_len,
                        75,
                        32,
                        &mut packed_hashes,
                    );
                    assert_eq!(single_match, packed_match, "position {pos}");
                    let (len, offset) = single_match;
                    if len > best_len {
                        assert_eq!(
                            len,
                            lz_extend(&input[pos..], &input[pos - offset as usize..], 0, max_len),
                            "position {pos}",
                        );
                    }
                    pos += 1;
                }
                assert_eq!(single_base, packed_base);
                assert_eq!(single_hashes, packed_hashes);
            }
        }
    }
}
