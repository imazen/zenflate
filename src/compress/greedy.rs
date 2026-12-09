//! Token parsing for the greedy DEFLATE encoder.

use crate::constants::{
    DEFLATE_FIRST_LEN_SYM, DEFLATE_MAX_MATCH_LEN, DEFLATE_MIN_MATCH_LEN, DEFLATE_NUM_OFFSET_SYMS,
};
use crate::matchfinder::hc::HcStorage;

use super::SEQ_STORE_LENGTH;
use super::block::{DeflateFreqs, LENGTH_SLOT, get_offset_slot};
use super::sequences::{SEQ_LENGTH_SHIFT, Sequence};

/// Input and hash-chain positions carried across greedy parser batches.
pub(super) struct GreedyCursor {
    pub(super) position: usize,
    pub(super) base: usize,
    pub(super) hashes: [u32; 2],
    pub(super) sequence: usize,
    pub(super) skipped_bytes: u32,
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_greedy_batch<
    M: HcStorage,
    const PACKED: bool,
    const CACHE_TAIL: bool,
    const FULL: bool,
>(
    cursor: &mut GreedyCursor,
    mf: &mut M,
    freqs: &mut DeflateFreqs,
    sequences: &mut [Sequence],
    input: &[u8],
    limit: usize,
    min_len: u32,
    preferred_nice: u32,
    max_search_depth: u32,
    good_match: u32,
) {
    let mut position = cursor.position;
    let mut base = cursor.base;
    let mut hashes = cursor.hashes;
    let mut sequence = cursor.sequence;
    let mut skipped_bytes = cursor.skipped_bytes;
    let mut literal_begin = position - sequences[sequence].litrunlen() as usize;
    let end = input.len();
    loop {
        let max_len = if FULL {
            DEFLATE_MAX_MATCH_LEN
        } else {
            (end - position).min(DEFLATE_MAX_MATCH_LEN as usize) as u32
        };
        let nice_len = preferred_nice.min(max_len);

        let (length, offset) = mf.longest_match::<PACKED, CACHE_TAIL>(
            input,
            &mut base,
            position,
            min_len - 1,
            max_len,
            nice_len,
            max_search_depth,
            good_match,
            &mut hashes,
        );

        if length >= min_len && (length > DEFLATE_MIN_MATCH_LEN || offset <= 4096) {
            let length_slot = LENGTH_SLOT[length as usize] as usize;
            freqs.litlen[DEFLATE_FIRST_LEN_SYM as usize + length_slot] += 1;
            let offset_slot = 0;
            sequences[sequence] = Sequence {
                litrunlen_and_length: (position - literal_begin) as u32
                    | (length << SEQ_LENGTH_SHIFT),
                offset: offset as u16,
                offset_slot,
            };
            sequence += 1;
            skipped_bytes += length - 1;
            mf.skip_bytes::<PACKED>(input, &mut base, position + 1, end, length - 1, &mut hashes);
            position += length as usize;
            literal_begin = position;
        } else {
            let literal = input[position];
            freqs.litlen[literal as usize] += 1;
            position += 1;
        }
        if sequence >= SEQ_STORE_LENGTH || position >= limit {
            break;
        }
    }
    sequences[sequence].litrunlen_and_length = (position - literal_begin) as u32;
    cursor.position = position;
    cursor.base = base;
    cursor.hashes = hashes;
    cursor.sequence = sequence;
    cursor.skipped_bytes = skipped_bytes;
}

#[inline(never)]
pub(super) fn tally_greedy_offsets(freqs: &mut DeflateFreqs, matches: &mut [Sequence]) {
    // Separate counters let the large-block loop tally repeated distance
    // symbols without waiting for an earlier update to the same counter.
    const MIN_INTERLEAVED_MATCHES: usize = 256;
    if matches.len() >= MIN_INTERLEAVED_MATCHES {
        let (quads, rest) = matches.as_chunks_mut::<4>();
        let mut hist1 = [0u32; DEFLATE_NUM_OFFSET_SYMS as usize];
        let mut hist2 = [0u32; DEFLATE_NUM_OFFSET_SYMS as usize];
        let mut hist3 = [0u32; DEFLATE_NUM_OFFSET_SYMS as usize];
        for [s0, s1, s2, s3] in quads {
            let i0 = get_offset_slot(s0.offset as u32) as usize;
            let i1 = get_offset_slot(s1.offset as u32) as usize;
            let i2 = get_offset_slot(s2.offset as u32) as usize;
            let i3 = get_offset_slot(s3.offset as u32) as usize;
            s0.offset_slot = i0 as u16;
            s1.offset_slot = i1 as u16;
            s2.offset_slot = i2 as u16;
            s3.offset_slot = i3 as u16;
            freqs.offset[i0] += 1;
            hist1[i1] += 1;
            hist2[i2] += 1;
            hist3[i3] += 1;
        }
        for (base, (one, (two, three))) in freqs
            .offset
            .iter_mut()
            .zip(hist1.into_iter().zip(hist2.into_iter().zip(hist3)))
        {
            *base += one + two + three;
        }
        for sequence in rest {
            let slot = get_offset_slot(sequence.offset as u32) as u16;
            sequence.offset_slot = slot;
            freqs.offset[slot as usize] += 1;
        }
        return;
    }
    for sequence in matches {
        let slot = get_offset_slot(sequence.offset as u32) as u16;
        sequence.offset_slot = slot;
        freqs.offset[slot as usize] += 1;
    }
}
