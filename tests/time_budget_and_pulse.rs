//! Deterministic cooperative time-budget and `how-far` integration tests.
#![cfg(feature = "compress")]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use how_far::prelude::*;
use how_far::{
    Child, Execution, NoPulse, Outcome, PhaseSpec, PlanError, SharedPulse, Stages, StopOnly, Total,
};
use zenflate::png::StripCompressor;
use zenflate::{
    AsStopReason, CompressionError, CompressionLevel, Compressor, DecompressionError, Decompressor,
    Stop, StopReason, StreamDecompressor, TimeBudget, Unstoppable, adler32, adler32_combine,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Deterministic mixed payload: compressible runs, structured repeats, and noise.
fn mixed_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let mut out = Vec::with_capacity(len);
    let phrase = b"zenflate cooperative time-budget test payload 0123456789 ";
    while out.len() < len {
        match (out.len() / 8192) % 4 {
            0 => out.extend_from_slice(&phrase[..phrase.len().min(len - out.len())]),
            1 => {
                let n = 512.min(len - out.len());
                out.extend(std::iter::repeat_n(
                    ((r.next() % 5) as u8).wrapping_mul(3),
                    n,
                ));
            }
            2 => {
                let n = 1024.min(len - out.len());
                for _ in 0..n {
                    out.push((b'a' + (r.next() % 16) as u8) ^ 0x20);
                }
            }
            _ => {
                let n = 1024.min(len - out.len());
                for _ in 0..n {
                    out.push(r.next() as u8);
                }
            }
        }
    }
    out
}

/// Deterministic monotonic fake clock advancing by `step_ms` on every read.
fn stepped_budget(budget_ms: u64, step_ms: u64) -> (TimeBudget, Arc<AtomicU64>) {
    let ticks = Arc::new(AtomicU64::new(0));
    let ticks_clone = Arc::clone(&ticks);
    let budget = TimeBudget::with_clock(Duration::from_millis(budget_ms), move || {
        let t = ticks_clone.fetch_add(step_ms, Ordering::Relaxed);
        Duration::from_millis(t)
    });
    (budget, ticks)
}

/// Independent three-decoder verification for raw DEFLATE, zlib, and gzip.
fn verify_three_decoders_deflate(encoded: &[u8], expected: &[u8], ctx: &str) {
    let mut back = vec![0u8; expected.len()];
    let r = Decompressor::new()
        .deflate_decompress(encoded, &mut back, Unstoppable)
        .unwrap_or_else(|e| panic!("{ctx}: zenflate deflate decode failed: {e:?}"));
    assert_eq!(r.output_written, expected.len(), "{ctx}: zenflate len");
    assert_eq!(back, expected, "{ctx}: zenflate bytes");

    let miniz = miniz_oxide::inflate::decompress_to_vec(encoded)
        .unwrap_or_else(|e| panic!("{ctx}: miniz_oxide deflate decode failed: {e:?}"));
    assert_eq!(miniz, expected, "{ctx}: miniz_oxide bytes");

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut ld_out = vec![0u8; expected.len()];
        let n = libdeflater::Decompressor::new()
            .deflate_decompress(encoded, &mut ld_out)
            .unwrap_or_else(|e| panic!("{ctx}: libdeflater deflate decode failed: {e:?}"));
        assert_eq!(n, expected.len(), "{ctx}: libdeflater len");
        assert_eq!(ld_out, expected, "{ctx}: libdeflater bytes");
    }
}

fn verify_three_decoders_zlib(encoded: &[u8], expected: &[u8], ctx: &str) {
    let mut back = vec![0u8; expected.len()];
    let r = Decompressor::new()
        .zlib_decompress(encoded, &mut back, Unstoppable)
        .unwrap_or_else(|e| panic!("{ctx}: zenflate zlib decode failed: {e:?}"));
    assert_eq!(r.output_written, expected.len(), "{ctx}: zenflate zlib len");
    assert_eq!(back, expected, "{ctx}: zenflate zlib bytes");

    let miniz = miniz_oxide::inflate::decompress_to_vec_zlib(encoded)
        .unwrap_or_else(|e| panic!("{ctx}: miniz_oxide zlib decode failed: {e:?}"));
    assert_eq!(miniz, expected, "{ctx}: miniz_oxide zlib bytes");

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut ld_out = vec![0u8; expected.len()];
        let n = libdeflater::Decompressor::new()
            .zlib_decompress(encoded, &mut ld_out)
            .unwrap_or_else(|e| panic!("{ctx}: libdeflater zlib decode failed: {e:?}"));
        assert_eq!(n, expected.len(), "{ctx}: libdeflater zlib len");
        assert_eq!(ld_out, expected, "{ctx}: libdeflater zlib bytes");
    }
}

