//! Block splitting statistics for DEFLATE compression.
//!
//! Ported from libdeflate's block split algorithm.
//!
//! Uses 10 observation categories (8 literal types + 2 match types) to detect
//! when the data distribution changes enough to warrant starting a new block.

/// Number of literal observation types (top 2 bits and low 1 bit of literal).
const NUM_LITERAL_OBSERVATION_TYPES: usize = 8;

/// Number of match observation types (short match vs long match).
const NUM_MATCH_OBSERVATION_TYPES: usize = 2;

/// Total number of observation types.
pub(crate) const NUM_OBSERVATION_TYPES: usize =
    NUM_LITERAL_OBSERVATION_TYPES + NUM_MATCH_OBSERVATION_TYPES;

/// Number of observations between block-end checks.
pub(crate) const NUM_OBSERVATIONS_PER_BLOCK_CHECK: u32 = 512;

/// Minimum block length we'll use (5000 uncompressed bytes).
pub(crate) const MIN_BLOCK_LENGTH: usize = 5000;

/// Block split statistics.
#[derive(Clone)]
pub(crate) struct BlockSplitStats {
    pub new_observations: [u32; NUM_OBSERVATION_TYPES],
    pub observations: [u32; NUM_OBSERVATION_TYPES],
    pub num_new_observations: u32,
    pub num_observations: u32,
}

impl BlockSplitStats {
    /// Initialize stats for a new block.
    pub fn new() -> Self {
        Self {
            new_observations: [0; NUM_OBSERVATION_TYPES],
            observations: [0; NUM_OBSERVATION_TYPES],
            num_new_observations: 0,
            num_observations: 0,
        }
    }

    /// Record a literal observation.
    #[inline(always)]
    pub fn observe_literal(&mut self, lit: u8) {
        self.count_literal(lit);
        self.num_new_observations += 1;
    }

    #[inline(always)]
    pub(crate) fn count_literal(&mut self, lit: u8) {
        self.new_observations[((lit >> 5) as usize & 0x6) | (lit as usize & 1)] += 1;
    }

    /// Record a match observation.
    #[inline(always)]
    #[allow(dead_code)]
    pub fn observe_match(&mut self, length: u32) {
        self.count_match(length);
        self.num_new_observations += 1;
    }

    #[inline(always)]
    pub(crate) fn count_match(&mut self, length: u32) {
        self.new_observations[NUM_LITERAL_OBSERVATION_TYPES + (length >= 9) as usize] += 1;
    }

    pub(crate) fn update_pending_count(&mut self) {
        self.num_new_observations = self.new_observations.iter().sum();
    }

    /// Merge new observations into the accumulated totals.
    pub(crate) fn merge_new_observations(&mut self) {
        for i in 0..NUM_OBSERVATION_TYPES {
            self.observations[i] += self.new_observations[i];
            self.new_observations[i] = 0;
        }
        self.num_observations += self.num_new_observations;
        self.num_new_observations = 0;
    }

    /// Check whether we have enough observations and enough block length to consider ending.
    pub fn ready_to_check(&self, in_block_begin: usize, in_next: usize, in_end: usize) -> bool {
        self.num_new_observations >= NUM_OBSERVATIONS_PER_BLOCK_CHECK
            && in_next - in_block_begin >= MIN_BLOCK_LENGTH
            && in_end - in_next >= MIN_BLOCK_LENGTH
    }

    /// Check if the block should be ended at the current position.
    ///
    /// Returns true if the distribution of recent observations differs
    /// enough from the accumulated distribution to warrant a new block.
    pub fn should_end_block(
        &mut self,
        in_block_begin: usize,
        in_next: usize,
        in_end: usize,
    ) -> bool {
        if !self.ready_to_check(in_block_begin, in_next, in_end) {
            return false;
        }
        self.do_end_block_check((in_next - in_block_begin) as u32)
    }

    /// Compare the latest histogram with the totals at the previous split check.
    #[inline(never)]
    pub(crate) fn should_end_block_from_freqs(
        &mut self,
        freqs: &super::block::DeflateFreqs,
        block_length: u32,
    ) -> bool {
        self.update_pending_from_freqs(freqs);
        self.num_new_observations >= NUM_OBSERVATIONS_PER_BLOCK_CHECK
            && self.do_end_block_check(block_length)
    }

