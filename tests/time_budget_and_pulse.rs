//! Deterministic cooperative time-budget and `how-far` integration tests.
#![cfg(feature = "compress")]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use how_far::prelude::*;
use how_far::{
    Child, Execution, NoPulse, Outcome, PhaseSpec, PlanError, SharedPulse, Stages, StopOnly, Total,
};
use zenflate::png::{StripCompressor, StripDecoder, StripKind};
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
                .compress(
                    strip,
                    &mut buf,
                    StripKind::from_is_last(i + 1 == chunks.len()),
                    Unstoppable,
                )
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

#[test]
fn how_far_decode_pulse_oneshot_streaming_strips_and_scan() {
    let data = mixed_payload(96 * 1024, 0x2026_1208);

    // Compress in all 3 formats.
    let mut comp = Compressor::new(CompressionLevel::balanced());
    let mut raw = vec![0u8; Compressor::deflate_compress_bound(data.len())];
    let n_raw = comp.deflate_compress(&data, &mut raw, Unstoppable).unwrap();
    let mut zlib = vec![0u8; Compressor::zlib_compress_bound(data.len())];
    let n_zlib = comp.zlib_compress(&data, &mut zlib, Unstoppable).unwrap();
    let mut gzip = vec![0u8; Compressor::gzip_compress_bound(data.len())];
    let n_gzip = comp.gzip_compress(&data, &mut gzip, Unstoppable).unwrap();

    // 1. One-shot Decompressor::{deflate,zlib,gzip}_decompress_with_pulse
    let mut dec = Decompressor::new();
    for (name, format) in [("deflate", 0u8), ("zlib", 1), ("gzip", 2)] {
        let pulse = TestPulse::new(None);
        let mut out = vec![0u8; data.len() + 4096];
        let outcome = match format {
            0 => dec
                .deflate_decompress_with_pulse(&raw[..n_raw], &mut out, &pulse)
                .unwrap(),
            1 => dec
                .zlib_decompress_with_pulse(&zlib[..n_zlib], &mut out, &pulse)
                .unwrap(),
            _ => dec
                .gzip_decompress_with_pulse(&gzip[..n_gzip], &mut out, &pulse)
                .unwrap(),
        };
        assert_eq!(outcome.output_written, data.len(), "{name}: len");
        assert_eq!(&out[..outcome.output_written], &data[..], "{name}: bytes");
        assert_eq!(
            pulse.total(),
            Some(Total::Exact(data.len() as u64)),
            "{name}: final total must be Exact(output_written)"
        );
        assert_eq!(
            pulse.advanced(),
            data.len() as u64,
            "{name}: reported output bytes must equal output_written"
        );
        assert!(
            pulse.advance_calls.load(Ordering::Relaxed) >= 1,
            "{name}: should advance"
        );
        assert!(
            pulse
                .issues
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty(),
            "{name}: no plan errors"
        );

        // NoPulse and StopOnly work identically.
        let mut out2 = vec![0u8; data.len()];
        let stop_only = StopOnly::new(Unstoppable);
        let o2 = match format {
            0 => dec
                .deflate_decompress_with_pulse(&raw[..n_raw], &mut out2, &stop_only)
                .unwrap(),
            1 => dec
                .zlib_decompress_with_pulse(&zlib[..n_zlib], &mut out2, &NoPulse)
                .unwrap(),
            _ => dec
                .gzip_decompress_with_pulse(&gzip[..n_gzip], &mut out2, &stop_only)
                .unwrap(),
        };
        assert_eq!(&out2[..o2.output_written], &data[..], "{name}: inert pulse");

        // Immediate cancellation via Pulse.
        let cancel_pulse = TestPulse::new(Some(0));
        let mut out3 = vec![0u8; data.len()];
        let err = match format {
            0 => dec
                .deflate_decompress_with_pulse(&raw[..n_raw], &mut out3, &cancel_pulse)
                .unwrap_err(),
            1 => dec
                .zlib_decompress_with_pulse(&zlib[..n_zlib], &mut out3, &cancel_pulse)
                .unwrap_err(),
            _ => dec
                .gzip_decompress_with_pulse(&gzip[..n_gzip], &mut out3, &cancel_pulse)
                .unwrap_err(),
        };
        assert_eq!(err, DecompressionError::Stopped(StopReason::Cancelled));
        assert_eq!(err.as_stop_reason(), Some(StopReason::Cancelled));
    }

    // 2. Stored-block decompression reports progress via Pulse too.
    let mut store_c = Compressor::new(CompressionLevel::none());
    let mut stored = vec![0u8; Compressor::deflate_compress_bound(data.len())];
    let n_stored = store_c
        .deflate_compress(&data, &mut stored, Unstoppable)
        .unwrap();
    let stored_pulse = TestPulse::new(None);
    let mut stored_out = vec![0u8; data.len()];
    let stored_res = dec
        .deflate_decompress_with_pulse(&stored[..n_stored], &mut stored_out, &stored_pulse)
        .unwrap();
    assert_eq!(&stored_out[..stored_res.output_written], &data[..]);
    assert_eq!(stored_pulse.advanced(), data.len() as u64);
    assert_eq!(stored_pulse.total(), Some(Total::Exact(data.len() as u64)));

    // 3. StreamDecompressor::fill_with_pulse
    {
        let pulse = TestPulse::new(None);
        let mut sd = StreamDecompressor::zlib(&zlib[..n_zlib], 8192);
        let mut out = Vec::with_capacity(data.len());
        while !sd.is_done() {
            let chunk = sd.fill_with_pulse(&pulse).unwrap();
            let n = chunk.len();
            out.extend_from_slice(chunk);
            sd.advance(n);
        }
        assert_eq!(out, data);
        assert_eq!(pulse.advanced(), data.len() as u64);
        assert!(pulse.advance_calls.load(Ordering::Relaxed) >= 2);

        // Cancellation mid-stream via fill_with_pulse.
        let cancel_pulse = TestPulse::new(Some(1));
        let mut sd2 = StreamDecompressor::zlib(&zlib[..n_zlib], 4096);
        let err = loop {
            match sd2.fill_with_pulse(&cancel_pulse) {
                Ok(chunk) => {
                    let n = chunk.len();
                    sd2.advance(n);
                    assert!(!sd2.is_done(), "must cancel before completing");
                }
                Err(e) => break e,
            }
        };
        assert_eq!(err.as_stop_reason(), Some(StopReason::Cancelled));
    }

    // 4. png::StripDecoder::fill_with_pulse
    {
        let mut sc = StripCompressor::new(CompressionLevel::png(6));
        let mut strip_stream = sc.zlib_header().to_vec();
        let mut starts = vec![0usize];
        let mut adler = 1u32;
        let parts: Vec<&[u8]> = data.chunks(data.len() / 2 + 1).collect();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                starts.push(strip_stream.len());
            }
            let mut buf = vec![0u8; StripCompressor::bound(part.len())];
            let n = sc
                .compress(
                    part,
                    &mut buf,
                    StripKind::from_is_last(i + 1 == parts.len()),
                    Unstoppable,
                )
                .unwrap();
            strip_stream.extend_from_slice(&buf[..n]);
            adler = adler32_combine(adler, adler32(1, part), part.len());
        }
        strip_stream.extend_from_slice(&adler.to_be_bytes());

        let pulse = TestPulse::new(None);
        let mut reconstructed = Vec::with_capacity(data.len());
        for k in 0..parts.len() {
            let begin = starts[k];
            let end = starts.get(k + 1).copied().unwrap_or(strip_stream.len());
            let mut sd = if k == 0 {
                StripDecoder::first_strip(&strip_stream[begin..end])
            } else {
                StripDecoder::continuation_strip(&strip_stream[begin..end])
            }
            .with_capacity(8192);
            while !sd.is_done() {
                let got = sd.fill_with_pulse(&pulse).unwrap();
                let n = got.len();
                reconstructed.extend_from_slice(got);
                sd.advance(n);
            }
            assert_eq!(sd.ended_at_strip_boundary(), k + 1 != parts.len());
        }
        assert_eq!(reconstructed, data);
        assert_eq!(pulse.advanced(), data.len() as u64);

        let cancel_pulse = TestPulse::new(Some(0));
        let mut sd_cancel =
            StripDecoder::first_strip(&strip_stream[..starts[1]]).with_capacity(8192);
        let err = sd_cancel.fill_with_pulse(&cancel_pulse).unwrap_err();
        assert_eq!(err.as_stop_reason(), Some(StopReason::Cancelled));
    }

    // 5. deflate_scan_with_pulse & zlib_scan_with_pulse
    #[cfg(feature = "scan")]
    {
        let p_raw = TestPulse::new(None);
        let s_raw = zenflate::deflate_scan_with_pulse(&raw[..n_raw], None, &p_raw).unwrap();
        assert_eq!(s_raw.output_len, data.len());
        assert_eq!(s_raw.input_consumed, n_raw);
        assert_eq!(p_raw.advanced(), data.len() as u64);
        assert_eq!(p_raw.total(), Some(Total::Exact(data.len() as u64)));

        let p_zlib = TestPulse::new(None);
        let s_zlib = zenflate::zlib_scan_with_pulse(&zlib[..n_zlib], None, &p_zlib).unwrap();
        assert_eq!(s_zlib.output_len, data.len());
        assert_eq!(s_zlib.input_consumed, n_zlib);
        assert_eq!(p_zlib.advanced(), data.len() as u64);
        assert_eq!(p_zlib.total(), Some(Total::Exact(data.len() as u64)));

        let p_stop = TestPulse::new(None);
        let s_stop = zenflate::zlib_scan_with_pulse(&zlib[..n_zlib], Some(4096), &p_stop).unwrap();
        assert!(s_stop.stopped);
        assert_eq!(p_stop.advanced(), s_stop.output_len as u64);
        assert_eq!(p_stop.total(), Some(Total::Exact(s_stop.output_len as u64)));

        let p_cancel = TestPulse::new(Some(0));
        let err = zenflate::zlib_scan_with_pulse(&zlib[..n_zlib], None, &p_cancel).unwrap_err();
        assert_eq!(err.as_stop_reason(), Some(StopReason::Cancelled));
    }
}