fn verify_three_decoders_gzip(encoded: &[u8], expected: &[u8], ctx: &str) {
    let mut back = vec![0u8; expected.len()];
    let r = Decompressor::new()
        .gzip_decompress(encoded, &mut back, Unstoppable)
        .unwrap_or_else(|e| panic!("{ctx}: zenflate gzip decode failed: {e:?}"));
    assert_eq!(r.output_written, expected.len(), "{ctx}: zenflate gzip len");
    assert_eq!(back, expected, "{ctx}: zenflate gzip bytes");

    // Strip gzip header (10B) and trailer (8B) for miniz raw deflate check, plus verify ISIZE.
    assert!(encoded.len() >= 18, "{ctx}: gzip too short");
    let miniz = miniz_oxide::inflate::decompress_to_vec(&encoded[10..encoded.len() - 8])
        .unwrap_or_else(|e| panic!("{ctx}: miniz_oxide gzip payload failed: {e:?}"));
    assert_eq!(miniz, expected, "{ctx}: miniz_oxide gzip bytes");
    let isize_le = u32::from_le_bytes(encoded[encoded.len() - 4..].try_into().unwrap());
    assert_eq!(isize_le, expected.len() as u32, "{ctx}: gzip ISIZE");

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut ld_out = vec![0u8; expected.len()];
        let n = libdeflater::Decompressor::new()
            .gzip_decompress(encoded, &mut ld_out)
            .unwrap_or_else(|e| panic!("{ctx}: libdeflater gzip decode failed: {e:?}"));
        assert_eq!(n, expected.len(), "{ctx}: libdeflater gzip len");
        assert_eq!(ld_out, expected, "{ctx}: libdeflater gzip bytes");
    }
}

fn representative_levels() -> Vec<(&'static str, CompressionLevel)> {
    vec![
        ("new(0)", CompressionLevel::new(0)),
        ("new(1)", CompressionLevel::new(1)),
        ("new(6)", CompressionLevel::new(6)),
        ("new(10)", CompressionLevel::new(10)),
        ("new(15)", CompressionLevel::new(15)),
        ("new(22)", CompressionLevel::new(22)),
        ("new(30)", CompressionLevel::new(30)),
        ("new(31)", CompressionLevel::new(31)),
        ("png(1)", CompressionLevel::png(1)),
        ("png(2)", CompressionLevel::png(2)),
        ("png(6)", CompressionLevel::png(6)),
        ("png(12)", CompressionLevel::png(12)),
        ("png(20)", CompressionLevel::png(20)),
        ("png(30)", CompressionLevel::png(30)),
        ("libdeflate(1)", CompressionLevel::libdeflate(1)),
        ("libdeflate(6)", CompressionLevel::libdeflate(6)),
        ("libdeflate(12)", CompressionLevel::libdeflate(12)),
    ]
}