    /// Rebuild pending observations from the complete block frequencies.
    #[inline(always)]
    pub(crate) fn update_pending_from_freqs(&mut self, freqs: &super::block::DeflateFreqs) {
        use super::block::LENGTH_SLOT;
        use crate::constants::{DEFLATE_FIRST_LEN_SYM, DEFLATE_NUM_LEN_SYMS, DEFLATE_NUM_LITERALS};

        const FIRST_LEN: usize = DEFLATE_FIRST_LEN_SYM as usize;
        const FIRST_LONG: usize = FIRST_LEN + LENGTH_SLOT[9] as usize;
        const LAST_LEN: usize = FIRST_LEN + DEFLATE_NUM_LEN_SYMS as usize;
        let mut totals = [0; NUM_OBSERVATION_TYPES];
        for (zone, lits) in freqs.litlen[..DEFLATE_NUM_LITERALS as usize]
            .as_chunks::<64>()
            .0
            .iter()
            .enumerate()
        {
            let mut even = 0;
            let mut odd = 0;
            for &[first, second] in lits.as_chunks::<2>().0 {
                even += first;
                odd += second;
            }
            totals[zone * 2] = even;
            totals[zone * 2 + 1] = odd;
        }
        totals[NUM_LITERAL_OBSERVATION_TYPES] = freqs.litlen[FIRST_LEN..FIRST_LONG].iter().sum();
        totals[NUM_LITERAL_OBSERVATION_TYPES + 1] = freqs.litlen[FIRST_LONG..LAST_LEN].iter().sum();
        for ((new, previous), total) in self
            .new_observations
            .iter_mut()
            .zip(self.observations)
            .zip(totals)
        {
            *new = total - previous;
        }
        self.update_pending_count();
    }

    /// Core block-end check: compare old vs new observation distributions.
    pub(crate) fn do_end_block_check(&mut self, block_length: u32) -> bool {
        if self.num_observations > 0 {
            let mut total_delta = 0u64;

            for i in 0..NUM_OBSERVATION_TYPES {
                let expected = self.observations[i] as u64 * self.num_new_observations as u64;
                let actual = self.new_observations[i] as u64 * self.num_observations as u64;
                let delta = actual.abs_diff(expected);
                total_delta += delta;
            }

            let num_items = self.num_observations + self.num_new_observations;
            let mut cutoff =
                self.num_new_observations as u64 * 200 / 512 * self.num_observations as u64;

            // Short blocks need stronger evidence.
            if block_length < 10000 && num_items < 8192 {
                cutoff += cutoff * (8192 - num_items) as u64 / 8192;
            }

            if total_delta + (block_length as u64 / 4096) * self.num_observations as u64 >= cutoff {
                return true;
            }
        }
        self.merge_new_observations();
        false
    }
}

/// Literal observation category of each byte value (top 2 bits and low bit).
const LITERAL_CATEGORY: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut b = 0;
    while b < 256 {
        t[b] = (((b >> 5) & 0x6) | (b & 1)) as u8;
        b += 1;
    }
    t
};