#[test]
fn granular_effort_progression_three_decoder_parity_and_png_identity() {
    let data = mixed_payload(24 * 1024, 0x9988_7766);
    let fo_data = &data[..4 * 1024];

    // Verify granular efforts across Turbo, NearOptimal, and FullOptimal bridge/peak.
    for effort in [1u32, 2, 3, 4, 23, 25, 27, 29, 30, 31, 32, 33, 35, 44, 60] {
        let payload = if effort >= 31 { fo_data } else { &data };
        let mut c = Compressor::new(CompressionLevel::new(effort));
        let mut out = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
        let n = c.zlib_compress(payload, &mut out, Unstoppable).unwrap();
        verify_three_decoders_zlib(&out[..n], payload, &format!("new({effort})"));

        // For effort >= 31, png(effort) must produce byte-identical output to new(effort).
        if effort >= 31 {
            let mut cp = Compressor::new(CompressionLevel::png(effort));
            let mut out_p = vec![0u8; Compressor::zlib_compress_bound(payload.len())];
            let np = cp.zlib_compress(payload, &mut out_p, Unstoppable).unwrap();
            assert_eq!(
                &out_p[..np],
                &out[..n],
                "png({effort}) must match new({effort}) byte-for-byte"
            );
        }
    }

    // Flat/run-heavy filtered-PNG-like payload: FullOptimal RunsGuard keeps
    // 31..=60 at least as small as png(2) runs-only.
    let mut flat = Vec::with_capacity(2048);
    for row in 0..16u8 {
        flat.push(1); // Sub filter byte
        flat.extend(std::iter::repeat_n(0u8, 120));
        flat.push(row.wrapping_mul(7));
        flat.extend(std::iter::repeat_n(0u8, 6));
    }
    let mut out_runs = vec![0u8; Compressor::deflate_compress_bound(flat.len())];
    let n_runs = Compressor::new(CompressionLevel::png(2))
        .deflate_compress(&flat, &mut out_runs, Unstoppable)
        .unwrap();
    for effort in [31u32, 33, 44, 60] {
        let mut out_fo = vec![0u8; Compressor::deflate_compress_bound(flat.len())];
        let n_fo = Compressor::new(CompressionLevel::new(effort))
            .deflate_compress(&flat, &mut out_fo, Unstoppable)
            .unwrap();
        verify_three_decoders_deflate(&out_fo[..n_fo], &flat, &format!("flat_fo({effort})"));
        assert!(
            n_fo <= n_runs,
            "flat payload effort {effort} ({n_fo} B) regressed behind png(2) ({n_runs} B)"
        );
    }
}

