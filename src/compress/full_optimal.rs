//! Full-optimal (Zopfli-style) DEFLATE compression.
//!
//! Ported from zenzop's squeeze/hash/cache/lz77/blocksplitter modules.
//! Uses a Zopfli-style forward DP parser with iterative cost model refinement,
//! then encodes blocks through zenflate's existing Huffman/precode encoder.

#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec, vec::Vec};

use core::cmp;

use enough::{Stop, StopReason};

use crate::CompressionError;
use crate::constants::*;

use super::bitstream::OutputBitstream;
use super::block::{
    BlockOutput, DeflateCodes, DeflateFreqs, LENGTH_SLOT, block_cost_best, block_cost_simple,
    block_cost_split, flush_block_best, get_offset_slot, make_huffman_codes_best,
};
use super::huffman::{make_huffman_lengths_optimal, optimize_huffman_for_rle};
use super::katajainen::HuffmanScratch;
use super::sequences::Sequence;

// ---- Constants ----

const WINDOW_SIZE: usize = 32768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MAX_MATCH: usize = 258;
const PEAK_ITERATIONS: u64 = 184;
const MIN_MATCH: usize = 3;
const MAX_CHAIN_HITS: usize = 8192;
const MIN_CACHE_LENGTH: usize = 8;
const MAX_CACHE_LENGTH: usize = 96;
const CACHE_SUBLEN_BYTE_BUDGET: usize = 5 * 1024 * 1024;
const NUM_LL: usize = 288;
const NUM_D: usize = 32;

const HASH_SHIFT: u32 = 5;
const HASH_MASK: u16 = 32767;
const HASH_TABLE_SIZE: usize = HASH_MASK as usize + 1;
const HASH_NONE: u16 = u16::MAX;

// ---- ZopfliHash ----

#[derive(Clone, Copy, PartialEq, Eq)]
enum WhichHash {
    Hash1,
    Hash2,
}

#[derive(Clone)]
struct HashChain {
    head: Box<[u16; HASH_TABLE_SIZE]>,
    prev: Box<[u16; WINDOW_SIZE]>,
    hashval: Box<[u16; WINDOW_SIZE]>,
    val: u16,
}

