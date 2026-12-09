#![cfg(feature = "compress")]

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use zenflate::png::{StripCompressor, StripDecoder, StripHistory, StripKind};
use zenflate::{
    CheckpointAction, CompressionError, CompressionLevel, Compressor, Decompressor, StopReason,
    Unstoppable, adler32, adler32_combine,
};

/// Deterministic mixed-entropy compressible payload (text + structured runs +
/// repeated records), good for exercising multiple DP passes.
fn structured_payload(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let phrases: &[&[u8]] = &[
        b"alpha=0123456789 beta=abcdefghij gamma=klmnopqrst\n",
        b"{\"id\":42,\"kind\":\"checkpoint\",\"values\":[1,2,3,5,8,13,21]}\n",
        b"row_filter: paeth sub up avg none 00000000 11111111\n",
        b"The quick brown fox jumps over the lazy dog repeatedly.\n",
    ];
    while out.len() < len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let pick = ((state >> 32) as usize) % 7;
        if pick < phrases.len() {
            out.extend_from_slice(phrases[pick]);
        } else if pick == 4 {
            let b = ((state >> 24) as u8) & 0x0F;
            let run = 4 + (((state >> 16) as usize) % 24);
            for _ in 0..run {
                out.push(b'A' + b);
            }
        } else {
            // Small pseudo-random perturbation to prevent trivial collapse
            let n = 6 + (((state >> 40) as usize) % 12);
            for _ in 0..n {
                state = state
                    .wrapping_mul(2862933555777941757)
                    .wrapping_add(3037000493);
                out.push((state >> 48) as u8);
            }
        }
    }
    out.truncate(len);
    out
}

/// Multi-regime payload that encourages multi-block splitting in FullOptimal
/// (distinct byte distributions across segments).
fn multi_regime_payload() -> Vec<u8> {
    let mut out = Vec::with_capacity(48 * 1024);
    // Regime 1: lowercase ASCII prose-like patterns
    for i in 0..16 * 1024 {
        let ch = match (i * 7 + (i / 13) * 3) % 19 {
            0..=2 => b' ',
            3..=5 => b'e',
            6..=7 => b't',
            8 => b'a',
            9 => b'o',
            10 => b'n',
            11 => b'r',
            12 => b'i',
            13 => b's',
            14 => b'h',
            15 => b'l',
            16 => b'd',
            17 => b'c',
            _ => b'\n',
        };
        out.push(ch);
    }
    // Regime 2: high-bit binary structured records
    let mut s = 0xCAFE_BABE_1234_5678u64;
    for i in 0..16 * 1024 {
        if i % 16 < 12 {
            out.push(0x80u8.wrapping_add(((i / 16 + i) % 16) as u8));
        } else {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            out.push(0xC0 | ((s >> 40) as u8 & 0x3F));
        }
    }
    // Regime 3: incompressible PRNG chunk (forces uncompressed block candidate)
    for _ in 0..16 * 1024 {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((s >> 56) as u8);
    }
    out
}

fn roundtrip_deflate(compressed: &[u8], expected: &[u8]) {
    let mut out = vec![0u8; expected.len() + 64];
    let res = Decompressor::new()
        .deflate_decompress(compressed, &mut out, Unstoppable)
        .expect("zenflate deflate_decompress failed");
    assert_eq!(res.input_consumed, compressed.len());
    assert_eq!(&out[..res.output_written], expected);

    let miniz = miniz_oxide::inflate::decompress_to_vec(compressed)
        .expect("miniz_oxide deflate inflate failed");
    assert_eq!(miniz, expected);
}

fn roundtrip_zlib(compressed: &[u8], expected: &[u8]) {
    let mut out = vec![0u8; expected.len() + 64];
    let res = Decompressor::new()
        .zlib_decompress(compressed, &mut out, Unstoppable)
        .expect("zenflate zlib_decompress failed");
    assert_eq!(res.input_consumed, compressed.len());
    assert_eq!(&out[..res.output_written], expected);

    let miniz = miniz_oxide::inflate::decompress_to_vec_zlib(compressed)
        .expect("miniz_oxide zlib inflate failed");
    assert_eq!(miniz, expected);
}

fn roundtrip_gzip(compressed: &[u8], expected: &[u8]) {
    let mut out = vec![0u8; expected.len() + 64];
    let res = Decompressor::new()
        .gzip_decompress(compressed, &mut out, Unstoppable)
        .expect("zenflate gzip_decompress failed");
    assert_eq!(res.input_consumed, compressed.len());
    assert_eq!(&out[..res.output_written], expected);
}