#[test]
fn error_display_source_time_budget_debug_and_long_hc_windows() {
    use core::error::Error;
    use zenflate::AsStopReason;
    use zenflate::{DecompressionError, StreamError};

    // Exercise Display / Error::source / AsStopReason across all variants.
    for err in [
        CompressionError::InsufficientSpace,
        CompressionError::Stopped(StopReason::Cancelled),
    ] {
        assert!(!err.to_string().is_empty());
    }
    for err in [
        DecompressionError::BadData,
        DecompressionError::InvalidHeader,
        DecompressionError::ChecksumMismatch,
        DecompressionError::InsufficientSpace,
        DecompressionError::OutputLimitExceeded,
        DecompressionError::StallLimitExceeded,
        DecompressionError::Stopped(StopReason::TimedOut),
    ] {
        assert!(!err.to_string().is_empty());
    }
    let io_err = std::io::Error::other("synthetic io error");
    let stream_src: StreamError<std::io::Error> = StreamError::Source(io_err);
    assert!(stream_src.to_string().contains("synthetic io error"));
    assert!(stream_src.source().is_some());
    assert_eq!(stream_src.as_stop_reason(), None);

    let stream_dec: StreamError<std::io::Error> =
        StreamError::Decompress(DecompressionError::BadData);
    assert!(!stream_dec.to_string().is_empty());
    assert!(stream_dec.source().is_some());
    assert_eq!(stream_dec.as_stop_reason(), None);

    // Exercise TimeBudget Debug (native & custom), StripCompressor budget setters,
    // and StripDecoder peek / into_inner.
    let native_tb = TimeBudget::new(Duration::from_millis(25));
    assert!(format!("{native_tb:?}").contains("native"));
    let custom_tb = TimeBudget::with_clock(Duration::from_millis(25), || Duration::ZERO);
    assert!(format!("{custom_tb:?}").contains("custom"));

    let mut sc = StripCompressor::new(CompressionLevel::png(12));
    assert!(sc.time_budget().is_none());
    sc.set_time_budget(Some(native_tb));
    assert!(sc.time_budget().is_some());
    sc.set_time_budget(None);
    assert!(sc.time_budget().is_none());

    let strip_in = mixed_payload(8 * 1024, 0x3344_5566);
    let mut strip_out = vec![0u8; StripCompressor::bound(strip_in.len())];
    let header = sc.zlib_header();
    let sn = sc
        .compress(&strip_in, &mut strip_out, StripKind::Final, Unstoppable)
        .unwrap();
    let mut full_zlib = header.to_vec();
    full_zlib.extend_from_slice(&strip_out[..sn]);
    full_zlib.extend_from_slice(&zenflate::adler32(1, &strip_in).to_be_bytes());
    let mut sd = StripDecoder::first_strip(&full_zlib[..]).with_capacity(32 * 1024);
    let _ = sd.fill().unwrap();
    assert!(!sd.peek().is_empty());
    let _src = sd.into_inner();

    // Exercise >32 KiB multi-window packed hash-chain matchfinder paths across
    // libdeflate, generic lazy, and PNG modes.
    let long_data = mixed_payload(96 * 1024, 0x7788_99AA);
    for level in [
        CompressionLevel::libdeflate(5),
        CompressionLevel::libdeflate(7),
        CompressionLevel::new(11),
        CompressionLevel::new(15),
        CompressionLevel::png(12),
    ] {
        let mut c = Compressor::new(level);
        let mut out = vec![0u8; Compressor::zlib_compress_bound(long_data.len())];
        let n = c
            .zlib_compress_with_pulse(&long_data, &mut out, &zenflate::NoPulse)
            .unwrap();
        verify_three_decoders_zlib(&out[..n], &long_data, &format!("long_hc({level:?})"));
    }
}