#[test]
fn deterministic_time_budget_all_formats_strategies_bounds_and_reuse() {
    let data = mixed_payload(96 * 1024, 0x1234_5678);
    let small_for_fo = &data[..24 * 1024];

    for (name, level) in representative_levels() {
        let payload = if level.effort() >= 31 {
            small_for_fo
        } else {
            &data
        };

        // Reference unconstrained output from a fresh compressor (for reuse verification).
        let mut fresh_deflate = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
        let fresh_d_len = Compressor::new(level)
            .deflate_compress(payload, &mut fresh_deflate, Unstoppable)
            .unwrap();
        let fresh_deflate = &fresh_deflate[..fresh_d_len];

        let mut c = Compressor::new(level);

        // Test both immediate expiry (0 ms) and mid-stream expiry (budget 3 ms, +1 ms/read).
        for (mode, budget_ms, step_ms) in [("immediate", 0, 1), ("midstream", 3, 1)] {
            let (budget, _) = stepped_budget(budget_ms, step_ms);
            c.set_time_budget(Some(budget));

            // 1. Raw DEFLATE (exact bound buffer!)
            let mut out_d = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
            let nd = c
                .deflate_compress(payload, &mut out_d, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}/{mode} deflate failed: {e:?}"));
            assert!(nd <= out_d.len());
            if mode == "immediate" {
                assert!(
                    c.time_budget_expired(),
                    "{name}: immediate budget must expire"
                );
            }
            verify_three_decoders_deflate(&out_d[..nd], payload, &format!("{name}/{mode}/deflate"));

            // 2. Zlib (exact bound buffer, checksum verified by all 3 decoders!)
            let mut out_z = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
            let nz = c
                .zlib_compress(payload, &mut out_z, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}/{mode} zlib failed: {e:?}"));
            assert!(nz <= out_z.len());
            if mode == "immediate" {
                assert!(
                    c.time_budget_expired(),
                    "{name}: immediate zlib budget must expire"
                );
            }
            verify_three_decoders_zlib(&out_z[..nz], payload, &format!("{name}/{mode}/zlib"));

            // 3. Gzip (exact bound buffer, CRC-32 + ISIZE verified by all 3 decoders!)
            let mut out_g = vec![0u8; Compressor::gzip_compress_bound(payload.len())];
            let ng = c
                .gzip_compress(payload, &mut out_g, Unstoppable)
                .unwrap_or_else(|e| panic!("{name}/{mode} gzip failed: {e:?}"));
            assert!(ng <= out_g.len());
            if mode == "immediate" {
                assert!(
                    c.time_budget_expired(),
                    "{name}: immediate gzip budget must expire"
                );
            }
            verify_three_decoders_gzip(&out_g[..ng], payload, &format!("{name}/{mode}/gzip"));

            // 4. Reuse on same compressor with generous budget must match fresh byte-for-byte!
            let (generous, _) = stepped_budget(3_600_000, 1);
            c.set_time_budget(Some(generous));
            let mut reused = vec![0u8; Compressor::deflate_compress_bound(payload.len())];
            let nr = c
                .deflate_compress(payload, &mut reused, Unstoppable)
                .unwrap();
            assert!(
                !c.time_budget_expired(),
                "{name}/{mode}: generous budget should not expire"
            );
            assert_eq!(
                &reused[..nr],
                fresh_deflate,
                "{name}/{mode}: reused compressor output diverged from fresh after timeout"
            );
        }
    }
}

#[cfg(feature = "threads")]
#[test]
fn deterministic_time_budget_parallel_gzip_and_strip_compressor() {
    let data = mixed_payload(160 * 1024, 0xCAFE_BABE);

    for level in [
        CompressionLevel::fastest(),
        CompressionLevel::balanced(),
        CompressionLevel::high(),
        CompressionLevel::best(),
        CompressionLevel::png(6),
    ] {
        // Parallel gzip with immediate and mid-stream budgets.
        for (budget_ms, step_ms) in [(0, 1), (4, 1)] {
            let (budget, _) = stepped_budget(budget_ms, step_ms);
            let mut c = Compressor::new(level).with_time_budget(budget);
            let bound = Compressor::gzip_compress_bound(data.len()) + 4 * 6;
            let mut out = vec![0u8; bound];
            let n = c
                .gzip_compress_parallel(&data, &mut out, 4, Unstoppable)
                .unwrap();
            if budget_ms == 0 {
                assert!(c.time_budget_expired());
            }
            verify_three_decoders_gzip(&out[..n], &data, "parallel_gzip_budget");
        }

        // StripCompressor with immediate budget across 3 strips + Adler-32 combine.
        let (budget, _) = stepped_budget(0, 1);
        let mut sc = StripCompressor::new(level).with_time_budget(budget);
        let mut z = sc.zlib_header().to_vec();
        let mut adler = 1u32;
        let chunks: Vec<&[u8]> = data.chunks(data.len() / 3 + 1).collect();
        for (i, strip) in chunks.iter().enumerate() {
            let mut buf = vec![0u8; StripCompressor::bound(strip.len())];
            let n = sc
                .compress(strip, i + 1 == chunks.len(), &mut buf, Unstoppable)
                .unwrap();
            assert!(sc.time_budget_expired());
            z.extend_from_slice(&buf[..n]);
            adler = adler32_combine(adler, adler32(1, strip), strip.len());
        }
        z.extend_from_slice(&adler.to_be_bytes());
        verify_three_decoders_zlib(&z, &data, "strip_compressor_budget");
    }
}