#[test]
fn continue_is_byte_identical_across_levels_and_edge_inputs() {
    let payload = structured_payload(12 * 1024);
    let levels = [
        CompressionLevel::none(),
        CompressionLevel::new(15),
        CompressionLevel::new(23),
        CompressionLevel::new(30),
        CompressionLevel::new(31),
        CompressionLevel::new(60),
        CompressionLevel::png(20),
        CompressionLevel::png(30),
        CompressionLevel::libdeflate(6),
        CompressionLevel::libdeflate(12),
    ];

    for level in levels {
        let mut ref_c = Compressor::new(level);
        let mut ckpt_c = Compressor::new(level);

        for input in [&b""[..], &b"abc"[..], &payload[..]] {
            // Raw DEFLATE
            let mut ref_out = vec![0u8; Compressor::deflate_compress_bound(input.len())];
            let ref_n = ref_c
                .deflate_compress(input, &mut ref_out, Unstoppable)
                .unwrap();

            let mut ckpt_out = vec![0u8; Compressor::deflate_compress_bound(input.len())];
            let mut calls = 0usize;
            let mut last_bytes = 0usize;
            let ckpt_n = ckpt_c
                .deflate_compress_with_checkpoint(input, &mut ckpt_out, Unstoppable, |ckpt| {
                    calls += 1;
                    last_bytes = ckpt.deflate_bytes();
                    CheckpointAction::Continue
                })
                .unwrap();

            assert_eq!(
                &ckpt_out[..ckpt_n],
                &ref_out[..ref_n],
                "deflate mismatch at {level:?} len {}",
                input.len()
            );
            assert!(calls >= 1, "expected at least one callback at {level:?}");
            assert_eq!(last_bytes, ckpt_n);

            // Zlib
            let mut ref_z = vec![0u8; Compressor::zlib_compress_bound(input.len())];
            let ref_zn = ref_c.zlib_compress(input, &mut ref_z, Unstoppable).unwrap();
            let mut ckpt_z = vec![0u8; Compressor::zlib_compress_bound(input.len())];
            let mut z_calls = 0usize;
            let mut last_z = 0usize;
            let ckpt_zn = ckpt_c
                .zlib_compress_with_checkpoint(input, &mut ckpt_z, Unstoppable, |ckpt| {
                    z_calls += 1;
                    last_z = ckpt.zlib_bytes();
                    CheckpointAction::Continue
                })
                .unwrap();
            assert_eq!(
                &ckpt_z[..ckpt_zn],
                &ref_z[..ref_zn],
                "zlib mismatch at {level:?} len {}",
                input.len()
            );
            assert!(z_calls >= 1);
            assert_eq!(last_z, ckpt_zn);

            // Gzip
            let mut ref_g = vec![0u8; Compressor::gzip_compress_bound(input.len())];
            let ref_gn = ref_c.gzip_compress(input, &mut ref_g, Unstoppable).unwrap();
            let mut ckpt_g = vec![0u8; Compressor::gzip_compress_bound(input.len())];
            let mut g_calls = 0usize;
            let mut last_g = 0usize;
            let ckpt_gn = ckpt_c
                .gzip_compress_with_checkpoint(input, &mut ckpt_g, Unstoppable, |ckpt| {
                    g_calls += 1;
                    last_g = ckpt.gzip_bytes();
                    CheckpointAction::Continue
                })
                .unwrap();
            assert_eq!(
                &ckpt_g[..ckpt_gn],
                &ref_g[..ref_gn],
                "gzip mismatch at {level:?} len {}",
                input.len()
            );
            assert!(g_calls >= 1);
            assert_eq!(last_g, ckpt_gn);
        }
    }

    // Spot-check peak effort e200 on a small input so test stays fast
    let small = structured_payload(1024);
    let mut ref_c = Compressor::new(CompressionLevel::new(200));
    let mut ckpt_c = Compressor::new(CompressionLevel::new(200));
    let mut ref_out = vec![0u8; Compressor::deflate_compress_bound(small.len())];
    let ref_n = ref_c
        .deflate_compress(&small, &mut ref_out, Unstoppable)
        .unwrap();
    let mut ckpt_out = vec![0u8; Compressor::deflate_compress_bound(small.len())];
    let mut calls = 0usize;
    let ckpt_n = ckpt_c
        .deflate_compress_with_checkpoint(&small, &mut ckpt_out, Unstoppable, |_| {
            calls += 1;
            CheckpointAction::Continue
        })
        .unwrap();
    assert_eq!(&ckpt_out[..ckpt_n], &ref_out[..ref_n]);
    assert!(calls > 10, "e200 should fire many pass checkpoints");
}