#[test]
fn stream_decompressor_accounting_concatenated_streams_and_060_api_symmetry() {
    // 1. Exact input_consumed / output_written on concatenated zlib streams, even
    //    when the second stream immediately follows the first in one slice.
    let raw0 = mixed_payload(20 * 1024, 0xAAAA_1111);
    let raw1 = mixed_payload(12 * 1024, 0xBBBB_2222);

    let mut comp = Compressor::new(CompressionLevel::from_effort(6));
    assert_eq!(CompressionLevel::from_effort(6), CompressionLevel::new(6));

    let mut z0 = vec![0u8; Compressor::zlib_compress_bound(raw0.len())];
    let n0 = comp.zlib_compress(&raw0, &mut z0, Unstoppable).unwrap();
    z0.truncate(n0);

    let mut z1 = vec![0u8; Compressor::zlib_compress_bound(raw1.len())];
    let n1 = comp.zlib_compress(&raw1, &mut z1, Unstoppable).unwrap();
    z1.truncate(n1);

    let mut concat = Vec::with_capacity(z0.len() + z1.len());
    concat.extend_from_slice(&z0);
    concat.extend_from_slice(&z1);

    // Decode first stream from the concatenated buffer.
    let mut dec0 = StreamDecompressor::zlib(&concat[..], 4096);
    let mut out0 = Vec::new();
    while !dec0.is_done() {
        let chunk = dec0.fill().unwrap();
        let n = chunk.len();
        out0.extend_from_slice(chunk);
        dec0.advance(n);
    }
    assert_eq!(out0, raw0);
    assert_eq!(dec0.output_written(), raw0.len() as u64);
    assert_eq!(dec0.input_consumed(), z0.len() as u64);

    // Decode second stream starting at exact input_consumed() offset.
    let offset = dec0.input_consumed() as usize;
    let mut dec1 = StreamDecompressor::zlib(&concat[offset..], 4096);
    let mut out1 = Vec::new();
    while !dec1.is_done() {
        let chunk = dec1.fill().unwrap();
        let n = chunk.len();
        out1.extend_from_slice(chunk);
        dec1.advance(n);
    }
    assert_eq!(out1, raw1);
    assert_eq!(dec1.output_written(), raw1.len() as u64);
    assert_eq!(dec1.input_consumed(), z1.len() as u64);

    // 2. Adler32Hasher and Crc32Hasher twin API symmetry + INITIAL constants.
    assert_eq!(zenflate::Adler32Hasher::INITIAL, 1);
    assert_eq!(zenflate::Crc32Hasher::INITIAL, 0);

    let mut ah = zenflate::Adler32Hasher::new();
    ah.update(&raw0);
    let mut ah2 = zenflate::Adler32Hasher::new_with_initial(ah.finalize());
    ah2.update(&raw1);
    let mut combined_raw = Vec::with_capacity(raw0.len() + raw1.len());
    combined_raw.extend_from_slice(&raw0);
    combined_raw.extend_from_slice(&raw1);
    assert_eq!(ah2.finalize(), zenflate::Adler32Hasher::hash(&combined_raw));
    assert_eq!(
        zenflate::Adler32Hasher::hash(&combined_raw),
        zenflate::adler32(zenflate::Adler32Hasher::INITIAL, &combined_raw)
    );

    let mut ch = zenflate::Crc32Hasher::new();
    ch.update(&raw0);
    let mut ch2 = zenflate::Crc32Hasher::new_with_initial(ch.finalize());
    ch2.update(&raw1);
    assert_eq!(
        DecompressionError::Stopped(StopReason::Cancelled).as_stop_reason(),
        Some(StopReason::Cancelled)
    );
    assert_eq!(DecompressionError::BadData.as_stop_reason(), None);

    // 0-byte input progress reporting edge case (ByteProgress::advance(0)).
    let empty_pulse = TestPulse::new(None);
    let mut empty_out = vec![0u8; Compressor::zlib_compress_bound(0)];
    let empty_n = Compressor::new(CompressionLevel::fastest())
        .zlib_compress_with_pulse(&[], &mut empty_out, &empty_pulse)
        .unwrap();
    verify_three_decoders_zlib(&empty_out[..empty_n], &[], "empty_pulse");
    assert_eq!(empty_pulse.total(), Some(Total::Exact(0)));

    assert_eq!(ch2.finalize(), zenflate::Crc32Hasher::hash(&combined_raw));
    assert_eq!(
        zenflate::Crc32Hasher::hash(&combined_raw),
        zenflate::crc32(zenflate::Crc32Hasher::INITIAL, &combined_raw)
    );
}