#[test]
fn time_budget_progressive_quality_on_near_and_full_optimal() {
    let data = mixed_payload(28 * 1024, 0x55AA_1234);

    for level in [CompressionLevel::new(30), CompressionLevel::new(46)] {
        let mut out_zero = vec![0u8; Compressor::zlib_compress_bound(data.len())];
        let (zero_budget, _) = stepped_budget(0, 1);
        let mut c = Compressor::new(level).with_time_budget(zero_budget);
        let n_zero = c.zlib_compress(&data, &mut out_zero, Unstoppable).unwrap();
        assert!(c.time_budget_expired());
        verify_three_decoders_zlib(&out_zero[..n_zero], &data, "progressive_zero");

        let mut out_full = vec![0u8; Compressor::zlib_compress_bound(data.len())];
        let (full_budget, _) = stepped_budget(10_000_000, 1);
        c.set_time_budget(Some(full_budget));
        let n_full = c.zlib_compress(&data, &mut out_full, Unstoppable).unwrap();
        assert!(!c.time_budget_expired());
        verify_three_decoders_zlib(&out_full[..n_full], &data, "progressive_full");

        assert!(
            n_full <= n_zero,
            "level {:?}: full budget ({n_full} B) exceeded immediate-expiry budget ({n_zero} B)",
            level
        );
    }
}

struct CancelAfter {
    remaining: AtomicUsize,
}

impl CancelAfter {
    fn new(n: usize) -> Self {
        Self {
            remaining: AtomicUsize::new(n),
        }
    }
}

fn dec_remaining(counter: &AtomicUsize) -> bool {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let Some(next) = cur.checked_sub(1) else {
            return false;
        };
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

impl Stop for CancelAfter {
    fn check(&self) -> Result<(), StopReason> {
        if dec_remaining(&self.remaining) {
            Ok(())
        } else {
            Err(StopReason::Cancelled)
        }
    }
}

#[test]
fn hard_cancellation_overrides_expired_time_budget() {
    let data = mixed_payload(64 * 1024, 0xBEEF_0001);

    for level in [
        CompressionLevel::new(0),
        CompressionLevel::fastest(),
        CompressionLevel::balanced(),
        CompressionLevel::best(),
        CompressionLevel::new(31),
        CompressionLevel::png(6),
    ] {
        let payload = if level.effort() >= 31 {
            &data[..20 * 1024]
        } else {
            &data
        };
        let (zero_budget, _) = stepped_budget(0, 1);
        let mut c = Compressor::new(level).with_time_budget(zero_budget);
        let mut out = vec![0u8; Compressor::zlib_compress_bound(payload.len())];

        // Immediate cancel + expired budget => must hard-cancel, never soft-finalize.
        let cancel = CancelAfter::new(0);
        let err = c
            .zlib_compress(payload, &mut out, &cancel)
            .expect_err("hard cancel must override expired time budget");
        assert_eq!(err, CompressionError::Stopped(StopReason::Cancelled));
        assert_eq!(err.as_stop_reason(), Some(StopReason::Cancelled));

        // Reuse after hard cancel with generous budget still matches fresh.
        let (generous, _) = stepped_budget(10_000_000, 1);
        c.set_time_budget(Some(generous));
        let n = c.zlib_compress(payload, &mut out, Unstoppable).unwrap();
        let mut fresh = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
        let nf = Compressor::new(level)
            .zlib_compress(payload, &mut fresh, Unstoppable)
            .unwrap();
        assert_eq!(&out[..n], &fresh[..nf]);
    }
}

/// Recording `how_far::Pulse` used to verify exact totals, monotonic progress,
/// no overruns, and cancellation classification.
struct TestPulse {
    total: Mutex<Option<Total>>,
    advanced: AtomicU64,
    advance_calls: AtomicUsize,
    cancel_after: Option<AtomicUsize>,
    cancelled: AtomicBool,
    issues: Mutex<Vec<PlanError>>,
}

impl TestPulse {
    fn new(cancel_after: Option<usize>) -> Self {
        Self {
            total: Mutex::new(None),
            advanced: AtomicU64::new(0),
            advance_calls: AtomicUsize::new(0),
            cancel_after: cancel_after.map(AtomicUsize::new),
            cancelled: AtomicBool::new(false),
            issues: Mutex::new(Vec::new()),
        }
    }

    fn total(&self) -> Option<Total> {
        *self.total.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn advanced(&self) -> u64 {
        self.advanced.load(Ordering::Relaxed)
    }
}

impl Stop for TestPulse {
    fn check(&self) -> Result<(), StopReason> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(StopReason::Cancelled);
        }
        if let Some(rem) = &self.cancel_after
            && !dec_remaining(rem)
        {
            self.cancelled.store(true, Ordering::Relaxed);
            return Err(StopReason::Cancelled);
        }
        Ok(())
    }

    fn may_stop(&self) -> bool {
        self.cancel_after.is_some()
    }
}