#[test]
fn every_checkpoint_is_bit_and_byte_exact_and_round_trips() {
    let single = structured_payload(16 * 1024);
    let multi_full = multi_regime_payload();
    let multi_near = structured_payload(360 * 1024);

    let cases: Vec<(&str, CompressionLevel, &[u8], bool)> = vec![
        ("near_e23_single", CompressionLevel::new(23), &single, false),
        ("near_e30_single", CompressionLevel::new(30), &single, false),
        (
            "near_png20_single",
            CompressionLevel::png(20),
            &single,
            false,
        ),
        (
            "near_png30_single",
            CompressionLevel::png(30),
            &single,
            false,
        ),
        (
            "near_e27_multi",
            CompressionLevel::new(27),
            &multi_near,
            true,
        ),
        ("full_e31_single", CompressionLevel::new(31), &single, false),
        (
            "full_e35_multi",
            CompressionLevel::new(35),
            &multi_full,
            false,
        ),
    ];

    for (name, level, input, expect_none_exact_bits_early) in cases {
        let precomputed_adler = adler32(1, input);
        let mut c = Compressor::new(level);
        let mut out = vec![0u8; Compressor::deflate_compress_bound(input.len())];
        let mut calls = 0usize;
        let mut saw_none_exact = false;
        let mut saw_some_exact = false;
        let mut saw_multi_block = false;
        let mut best_seen_bits = u64::MAX;

        let n = c
            .deflate_compress_with_checkpoint(input, &mut out, Unstoppable, |ckpt| {
                calls += 1;
                assert_eq!(ckpt.improved(), ckpt.stagnant_passes() == 0, "{name}");
                assert!(ckpt.blocks_total() >= 1, "{name}");
                if ckpt.blocks_total() >= 2 {
                    saw_multi_block = true;
                }
                match ckpt.exact_bits() {
                    None => saw_none_exact = true,
                    Some(bits) => {
                        saw_some_exact = true;
                        assert_eq!(
                            bits.div_ceil(8) as usize,
                            ckpt.deflate_bytes(),
                            "{name} pass {}",
                            ckpt.pass()
                        );
                        if ckpt.improved() {
                            assert!(
                                bits < best_seen_bits,
                                "{name}: improved=true but {bits} >= {best_seen_bits}"
                            );
                            best_seen_bits = bits;
                        }
                    }
                }

                // Exact-sized buffers must succeed; 1 byte short must fail.
                let d_len = ckpt.deflate_bytes();
                let z_len = ckpt.zlib_bytes();
                let g_len = ckpt.gzip_bytes();
                assert_eq!(z_len, d_len + 6, "{name}");
                assert_eq!(g_len, d_len + 18, "{name}");

                let mut short = vec![0u8; d_len.saturating_sub(1)];
                if d_len > 0 {
                    assert_eq!(
                        ckpt.write_deflate_to(&mut short),
                        Err(CompressionError::InsufficientSpace),
                        "{name} short deflate"
                    );
                }

                let mut d_buf = vec![0u8; d_len];
                let d_written = ckpt
                    .write_deflate_to(&mut d_buf)
                    .expect("exact deflate buffer must fit");
                assert_eq!(d_written, d_len, "{name} deflate length mismatch");

                let mut z_buf = vec![0u8; z_len];
                let z_written = ckpt
                    .write_zlib_to(&mut z_buf)
                    .expect("exact zlib buffer must fit");
                assert_eq!(z_written, z_len, "{name} zlib length mismatch");

                let mut z_pre = vec![0u8; z_len];
                let z_pre_written = ckpt
                    .write_zlib_with_adler32(&mut z_pre, precomputed_adler)
                    .expect("exact precomputed-adler zlib buffer must fit");
                assert_eq!(z_pre_written, z_len);
                assert_eq!(z_pre, z_buf, "{name} precomputed adler mismatch");

                let mut g_buf = vec![0u8; g_len];
                let g_written = ckpt
                    .write_gzip_to(&mut g_buf)
                    .expect("exact gzip buffer must fit");
                assert_eq!(g_written, g_len, "{name} gzip length mismatch");

                // Validate full round-trips on initial, improving, and periodic checkpoints
                if calls <= 3 || ckpt.improved() {
                    roundtrip_deflate(&d_buf, input);
                    roundtrip_zlib(&z_buf, input);
                    roundtrip_gzip(&g_buf, input);
                }

                // Debug formatting works cleanly
                let dbg = format!("{ckpt:?}");
                assert!(dbg.contains("Checkpoint"), "{dbg}");

                CheckpointAction::Continue
            })
            .unwrap();

        roundtrip_deflate(&out[..n], input);
        assert!(calls >= 2, "{name}: expected >= 2 callbacks, got {calls}");
        assert!(
            saw_some_exact,
            "{name}: expected exact_bits() = Some at completion"
        );
        if expect_none_exact_bits_early {
            assert!(
                saw_none_exact,
                "{name}: multi-block NearOptimal should report exact_bits() = None while tail remains"
            );
            assert!(saw_multi_block, "{name}: expected multi-block NearOptimal");
        }
        if name == "full_e35_multi" {
            assert!(saw_multi_block, "{name}: expected multi-block FullOptimal");
        }
    }
}

