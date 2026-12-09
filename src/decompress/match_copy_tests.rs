//! RFC 1951 back-references copy one byte at a time, including overlaps.
use super::{fastloop_match_copy, fastloop_match_copy_16};
use alloc::vec::Vec;

#[test]
fn chunked_copy_matches_bytewise_back_references() {
    for offset in (1..=64).chain([255, 256, 32767, 32768]) {
        let src_start = 37;
        let out_pos = src_start + offset;
        let mut state = 0x1234_5678u32;
        let initial: Vec<u8> = (0..out_pos + 258 + 31)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        for length in 3..=258 {
            let mut expected = initial.clone();
            let mut actual = initial.clone();
            let mut actual_16 = initial.clone();
            for i in 0..length {
                expected[out_pos + i] = expected[src_start + i];
            }
            fastloop_match_copy::<true>(&mut actual, out_pos, src_start, length, offset);
            fastloop_match_copy_16(&mut actual_16, out_pos, src_start, length, offset);
            assert_eq!(
                &actual[..out_pos + length],
                &expected[..out_pos + length],
                "offset {offset}, length {length}"
            );
            assert_eq!(
                &actual_16[..out_pos + length],
                &expected[..out_pos + length],
                "16-byte copy at offset {offset}, length {length}"
            );
        }
    }
}
