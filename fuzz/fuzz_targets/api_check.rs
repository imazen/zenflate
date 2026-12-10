// Checks behind the `fuzz_api` target, shared with the stable seed replay in
// `tests/fuzz_regression.rs` (both `include!` this file).

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use zenflate::{CompressionError, CompressionLevel, Compressor, Decompressor, Unstoppable};

#[derive(arbitrary::Arbitrary, Debug)]
pub struct Input {
    level: u8,
    mode: u8,
    expand: bool,
    stop_after: u8,
    cap: u16,
    threads: u8,
    cuts: Vec<u16>,
    data: Vec<u8>,
}

/// Op stream → image-like bytes: zero runs, literals, back-copies, byte runs.
fn expand(seed: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < seed.len() && out.len() < 300_000 {
        let op = seed[i] as usize;
        i += 1;
        match op >> 6 {
            0 => out.extend(std::iter::repeat_n(0u8, (op & 63) * 37 + 1)),
            1 => {
                let end = (i + (op & 63) + 1).min(seed.len());
                out.extend_from_slice(&seed[i..end]);
                i = end;
            }
            2 => {
                let d = ((op & 63) + 1) * 521 % 32768 + 1;
                let len = 3 + (op & 15) * 17;
                if out.len() >= d {
                    for _ in 0..len {
                        out.push(out[out.len() - d]);
                    }
                }
            }
            _ => {
                let b = seed.get(i).copied().unwrap_or(0);
                i += 1;
                out.extend(std::iter::repeat_n(b, (op & 63) * 5 + 3));
            }
        }
    }
    out
}

struct StopAfter(AtomicUsize);

impl enough::Stop for StopAfter {
    fn check(&self) -> Result<(), enough::StopReason> {
        match self.0.load(Relaxed) {
            0 => Err(enough::StopReason::Cancelled),
            n => {
                self.0.store(n - 1, Relaxed);
                Ok(())
            }
        }
    }
}

fn decodes_to(deflate: &[u8], data: &[u8], what: &str) {
    let mut out = vec![0u8; data.len()];
    let r = Decompressor::new()
        .deflate_decompress(deflate, &mut out, Unstoppable)
        .unwrap_or_else(|e| panic!("{what}: zenflate decode: {e:?}"));
    assert!(
        r.output_written == data.len() && out == data,
        "{what}: zenflate content"
    );
    let mz = miniz_oxide::inflate::decompress_to_vec(deflate)
        .unwrap_or_else(|e| panic!("{what}: miniz decode: {e:?}"));
    assert!(mz == data, "{what}: miniz content");
}

fn zlib_decodes_to(zlib: &[u8], data: &[u8], what: &str) {
    let mut out = vec![0u8; data.len()];
    let r = Decompressor::new()
        .zlib_decompress(zlib, &mut out, Unstoppable)
        .unwrap_or_else(|e| panic!("{what}: zenflate zlib decode: {e:?}"));
    assert!(
        r.output_written == data.len() && out == data,
        "{what}: zlib content"
    );
}

fn fresh_zlib(level: CompressionLevel, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let n = Compressor::new(level)
        .zlib_compress(data, &mut out, Unstoppable)
        .expect("zlib into its bound");
    out.truncate(n);
    out
}