/// Exercises the >= 24 MiB / >= 30 MiB compressed-input `COPY_16` large-buffer
/// whole-buffer inflate path (`slice_cursor`, `packed_offsets`, `fastloop_match_copy_16`,
/// and `core_v4_copy_16` on AVX-512) end-to-end.
#[cfg(target_pointer_width = "64")]
#[test]
fn oneshot_large_copy_16_inflate_roundtrip() {
    // Build a deterministic 36 MiB 7-bit input (~7 bits/byte, ~30.5 MiB
    // compressed) punctuated with short matches and 258-byte runs so `Turbo`
    // emits dynamic Huffman blocks (not stored blocks) totaling > 30 MiB
    // (crossing both x86_64 24 MiB and aarch64 30 MiB thresholds).
    const TOTAL: usize = 36 * 1024 * 1024;
    let mut input = vec![0u8; TOTAL];
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut pos = 0usize;
    while pos + 8 <= TOTAL {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes().map(|b| b & 0x7F);
        input[pos..pos + 8].copy_from_slice(&bytes);
        pos += 8;
    }
    // Sprinkle short/long repeats every 8 KiB so the dynamic Huffman fastloop
    // exercises literal+length pairs, short matches, and run copies in COPY_16.
    let mut blk = 8 * 1024;
    while blk + 320 < TOTAL {
        input.copy_within(blk - 200..blk - 180, blk); // 20B match, dist 200
        input[blk + 32..blk + 290].fill(0x5A); // 258B run
        blk += 8 * 1024;
    }

    let mut compressed = vec![0u8; Compressor::deflate_compress_bound(TOTAL)];
    let n = Compressor::new(CompressionLevel::fastest())
        .deflate_compress(&input, &mut compressed, Unstoppable)
        .unwrap();
    assert!(
        (30 * 1024 * 1024..TOTAL).contains(&n),
        "expected >= 30 MiB dynamic-Huffman compressed stream (< {TOTAL}), got {n}"
    );

    let mut decoded = vec![0u8; TOTAL];
    let r = Decompressor::new()
        .deflate_decompress(&compressed[..n], &mut decoded, Unstoppable)
        .unwrap();
    assert_eq!(r.input_consumed, n);
    assert_eq!(r.output_written, TOTAL);
    assert_eq!(decoded, input);
}