impl HashChain {
    fn new() -> Self {
        let mut prev: Box<[u16; WINDOW_SIZE]> = vec![0u16; WINDOW_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        for (i, p) in prev.iter_mut().enumerate() {
            *p = i as u16;
        }
        Self {
            head: vec![HASH_NONE; HASH_TABLE_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            prev,
            hashval: vec![HASH_NONE; WINDOW_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            val: 0,
        }
    }

    fn reset(&mut self) {
        self.head.fill(HASH_NONE);
        for (i, p) in self.prev.iter_mut().enumerate() {
            *p = i as u16;
        }
        self.hashval.fill(HASH_NONE);
        self.val = 0;
    }

    fn update(&mut self, hpos: usize) {
        let hashval = self.val;
        let index = self.val as usize;
        let head_index = self.head[index];
        let prev = if head_index != HASH_NONE && self.hashval[head_index as usize] == self.val {
            head_index
        } else {
            hpos as u16
        };
        self.prev[hpos] = prev;
        self.hashval[hpos] = hashval;
        self.head[index] = hpos as u16;
    }
}

#[derive(Clone)]
struct ZopfliHash {
    hash1: HashChain,
    hash2: HashChain,
    same: Box<[u16; WINDOW_SIZE]>,
}

impl ZopfliHash {
    fn new() -> Box<Self> {
        Box::new(Self {
            hash1: HashChain::new(),
            hash2: HashChain::new(),
            same: vec![0u16; WINDOW_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        })
    }

    fn reset(&mut self) {
        self.hash1.reset();
        self.hash2.reset();
        self.same.fill(0);
    }

    fn warmup(&mut self, arr: &[u8], pos: usize, end: usize) {
        self.update_val(arr[pos]);
        if pos + 1 < end {
            self.update_val(arr[pos + 1]);
        }
    }

    fn update_val(&mut self, c: u8) {
        self.hash1.val = ((self.hash1.val << HASH_SHIFT) ^ u16::from(c)) & HASH_MASK;
    }

    fn update(&mut self, array: &[u8], pos: usize) {
        let hash_value = array.get(pos + MIN_MATCH - 1).copied().unwrap_or(0);
        self.update_val(hash_value);

        let hpos = pos & WINDOW_MASK;
        self.hash1.update(hpos);

        // Update "same" (run-length of identical bytes).
        let mut amount: u16 = 0;
        let same = self.same[pos.wrapping_sub(1) & WINDOW_MASK];
        if same > 1 {
            amount = same - 1;
        }

        let array_pos = array[pos];
        let start = pos + amount as usize + 1;
        let scan_end = cmp::min(pos + u16::MAX as usize + 1, array.len());
        if start < scan_end {
            for &byte in &array[start..scan_end] {
                if byte != array_pos {
                    break;
                }
                amount += 1;
            }
        }

        self.same[hpos] = amount;
        self.hash2.val = (amount.wrapping_sub(MIN_MATCH as u16) & 255) ^ self.hash1.val;
        self.hash2.update(hpos);
    }

    fn prev_at(&self, index: usize, which: WhichHash) -> usize {
        (match which {
            WhichHash::Hash1 => self.hash1.prev[index],
            WhichHash::Hash2 => self.hash2.prev[index],
        }) as usize
            & WINDOW_MASK
    }

    fn hash_val_at(&self, index: usize, which: WhichHash) -> i32 {
        let hashval = match which {
            WhichHash::Hash1 => self.hash1.hashval[index],
            WhichHash::Hash2 => self.hash2.hashval[index],
        };
        if hashval == HASH_NONE {
            -1
        } else {
            hashval as i32
        }
    }

    fn val(&self, which: WhichHash) -> u16 {
        match which {
            WhichHash::Hash1 => self.hash1.val,
            WhichHash::Hash2 => self.hash2.val,
        }
    }
}

// ---- Match Cache ----

struct MatchCache {
    length: Vec<u16>,
    dist: Vec<u16>,
    sublen: Vec<u8>,
    cache_length: usize,
    /// True if all positions have complete sublen data in the cache.
    /// When true, subsequent iterations never need `find_longest_match_loop`
    /// and can safely skip hash chain updates.
    sublen_complete: bool,
}

impl MatchCache {
    fn new(blocksize: usize) -> Self {
        let cache_length = (CACHE_SUBLEN_BYTE_BUDGET / (blocksize.max(1) * 3))
            .clamp(MIN_CACHE_LENGTH, MAX_CACHE_LENGTH);
        Self {
            length: vec![1; blocksize],
            dist: vec![0; blocksize],
            sublen: vec![0; cache_length * blocksize * 3],
            cache_length,
            sublen_complete: true, // Assumed true until a store_sublen overflows
        }
    }

    fn is_sublen_complete(&self) -> bool {
        self.sublen_complete
    }

    fn max_sublen(&self, pos: usize) -> u32 {
        let start = self.cache_length * pos * 3;
        if self.sublen[start + 1] == 0 && self.sublen[start + 2] == 0 {
            return 0;
        }
        u32::from(self.sublen[start + ((self.cache_length - 1) * 3)]) + 3
    }

    fn store_sublen(&mut self, sublen: &[u16], pos: usize, length: usize) {
        if length < 3 {
            return;
        }
        let start = self.cache_length * pos * 3;
        let mut i = 3;
        let mut j = 0;
        let mut bestlength = 0;
        let mut overflow = false;
        while i <= length {
            if i == length || sublen[i] != sublen[i + 1] {
                if j >= self.cache_length {
                    overflow = true;
                    break;
                }
                self.sublen[start + (j * 3)] = (i - 3) as u8;
                self.sublen[start + (j * 3 + 1)] = sublen[i].wrapping_rem(256) as u8;
                self.sublen[start + (j * 3 + 2)] = (sublen[i] >> 8).wrapping_rem(256) as u8;
                bestlength = i as u32;
                j += 1;
            }
            i += 1;
        }
        if overflow {
            self.sublen_complete = false;
        } else {
            self.sublen[start + ((self.cache_length - 1) * 3)] = (bestlength - 3) as u8;
        }
    }

    fn fetch_sublen(&self, pos: usize, length: usize, sublen: &mut [u16]) {
        if length < 3 {
            return;
        }
        let start = self.cache_length * pos * 3;
        let maxlength = self.max_sublen(pos) as usize;
        let mut prevlength = 0;
        for j in 0..self.cache_length {
            let length = self.sublen[start + (j * 3)] as usize + 3;
            let dist = u16::from(self.sublen[start + (j * 3 + 1)])
                + 256 * u16::from(self.sublen[start + (j * 3 + 2)]);
            sublen[prevlength..=length].fill(dist);
            if length == maxlength {
                break;
            }
            prevlength = length + 1;
        }
    }

    fn try_get(
        &self,
        pos: usize,
        mut limit: usize,
        sublen: &mut Option<&mut [u16]>,
        blockstart: usize,
    ) -> LongestMatch {
        let mut longest_match = LongestMatch::new(limit);
        let lmcpos = pos - blockstart;
        let length_lmcpos = self.length[lmcpos];
        let dist_lmcpos = self.dist[lmcpos];
        let cache_available = length_lmcpos == 0 || dist_lmcpos != 0;
        let max_sublen = self.max_sublen(lmcpos);
        let limit_ok = limit == MAX_MATCH
            || length_lmcpos <= limit as u16
            || (sublen.is_some() && max_sublen >= limit as u32);

        if limit_ok && cache_available {
            if sublen.is_none() || u32::from(length_lmcpos) <= max_sublen {
                let length = cmp::min(length_lmcpos, limit as u16);
                let distance;
                if let Some(ref mut subl) = *sublen {
                    self.fetch_sublen(lmcpos, length as usize, subl);
                    distance = subl[length as usize];
                    if limit == MAX_MATCH && length >= MIN_MATCH as u16 {
                        debug_assert_eq!(subl[length as usize], dist_lmcpos);
                    }
                } else {
                    distance = dist_lmcpos;
                }
                longest_match.distance = distance;
                longest_match.length = length;
                longest_match.from_cache = true;
                return longest_match;
            }
            limit = length_lmcpos as usize;
            longest_match.limit = limit;
        }
        longest_match
    }

    fn store(
        &mut self,
        pos: usize,
        _limit: usize,
        sublen: &mut Option<&mut [u16]>,
        distance: u16,
        length: u16,
        blockstart: usize,
    ) {
        if let Some(ref mut subl) = *sublen {
            let lmcpos = pos - blockstart;
            let cache_available = self.length[lmcpos] == 0 || self.dist[lmcpos] != 0;
            if !cache_available {
                if length < MIN_MATCH as u16 {
                    self.dist[lmcpos] = 0;
                    self.length[lmcpos] = 0;
                } else {
                    self.dist[lmcpos] = distance;
                    self.length[lmcpos] = length;
                }
                self.store_sublen(subl, lmcpos, length as usize);
            }
        }
    }
}

// ---- Match Finding ----

struct LongestMatch {
    distance: u16,
    length: u16,
    from_cache: bool,
    limit: usize,
}

impl LongestMatch {
    const fn new(limit: usize) -> Self {
        Self {
            distance: 0,
            length: 0,
            from_cache: false,
            limit,
        }
    }
}

fn get_match(scan_arr: &[u8], match_arr: &[u8]) -> usize {
    let max_prefix_len = cmp::min(scan_arr.len(), match_arr.len());
    let mut i = 0;
    const CHUNK_SIZE: usize = core::mem::size_of::<u128>();
    while i + CHUNK_SIZE < max_prefix_len && i + CHUNK_SIZE <= usize::MAX - CHUNK_SIZE {
        let scan_chunk = u128::from_le_bytes(scan_arr[i..i + CHUNK_SIZE].try_into().unwrap());
        let match_chunk = u128::from_le_bytes(match_arr[i..i + CHUNK_SIZE].try_into().unwrap());
        let bit_diff_mask = scan_chunk ^ match_chunk;
        if bit_diff_mask != 0 {
            return i + bit_diff_mask.trailing_zeros() as usize / 8;
        }
        i += CHUNK_SIZE;
    }
    for j in i..max_prefix_len {
        if scan_arr[j] != match_arr[j] {
            return j;
        }
    }
    max_prefix_len
}

/// Hash-chain steps between `stop` polls inside `find_longest_match_loop`.
/// A single call can consume the whole `MAX_CHAIN_HITS` budget on adversarial
/// input, so the position-stride checks in the callers cannot bound latency
/// there on their own.
const CHAIN_STOP_STRIDE: usize = 1024;
/// Cumulative hash-chain steps between `stop` polls in the callers of
/// `find_longest_match*`, bounding runs of moderately expensive positions
/// that individually stay under `CHAIN_STOP_STRIDE`.
const CHAIN_WORK_BUDGET: usize = 32768;

/// Full-optimal's stop policy. `Cancelled` aborts the call; any other reason
/// (a deadline) asks for the best result found so far, so callers finish the
/// current step cheaply and return a valid stream. `Ok(None)` means "finish
/// now".
#[inline]
fn soft<T>(r: Result<T, StopReason>) -> Result<Option<T>, StopReason> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(r) if r.is_cancelled() => Err(r),
        Err(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn find_longest_match(
    lmc: &mut MatchCache,
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    size: usize,
    blockstart: usize,
    limit: usize,
    sublen: &mut Option<&mut [u16]>,
    stop: Option<&dyn Stop>,
) -> Result<(LongestMatch, usize), StopReason> {
    let mut longest_match = lmc.try_get(pos, limit, sublen, blockstart);
    if longest_match.from_cache {
        return Ok((longest_match, 0));
    }
    let mut limit = longest_match.limit;
    if size - pos < MIN_MATCH {
        longest_match.distance = 0;
        longest_match.length = 0;
        return Ok((longest_match, 0));
    }
    if pos + limit > size {
        limit = size - pos;
    }
    let (bestlength, bestdist, steps) =
        find_longest_match_loop(h, array, pos, size, limit, sublen, stop)?;
    lmc.store(pos, limit, sublen, bestdist, bestlength, blockstart);
    longest_match.distance = bestdist;
    longest_match.length = bestlength;
    Ok((longest_match, steps))
}

fn find_longest_match_loop(
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    size: usize,
    limit: usize,
    sublen: &mut Option<&mut [u16]>,
    stop: Option<&dyn Stop>,
) -> Result<(u16, u16, usize), StopReason> {
    let mut which_hash = WhichHash::Hash1;
    let hpos = pos & WINDOW_MASK;
    let mut pp = hpos;
    let mut p = h.prev_at(pp, which_hash);
    let mut dist = if p < pp { pp - p } else { WINDOW_SIZE - p + pp };
    let mut bestlength = 1;
    let mut bestdist = 0;
    let mut chain_counter = MAX_CHAIN_HITS;
    let arrayend = pos + limit;

    // Bound each batch with the existing chain counter, so individual hash
    // hits do not need separate polling arithmetic. Short searches never poll.
    'search: while dist < WINDOW_SIZE && chain_counter > 0 {
        let batch_end = chain_counter.saturating_sub(CHAIN_STOP_STRIDE);
        while dist < WINDOW_SIZE && chain_counter > batch_end {
            let mut currentlength = 0;
            if dist > 0 {
                let scan_offset = pos;
                let match_offset = pos - dist;
                if pos + bestlength >= size
                    || array[scan_offset + bestlength] == array[match_offset + bestlength]
                {
                    let same0 = h.same[pos & WINDOW_MASK];
                    let mut so = scan_offset;
                    let mut mo = match_offset;
                    if same0 > 2 && array[so] == array[mo] {
                        let same1 = h.same[(pos - dist) & WINDOW_MASK];
                        let same = cmp::min(cmp::min(same0, same1), limit as u16) as usize;
                        so += same;
                        mo += same;
                    }
                    let matched = get_match(&array[so..arrayend], &array[mo..arrayend]);
                    currentlength = matched + so - pos;
                }
                if currentlength > bestlength {
                    if let Some(ref mut subl) = *sublen {
                        for sublength in
                            subl.iter_mut().take(currentlength + 1).skip(bestlength + 1)
                        {
                            *sublength = dist as u16;
                        }
                    }
                    bestdist = dist;
                    bestlength = currentlength;
                    if currentlength >= limit {
                        break 'search;
                    }
                }
            }

            if which_hash == WhichHash::Hash1
                && bestlength >= h.same[hpos] as usize
                && i32::from(h.val(WhichHash::Hash2)) == h.hash_val_at(p, WhichHash::Hash2)
            {
                which_hash = WhichHash::Hash2;
            }

            pp = p;
            p = h.prev_at(p, which_hash);
            if p == pp {
                break 'search;
            }
            dist += if p < pp { pp - p } else { WINDOW_SIZE - p + pp };
            chain_counter -= 1;
        }
        // On a deadline, keep the best match found so far.
        if dist < WINDOW_SIZE && chain_counter > 0 && soft(stop.check())?.is_none() {
            break;
        }
    }
    debug_assert!(
        bestlength <= limit,
        "find_longest_match_loop: bestlength={bestlength} > limit={limit}"
    );
    Ok((
        bestlength as u16,
        bestdist as u16,
        MAX_CHAIN_HITS - chain_counter,
    ))
}

// ---- LZ77 Store ----

#[derive(Clone, Copy)]
enum LitLen {
    Literal(u16),
    LengthDist(u16, u16),
}

impl LitLen {
    const fn size(&self) -> usize {
        match *self {
            Self::Literal(_) => 1,
            Self::LengthDist(len, _) => len as usize,
        }
    }
}

#[derive(Clone, Default)]
struct Lz77Store {
    litlens: Vec<LitLen>,
    pos: Vec<u32>,
}

impl Lz77Store {
    fn with_capacity(blocksize: usize) -> Self {
        let cap = blocksize / 2;
        Self {
            litlens: Vec::with_capacity(cap),
            pos: Vec::with_capacity(cap),
        }
    }

    fn reset(&mut self) {
        self.litlens.clear();
        self.pos.clear();
    }

    fn size(&self) -> usize {
        self.litlens.len()
    }

    /// Extract a sub-store covering lz77 indices `start..end`.
    fn sub_store(&self, start: usize, end: usize) -> Self {
        Self {
            litlens: self.litlens[start..end].to_vec(),
            pos: if self.pos.is_empty() {
                Vec::new()
            } else {
                self.pos[start..end].to_vec()
            },
        }
    }

    fn lit_len_dist(&mut self, length: u16, dist: u16, pos: usize) {
        let litlen = if dist == 0 {
            debug_assert!(
                (length as usize) < NUM_LL,
                "literal value out of range: {length}"
            );
            LitLen::Literal(length)
        } else {
            debug_assert!(
                length as usize >= MIN_MATCH && length as usize <= MAX_MATCH,
                "match length out of range: {length}"
            );
            LitLen::LengthDist(length, dist)
        };
        self.litlens.push(litlen);
        self.pos.push(pos as u32);
    }

    /// Greedy seed parse. `stop` is polled every `STOP_CHECK_INTERVAL` input
    /// positions. `Cancelled` aborts immediately; `TimedOut` finishes the
    /// remaining range as literals (the fastest valid store completion) so
    /// the caller can still return a coherent result.
    fn greedy(
        &mut self,
        in_data: &[u8],
        instart: usize,
        inend: usize,
        stop: Option<&dyn enough::Stop>,
    ) -> Result<(), enough::StopReason> {
        if instart == inend {
            return Ok(());
        }
        let windowstart = instart.saturating_sub(WINDOW_SIZE);
        let mut h = ZopfliHash::new();
        let arr = &in_data[..inend];
        h.warmup(arr, windowstart, inend);
        for i in windowstart..instart {
            h.update(arr, i);
        }

        // Use NoCache equivalent (just pass through to hash chain search)
        let mut i = instart;
        let mut prev_length: u32 = 0;
        let mut prev_match: u32 = 0;
        let mut match_available = false;
        let mut next_stop_check = i + super::STOP_CHECK_INTERVAL;
        let mut literal_tail = false;
        let mut chain_work = 0usize;

        while i < inend {
            if i >= next_stop_check {
                if soft(stop.check())?.is_none() {
                    literal_tail = true;
                    break;
                }
                next_stop_check = i + super::STOP_CHECK_INTERVAL;
            }
            h.update(arr, i);
            // A deadline inside the chain search returns the best match so far.
            let (leng, dist, steps) =
                find_longest_match_no_cache(&h, arr, i, inend, MAX_MATCH, stop)?;
            chain_work += steps;
            if chain_work >= CHAIN_WORK_BUDGET {
                chain_work = 0;
                if soft(stop.check())?.is_none() {
                    literal_tail = true;
                    break;
                }
            }
            let lengthscore = get_length_score(i32::from(leng), i32::from(dist));
            let prevlengthscore = get_length_score(prev_length as i32, prev_match as i32);

            if match_available {
                match_available = false;
                if lengthscore > prevlengthscore + 1 {
                    self.lit_len_dist(u16::from(arr[i - 1]), 0, i - 1);
                    if (lengthscore as usize) >= MIN_MATCH && (leng as usize) < MAX_MATCH {
                        match_available = true;
                        prev_length = u32::from(leng);
                        prev_match = u32::from(dist);
                        i += 1;
                        continue;
                    }
                } else {
                    let leng = prev_length as u16;
                    let dist = prev_match as u16;
                    self.lit_len_dist(leng, dist, i - 1);
                    for _ in 2..leng {
                        i += 1;
                        if i < inend {
                            h.update(arr, i);
                        }
                    }
                    i += 1;
                    continue;
                }
            } else if (lengthscore as usize) >= MIN_MATCH && (leng as usize) < MAX_MATCH {
                match_available = true;
                prev_length = u32::from(leng);
                prev_match = u32::from(dist);
                i += 1;
                continue;
            }

            if (lengthscore as usize) >= MIN_MATCH {
                self.lit_len_dist(leng, dist, i);
                let step = leng;
                for _ in 1..step {
                    i += 1;
                    if i < inend {
                        h.update(arr, i);
                    }
                }
            } else {
                self.lit_len_dist(u16::from(arr[i]), 0, i);
            }
            i += 1;
        }

        if literal_tail {
            // Flush a pending deferred match as a literal, then fill the rest
            // of the range so the store still covers [instart, inend).
            if match_available {
                self.lit_len_dist(u16::from(arr[i - 1]), 0, i - 1);
            }
            while i < inend {
                self.lit_len_dist(u16::from(arr[i]), 0, i);
                i += 1;
            }
        }
        Ok(())
    }

    fn store_from_path(&mut self, in_data: &[u8], instart: usize, path: &[(u16, u16)]) {
        let mut pos = instart;
        for &(length, dist) in path.iter().rev() {
            if length >= MIN_MATCH as u16 {
                self.lit_len_dist(length, dist, pos);
            } else {
                self.lit_len_dist(u16::from(in_data[pos]), 0, pos);
            }
            pos += length as usize;
        }
    }
}

fn find_longest_match_no_cache(
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    size: usize,
    limit: usize,
    stop: Option<&dyn Stop>,
) -> Result<(u16, u16, usize), StopReason> {
    if size - pos < MIN_MATCH {
        return Ok((0, 0, 0));
    }
    let limit = cmp::min(limit, size - pos);
    // Returns (length, dist)
    find_longest_match_loop(h, array, pos, size, limit, &mut None, stop)
}

const fn get_length_score(length: i32, distance: i32) -> i32 {
    if distance > 1024 { length - 1 } else { length }
}

// ---- Symbol Tables ----

fn get_length_symbol(length: usize) -> usize {
    DEFLATE_FIRST_LEN_SYM as usize + LENGTH_SLOT[length] as usize
}

fn get_dist_symbol(dist: u16) -> usize {
    get_offset_slot(dist as u32) as usize
}

fn get_length_symbol_extra_bits(sym: usize) -> u32 {
    DEFLATE_LENGTH_EXTRA_BITS[sym - DEFLATE_FIRST_LEN_SYM as usize] as u32
}

fn get_dist_symbol_extra_bits(dsym: usize) -> u32 {
    DEFLATE_OFFSET_EXTRA_BITS[dsym] as u32
}

// ---- Cost Model + SymbolStats ----

#[derive(Copy, Clone)]
struct SymbolStats {
    litlens: [usize; NUM_LL],
    dists: [usize; NUM_D],
    ll_symbols: [f64; NUM_LL],
    d_symbols: [f64; NUM_D],
}

impl Default for SymbolStats {
    fn default() -> Self {
        Self {
            litlens: [0; NUM_LL],
            dists: [0; NUM_D],
            ll_symbols: [0.0; NUM_LL],
            d_symbols: [0.0; NUM_D],
        }
    }
}

/// log2 of the positive integer-valued f64 counts used by the entropy
/// estimate in [`SymbolStats::calculate_entropy`].
///
/// With `std`, defers to [`f64::log2`]. Without it, uses [`log2_series`].
#[inline]
fn log2(x: f64) -> f64 {
    #[cfg(feature = "std")]
    {
        x.log2()
    }
    #[cfg(not(feature = "std"))]
    {
        log2_series(x)
    }
}

/// Deterministic log2 for positive integer-valued f64 inputs (symbol counts
/// and their sums — never zero, negative, NaN, or subnormal).
///
/// Extracts the exponent exactly from the bit pattern, then evaluates
/// `ln(m) = 2·atanh(z)` for the normalized mantissa `m ∈ [1, 2)` with
/// `z = (m − 1)/(m + 1) ∈ [0, 1/3)` as an odd polynomial through `z¹³`.
/// Absolute error is ≈1e-8 bits — five orders of magnitude below the
/// cost-model differences that change parse decisions. Pure arithmetic,
/// so results are identical on every platform.
#[cfg(any(test, not(feature = "std")))]
fn log2_series(x: f64) -> f64 {
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7FF) as i32 - 1023;
    let m = f64::from_bits((bits & 0x000F_FFFF_FFFF_FFFF) | (1023u64 << 52));
    let z = (m - 1.0) / (m + 1.0);
    let z2 = z * z;
    #[rustfmt::skip]
    let series = z * (1.0
        + z2 * (1.0 / 3.0
        + z2 * (1.0 / 5.0
        + z2 * (1.0 / 7.0
        + z2 * (1.0 / 9.0
        + z2 * (1.0 / 11.0
        + z2 * (1.0 / 13.0)))))));
    f64::from(e) + 2.0 * core::f64::consts::LOG2_E * series
}

impl SymbolStats {
    fn get_statistics(&mut self, store: &Lz77Store) {
        for &litlen in &store.litlens {
            match litlen {
                LitLen::Literal(lit) => self.litlens[lit as usize] += 1,
                LitLen::LengthDist(len, dist) => {
                    self.litlens[get_length_symbol(len as usize)] += 1;
                    self.dists[get_dist_symbol(dist)] += 1;
                }
            }
        }
        self.litlens[256] = 1;
        self.calculate_entropy();
    }

    fn calculate_entropy(&mut self) {
        fn calculate_and_store(count: &[usize], bitlengths: &mut [f64]) {
            let n = count.len();
            let sum: usize = count.iter().sum();
            let log2sum = log2(if sum == 0 { n } else { sum } as f64);
            for i in 0..n {
                if count[i] == 0 {
                    bitlengths[i] = log2sum;
                } else {
                    bitlengths[i] = log2sum - log2(count[i] as f64);
                }
            }
        }
        calculate_and_store(&self.litlens, &mut self.ll_symbols);
        calculate_and_store(&self.dists, &mut self.d_symbols);
    }

    /// Set frequencies from pre-computed counts and calculate entropy.
    fn set_frequencies(&mut self, ll_counts: &[usize; NUM_LL], d_counts: &[usize; NUM_D]) {
        self.litlens = *ll_counts;
        self.dists = *d_counts;
        self.litlens[256] = 1; // End symbol
        self.calculate_entropy();
    }

    fn randomize_stat_freqs(&mut self, state: &mut RanState) {
        fn randomize_freqs(freqs: &mut [usize], state: &mut RanState) {
            let n = freqs.len();
            for i in 0..n {
                if (state.random_marsaglia() >> 4).is_multiple_of(3) {
                    let index = state.random_marsaglia() as usize % n;
                    freqs[i] = freqs[index];
                }
            }
        }
        randomize_freqs(&mut self.litlens, state);
        randomize_freqs(&mut self.dists, state);
        self.litlens[256] = 1;
    }

    /// Build Huffman code lengths and use them as cost model.
    fn calculate_huffman_costs(&mut self, beststats: &SymbolStats, scratch: &mut HuffmanScratch) {
        let mut ll_counts = beststats.litlens;
        let mut d_counts = beststats.dists;
        optimize_huffman_for_rle_usize(&mut ll_counts);
        optimize_huffman_for_rle_usize(&mut d_counts);

        // Build code lengths via katajainen's optimal bounded package merge
        let ll_freqs: Vec<u32> = ll_counts.iter().map(|&c| c as u32).collect();
        let d_freqs: Vec<u32> = d_counts.iter().map(|&c| c as u32).collect();

        let mut ll_lens = [0u8; NUM_LL];
        make_huffman_lengths_optimal(NUM_LL, 15, &ll_freqs, &mut ll_lens, scratch);

        let mut d_lens = [0u8; NUM_D];
        make_huffman_lengths_optimal(NUM_D, 15, &d_freqs, &mut d_lens, scratch);

        for (i, &len) in ll_lens.iter().enumerate() {
            self.ll_symbols[i] = f64::from(len);
        }
        for (i, &len) in d_lens.iter().enumerate() {
            self.d_symbols[i] = f64::from(len);
        }
    }
}

/// Zopfli-style RLE smoothing on usize arrays.
fn optimize_huffman_for_rle_usize(counts: &mut [usize]) {
    // Convert to u32, apply zenflate's optimize_huffman_for_rle, convert back
    let mut u32_counts: Vec<u32> = counts.iter().map(|&c| c as u32).collect();
    optimize_huffman_for_rle(&mut u32_counts);
    for (dst, &src) in counts.iter_mut().zip(u32_counts.iter()) {
        *dst = src as usize;
    }
}

struct CostModel {
    ll_literal: [f32; 256],
    ll_length: [f32; MAX_MATCH + 1],
    d_cost: [f32; NUM_D],
}

impl CostModel {
    fn from_stats(stats: &SymbolStats) -> Self {
        let mut ll_literal = [0.0f32; 256];
        for (i, cost) in ll_literal.iter_mut().enumerate() {
            *cost = stats.ll_symbols[i] as f32;
        }

        let mut ll_length = [0.0f32; MAX_MATCH + 1];
        for (i, cost) in ll_length.iter_mut().enumerate().skip(3) {
            let lsym = get_length_symbol(i);
            *cost = (stats.ll_symbols[lsym] + f64::from(get_length_symbol_extra_bits(lsym))) as f32;
        }

        let mut d_cost = [0.0f32; NUM_D];
        for (dsym, cost) in d_cost.iter_mut().enumerate().take(30) {
            *cost = (stats.d_symbols[dsym] + f64::from(get_dist_symbol_extra_bits(dsym))) as f32;
        }

        Self {
            ll_literal,
            ll_length,
            d_cost,
        }
    }

    #[inline(always)]
    fn cost(&self, litlen: usize, dist: u16) -> f64 {
        if dist == 0 {
            f64::from(self.ll_literal[litlen])
        } else {
            f64::from(self.ll_length[litlen]) + f64::from(self.d_cost[get_dist_symbol(dist)])
        }
    }
}

fn add_weighed_stat_freqs(
    stats1: &SymbolStats,
    w1: f64,
    stats2: &SymbolStats,
    w2: f64,
) -> SymbolStats {
    let mut result = SymbolStats::default();
    for i in 0..NUM_LL {
        result.litlens[i] =
            (stats1.litlens[i] as f64 * w1 + stats2.litlens[i] as f64 * w2) as usize;
    }
    for i in 0..NUM_D {
        result.dists[i] = (stats1.dists[i] as f64 * w1 + stats2.dists[i] as f64 * w2) as usize;
    }
    result.litlens[256] = 1;
    result
}

// ---- RNG ----

#[derive(Default)]
struct RanState {
    m_w: u32,
    m_z: u32,
}

impl RanState {
    fn random_marsaglia(&mut self) -> u32 {
        self.m_z = 36969u32
            .wrapping_mul(self.m_z & 65535)
            .wrapping_add(self.m_z >> 16);
        self.m_w = 18000u32
            .wrapping_mul(self.m_w & 65535)
            .wrapping_add(self.m_w >> 16);
        (self.m_z << 16).wrapping_add(self.m_w)
    }
}

// ---- Forward DP ----

fn get_cost_model_min_cost(cost_model: &CostModel) -> f64 {
    const DSYMBOLS: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    let mut bestlength = 3;
    let mut mincost = f64::INFINITY;
    for i in 3..259 {
        let c = cost_model.cost(i, 1);
        if c < mincost {
            bestlength = i;
            mincost = c;
        }
    }
    let mut bestdist = 1u16;
    mincost = f64::INFINITY;
    for dsym in DSYMBOLS {
        let c = cost_model.cost(3, dsym);
        if c < mincost {
            bestdist = dsym;
            mincost = c;
        }
    }
    cost_model.cost(bestlength, bestdist)
}

#[allow(clippy::too_many_arguments)]
/// `stop` is polled every `STOP_CHECK_INTERVAL` input positions; on `Err` the
/// partial DP state is abandoned (the caller keeps the previous best store).
fn get_best_lengths(
    lmc: &mut MatchCache,
    in_data: &[u8],
    instart: usize,
    inend: usize,
    cost_model: &CostModel,
    h: &mut ZopfliHash,
    costs: &mut Vec<f32>,
    length_array: &mut Vec<u16>,
    dist_array: &mut Vec<u16>,
    sublen: &mut Vec<u16>,
    skip_hash: bool,
    stop: Option<&dyn enough::Stop>,
) -> Result<f64, enough::StopReason> {
    let blocksize = inend - instart;
    length_array.clear();
    length_array.resize(blocksize + 1, 0);
    dist_array.clear();
    dist_array.resize(blocksize + 1, 0);
    if instart == inend {
        return Ok(0.0);
    }
    let windowstart = instart.saturating_sub(WINDOW_SIZE);

    let arr = &in_data[..inend];
    if !skip_hash {
        // Only iteration 0 needs full hash chain setup.
        // On cached iterations (skip_hash=true), all match lookups return from
        // cache — neither hash chains nor the `same` array are needed.
        h.reset();
        h.warmup(arr, windowstart, inend);
        for i in windowstart..instart {
            h.update(arr, i);
        }
    }

    costs.resize(blocksize + 1, 0.0);
    for cost in costs.iter_mut().take(blocksize + 1).skip(1) {
        *cost = f32::INFINITY;
    }
    costs[0] = 0.0;

    let mut i = instart;
    sublen.resize(MAX_MATCH + 1, 0);
    let mincost = get_cost_model_min_cost(cost_model);
    let mut next_stop_check = i + super::STOP_CHECK_INTERVAL;
    let mut chain_work = 0usize;

    while i < inend {
        if i >= next_stop_check {
            stop.check()?;
            next_stop_check = i + super::STOP_CHECK_INTERVAL;
        }
        let mut j = i - instart;
        if !skip_hash {
            h.update(arr, i);
        }

        // Skip optimization for long repetitions.
        // Skip this shortcut on cached iterations — `same` is not maintained.
        if !skip_hash
            && h.same[i & WINDOW_MASK] > MAX_MATCH as u16 * 2
            && i > instart + MAX_MATCH + 1
            && i + MAX_MATCH * 2 + 1 < inend
            && h.same[(i - MAX_MATCH) & WINDOW_MASK] > MAX_MATCH as u16
        {
            let symbolcost = cost_model.cost(MAX_MATCH, 1);
            for _ in 0..MAX_MATCH {
                costs[j + MAX_MATCH] = costs[j] + symbolcost as f32;
                length_array[j + MAX_MATCH] = MAX_MATCH as u16;
                dist_array[j + MAX_MATCH] = 1;
                i += 1;
                j += 1;
                h.update(arr, i);
            }
        }

        let (longest_match, steps) = find_longest_match(
            lmc,
            h,
            arr,
            i,
            inend,
            instart,
            MAX_MATCH,
            &mut Some(sublen.as_mut_slice()),
            stop,
        )?;
        chain_work += steps;
        if chain_work >= CHAIN_WORK_BUDGET {
            stop.check()?;
            chain_work = 0;
        }
        let leng = longest_match.length;

        // Literal.
        if i < inend {
            let new_cost = cost_model.cost(arr[i] as usize, 0) + f64::from(costs[j]);
            if new_cost < f64::from(costs[j + 1]) {
                costs[j + 1] = new_cost as f32;
                length_array[j + 1] = 1;
                dist_array[j + 1] = 0;
            }
        }

        // Lengths.
        let kend = cmp::min(leng as usize, inend - i);
        if kend >= 3 {
            let base_cost = f64::from(costs[j]);
            let minimum = mincost + base_cost;
            let range = j + 3..j + kend + 1;
            let lengths = length_array[range.clone()].iter_mut();
            let distances = dist_array[range.clone()].iter_mut();
            let destinations = costs[range].iter_mut().zip(lengths).zip(distances);
            for (offset, (((destination, length), distance), &match_distance)) in
                destinations.zip(&sublen[3..=kend]).enumerate()
            {
                // Calling the cost model is expensive. Skip destinations already
                // reachable at the lowest possible cost of a match.
                if f64::from(*destination) <= minimum {
                    continue;
                }
                let match_length = offset + 3;
                let new_cost = cost_model.cost(match_length, match_distance) + base_cost;
                debug_assert!(new_cost >= 0.0);
                if new_cost < f64::from(*destination) {
                    *destination = new_cost as f32;
                    *length = match_length as u16;
                    *distance = match_distance;
                }
            }
        }
        i += 1;
    }

    Ok(f64::from(costs[blocksize]))
}

fn trace(size: usize, length_array: &[u16], dist_array: &[u16], path: &mut Vec<(u16, u16)>) {
    path.clear();
    if size == 0 {
        return;
    }
    let mut index = size;
    while index > 0 {
        let lai = length_array[index];
        let dai = dist_array[index];
        path.push((lai, dai));
        index -= lai as usize;
    }
}

/// Compute symbol frequencies directly from a trace path, without building an Lz77Store.
/// The path is in reverse order (end to start).
fn compute_frequencies_from_path(
    in_data: &[u8],
    instart: usize,
    path: &[(u16, u16)],
) -> DeflateFreqs {
    let mut freqs = DeflateFreqs::default();
    let mut pos = instart;
    for &(length, dist) in path.iter().rev() {
        if length >= MIN_MATCH as u16 {
            freqs.litlen[get_length_symbol(length as usize)] += 1;
            freqs.offset[get_dist_symbol(dist)] += 1;
        } else {
            freqs.litlen[in_data[pos] as usize] += 1;
        }
        pos += length as usize;
    }
    freqs.litlen[256] += 1; // End symbol
    freqs
}

// ---- Block Cost Estimation ----

/// Compute accurate dynamic block cost from LZ77 store histogram.
///
/// Uses multi-strategy Huffman optimization (3 RLE strategies + max-bits sweep)
/// with exhaustive precode flag search for accurate tree header cost.
/// This matches the quality of block encoding in `flush_block_best`, ensuring
/// block split decisions use the same cost model as final output.
// ---- Block Splitter ----
/// Precomputed symbol arrays and chunked prefix-sum histograms for fast range queries.
struct SplitHistograms {
    /// Litlen symbol for each LZ77 entry.
    ll_sym: Vec<u16>,
    peak_costs: Option<PeakSplitCosts>,
    /// Offset symbol for each LZ77 entry (0 for literals).
    d_sym: Vec<u16>,
    /// Chunked cumulative litlen histograms. Each chunk of NUM_LL u32 values
    /// covers CHUNK_SIZE entries. `ll_prefix[c * NUM_LL + s]` = count of symbol
    /// `s` in entries `0 .. c * CHUNK_SIZE`.
    ll_prefix: Vec<u32>,
    /// Chunked cumulative offset histograms.
    d_prefix: Vec<u32>,
}

struct PeakSplitCosts {
    byte_positions: Vec<usize>,
    static_codes: DeflateCodes,
}

const SPLIT_CHUNK: usize = 64;

impl SplitHistograms {
    fn build(store: &Lz77Store, peak: bool, stop: Option<&dyn Stop>) -> Result<Self, StopReason> {
        let n = store.size();
        let mut ll_sym = Vec::with_capacity(n);
        let mut byte_positions = peak.then(|| {
            let mut positions = Vec::with_capacity(n + 1);
            positions.push(0);
            positions
        });
        let mut byte_pos = 0;
        let mut d_sym = Vec::with_capacity(n);

        // Sentinel: u16::MAX means "literal, no offset symbol".
        const NO_DIST: u16 = u16::MAX;
        for batch in store.litlens.chunks(1 << 18) {
            stop.check()?;
            for &litlen in batch {
                if let Some(positions) = &mut byte_positions {
                    byte_pos += litlen.size();
                    positions.push(byte_pos);
                }
                match litlen {
                    LitLen::Literal(lit) => {
                        ll_sym.push(lit);
                        d_sym.push(NO_DIST);
                    }
                    LitLen::LengthDist(len, dist) => {
                        ll_sym.push(get_length_symbol(len as usize) as u16);
                        d_sym.push(get_dist_symbol(dist) as u16);
                    }
                }
            }
        }

        // Build prefix-sum histograms at every SPLIT_CHUNK boundary.
        // Entry [c] represents cumulative counts for entries 0..c*SPLIT_CHUNK.
        let num_chunks = n / SPLIT_CHUNK + 1; // +1 for the final partial chunk
        let mut ll_prefix = vec![0u32; (num_chunks + 1) * NUM_LL];
        let mut d_prefix = vec![0u32; (num_chunks + 1) * NUM_D];

        let mut ll_running = [0u32; NUM_LL];
        let mut d_running = [0u32; NUM_D];

        for c in 0..num_chunks {
            if c & 1023 == 0 {
                stop.check()?;
            }
            let start = c * SPLIT_CHUNK;
            let end = core::cmp::min(start + SPLIT_CHUNK, n);
            for i in start..end {
                ll_running[ll_sym[i] as usize] += 1;
                if d_sym[i] != NO_DIST {
                    d_running[d_sym[i] as usize] += 1;
                }
            }
            let offset_ll = (c + 1) * NUM_LL;
            ll_prefix[offset_ll..offset_ll + NUM_LL].copy_from_slice(&ll_running);
            let offset_d = (c + 1) * NUM_D;
            d_prefix[offset_d..offset_d + NUM_D].copy_from_slice(&d_running);
        }

        let peak_costs = byte_positions.map(|byte_positions| {
            let mut static_freqs = DeflateFreqs::default();
            let mut static_codes = DeflateCodes::default();
            super::block::init_static_codes(&mut static_freqs, &mut static_codes);
            PeakSplitCosts {
                byte_positions,
                static_codes,
            }
        });
        Ok(Self {
            ll_sym,
            peak_costs,
            d_sym,
            ll_prefix,
            d_prefix,
        })
    }

    /// Get the histogram for range [lstart, lend).
    fn histogram(&self, lstart: usize, lend: usize, freqs: &mut DeflateFreqs) {
        const NO_DIST: u16 = u16::MAX;
        freqs.litlen.fill(0);
        freqs.offset.fill(0);

        // Find chunk boundaries
        let chunk_start = lstart.div_ceil(SPLIT_CHUNK); // first full chunk >= lstart
        let chunk_end = lend / SPLIT_CHUNK; // last full chunk < lend

        if chunk_start <= chunk_end {
            // Bulk: subtract prefix sums
            let cs = chunk_start * NUM_LL;
            let ce = chunk_end * NUM_LL;
            for s in 0..NUM_LL {
                freqs.litlen[s] = self.ll_prefix[ce + s] - self.ll_prefix[cs + s];
            }
            let ds = chunk_start * NUM_D;
            let de = chunk_end * NUM_D;
            for s in 0..NUM_D {
                freqs.offset[s] = self.d_prefix[de + s] - self.d_prefix[ds + s];
            }

            // Add partial entries before first chunk boundary
            for i in lstart..core::cmp::min(chunk_start * SPLIT_CHUNK, lend) {
                freqs.litlen[self.ll_sym[i] as usize] += 1;
                let d = self.d_sym[i];
                if d != NO_DIST {
                    freqs.offset[d as usize] += 1;
                }
            }

            // Add partial entries after last chunk boundary
            for i in (chunk_end * SPLIT_CHUNK)..lend {
                freqs.litlen[self.ll_sym[i] as usize] += 1;
                let d = self.d_sym[i];
                if d != NO_DIST {
                    freqs.offset[d as usize] += 1;
                }
            }
        } else {
            // Range is smaller than one chunk — just iterate
            for i in lstart..lend {
                freqs.litlen[self.ll_sym[i] as usize] += 1;
                let d = self.d_sym[i];
                if d != NO_DIST {
                    freqs.offset[d as usize] += 1;
                }
            }
        }

        freqs.litlen[256] += 1; // end symbol
    }

    fn block_cost(
        &self,
        lstart: usize,
        lend: usize,
        freqs: &mut DeflateFreqs,
        scratch: &mut HuffmanScratch,
    ) -> f64 {
        self.histogram(lstart, lend, freqs);
        let Some(peak) = &self.peak_costs else {
            return f64::from(block_cost_simple(freqs, scratch));
        };
        let bytes = peak.byte_positions[lend] - peak.byte_positions[lstart];
        let stored = bytes as u64 * 8 + bytes.div_ceil(65535).max(1) as u64 * 40;
        let fixed = 3 + super::block::block_symbol_cost(
            freqs,
            &peak.static_codes.lens_litlen,
            &peak.static_codes.lens_offset,
        );
        let upper = u64::from(fixed).min(stored) as u32;
        // Tiny fixed/stored blocks cannot be beaten by even a minimal dynamic header.
        if upper <= 29 {
            return f64::from(upper);
        }
        f64::from(upper.min(block_cost_split(freqs, scratch)))
    }
}

fn find_minimum<F: FnMut(usize) -> f64>(
    mut f: F,
    start: usize,
    end: usize,
    peak: bool,
    stop: Option<&dyn Stop>,
) -> Result<(usize, f64), StopReason> {
    let exhaustive_limit = if peak { 48 } else { 10 };
    if end - start < exhaustive_limit {
        let mut best = f64::INFINITY;
        let mut result = start;
        for (n, i) in (start..end).enumerate() {
            if n & 31 == 0 {
                stop.check()?;
            }
            let v = f(i);
            if v < best {
                best = v;
                result = i;
            }
        }
        Ok((result, best))
    } else {
        let mut start = start;
        let mut end = end;
        const NUM: usize = 9;
        let mut p = [0; NUM];
        let mut vp = [0.0; NUM];
        let mut lastbest = f64::INFINITY;
        let mut pos = start;

        while end - start > NUM && (!peak || end - start >= exhaustive_limit) {
            let mut besti = 0;
            let mut best = f64::INFINITY;
            let multiplier = (end - start) / (NUM + 1);
            for i in 0..NUM {
                p[i] = start + (i + 1) * multiplier;
                // Each probe evaluates two block_cost passes over the current
                // range — O(range) work per call.
                stop.check()?;
                vp[i] = f(p[i]);
                if vp[i] < best {
                    best = vp[i];
                    besti = i;
                }
            }
            if best > lastbest {
                break;
            }
            start = if besti == 0 { start } else { p[besti - 1] };
            end = if besti == NUM - 1 { end } else { p[besti + 1] };
            pos = p[besti];
            lastbest = best;
        }
        if !peak || end - start >= exhaustive_limit {
            return Ok((pos, lastbest));
        }
        for (n, i) in (start..end).enumerate() {
            if n & 31 == 0 {
                stop.check()?;
            }
            let cost = f(i);
            if cost < lastbest {
                pos = i;
                lastbest = cost;
            }
        }
        Ok((pos, lastbest))
    }
}

fn blocksplit_lz77(
    lz77: &Lz77Store,
    maxblocks: u16,
    splitpoints: &mut Vec<usize>,
    peak: bool,
    stop: Option<&dyn Stop>,
) -> Result<(), StopReason> {
    if lz77.size() < 10 {
        return Ok(());
    }

    // Precompute symbol arrays and chunked prefix histograms for O(CHUNK) range queries.
    // On a deadline: no splits (one block is a valid encoding).
    let Some(histograms) = soft(SplitHistograms::build(lz77, peak, stop))? else {
        return Ok(());
    };
    let mut freqs = DeflateFreqs::default();

    let mut numblocks = 1u32;
    let mut done = vec![0u8; lz77.size()];
    let mut lstart = 0;
    let mut lend = lz77.size();
    let mut scratch = HuffmanScratch::new();

    while maxblocks != 0 && numblocks < u32::from(maxblocks) {
        // On a deadline, keep the splits found so far.
        if soft(stop.check())?.is_none() {
            return Ok(());
        }
        let Some((llpos, splitcost)) = soft(find_minimum(
            |i| {
                histograms.block_cost(lstart, i, &mut freqs, &mut scratch)
                    + histograms.block_cost(i, lend, &mut freqs, &mut scratch)
            },
            lstart + 1,
            lend,
            peak,
            stop,
        ))?
        else {
            return Ok(());
        };
        let origcost = histograms.block_cost(lstart, lend, &mut freqs, &mut scratch);

        if splitcost > origcost || llpos == lstart + 1 || llpos == lend {
            done[lstart] = 1;
        } else {
            splitpoints.push(llpos);
            splitpoints.sort_unstable();
            numblocks += 1;
        }

        // Find largest splittable block
        let mut longest = 0;
        let mut found = false;
        let mut last = 0;
        for &item in splitpoints.iter() {
            if done[last] == 0 && item - last > longest {
                lstart = last;
                lend = item;
                longest = item - last;
                found = true;
            }
            last = item;
        }
        let end = lz77.size() - 1;
        if done[last] == 0 && end - last > longest {
            lstart = last;
            lend = end;
            found = true;
        }
        if !found || lend - lstart < 10 {
            break;
        }
    }
    Ok(())
}

fn blocksplit(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    maxblocks: u16,
    splitpoints: &mut Vec<usize>,
    peak: bool,
    stop: Option<&dyn enough::Stop>,
) -> Result<(Lz77Store, Vec<usize>), enough::StopReason> {
    splitpoints.clear();
    let mut store = Lz77Store::with_capacity(inend - instart);
    store.greedy(in_data, instart, inend, stop)?;

    let mut lz77splitpoints = Vec::with_capacity(maxblocks as usize);
    // Only cancellation errors; a deadline returns the splits found so far.
    blocksplit_lz77(&store, maxblocks, &mut lz77splitpoints, peak, stop)?;

    let nlz77points = lz77splitpoints.len();
    let mut pos = instart;
    if nlz77points > 0 {
        for (i, item) in store.litlens.iter().enumerate() {
            let length = item.size();
            if lz77splitpoints[splitpoints.len()] == i {
                splitpoints.push(pos);
                if splitpoints.len() == nlz77points {
                    break;
                }
            }
            pos += length;
        }
    }
    Ok((store, lz77splitpoints))
}

// ---- Squeeze Loop ----

fn lz77_optimal(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    iterations: u64,
    seed: Option<&Lz77Store>,
    stop: Option<&dyn enough::Stop>,
) -> Result<Lz77Store, CompressionError> {
    if let Some(seed) = seed
        && soft(stop.check())?.is_none()
    {
        return Ok(seed.clone());
    }
    let blocksize = inend - instart;
    let mut lmc = MatchCache::new(blocksize);
    let mut currentstore = Lz77Store::with_capacity(blocksize);
    let mut outputstore = Lz77Store::default();
    let mut huff_scratch = HuffmanScratch::new();

    // Initial greedy seed
    if let Some(seed) = seed {
        currentstore.clone_from(seed);
    } else {
        currentstore
            .greedy(in_data, instart, inend, stop)
            .map_err(CompressionError::Stopped)?;
    }
    let mut stats = SymbolStats::default();
    stats.get_statistics(&currentstore);
    outputstore.clone_from(&currentstore);

    let parse_cost: fn(&DeflateFreqs, &mut HuffmanScratch) -> u32 = if iterations >= PEAK_ITERATIONS
    {
        block_cost_best
    } else {
        block_cost_simple
    };

    let mut bestcost = {
        let mut freqs = DeflateFreqs::default();
        for &litlen in &currentstore.litlens {
            match litlen {
                LitLen::Literal(lit) => freqs.litlen[lit as usize] += 1,
                LitLen::LengthDist(len, dist) => {
                    freqs.litlen[get_length_symbol(len as usize)] += 1;
                    freqs.offset[get_dist_symbol(dist)] += 1;
                }
            }
        }
        freqs.litlen[256] += 1;
        f64::from(parse_cost(&freqs, &mut huff_scratch))
    };

    let mut h = ZopfliHash::new();
    let mut costs = Vec::with_capacity(inend - instart + 1);
    let mut length_array = Vec::new();
    let mut dist_array = Vec::new();
    let mut sublen = Vec::new();
    let mut path_buf = Vec::new();

    let mut beststats = SymbolStats::default();
    let mut lastcost = 0.0;

    let mut ran_state = RanState {
        m_w: (blocksize as u32).wrapping_mul(0x9E3779B9).wrapping_add(1),
        m_z: (blocksize as u32).wrapping_mul(0x9E3779B9).wrapping_add(2),
    };
    let mut lastrandomstep = u64::MAX;
    let mut diversification_attempts: u64 = 0;
    let mut checkpoint: Option<SymbolStats> = None;

    let mut current_iteration: u64 = 0;
    // Longer schedules run every requested iteration. The shortest schedule may
    // finish early after sustained stagnation, but never before half of it is complete.
    let max_iterations_without_improvement = if iterations <= 15 { 6 } else { u64::MAX };

    let mut iterations_without_improvement: u64 = 0;
    let mut finish_requested = false;

    loop {
        // Check cooperative cancellation
        // A deadline returns the best store so far.
        if soft(stop.check())?.is_none() {
            break;
        }

        // Enhanced: milestone RLE at iteration 29
        if current_iteration == 29 {
            stats.calculate_huffman_costs(&beststats, &mut huff_scratch);
        }

        let cost_model = CostModel::from_stats(&stats);
        // After the first iteration populates the match cache, skip hash chain
        // updates on subsequent iterations if the cache has complete sublen data.
        let skip_hash = current_iteration > 0 && lmc.is_sublen_complete();
        // Run DP forward pass + trace without building an Lz77Store.
        // Frequencies and block cost are computed directly from the path.
        if soft(get_best_lengths(
            &mut lmc,
            in_data,
            instart,
            inend,
            &cost_model,
            &mut h,
            &mut costs,
            &mut length_array,
            &mut dist_array,
            &mut sublen,
            skip_hash,
            stop,
        ))?
        .is_none()
            || soft(stop.check())?.is_none()
        {
            break;
        }
        trace(inend - instart, &length_array, &dist_array, &mut path_buf);
        let freqs = compute_frequencies_from_path(in_data, instart, &path_buf);
        let cost = f64::from(parse_cost(&freqs, &mut huff_scratch));

        if cost < bestcost {
            iterations_without_improvement = 0;
            // Build full store only on improvement (needed for block splitting later)
            outputstore.reset();
            outputstore.store_from_path(in_data, instart, &path_buf);
            if soft(stop.check())?.is_none() {
                break;
            }
            beststats = stats;
            bestcost = cost;

            if lastrandomstep != u64::MAX && checkpoint.is_none() {
                checkpoint = Some(beststats);
            }
        } else {
            iterations_without_improvement += 1;
            let completed_iterations = current_iteration + 1;
            if iterations_without_improvement >= max_iterations_without_improvement
                && completed_iterations >= iterations.div_ceil(2)
            {
                finish_requested = true;
            }
        }

        current_iteration += 1;
        if current_iteration >= iterations || finish_requested {
            // Ultra post-processing pass
            if current_iteration > 4 {
                // Try the previous model first, then fit to the selected parse.
                for from_parse in [false, true]
                    .into_iter()
                    .take(1 + usize::from(iterations >= PEAK_ITERATIONS))
                {
                    let mut ultra_stats = SymbolStats::default();
                    let mut parse_stats = SymbolStats::default();
                    let model = if from_parse {
                        parse_stats.get_statistics(&outputstore);
                        &parse_stats
                    } else {
                        &beststats
                    };
                    ultra_stats.calculate_huffman_costs(model, &mut huff_scratch);
                    if from_parse {
                        for cost in ultra_stats
                            .ll_symbols
                            .iter_mut()
                            .chain(&mut ultra_stats.d_symbols)
                        {
                            if *cost == 0.0 {
                                *cost = 15.0;
                            }
                        }
                    }
                    let cost_model = CostModel::from_stats(&ultra_stats);
                    let ultra_skip_hash = lmc.is_sublen_complete();
                    // Final pass; a deadline skips it.
                    if soft(get_best_lengths(
                        &mut lmc,
                        in_data,
                        instart,
                        inend,
                        &cost_model,
                        &mut h,
                        &mut costs,
                        &mut length_array,
                        &mut dist_array,
                        &mut sublen,
                        ultra_skip_hash,
                        stop,
                    ))?
                    .is_some()
                        && soft(stop.check())?.is_some()
                    {
                        trace(inend - instart, &length_array, &dist_array, &mut path_buf);
                        let ultra_freqs =
                            compute_frequencies_from_path(in_data, instart, &path_buf);
                        let ultra_cost = f64::from(parse_cost(&ultra_freqs, &mut huff_scratch));
                        if ultra_cost < bestcost {
                            outputstore.reset();
                            outputstore.store_from_path(in_data, instart, &path_buf);
                            bestcost = ultra_cost;
                        }
                    }
                }
            }
            break;
        }

        let laststats = stats;
        // Convert DeflateFreqs (u32) to SymbolStats (usize) frequencies
        let mut ll_counts = [0usize; NUM_LL];
        let mut d_counts = [0usize; NUM_D];
        for (i, &c) in freqs.litlen.iter().enumerate() {
            ll_counts[i] = c as usize;
        }
        for (i, &c) in freqs.offset.iter().enumerate() {
            d_counts[i] = c as usize;
        }
        stats.set_frequencies(&ll_counts, &d_counts);

        if lastrandomstep != u64::MAX {
            stats = add_weighed_stat_freqs(&stats, 1.0, &laststats, 0.5);
            stats.calculate_entropy();
        }

        if current_iteration > 5 && (cost - lastcost).abs() < f64::EPSILON {
            if diversification_attempts < 3 {
                diversification_attempts += 1;
                stats = beststats;
                stats.randomize_stat_freqs(&mut ran_state);
                stats.calculate_entropy();
                lastrandomstep = current_iteration;
            } else if diversification_attempts >= 3 {
                if let Some(cp) = checkpoint.take() {
                    stats = cp;
                    stats.calculate_entropy();
                } else {
                    stats = beststats;
                    stats.randomize_stat_freqs(&mut ran_state);
                    stats.calculate_entropy();
                    lastrandomstep = current_iteration;
                }
            }
        }
        lastcost = cost;
    }
    Ok(outputstore)
}

// ---- Public entry point ----

/// Full-optimal state (heap-allocated to avoid stack overflow).
pub(crate) struct FullOptimalState {
    iterations: u64,
}

impl Clone for FullOptimalState {
    fn clone(&self) -> Self {
        Self {
            iterations: self.iterations,
        }
    }
}

impl FullOptimalState {
    pub fn new(iterations: u64) -> Box<Self> {
        Box::new(Self { iterations })
    }

    pub fn iterations(&self) -> u64 {
        self.iterations
    }
}

/// Compress a block using the full-optimal (Zopfli) parser.
///
/// Supports cooperative cancellation via the `stop` token. On timeout,
/// returns the best result found so far. On cancel, returns an error.
pub(crate) fn compress_full_optimal(
    os: &mut OutputBitstream<'_>,
    input: &[u8],
    iterations: u64,
    is_final: bool,
    ctl: super::budget::Control<'_>,
) -> Result<(), CompressionError> {
    if input.is_empty() {
        return Ok(());
    }
    let stop = ctl.stop;

    // Phase 1: Initial byte-based block splitting
    let maxblocks = 15u16;
    let peak = iterations >= PEAK_ITERATIONS;
    let mut byte_splitpoints = Vec::new();
    let (seed_store, seed_lz_splitpoints) = blocksplit(
        input,
        0,
        input.len(),
        maxblocks,
        &mut byte_splitpoints,
        peak,
        stop,
    )
    .map_err(CompressionError::Stopped)?;

    // Build block boundaries from byte split points
    let mut boundaries = Vec::with_capacity(byte_splitpoints.len() + 2);
    boundaries.push(0usize);
    for &sp in &byte_splitpoints {
        boundaries.push(sp);
    }
    boundaries.push(input.len());

    let mut seed_lz_boundaries = Vec::with_capacity(seed_lz_splitpoints.len() + 2);
    seed_lz_boundaries.push(0usize);
    seed_lz_boundaries.extend(seed_lz_splitpoints);
    seed_lz_boundaries.push(seed_store.size());

    // Phase 2: LZ77-optimize each block and concatenate
    let mut combined_lz77 = Lz77Store::with_capacity(input.len());
    let mut lz77_splitpoints = Vec::with_capacity(byte_splitpoints.len());

    for (block_index, window) in boundaries.windows(2).enumerate() {
        let block_start = window[0];
        let block_end = window[1];
        let seed = seed_store.sub_store(
            seed_lz_boundaries[block_index],
            seed_lz_boundaries[block_index + 1],
        );

        let store = lz77_optimal(input, block_start, block_end, iterations, Some(&seed), stop)?;

        // Append to combined store
        for &litlen in &store.litlens {
            combined_lz77.litlens.push(litlen);
        }

        // Record split point (all but last block)
        if block_end < input.len() {
            lz77_splitpoints.push(combined_lz77.size());
        }
        ctl.advance(block_end - block_start);
    }

    // Phase 3: Second block split attempt on the LZ77 data (matches zenzop)
    let npoints = byte_splitpoints.len();
    if (npoints > 1 || peak) && soft(stop.check())?.is_some() {
        let mut splitpoints2 = Vec::with_capacity(npoints);
        // Only cancellation errors; a deadline returns the splits found so far.
        blocksplit_lz77(&combined_lz77, maxblocks, &mut splitpoints2, peak, stop)?;

        // Compare costs of both splits
        let mut scratch = HuffmanScratch::new();
        // On a deadline the costs come back as None and the phase-2 split stays.
        let cost1 = soft(calculate_split_cost(
            &combined_lz77,
            &lz77_splitpoints,
            &mut scratch,
            peak,
            stop,
        ))?;
        let cost2 = soft(calculate_split_cost(
            &combined_lz77,
            &splitpoints2,
            &mut scratch,
            peak,
            stop,
        ))?;
        if let (Some(cost1), Some(cost2)) = (cost1, cost2)
            && cost2 < cost1
        {
            lz77_splitpoints = splitpoints2;
        }
    }

    // Phase 4: Flush blocks using the best split
    let mut block_ranges = Vec::with_capacity(lz77_splitpoints.len() + 1);
    let mut last = 0;
    for &sp in &lz77_splitpoints {
        block_ranges.push((last, sp));
        last = sp;
    }
    block_ranges.push((last, combined_lz77.size()));

    // We need to track byte offsets for each LZ77 block
    let mut byte_offset = 0usize;
    for (bi, &(lz_start, lz_end)) in block_ranges.iter().enumerate() {
        let is_final_block = is_final && bi == block_ranges.len() - 1;

        // Extract the sub-store for this block
        let sub_store = combined_lz77.sub_store(lz_start, lz_end);

        // Calculate byte length of this sub-store
        let block_byte_len: usize = sub_store.litlens.iter().map(|ll| ll.size()).sum();

        flush_lz77_block(os, &input[byte_offset..], 0, &sub_store, is_final_block);
        byte_offset += block_byte_len;
    }
    Ok(())
}

/// Calculate the total block cost for a given set of LZ77 split points.
fn calculate_split_cost(
    lz77: &Lz77Store,
    splitpoints: &[usize],
    scratch: &mut HuffmanScratch,
    peak: bool,
    stop: Option<&dyn Stop>,
) -> Result<f64, StopReason> {
    let histograms = SplitHistograms::build(lz77, peak, stop)?;
    let mut freqs = DeflateFreqs::default();
    let mut block_cost = |start, end| {
        let Some(peak) = &histograms.peak_costs else {
            return histograms.block_cost(start, end, &mut freqs, scratch);
        };
        histograms.histogram(start, end, &mut freqs);
        let fixed = 3 + super::block::block_symbol_cost(
            &freqs,
            &peak.static_codes.lens_litlen,
            &peak.static_codes.lens_offset,
        );
        f64::from(fixed.min(block_cost_best(&freqs, scratch)))
    };
    let mut cost = 0.0;
    let mut last = 0;
    for &sp in splitpoints {
        cost += block_cost(last, sp);
        last = sp;
    }
    cost += block_cost(last, lz77.size());
    Ok(cost)
}

/// Convert an Lz77Store to zenflate's Sequence format and flush through the block encoder.
///
/// GUARD (issue #7): a single DEFLATE block here must keep every literal run
/// strictly below `SEQ_LITRUNLEN_MASK` (2^23 - 1). The run count is packed
/// into the low 23 bits of `Sequence::litrunlen_and_length`; an overflowing
/// run bleeds into the 9-bit length field, and the garbage length indexes
/// codeword slots the Huffman tables never filled — emitted as ZERO bits,
/// silently corrupting the stream. Matchless data (unique trigrams) parses
/// as one giant literal run, so any store above the cap is subdivided into
/// multiple blocks here, at the leaf, where every caller is protected.
/// DEFLATE permits any block count; the cost is one block header per 2^22
/// items.
fn flush_lz77_block(
    os: &mut OutputBitstream<'_>,
    input: &[u8],
    block_start: usize,
    store: &Lz77Store,
    is_final_block: bool,
) {
    const MAX_ITEMS_PER_BLOCK: usize = 1 << 22;
    if store.size() > MAX_ITEMS_PER_BLOCK {
        let mut item_start = 0usize;
        let mut byte_offset = block_start;
        while item_start < store.size() {
            let item_end = (item_start + MAX_ITEMS_PER_BLOCK).min(store.size());
            let sub = store.sub_store(item_start, item_end);
            let last = item_end == store.size();
            flush_lz77_block_one(os, input, byte_offset, &sub, is_final_block && last);
            byte_offset += sub.litlens.iter().map(|ll| ll.size()).sum::<usize>();
            item_start = item_end;
        }
        return;
    }
    flush_lz77_block_one(os, input, block_start, store, is_final_block);
}

/// Flush exactly one DEFLATE block (store size pre-capped by the wrapper).
fn flush_lz77_block_one(
    os: &mut OutputBitstream<'_>,
    input: &[u8],
    block_start: usize,
    store: &Lz77Store,
    is_final_block: bool,
) {
    let block_data = &input[block_start..];
    let mut block_length = 0usize;

    // Build frequency tables
    let mut freqs = DeflateFreqs::default();
    for &litlen in &store.litlens {
        match litlen {
            LitLen::Literal(lit) => {
                freqs.litlen[lit as usize] += 1;
            }
            LitLen::LengthDist(len, dist) => {
                let len_slot = LENGTH_SLOT[len as usize] as usize;
                freqs.litlen[DEFLATE_FIRST_LEN_SYM as usize + len_slot] += 1;
                freqs.offset[get_offset_slot(dist as u32) as usize] += 1;
            }
        }
        block_length += litlen.size();
    }
    freqs.litlen[DEFLATE_END_OF_BLOCK as usize] += 1;

    // Build sequences
    let mut sequences = Vec::with_capacity(store.size() + 1);
    let mut litrunlen = 0u32;
    for &litlen in &store.litlens {
        match litlen {
            LitLen::Literal(_) => {
                litrunlen += 1;
            }
            LitLen::LengthDist(len, dist) => {
                let offset_slot = get_offset_slot(dist as u32);
                let seq = Sequence {
                    litrunlen_and_length: litrunlen
                        | ((len as u32) << super::sequences::SEQ_LENGTH_SHIFT),
                    offset: dist,
                    offset_slot: offset_slot as u16,
                };
                sequences.push(seq);
                litrunlen = 0;
            }
        }
    }
    // Final sequence (end-of-block marker with remaining literals)
    sequences.push(Sequence {
        litrunlen_and_length: litrunlen,
        offset: 0,
        offset_slot: 0,
    });

    // Build Huffman codes with multi-strategy optimization
    let mut codes = DeflateCodes::default();
    make_huffman_codes_best(&freqs, &mut codes);

    // Also build static codes for comparison
    let mut static_freqs = DeflateFreqs::default();
    let mut static_codes = DeflateCodes::default();
    super::block::init_static_codes(&mut static_freqs, &mut static_codes);

    // Flush through zenflate's block encoder
    flush_block_best(
        os,
        block_data,
        block_length,
        BlockOutput::Sequences(&sequences),
        &freqs,
        &codes,
        &static_codes,
        is_final_block,
    );
}

#[cfg(all(test, feature = "std"))]
mod tests {
    /// Regression for issue #7: a literal run >= 2^23 items overflowed the
    /// 23-bit litrunlen field in `Sequence::litrunlen_and_length`, bleeding
    /// into the 9-bit length field; the garbage length indexed codeword
    /// slots the Huffman tables never filled and was emitted as ZERO bits —
    /// a silently corrupt DEFLATE stream returned as success.
    ///
    /// Reaching the Sequences emit arm needs the dynamic-Huffman cost to
    /// beat the uncompressed block (pure incompressible literals pick the
    /// uncompressed arm and dodge the bug), so the store carries a large
    /// match-compressible prefix followed by a >2^23-item literal run — the
    /// shape a real optimal parse produces for repetitive data followed by
    /// unique-trigram data. The leaf guard in `flush_lz77_block` now
    /// subdivides oversized stores into multiple blocks.
    #[test]
    fn flush_survives_literal_run_over_23_bits() {
        use super::super::bitstream::OutputBitstream;
        use super::{Lz77Store, flush_lz77_block};

        const LITS: usize = (1 << 23) + 4096;
        const MATCHES: usize = 40_000; // x258 bytes of 'A'
        let match_bytes = 1 + MATCHES * 258;

        let mut input = Vec::with_capacity(match_bytes + LITS);
        input.resize(match_bytes, b'A');
        let mut state = 0x2468_ACE1u32;
        for _ in 0..LITS {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            input.push((state >> 24) as u8);
        }

        let mut store = Lz77Store::with_capacity(MATCHES + LITS + 1);
        store.litlens.push(super::LitLen::Literal(u16::from(b'A')));
        for _ in 0..MATCHES {
            store.litlens.push(super::LitLen::LengthDist(258, 1));
        }
        for &b in &input[match_bytes..] {
            store.litlens.push(super::LitLen::Literal(u16::from(b)));
        }

        // Matches compress ~10.3 MB to almost nothing; literals stay ~1:1.
        let mut out = vec![0u8; input.len()];
        let written = {
            let mut os = OutputBitstream::new(&mut out);
            flush_lz77_block(&mut os, &input, 0, &store, true);
            assert!(!os.overflow, "bitstream overflow");
            if os.bitcount > 0 {
                os.buf[os.pos] = os.bitbuf as u8;
                os.pos += 1;
            }
            os.pos
        };
        // The ~10.3 MB match prefix must have compressed to almost nothing
        // (its sub-block takes the dynamic/Sequences arm), leaving roughly
        // the literal payload. Pre-fix, the whole store went through ONE
        // Sequences block whose overflowed final sequence corrupted the
        // stream; post-fix the capped sub-blocks may individually pick the
        // uncompressed arm for the incompressible literal tail — both are
        // valid, the roundtrip below is the real oracle.
        assert!(
            written < LITS + LITS / 8,
            "match prefix did not compress (written {written}) — the \
             Sequences path was not exercised"
        );

        let mut d = crate::Decompressor::new();
        let mut round = vec![0u8; input.len()];
        let res = d
            .deflate_decompress(&out[..written], &mut round, enough::Unstoppable)
            .expect("issue #7 stream must decompress");
        assert_eq!(res.output_written, input.len());
        assert_eq!(round, input, "roundtrip bytes differ");
    }

    fn sublen_with_run_ends(ends: &[usize]) -> [u16; super::MAX_MATCH + 1] {
        let mut sublen = [1u16; super::MAX_MATCH + 1];
        let mut start = 3;
        for (index, &end) in ends.iter().enumerate() {
            let dist = (index + 1) as u16;
            for item in sublen.iter_mut().take(end + 1).skip(start) {
                *item = dist;
            }
            start = end + 1;
        }
        sublen
    }

    #[test]
    fn match_cache_accepts_exactly_full_sublen_entries() {
        let mut cache = super::MatchCache::new(1);
        let entries = cache.cache_length;
        let length = 4 + 2 * entries;
        let mut ends: Vec<usize> = (0..entries - 1).map(|i| 4 + 2 * i).collect();
        ends.push(length);
        let full = sublen_with_run_ends(&ends);
        cache.store_sublen(&full, 0, length);
        assert!(cache.is_sublen_complete());
        assert_eq!(cache.max_sublen(0), length as u32);

        let mut overflow_ends: Vec<usize> = (0..entries - 1).map(|i| 4 + 2 * i).collect();
        overflow_ends.push(length - 1);
        overflow_ends.push(length);
        let overflowing = sublen_with_run_ends(&overflow_ends);
        let mut cache = super::MatchCache::new(1);
        cache.store_sublen(&overflowing, 0, length);
        assert!(!cache.is_sublen_complete());
    }

    /// The no_std series impl must agree with std's f64::log2 to well below
    /// the precision that could flip a cost-model comparison.
    #[test]
    fn log2_series_matches_std() {
        let mut worst = 0.0f64;
        // Every count a 64 KiB block could produce, plus large sums.
        for n in (1u64..=70_000).chain([1 << 20, 1 << 26, (1 << 32) - 1, 1 << 40]) {
            let x = n as f64;
            let err = (super::log2_series(x) - x.log2()).abs();
            if err > worst {
                worst = err;
            }
        }
        assert!(worst < 1e-7, "worst log2_series error {worst:e}");
    }

    /// Returns `Err(reason)` on the n-th `check()` call — a deterministic
    /// stand-in for a cancellation source / deadline firing mid-operation.
    struct FailAfter {
        n: u32,
        count: core::sync::atomic::AtomicU32,
        reason: enough::StopReason,
    }

    impl FailAfter {
        fn new(n: u32, reason: enough::StopReason) -> Self {
            Self {
                n,
                count: core::sync::atomic::AtomicU32::new(0),
                reason,
            }
        }
        fn count(&self) -> u32 {
            self.count.load(core::sync::atomic::Ordering::Relaxed)
        }
    }

    impl enough::Stop for FailAfter {
        fn check(&self) -> Result<(), enough::StopReason> {
            let c = self
                .count
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if c >= self.n - 1 {
                Err(self.reason)
            } else {
                Ok(())
            }
        }
    }

    /// Cancellation must be observable *inside* the greedy seed parse, not
    /// only after it completes — the cancel-latency harness measured >1 s
    /// blind spots at large inputs because the seed ran unpollled.
    #[test]
    fn greedy_seed_aborts_on_cancel_mid_parse() {
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let mut store = super::Lz77Store::with_capacity(data.len());
        let stop = FailAfter::new(5, enough::StopReason::Cancelled);
        let res = store.greedy(&data, 0, data.len(), Some(&stop));
        assert_eq!(
            res,
            Err(enough::StopReason::Cancelled),
            "seed must abort mid-parse on cancel"
        );
        assert_eq!(stop.count(), 5, "abort did not propagate immediately");
    }

    /// A `TimedOut` mid-parse cannot abandon the store half-covered (the
    /// caller returns it as best-so-far), so greedy must finish the range as
    /// literals and still report `Ok`.
    #[test]
    fn greedy_timeout_completes_store_with_literal_tail() {
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let mut store = super::Lz77Store::with_capacity(data.len());
        let stop = FailAfter::new(5, enough::StopReason::TimedOut);
        store
            .greedy(&data, 0, data.len(), Some(&stop))
            .expect("timeout must produce a completed store");
        let covered: usize = store.litlens.iter().map(|ll| ll.size()).sum();
        assert_eq!(covered, data.len(), "store does not cover the input range");
    }

    /// The squeeze loop used to poll once per *iteration*, but one DP pass
    /// over a large block is the expensive part (hundreds of ms). Polls must
    /// exist inside `get_best_lengths`'s position loop: with a cancel on the
    /// 60th poll, `lz77_optimal` must abort mid-iteration rather than needing
    /// 60 completed iterations (which would take seconds at this size and
    /// previously returned `Ok` because the poll count was never reached).
    #[test]
    fn lz77_optimal_polls_inside_dp_pass() {
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let stop = FailAfter::new(60, enough::StopReason::Cancelled);
        let res = super::lz77_optimal(&data, 0, data.len(), 8, None, Some(&stop));
        assert!(
            matches!(
                res,
                Err(crate::CompressionError::Stopped(
                    enough::StopReason::Cancelled
                ))
            ),
            "expected Stopped(Cancelled)"
        );
        assert!(stop.count() >= 60);
    }

    /// A timeout mid-squeeze returns the best store found so far — the
    /// returned store must still cover the whole input range.
    #[test]
    fn lz77_optimal_timeout_returns_covering_store() {
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let stop = FailAfter::new(40, enough::StopReason::TimedOut);
        let store = super::lz77_optimal(&data, 0, data.len(), 8, None, Some(&stop))
            .expect("timeout must return best-so-far");
        let covered: usize = store.litlens.iter().map(|ll| ll.size()).sum();
        assert_eq!(covered, data.len(), "best-so-far store has gaps");
    }
}