#[test]
fn finish_early_matches_checkpoint_bytes_with_zero_trailing_callbacks() {
    let single = structured_payload(14 * 1024);
    let multi_near = structured_payload(360 * 1024);
    let multi_full = multi_regime_payload();

    // Cases: (name, level, input, stop_on_call_index)
    // Note: for FullOptimal, call 1 is pass 0 (seed), call 2+ are DP passes.
    let cases: Vec<(&str, CompressionLevel, &[u8], usize)> = vec![
        ("near_e30_pass2", CompressionLevel::new(30), &single, 2),
        ("near_png20_pass1", CompressionLevel::png(20), &single, 1),
        ("near_png30_pass2", CompressionLevel::png(30), &single, 2),
        (
            "near_multi_block0",
            CompressionLevel::new(27),
            &multi_near,
            1,
        ),
        (
            "full_e35_pass0_seed",
            CompressionLevel::new(35),
            &multi_full,
            1,
        ),
        (
            "full_e35_pass3_mid",
            CompressionLevel::new(35),
            &multi_full,
            4,
        ),
        ("full_e60_pass2", CompressionLevel::new(60), &single, 3),
    ];

    for (name, level, input, stop_at) in cases {
        let mut c = Compressor::new(level);

        // 1. Raw DEFLATE Finish
        let mut out = vec![0u8; Compressor::deflate_compress_bound(input.len())];
        let mut snapshot = Vec::new();
        let mut calls = 0usize;
        let mut trailing_calls = 0usize;
        let mut finished = false;
        let n = c
            .deflate_compress_with_checkpoint(input, &mut out, Unstoppable, |ckpt| {
                if finished {
                    trailing_calls += 1;
                }
                calls += 1;
                if calls == stop_at {
                    snapshot.resize(ckpt.deflate_bytes(), 0);
                    let w = ckpt.write_deflate_to(&mut snapshot).unwrap();
                    assert_eq!(w, snapshot.len(), "{name}");
                    finished = true;
                    CheckpointAction::Finish
                } else {
                    CheckpointAction::Continue
                }
            })
            .unwrap();

        assert!(
            finished,
            "{name}: did not reach stop_at={stop_at} (calls={calls})"
        );
        assert_eq!(trailing_calls, 0, "{name}: trailing callbacks after Finish");
        assert_eq!(
            &out[..n],
            &snapshot[..],
            "{name}: Finish deflate output differed from ckpt.write_deflate_to"
        );
        roundtrip_deflate(&out[..n], input);

        // 2. Zlib Finish
        let mut z_out = vec![0u8; Compressor::zlib_compress_bound(input.len())];
        let mut z_snap = Vec::new();
        let mut z_calls = 0usize;
        let mut z_trailing = 0usize;
        let mut z_finished = false;
        let zn = c
            .zlib_compress_with_checkpoint(input, &mut z_out, Unstoppable, |ckpt| {
                if z_finished {
                    z_trailing += 1;
                }
                z_calls += 1;
                if z_calls == stop_at {
                    z_snap.resize(ckpt.zlib_bytes(), 0);
                    let w = ckpt.write_zlib_to(&mut z_snap).unwrap();
                    assert_eq!(w, z_snap.len(), "{name} zlib");
                    z_finished = true;
                    CheckpointAction::Finish
                } else {
                    CheckpointAction::Continue
                }
            })
            .unwrap();
        assert_eq!(
            z_trailing, 0,
            "{name}: trailing zlib callbacks after Finish"
        );
        assert_eq!(
            &z_out[..zn],
            &z_snap[..],
            "{name}: Finish zlib output differed from ckpt.write_zlib_to"
        );
        roundtrip_zlib(&z_out[..zn], input);

        // 3. Gzip Finish
        let mut g_out = vec![0u8; Compressor::gzip_compress_bound(input.len())];
        let mut g_snap = Vec::new();
        let mut g_calls = 0usize;
        let mut g_trailing = 0usize;
        let mut g_finished = false;
        let gn = c
            .gzip_compress_with_checkpoint(input, &mut g_out, Unstoppable, |ckpt| {
                if g_finished {
                    g_trailing += 1;
                }
                g_calls += 1;
                if g_calls == stop_at {
                    g_snap.resize(ckpt.gzip_bytes(), 0);
                    let w = ckpt.write_gzip_to(&mut g_snap).unwrap();
                    assert_eq!(w, g_snap.len(), "{name} gzip");
                    g_finished = true;
                    CheckpointAction::Finish
                } else {
                    CheckpointAction::Continue
                }
            })
            .unwrap();
        assert_eq!(
            g_trailing, 0,
            "{name}: trailing gzip callbacks after Finish"
        );
        assert_eq!(
            &g_out[..gn],
            &g_snap[..],
            "{name}: Finish gzip output differed from ckpt.write_gzip_to"
        );
        roundtrip_gzip(&g_out[..gn], input);
    }

    // Also test Finish on block 1 (after block 0 already flushed into os) in multi-block NearOptimal
    let mut c = Compressor::new(CompressionLevel::new(27));
    let mut out = vec![0u8; Compressor::deflate_compress_bound(multi_near.len())];
    let mut snap = Vec::new();
    let mut finished = false;
    let mut trailing = 0usize;
    let n = c
        .deflate_compress_with_checkpoint(&multi_near, &mut out, Unstoppable, |ckpt| {
            if finished {
                trailing += 1;
            }
            if ckpt.blocks_done() >= 1 {
                snap.resize(ckpt.deflate_bytes(), 0);
                ckpt.write_deflate_to(&mut snap).unwrap();
                finished = true;
                CheckpointAction::Finish
            } else {
                CheckpointAction::Continue
            }
        })
        .unwrap();
    assert!(
        finished,
        "expected to reach block 1 in multi-block NearOptimal"
    );
    assert_eq!(trailing, 0);
    assert_eq!(&out[..n], &snap[..]);
    roundtrip_deflate(&out[..n], &multi_near);
}