impl how_far::Report for TestPulse {
    fn advance(&self, completed: u64) {
        self.advanced.fetch_add(completed, Ordering::Relaxed);
        self.advance_calls.fetch_add(1, Ordering::Relaxed);
    }
}

impl how_far::Pulse for TestPulse {
    fn record_issue(&self, error: PlanError) {
        self.issues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error);
    }

    fn split(
        &self,
        _execution: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<Vec<Child<'_>>, PlanError> {
        PhaseSpec::validate_split(parts)?;
        Ok(parts.iter().map(|_| Child::inert()).collect())
    }

    fn set_total(&self, total: Total) -> Result<(), PlanError> {
        *self.total.lock().unwrap_or_else(PoisonError::into_inner) = Some(total);
        Ok(())
    }

    fn share(&self) -> Result<SharedPulse, PlanError> {
        Err(PlanError::NotShareable)
    }
}

#[test]
fn how_far_pulse_bounded_progress_and_stop_only() {
    let data = mixed_payload(96 * 1024, 0x9988_7766);

    for level in [
        CompressionLevel::new(0),
        CompressionLevel::fastest(),
        CompressionLevel::balanced(),
        CompressionLevel::best(),
        CompressionLevel::new(31),
        CompressionLevel::png(6),
    ] {
        let payload = if level.effort() >= 31 {
            &data[..20 * 1024]
        } else {
            &data
        };
        let mut c = Compressor::new(level);

        // NoPulse works and produces identical output to Unstoppable.
        let mut out_a = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
        let mut out_b = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
        let na = c.zlib_compress(payload, &mut out_a, Unstoppable).unwrap();
        let nb = c
            .zlib_compress_with_pulse(payload, &mut out_b, &NoPulse)
            .unwrap();
        assert_eq!(&out_a[..na], &out_b[..nb]);

        // Live Pulse receives Total::Exact(payload.len()) and reaches it with zero overrun.
        let pulse = TestPulse::new(None);
        let nd = c
            .deflate_compress_with_pulse(payload, &mut out_a, &pulse)
            .unwrap();
        verify_three_decoders_deflate(&out_a[..nd], payload, "pulse_deflate");
        assert_eq!(pulse.total(), Some(Total::Exact(payload.len() as u64)));
        assert_eq!(pulse.advanced(), payload.len() as u64);
        assert!(
            pulse
                .issues
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );

        // Gzip with pulse + StopOnly cancellation.
        let mut out_g = vec![0u8; Compressor::gzip_compress_bound(payload.len())];
        let pulse_g = TestPulse::new(None);
        let ng = c
            .gzip_compress_with_pulse(payload, &mut out_g, &pulse_g)
            .unwrap();
        verify_three_decoders_gzip(&out_g[..ng], payload, "pulse_gzip");
        assert_eq!(pulse_g.advanced(), payload.len() as u64);

        if level.effort() > 0 {
            let cancel_stop = CancelAfter::new(1);
            let stop_only = StopOnly::borrowed(&cancel_stop);
            let err = c
                .deflate_compress_with_pulse(payload, &mut out_a, &stop_only)
                .expect_err("StopOnly cancel must abort");
            assert_eq!(err, CompressionError::Stopped(StopReason::Cancelled));
        }

        // Combined Pulse + TimeBudget: completes early and still reports exact total bytes.
        let (zero_budget, _) = stepped_budget(0, 1);
        c.set_time_budget(Some(zero_budget));
        let pulse_budget = TestPulse::new(None);
        let nz = c
            .zlib_compress_with_pulse(payload, &mut out_b, &pulse_budget)
            .unwrap();
        assert!(c.time_budget_expired());
        assert_eq!(
            pulse_budget.total(),
            Some(Total::Exact(payload.len() as u64))
        );
        assert_eq!(pulse_budget.advanced(), payload.len() as u64);
        verify_three_decoders_zlib(&out_b[..nz], payload, "pulse_plus_budget");
    }

    #[cfg(feature = "threads")]
    {
        let mut c = Compressor::new(CompressionLevel::balanced());
        let bound = Compressor::gzip_compress_bound(data.len()) + 4 * 6;
        let mut out = vec![0u8; bound];
        let pulse = TestPulse::new(None);
        let n = c
            .gzip_compress_parallel_with_pulse(&data, &mut out, 4, &pulse)
            .unwrap();
        assert_eq!(pulse.total(), Some(Total::Exact(data.len() as u64)));
        assert_eq!(pulse.advanced(), data.len() as u64);
        verify_three_decoders_gzip(&out[..n], &data, "pulse_parallel_gzip");
    }
}