/// Run every check `input` selects; panics on a violation.
pub fn check(input: &Input) {
    // Selector bytes keep their meaning so committed seeds keep testing what
    // they were written for: new levels and entry points take reserved values.
    let (level, incremental_ok) = match input.level % 64 {
        e @ 0..=31 => (CompressionLevel::new(e as u32), (10..=22).contains(&e)),
        l @ 32..=44 => {
            let l = (l - 32) as u32;
            (CompressionLevel::libdeflate(l), (1..=9).contains(&l))
        }
        p @ 45..=62 => {
            // png(10..=18) uses the incremental lazy parser.
            let p = (p - 45) as u32;
            (CompressionLevel::png(p), (10..=18).contains(&p))
        }
        // Reserved (63): reach png(18..=30) and full-optimal peak levels.
        _ => match input.level >> 6 {
            0 => (CompressionLevel::png(18), true),
            1 => (CompressionLevel::png(24), false),
            2 => (CompressionLevel::new(43), false),
            _ => (CompressionLevel::new(60), false),
        },
    };
    let data = if input.expand {
        expand(&input.data)
    } else {
        input.data.clone()
    };
    let max = if level.effort() >= 31 {
        16 << 10
    } else {
        256 << 10
    };
    if data.len() > max {
        return;
    }
    let name = format!("{level:?} len {}", data.len());

    match input.mode % 8 {
        0 => {
            let mut c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len())];
            let n = c
                .deflate_compress(&data, &mut out, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}: deflate into its bound: {e:?}"));
            decodes_to(&out[..n], &data, &name);
            let mut out = vec![0u8; Compressor::gzip_compress_bound(data.len())];
            let n = c
                .gzip_compress(&data, &mut out, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}: gzip into its bound: {e:?}"));
            let mut back = vec![0u8; data.len()];
            let r = Decompressor::new()
                .gzip_decompress(&out[..n], &mut back, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}: gzip decode: {e:?}"));
            assert!(
                r.output_written == data.len() && back == data,
                "{name}: gzip content"
            );
        }
        1 => {
            // Short buffer, then reuse.
            let fresh = fresh_zlib(level, &data);
            let mut c = Compressor::new(level);
            let mut small = vec![0u8; input.cap as usize % (fresh.len() + 1)];
            match c.zlib_compress(&data, &mut small, Unstoppable) {
                Ok(n) => zlib_decodes_to(&small[..n], &data, &name),
                Err(CompressionError::InsufficientSpace) => {}
                Err(e) => panic!("{name}: short buffer: {e:?}"),
            }
            let mut out = vec![0u8; Compressor::zlib_compress_bound(data.len())];
            let n = c.zlib_compress(&data, &mut out, Unstoppable).unwrap();
            assert!(out[..n] == fresh[..], "{name}: reuse after a short buffer");
        }
        2 => {
            // Stop after N checks, then reuse.
            let fresh = fresh_zlib(level, &data);
            let mut c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::zlib_compress_bound(data.len())];
            let stop = StopAfter(AtomicUsize::new(input.stop_after as usize));
            match c.zlib_compress(&data, &mut out, &stop) {
                Ok(n) => assert!(
                    out[..n] == fresh[..],
                    "{name}: completed differently under a stop"
                ),
                Err(CompressionError::Stopped(_)) => {}
                Err(e) => panic!("{name}: stop: {e:?}"),
            }
            let n = c.zlib_compress(&data, &mut out, Unstoppable).unwrap();
            assert!(out[..n] == fresh[..], "{name}: reuse after a stop");
        }
        3 => {
            // Incremental at fuzz-chosen cut points.
            let mut c = Compressor::new(level);
            let mut stream = Vec::new();
            let mut end = 0usize;
            for &cut in input.cuts.iter().take(64) {
                if end >= data.len() {
                    break;
                }
                let prev = end;
                end = (end + 1 + cut as usize).min(data.len());
                let mut out = vec![0u8; Compressor::deflate_compress_bound(end - prev) + 64];
                match c.deflate_compress_incremental(&data[..end], &mut out, false, Unstoppable) {
                    Ok(n) => stream.extend_from_slice(&out[..n]),
                    Err(e) => {
                        assert!(!incremental_ok, "{name}: incremental at {end}: {e:?}");
                        return;
                    }
                }
            }
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len() - end) + 64];
            match c.deflate_compress_incremental(&data, &mut out, true, Unstoppable) {
                Ok(n) => {
                    stream.extend_from_slice(&out[..n]);
                    decodes_to(&stream, &data, &format!("{name} incremental"));
                }
                Err(e) => assert!(!incremental_ok, "{name}: incremental final: {e:?}"),
            }
        }
        4 => {
            // Parallel gzip.
            let threads = 1 + input.threads as usize % 8;
            let mut c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::gzip_compress_bound(data.len()) + 5 * threads];
            let n = c
                .gzip_compress_parallel(&data, &mut out, threads, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}: parallel x{threads}: {e:?}"));
            let mut back = vec![0u8; data.len()];
            let r = Decompressor::new()
                .gzip_decompress(&out[..n], &mut back, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}: parallel x{threads} decode: {e:?}"));
            assert!(
                r.output_written == data.len() && back == data,
                "{name}: parallel content"
            );
        }
        5 => {
            // Independent segments at fuzz-chosen ends: one reused compressor
            // must match fresh ones, the zlib-framed stream decodes back, and
            // each strip decodes alone with StripDecoder.
            let mut ends: Vec<usize> = input
                .cuts
                .iter()
                .take(16)
                .map(|&c| c as usize % (data.len() + 1))
                .collect();
            ends.push(data.len());
            ends.sort_unstable();
            let mut reused = zenflate::png::StripCompressor::new(level);
            let mut z = reused.zlib_header().to_vec();
            let mut start = 0;
            let mut cuts = Vec::new();
            for (k, &end) in ends.iter().enumerate() {
                let seg = &data[start..end];
                let last = k + 1 == ends.len();
                let bound = zenflate::png::StripCompressor::bound(seg.len());
                let mut out = vec![0u8; bound];
                let kind = zenflate::png::StripKind::from_is_last(last);
                let n = reused
                    .compress(seg, &mut out, kind, Unstoppable)
                    .unwrap_or_else(|e| panic!("{name}: segment {k}: {e:?}"));
                let mut fresh = vec![0u8; bound];
                let m = zenflate::png::StripCompressor::new(level)
                    .compress(seg, &mut fresh, kind, Unstoppable)
                    .unwrap();
                assert!(
                    out[..n] == fresh[..m],
                    "{name}: segment {k} depends on reuse"
                );
                z.extend_from_slice(&out[..n]);
                cuts.push(z.len());
                start = end;
            }
            z.extend_from_slice(&zenflate::adler32(1, &data).to_be_bytes());
            *cuts.last_mut().unwrap() = z.len();
            zlib_decodes_to(&z, &data, &format!("{name} segments"));

            let mut prev = 0;
            let mut dstart = 0;
            let mut adler = 1;
            let mut trailer = None;
            for (k, (&cend, &dend)) in cuts.iter().zip(&ends).enumerate() {
                let mut d = if k == 0 {
                    zenflate::png::StripDecoder::first_strip(&z[prev..cend])
                } else {
                    zenflate::png::StripDecoder::continuation_strip(&z[prev..cend])
                }
                .with_capacity(1 << 12);
                let mut got = Vec::new();
                while !d.is_done() {
                    let o = d
                        .fill()
                        .unwrap_or_else(|e| panic!("{name}: strip decoder {k}: {e:?}"));
                    let m = o.len();
                    got.extend_from_slice(o);
                    d.advance(m);
                }
                assert!(got == data[dstart..dend], "{name}: strip decoder {k}");
                assert!(
                    d.ended_at_strip_boundary() == (k + 1 < ends.len()),
                    "{name}: strip decoder {k} boundary"
                );
                adler = zenflate::adler32_combine(adler, d.adler32(), got.len());
                trailer = d.trailer();
                prev = cend;
                dstart = dend;
            }
            assert!(trailer == Some(adler), "{name}: strip decoder trailer");
        }
        6 => {
            // Incremental short-buffer and stop recovery: retry must match
            // an uninterrupted incremental stream.
            if !incremental_ok || data.len() < 2 {
                return;
            }
            let half = data.len() / 2;
            let mut ref_c = Compressor::new(level);
            let mut out = vec![0u8; Compressor::deflate_compress_bound(data.len()) + 64];
            let n1 = ref_c
                .deflate_compress_incremental(&data[..half], &mut out, false, Unstoppable)
                .unwrap();
            let head = out[..n1].to_vec();
            let n2 = ref_c
                .deflate_compress_incremental(&data, &mut out, true, Unstoppable)
                .unwrap();
            let ref_tail = out[..n2].to_vec();

            let mut c = Compressor::new(level);
            let m1 = c
                .deflate_compress_incremental(&data[..half], &mut out, false, Unstoppable)
                .unwrap();
            assert!(out[..m1] == head[..], "{name}: inc recovery prefix");
            let mut small = vec![0u8; input.cap as usize % n2.max(1)];
            let _ = c.deflate_compress_incremental(&data, &mut small, true, Unstoppable);
            let stop = StopAfter(AtomicUsize::new(input.stop_after as usize % 4));
            let _ = c.deflate_compress_incremental(&data, &mut out, true, &stop);
            if c.incremental_pos() == half {
                let m2 = c
                    .deflate_compress_incremental(&data, &mut out, true, Unstoppable)
                    .unwrap();
                assert!(out[..m2] == ref_tail[..], "{name}: inc recovery tail");
                decodes_to(
                    &[head, out[..m2].to_vec()].concat(),
                    &data,
                    &format!("{name} inc recovery"),
                );
            }
        }
        7 => {
            // Strip compression with history + StripDecoder::with_history.
            if data.len() < 2 {
                return;
            }
            let cut = (input.cap as usize % (data.len() - 1)) + 1;
            let (s0, s1) = data.split_at(cut);
            let mut sc = zenflate::png::StripCompressor::new(level);
            let mut z0 = vec![0u8; zenflate::png::StripCompressor::bound(s0.len())];
            let n0 = sc
                .compress(s0, &mut z0, zenflate::png::StripKind::NonFinal, Unstoppable)
                .unwrap();
            let mut z1 = vec![0u8; zenflate::png::StripCompressor::bound(s1.len())];
            let n1 = sc
                .compress_with_history(
                    zenflate::png::StripHistory::new(s0),
                    s1,
                    &mut z1,
                    zenflate::png::StripKind::Final,
                    Unstoppable,
                )
                .unwrap();
            let mut z = sc.zlib_header().to_vec();
            z.extend_from_slice(&z0[..n0]);
            let s1_start = z.len();
            z.extend_from_slice(&z1[..n1]);
            z.extend_from_slice(&zenflate::adler32(1, &data).to_be_bytes());
            zlib_decodes_to(&z, &data, &format!("{name} strip history"));

            let mut d1 = zenflate::png::StripDecoder::continuation_strip(&z[s1_start..])
                .with_history(zenflate::png::StripHistory::new(s0))
                .with_capacity(1 << 12);
            let mut got1 = Vec::new();
            while !d1.is_done() {
                let o = d1
                    .fill()
                    .unwrap_or_else(|e| panic!("{name}: strip history decode: {e:?}"));
                let m = o.len();
                got1.extend_from_slice(o);
                d1.advance(m);
            }
            assert!(got1 == s1, "{name}: strip history content");
        }
        _ => unreachable!(),
    }
}