#[test]
fn cancel_mid_pass_aborts_and_leaves_compressor_reusable() {
    let payload = structured_payload(12 * 1024);

    for (level, cancel_at) in [
        (CompressionLevel::new(15), 1usize),
        (CompressionLevel::new(30), 2usize),
        (CompressionLevel::new(60), 1usize),
        (CompressionLevel::new(60), 3usize),
    ] {
        let mut c = Compressor::new(level);
        let mut out = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
        let mut calls = 0usize;
        let mut trailing = 0usize;
        let mut cancelled = false;

        let res = c.deflate_compress_with_checkpoint(&payload, &mut out, Unstoppable, |_| {
            if cancelled {
                trailing += 1;
            }
            calls += 1;
            if calls == cancel_at {
                cancelled = true;
                CheckpointAction::Cancel
            } else {
                CheckpointAction::Continue
            }
        });
        assert_eq!(
            res,
            Err(CompressionError::Stopped(StopReason::Cancelled)),
            "expected Cancelled at {level:?}"
        );
        assert_eq!(trailing, 0, "no callbacks after Cancel at {level:?}");

        // Compressor must be cleanly reusable and match a fresh compressor byte-for-byte
        let mut fresh = Compressor::new(level);
        let mut reused_out = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
        let mut fresh_out = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
        let n1 = c
            .deflate_compress(&payload, &mut reused_out, Unstoppable)
            .unwrap();
        let n2 = fresh
            .deflate_compress(&payload, &mut fresh_out, Unstoppable)
            .unwrap();
        assert_eq!(
            &reused_out[..n1],
            &fresh_out[..n2],
            "reuse mismatch at {level:?}"
        );
    }
}

#[test]
fn parallel_png_co_optimization_incumbent_and_stagnation_pruning() {
    // Four synthetic filtered-PNG candidates of varying compressibility:
    // candidate 0 is highly compressible; candidates 1..3 are noisier so they
    // should be dominated and pruned early without serializing.
    let base = structured_payload(10 * 1024);
    let mut cand0 = vec![0u8; base.len()];
    for (i, b) in cand0.iter_mut().enumerate() {
        *b = ((i / 17) % 12) as u8;
    }
    let cand1 = base.clone();
    let mut cand2 = base.clone();
    for (i, b) in cand2.iter_mut().enumerate() {
        *b = b.wrapping_add(((i.wrapping_mul(37)) >> 3) as u8);
    }
    let mut cand3 = vec![0u8; base.len()];
    let mut s = 0xDEAD_BEEF_1337_4242u64;
    for b in &mut cand3 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (s >> 56) as u8;
    }
    let candidates: [&[u8]; 4] = [&cand0, &cand1, &cand2, &cand3];

    let best_zlib_len = AtomicUsize::new(usize::MAX);
    let best_result: Mutex<Option<(usize, Vec<u8>)>> = Mutex::new(None);
    let pruned_count = AtomicUsize::new(0);
    let serializations = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for (idx, cand) in candidates.iter().enumerate() {
            let best_zlib_len = &best_zlib_len;
            let best_result = &best_result;
            let pruned_count = &pruned_count;
            let serializations = &serializations;
            scope.spawn(move || {
                let pre_adler = adler32(1, cand);
                let mut c = Compressor::new(CompressionLevel::png(34));
                let mut out = vec![0u8; Compressor::zlib_compress_bound(cand.len())];
                let res = c.zlib_compress_with_checkpoint(cand, &mut out, Unstoppable, |ckpt| {
                    let sz = ckpt.zlib_bytes();
                    let cur_best = best_zlib_len.load(Ordering::Relaxed);
                    if sz < cur_best {
                        // Only serialize when strictly beating the shared incumbent
                        let mut zbuf = vec![0u8; sz];
                        let w = ckpt.write_zlib_with_adler32(&mut zbuf, pre_adler).unwrap();
                        debug_assert_eq!(w, sz);
                        serializations.fetch_add(1, Ordering::Relaxed);

                        let mut guard = best_result.lock().unwrap_or_else(|e| e.into_inner());
                        let prev = best_zlib_len.load(Ordering::Relaxed);
                        if sz < prev {
                            best_zlib_len.store(sz, Ordering::Relaxed);
                            *guard = Some((idx, zbuf));
                        }
                        CheckpointAction::Continue
                    } else if sz > cur_best + 512 && ckpt.stagnant_passes() >= 1 {
                        // Clearly dominated & stagnating — prune early
                        pruned_count.fetch_add(1, Ordering::Relaxed);
                        CheckpointAction::Cancel
                    } else {
                        CheckpointAction::Continue
                    }
                });
                if let Err(e) = res {
                    assert_eq!(e, CompressionError::Stopped(StopReason::Cancelled));
                }
            });
        }
    });

    let guard = best_result.lock().unwrap_or_else(|e| e.into_inner());
    let (winner_idx, ref winner_zlib) = *guard.as_ref().expect("expected a winning candidate");
    assert_eq!(winner_idx, 0, "most compressible candidate should win");
    assert_eq!(winner_zlib.len(), best_zlib_len.load(Ordering::Relaxed));
    roundtrip_zlib(winner_zlib, candidates[winner_idx]);
    assert!(
        serializations.load(Ordering::Relaxed) >= 1,
        "winner must have serialized at least once"
    );
    // Notice pruning is non-deterministic only if thread 0 hasn't finished pass 0 yet,
    // so run a deterministic single-thread check of stagnation pruning too.
    let mut c = Compressor::new(CompressionLevel::png(35));
    let mut out = vec![0u8; Compressor::zlib_compress_bound(cand3.len())];
    let mut saw_stagnant = false;
    let res = c.zlib_compress_with_checkpoint(&cand3, &mut out, Unstoppable, |ckpt| {
        if ckpt.stagnant_passes() >= 1 {
            saw_stagnant = true;
            CheckpointAction::Cancel
        } else {
            CheckpointAction::Continue
        }
    });
    assert!(saw_stagnant, "incompressible data should stagnate quickly");
    assert_eq!(res, Err(CompressionError::Stopped(StopReason::Cancelled)));
}