#[test]
fn how_far_stages_and_as_stop_reason_classification() {
    let data = mixed_payload(32 * 1024, 0xABCD_EF01);

    // Stages::define + finish_phase works directly with Compressor and Decompressor
    // because CompressionError, DecompressionError, and StreamError implement AsStopReason.
    let (mut stages, [enc_key, dec_key]) = Stages::define(
        &NoPulse,
        [
            PhaseSpec::new("compress", 1, Total::Exact(data.len() as u64)),
            PhaseSpec::new("decompress", 1, Total::Exact(data.len() as u64)),
        ],
    );
    let enc = stages.begin(enc_key);
    let mut c = Compressor::new(CompressionLevel::balanced());
    let mut z = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let n = c
        .zlib_compress_with_pulse(&data, &mut z, &enc)
        .finish_phase(enc)
        .unwrap();

    let dec = stages.begin(dec_key);
    let mut back = vec![0u8; data.len()];
    let out = Decompressor::new()
        .zlib_decompress(&z[..n], &mut back, &dec)
        .finish_phase(dec)
        .unwrap();
    let final_res: Result<(), DecompressionError> = stages.complete(Ok(()));
    final_res.unwrap();
    assert_eq!(out.output_written, data.len());
    assert_eq!(back, data);

    // Explicit Outcome classification checks via AsStopReason.
    assert_eq!(
        Outcome::from_result::<(), _>(
            &Err(CompressionError::Stopped(StopReason::Cancelled)),
            |e| { e.as_stop_reason().is_some() }
        ),
        Outcome::Cancelled
    );
    assert_eq!(
        Outcome::from_result::<(), _>(&Err(CompressionError::InsufficientSpace), |e| {
            e.as_stop_reason().is_some()
        }),
        Outcome::Failed
    );
    assert_eq!(
        DecompressionError::Stopped(StopReason::TimedOut).as_stop_reason(),
        Some(StopReason::TimedOut)
    );
    assert_eq!(DecompressionError::BadData.as_stop_reason(), None);

    // StreamError delegates AsStopReason to DecompressionError.
    let mut sd = StreamDecompressor::zlib(&b"not valid zlib"[..], 1024);
    let stream_err = sd.fill().unwrap_err();
    assert_eq!(stream_err.as_stop_reason(), None);
    let cancelled_stream_err: zenflate::StreamError<core::convert::Infallible> =
        DecompressionError::Stopped(StopReason::Cancelled).into();
    assert_eq!(
        cancelled_stream_err.as_stop_reason(),
        Some(StopReason::Cancelled)
    );

    #[cfg(feature = "scan")]
    {
        let cancel = CancelAfter::new(0);
        let scan_err = zenflate::zlib_scan(&z[..n], None, &cancel).unwrap_err();
        assert_eq!(scan_err.as_stop_reason(), Some(StopReason::Cancelled));
    }
}

#[cfg(all(
    feature = "std",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
#[test]
fn native_std_time_budget_constructor_and_getter() {
    let budget = TimeBudget::new(Duration::from_millis(50));
    assert_eq!(budget.duration(), Duration::from_millis(50));
    let mut c = Compressor::new(CompressionLevel::balanced()).with_time_budget(budget);
    assert_eq!(
        c.time_budget().map(TimeBudget::duration),
        Some(Duration::from_millis(50))
    );
    let data = mixed_payload(16 * 1024, 7);
    let mut out = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let n = c.zlib_compress(&data, &mut out, Unstoppable).unwrap();
    verify_three_decoders_zlib(&out[..n], &data, "native_std_budget");
    c.set_time_budget(None);
    assert!(c.time_budget().is_none());
}