/// End of the block starting at `begin`, chosen from the input bytes alone,
/// using the same distribution test as the parse-driven splitter. The input
/// is observed as a runs-only parse would see it: a run of 5+ equal bytes is
/// a literal plus one match observation, any other byte a literal.
/// Parse-independent, so every parser that uses it splits the input
/// identically. Extends the cap by up to [`MIN_BLOCK_LENGTH`] to absorb a
/// short final tail; never goes past `end`.
pub(crate) fn input_block_end(input: &[u8], begin: usize, end: usize, max_len: usize) -> usize {
    let max_end = if end - begin <= max_len + MIN_BLOCK_LENGTH {
        end
    } else {
        begin + max_len
    };
    // A split must leave a minimum-sized block on either side.
    if end - begin < 2 * MIN_BLOCK_LENGTH || max_end - begin < MIN_BLOCK_LENGTH {
        return max_end;
    }
    // Observe the input the way a runs-only parse would see it: a run of 5+
    // equal bytes is a literal plus one match observation, any other byte a
    // literal. That tokenization depends only on the input, so every parser
    // splits alike. Counts accumulate locally and go into `stats` every 512
    // observations, when the end-of-block test runs.
    let data = &input[begin..max_end];
    let mut stats = BlockSplitStats::new();
    let mut hist = [0u32; NUM_OBSERVATION_TYPES];
    let mut n = 0u32;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        hist[LITERAL_CATEGORY[b as usize] as usize] += 1;
        n += 1;
        let run = data
            .get(i..i + 5)
            .is_some_and(|word| word[..4] == word[1..]);
        if run {
            let cap = (i + 258).min(data.len());
            let r = 5 + super::png_mode::run_length(data, i + 5, cap, b);
            hist[NUM_LITERAL_OBSERVATION_TYPES + (r > 9) as usize] += 1; // match length r - 1 >= 9
            n += 1;
            i += r;
        } else {
            i += 1;
        }
        if n >= NUM_OBSERVATIONS_PER_BLOCK_CHECK {
            for (o, h) in stats.new_observations.iter_mut().zip(&mut hist) {
                *o += *h;
                *h = 0;
            }
            stats.num_new_observations += n;
            n = 0;
            if stats.should_end_block(begin, begin + i, end) {
                return begin + i;
            }
        }
    }
    max_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::block::{DeflateFreqs, LENGTH_SLOT};
    use crate::constants::{DEFLATE_FIRST_LEN_SYM, DEFLATE_MAX_MATCH_LEN, DEFLATE_MIN_MATCH_LEN};

    #[test]
    fn input_split_accepts_a_minimum_block_after_split() {
        let begin = 7;
        let split = NUM_OBSERVATIONS_PER_BLOCK_CHECK as usize * 11;
        let end = begin + split + MIN_BLOCK_LENGTH;
        let mut input = alloc::vec![0; end];
        // Eleven checkpoints, with an abrupt change at the final one.
        let change = begin + split - NUM_OBSERVATIONS_PER_BLOCK_CHECK as usize;
        for (i, byte) in input[begin..].iter_mut().enumerate() {
            let category = if begin + i < change { 0 } else { 128 };
            *byte = category | (i & 1) as u8;
        }
        assert_eq!(input_block_end(&input, begin, end, end), begin + split);
        assert_eq!(input_block_end(&input, begin, end - 1, end), end - 1);
        assert_eq!(
            input_block_end(&input, begin, end, split - 1),
            begin + split - 1
        );

        let short_end = begin + 2 * MIN_BLOCK_LENGTH - 1;
        assert_eq!(input_block_end(&input, begin, short_end, end), short_end);
    }

    #[test]
    fn split_checks_from_frequencies_match_recorded_observations() {
        let mut freqs = DeflateFreqs::default();
        let mut recorded = BlockSplitStats::new();
        let mut derived = BlockSplitStats::new();
        let mut check = |recorded: &mut BlockSplitStats, freqs: &DeflateFreqs, length: usize| {
            let expected = recorded.should_end_block(0, length, length + MIN_BLOCK_LENGTH);
            assert_eq!(
                derived.should_end_block_from_freqs(freqs, length as u32),
                expected
            );
            assert_eq!(derived.observations, recorded.observations);
            assert_eq!(derived.new_observations, recorded.new_observations);
            assert_eq!(derived.num_observations, recorded.num_observations);
            assert_eq!(derived.num_new_observations, recorded.num_new_observations);
            expected
        };

        for literal in 0..=u8::MAX {
            for _ in 0..1 + literal % 3 {
                recorded.observe_literal(literal);
                freqs.litlen[usize::from(literal)] += 1;
            }
        }
        assert_eq!(
            recorded.num_new_observations,
            NUM_OBSERVATIONS_PER_BLOCK_CHECK - 1
        );
        assert!(!check(&mut recorded, &freqs, MIN_BLOCK_LENGTH));

        for length in DEFLATE_MIN_MATCH_LEN..=DEFLATE_MAX_MATCH_LEN {
            recorded.observe_match(length);
            let slot = LENGTH_SLOT[length as usize];
            freqs.litlen[DEFLATE_FIRST_LEN_SYM as usize + usize::from(slot)] += 1;
        }
        assert!(!check(&mut recorded, &freqs, 12000));
        assert_eq!(recorded.num_new_observations, 0);

        for _ in 0..2 * NUM_OBSERVATIONS_PER_BLOCK_CHECK {
            recorded.observe_literal(u8::MAX);
            freqs.litlen[usize::from(u8::MAX)] += 1;
        }
        assert!(check(&mut recorded, &freqs, 15000));
    }
}