#[test]
fn strip_compressor_checkpoints_concat_and_standalone_zlib() {
    let s0 = structured_payload(10 * 1024);
    let s1 = structured_payload(9 * 1024);
    let s2 = structured_payload(8 * 1024);
    let strips: [&[u8]; 3] = [&s0, &s1, &s2];

    for level in [
        CompressionLevel::png(20),
        CompressionLevel::png(30),
        CompressionLevel::png(34),
    ] {
        // 1. Continue mode: byte-identical to StripCompressor::compress, plus
        // every mid-pass write_zlib_to on non-final strips is a valid standalone zlib stream.
        let mut ref_sc = StripCompressor::new(level);
        let mut ckpt_sc = StripCompressor::new(level);

        let mut z_stream = ckpt_sc.zlib_header().to_vec();
        let mut starts = Vec::new();
        let mut combined_adler = 1u32;

        for (k, strip) in strips.iter().enumerate() {
            let is_last = k + 1 == strips.len();
            let strip_adler = adler32(1, strip);
            starts.push(z_stream.len());

            let kind = StripKind::from_is_last(is_last);
            let mut ref_out = vec![0u8; StripCompressor::bound(strip.len())];
            let ref_n = ref_sc
                .compress(strip, &mut ref_out, kind, Unstoppable)
                .unwrap();

            let mut ckpt_out = vec![0u8; StripCompressor::bound(strip.len())];
            let mut calls = 0usize;
            let ckpt_n = ckpt_sc
                .compress_with_checkpoint(strip, &mut ckpt_out, kind, Unstoppable, |ckpt| {
                    calls += 1;
                    // Exact expected sizes
                    let expected_z_extra = if is_last { 6 } else { 11 };
                    let expected_g_extra = if is_last { 18 } else { 23 };
                    assert_eq!(ckpt.zlib_bytes(), ckpt.deflate_bytes() + expected_z_extra);
                    assert_eq!(ckpt.gzip_bytes(), ckpt.deflate_bytes() + expected_g_extra);

                    if calls <= 2 {
                        let mut z_standalone = vec![0u8; ckpt.zlib_bytes()];
                        let zn = ckpt.write_zlib_to(&mut z_standalone).unwrap();
                        assert_eq!(zn, z_standalone.len());
                        roundtrip_zlib(&z_standalone, strip);

                        let mut z_pre = vec![0u8; ckpt.zlib_bytes()];
                        ckpt.write_zlib_with_adler32(&mut z_pre, strip_adler)
                            .unwrap();
                        assert_eq!(z_pre, z_standalone);

                        let mut g_standalone = vec![0u8; ckpt.gzip_bytes()];
                        let gn = ckpt.write_gzip_to(&mut g_standalone).unwrap();
                        assert_eq!(gn, g_standalone.len());
                        roundtrip_gzip(&g_standalone, strip);
                    }
                    CheckpointAction::Continue
                })
                .unwrap();

            assert!(calls >= 2, "{level:?} strip {k} expected >= 2 callbacks");
            assert_eq!(
                &ckpt_out[..ckpt_n],
                &ref_out[..ref_n],
                "{level:?} strip {k} mismatch"
            );

            z_stream.extend_from_slice(&ckpt_out[..ckpt_n]);
            combined_adler = adler32_combine(combined_adler, strip_adler, strip.len());
        }
        z_stream.extend_from_slice(&combined_adler.to_be_bytes());

        // Serial decode
        let expected_all: Vec<u8> = strips.iter().flat_map(|s| s.iter().copied()).collect();
        roundtrip_zlib(&z_stream, &expected_all);

        // Parallel StripDecoder verification
        let mut dec_adler = 1u32;
        let mut trailer = None;
        for (k, strip) in strips.iter().enumerate() {
            let begin = if k == 0 { 0 } else { starts[k] };
            let end = starts.get(k + 1).copied().unwrap_or(z_stream.len());
            let mut d = if k == 0 {
                StripDecoder::first_strip(&z_stream[begin..end])
            } else {
                StripDecoder::continuation_strip(&z_stream[begin..end])
            }
            .with_capacity(1 << 16);
            let mut rows = Vec::new();
            while !d.is_done() {
                let got = d.fill().unwrap();
                let n = got.len();
                rows.extend_from_slice(got);
                d.advance(n);
            }
            assert_eq!(rows, *strip);
            assert_eq!(d.ended_at_strip_boundary(), k + 1 != strips.len());
            dec_adler = adler32_combine(dec_adler, d.adler32(), rows.len());
            trailer = d.trailer();
        }
        assert_eq!(trailer, Some(dec_adler));

        // 2. Early Finish on non-final and final strips: exact match with
        // ckpt.write_deflate_to, and concatenated stream decodes cleanly!
        let mut early_z = ckpt_sc.zlib_header().to_vec();
        for (k, strip) in strips.iter().enumerate() {
            let is_last = k + 1 == strips.len();
            let mut out = vec![0u8; StripCompressor::bound(strip.len())];
            let mut snap = Vec::new();
            let mut calls = 0usize;
            let mut finished = false;
            let mut trailing = 0usize;
            let n = ckpt_sc
                .compress_with_checkpoint(
                    strip,
                    &mut out,
                    StripKind::from_is_last(is_last),
                    Unstoppable,
                    |ckpt| {
                        if finished {
                            trailing += 1;
                        }
                        calls += 1;
                        if calls == 1 {
                            snap.resize(ckpt.deflate_bytes(), 0);
                            let w = ckpt.write_deflate_to(&mut snap).unwrap();
                            assert_eq!(w, snap.len());
                            finished = true;
                            CheckpointAction::Finish
                        } else {
                            CheckpointAction::Continue
                        }
                    },
                )
                .unwrap();
            assert_eq!(trailing, 0);
            assert_eq!(&out[..n], &snap[..], "{level:?} strip {k} Finish mismatch");
            early_z.extend_from_slice(&out[..n]);
        }
        early_z.extend_from_slice(&combined_adler.to_be_bytes());
        roundtrip_zlib(&early_z, &expected_all);
    }

    // 3. compress_with_history_and_checkpoint matches compress_with_history
    let combined: Vec<u8> = strips.iter().flat_map(|s| s.iter().copied()).collect();
    let split = s0.len();
    let mut ref_sc = StripCompressor::new(CompressionLevel::png(24));
    let mut ckpt_sc = StripCompressor::new(CompressionLevel::png(24));

    let mut z_ref = ref_sc.zlib_header().to_vec();
    let mut z_ckpt = ckpt_sc.zlib_header().to_vec();

    // First strip (non-final)
    let mut b0 = vec![0u8; StripCompressor::bound(split)];
    let n0 = ref_sc
        .compress_with_history(
            StripHistory(&[]),
            &combined[..split],
            &mut b0,
            StripKind::NonFinal,
            Unstoppable,
        )
        .unwrap();
    z_ref.extend_from_slice(&b0[..n0]);

    let mut c0 = vec![0u8; StripCompressor::bound(split)];
    let mut calls0 = 0usize;
    let m0 = ckpt_sc
        .compress_with_history_and_checkpoint(
            StripHistory(&[]),
            &combined[..split],
            &mut c0,
            StripKind::NonFinal,
            Unstoppable,
            |_| {
                calls0 += 1;
                CheckpointAction::Continue
            },
        )
        .unwrap();
    assert_eq!(&c0[..m0], &b0[..n0]);
    assert!(calls0 >= 2);
    z_ckpt.extend_from_slice(&c0[..m0]);

    // Second strip with history (final)
    let rest_len = combined.len() - split;
    let mut b1 = vec![0u8; StripCompressor::bound(rest_len)];
    let n1 = ref_sc
        .compress_with_history(
            StripHistory(&combined[..split]),
            &combined[split..],
            &mut b1,
            StripKind::Final,
            Unstoppable,
        )
        .unwrap();
    z_ref.extend_from_slice(&b1[..n1]);

    let mut c1 = vec![0u8; StripCompressor::bound(rest_len)];
    let mut calls1 = 0usize;
    let m1 = ckpt_sc
        .compress_with_history_and_checkpoint(
            StripHistory(&combined[..split]),
            &combined[split..],
            &mut c1,
            StripKind::Final,
            Unstoppable,
            |_| {
                calls1 += 1;
                CheckpointAction::Continue
            },
        )
        .unwrap();
    assert_eq!(&c1[..m1], &b1[..n1]);
    assert!(calls1 >= 2);
    z_ckpt.extend_from_slice(&c1[..m1]);

    let full_adler = adler32(1, &combined);
    z_ref.extend_from_slice(&full_adler.to_be_bytes());
    z_ckpt.extend_from_slice(&full_adler.to_be_bytes());
    assert_eq!(z_ckpt, z_ref);
    roundtrip_zlib(&z_ckpt, &combined);
}

#[test]
fn checkpoint_getters_error_bounds_near_optimal_standard_and_peak_multi_block() {
    // 1. NearOptimal effort 23 (`use_best_precode = false`) exercises standard
    //    `flush_block`, all getter methods, and InsufficientSpace error paths.
    let data = structured_payload(12 * 1024);
    let mut c23 = Compressor::new(CompressionLevel::new(23));
    let mut out23 = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let mut checked_bounds = false;
    let mut saw_progress = false;
    let n23 = c23
        .zlib_compress_with_checkpoint(&data, &mut out23, Unstoppable, |ckpt| {
            let _ = ckpt.pass();
            assert!(ckpt.blocks_total() >= 1);
            assert!(ckpt.blocks_done() <= ckpt.blocks_total());
            assert!(ckpt.exact_bits() > Some(0));
            assert_eq!(ckpt.zlib_bytes(), ckpt.deflate_bytes() + 6);
            assert_eq!(ckpt.gzip_bytes(), ckpt.deflate_bytes() + 18);

            if !checked_bounds {
                let mut tiny_d = vec![0u8; ckpt.deflate_bytes().saturating_sub(1)];
                assert_eq!(
                    ckpt.write_deflate_to(&mut tiny_d),
                    Err(CompressionError::InsufficientSpace)
                );
                let mut tiny_z = vec![0u8; ckpt.zlib_bytes().saturating_sub(1)];
                assert_eq!(
                    ckpt.write_zlib_to(&mut tiny_z),
                    Err(CompressionError::InsufficientSpace)
                );
                assert_eq!(
                    ckpt.write_zlib_with_adler32(&mut tiny_z, 1),
                    Err(CompressionError::InsufficientSpace)
                );
                let mut tiny_g = vec![0u8; ckpt.gzip_bytes().saturating_sub(1)];
                assert_eq!(
                    ckpt.write_gzip_to(&mut tiny_g),
                    Err(CompressionError::InsufficientSpace)
                );
                let mut exact_d = vec![0u8; ckpt.deflate_bytes()];
                let written = ckpt.write_deflate_to(&mut exact_d).unwrap();
                assert_eq!(written, ckpt.deflate_bytes());
                roundtrip_deflate(&exact_d, &data);
                checked_bounds = true;
            }
            saw_progress = true;
            CheckpointAction::Continue
        })
        .unwrap();
    assert!(checked_bounds && saw_progress);
    roundtrip_zlib(&out23[..n23], &data);

    // 1b. NearOptimal `png(19)` (`effort = 19 < 23`, so `use_best_precode = false`)
    //     exercises the standard precode cost and `flush_block` branches in
    //     `exact_dynamic_block_bits`, `Checkpoint::write_deflate_to`, and early `Finish`.
    let mut c19 = Compressor::new(CompressionLevel::png(19));
    let mut out19 = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let mut snap19 = Vec::new();
    let n19 = c19
        .zlib_compress_with_checkpoint(&data, &mut out19, Unstoppable, |ckpt| {
            if ckpt.pass() == 1 {
                snap19.resize(ckpt.zlib_bytes(), 0);
                let w = ckpt.write_zlib_to(&mut snap19).unwrap();
                assert_eq!(w, snap19.len());
                CheckpointAction::Finish
            } else {
                CheckpointAction::Continue
            }
        })
        .unwrap();
    assert_eq!(&out19[..n19], &snap19[..]);
    roundtrip_zlib(&out19[..n19], &data);

    // 1c. FullOptimal `Compressor::clone()` after use (exercises `HuffmanScratch::clone`)
    //     and `StripCompressor::compress_with_history_and_checkpoint` at FullOptimal.
    let mut c31 = Compressor::new(CompressionLevel::new(31));
    let mut out31 = vec![0u8; Compressor::zlib_compress_bound(2048)];
    let n31 = c31
        .zlib_compress(&data[..2048], &mut out31, Unstoppable)
        .unwrap();
    roundtrip_zlib(&out31[..n31], &data[..2048]);
    let mut c31_clone = c31.clone();
    let n31_b = c31_clone
        .zlib_compress(&data[..2048], &mut out31, Unstoppable)
        .unwrap();
    assert_eq!(n31_b, n31);

    let mut sc31 = StripCompressor::new(CompressionLevel::new(31));
    let mut s_out31 = vec![0u8; StripCompressor::bound(2048)];
    let sn31 = sc31
        .compress_with_history_and_checkpoint(
            StripHistory::new(&data[..1024]),
            &data[1024..3072],
            &mut s_out31,
            StripKind::Final,
            Unstoppable,
            |_| CheckpointAction::Continue,
        )
        .unwrap();
    roundtrip_deflate(&s_out31[..sn31], &data[1024..3072]);

    // 2. Peak FullOptimal (effort 90, `peak_scoring = true`, `iterations >= 56`)
    //    on a compact multi-regime input exercises `keep_standard` and Phase 3
    //    dual-scored trajectory re-split comparison plus mid-pass checkpoints.
    let mut multi = Vec::with_capacity(12 * 1024);
    for i in 0..4096usize {
        multi.push(b"the quick brown fox jumps over the lazy dog; "[i % 45]);
    }
    let mut rng = 0x517C_C1B7_2722_0A95u64;
    for i in 0..4096usize {
        if i % 6 == 0 {
            multi.extend_from_slice(&[0x00, 0x01, 0x02, 0xFF]);
        } else {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            multi.push(((rng >> 56) as u8) & 0x3F);
        }
    }
    while multi.len() < 12 * 1024 {
        multi.extend_from_slice(b"<div class=\"row\"><span>item</span></div>\n");
    }
    multi.truncate(12 * 1024);

    let mut c90 = Compressor::new(CompressionLevel::new(90));
    let mut out90 = vec![0u8; Compressor::zlib_compress_bound(multi.len())];
    let mut peak_callbacks = 0usize;
    let n90 = c90
        .zlib_compress_with_checkpoint(&multi, &mut out90, Unstoppable, |ckpt| {
            peak_callbacks += 1;
            assert!(ckpt.blocks_total() >= 1);
            CheckpointAction::Continue
        })
        .unwrap();
    assert!(peak_callbacks >= 2);
    roundtrip_zlib(&out90[..n90], &multi);
}
