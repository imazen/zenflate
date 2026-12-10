//! Cooperative wall-clock time budgets and bounded progress reporting for compression.
//!
//! A [`TimeBudget`] bounds how long a single compression call spends searching
//! and optimizing before finalizing the best complete DEFLATE/zlib/gzip stream
//! it has built so far. Unlike hard cancellation (`enough::StopReason::Cancelled`),
//! budget expiry still emits a complete, independently decodable stream within
//! the documented output bound and with exact wrapper checksums.

#[cfg(not(feature = "std"))]
use alloc::sync::Arc;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;
#[cfg(feature = "std")]
use std::sync::Arc;

use enough::{Stop, StopReason};

use crate::error::CompressionError;

#[derive(Clone)]
struct CustomClock(Arc<dyn Fn() -> Duration + Send + Sync>);

impl core::panic::UnwindSafe for CustomClock {}
impl core::panic::RefUnwindSafe for CustomClock {}

#[derive(Clone)]
enum ClockSource {
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    Native,
    Custom(CustomClock),
}

enum ClockInstant {
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    Native(std::time::Instant),
    Custom(Duration),
}

/// Cooperative time budget for one-shot or strip compression.
///
/// Configure on [`Compressor`](crate::Compressor) with
/// [`Compressor::with_time_budget`](crate::Compressor::with_time_budget) or
/// [`Compressor::set_time_budget`](crate::Compressor::set_time_budget) (or on
/// [`StripCompressor`](crate::png::StripCompressor)). Each compression call
/// starts a fresh timer from the configured clock. When the budget expires, the
/// compressor finishes the best complete stream it has produced so far instead
/// of returning an error, and
/// [`Compressor::time_budget_expired`](crate::Compressor::time_budget_expired)
/// reports `true`.
///
/// Hard cancellation via `enough::Stop` (`StopReason::Cancelled`) always takes
/// precedence over a time budget and aborts with
/// [`CompressionError::Stopped`].
///
/// # Clock selection
///
/// - On native `std` targets (and WASI), `TimeBudget::new` reads the standard
///   monotonic clock (`std::time::Instant`).
/// - On browser WebAssembly (`wasm32-unknown-unknown`, where `Instant::now()`
///   panics) and `no_std` targets, use [`TimeBudget::with_clock`] with a
///   caller-provided monotonic clock (for example wrapping `performance.now()`
///   in a `Duration`).
///
/// # Check granularity and minimum finalization work
///
/// Budget checks run at the same cooperative checkpoints as `enough::Stop`:
///
/// - **Block-based LZ strategies** (Turbo, FastHt, HtGreedy, Greedy, Lazy,
///   Lazy2, PNG): every block boundary and every 16 KiB of input inside a
///   block. On expiry, already-emitted compressed blocks are kept, any
///   already-parsed lazy/PNG block awaiting only its runs-only guard is
///   flushed, and any remaining unparsed tail is written as 64 KiB stored
///   blocks in a single linear copy.
/// - **Near-optimal (`new(23..=30)`, `png(19..=30)`, `libdeflate(10..=12)`)**:
///   every 16 KiB during binary-tree matchfinding and before each backward-DP
///   refinement pass. On expiry mid-DP, the best completed DP parse for the
///   current block is flushed; on expiry during matchfinding, the remaining
///   tail is emitted as stored blocks.
/// - **Full-optimal (`new(31..=200)`, `png(31..=200)`)**: every 128 input
///   positions (and every 8,192 warmup positions), every 1,024 hash-chain steps
///   (and 32,768 cumulative steps), every 16 exhaustive block-split probes (or
///   every coarse probe), every squeeze iteration, and between emitted blocks.
///   On expiry, Phase 1 completes any remaining greedy seed tail as literals,
///   Phase 2 keeps the best parse found per block (or its greedy seed without
///   allocating further match caches), Phase 3 re-splitting is skipped, and
///   Phase 4 encodes the resulting blocks linearly.
///
/// Wrapper headers and trailers (zlib Adler-32, gzip CRC-32 + ISIZE) are
/// always computed and written in full on timeout, and the output always fits
/// within `deflate_compress_bound` / `zlib_compress_bound` /
/// `gzip_compress_bound`.
#[derive(Clone)]
pub struct TimeBudget {
    duration: Duration,
    clock: ClockSource,
}

impl TimeBudget {
    /// Create a time budget backed by the standard monotonic clock
    /// (`std::time::Instant`).
    ///
    /// Unavailable on `wasm32-unknown-unknown` (browser WebAssembly) and
    /// `no_std` builds; use [`TimeBudget::with_clock`] there.
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    #[must_use]
    pub fn new(duration: Duration) -> Self {
        Self {
            duration,
            clock: ClockSource::Native,
        }
    }

    /// Create a time budget backed by a caller-provided monotonic clock.
    ///
    /// `now` must return elapsed time since an arbitrary monotonic origin (such
    /// as browser `performance.now()` converted to a [`Duration`]). Non-monotonic
    /// readings are saturated to zero elapsed time rather than panicking.
    #[must_use]
    pub fn with_clock(
        duration: Duration,
        now: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        Self {
            duration,
            clock: ClockSource::Custom(CustomClock(Arc::new(now))),
        }
    }

    /// Configured budget duration per compression call.
    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.duration
    }

    fn now(&self) -> ClockInstant {
        match &self.clock {
            #[cfg(all(
                feature = "std",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            ClockSource::Native => ClockInstant::Native(std::time::Instant::now()),
            ClockSource::Custom(f) => ClockInstant::Custom((f.0)()),
        }
    }

    fn elapsed_since(&self, start: &ClockInstant) -> Duration {
        match (&self.clock, start) {
            #[cfg(all(
                feature = "std",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            (ClockSource::Native, ClockInstant::Native(t0)) => {
                std::time::Instant::now().saturating_duration_since(*t0)
            }
            (ClockSource::Custom(f), ClockInstant::Custom(t0)) => (f.0)().saturating_sub(*t0),
            #[cfg(all(
                feature = "std",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            _ => unreachable!(),
        }
    }
}

impl fmt::Debug for TimeBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clock = match &self.clock {
            #[cfg(all(
                feature = "std",
                not(all(target_arch = "wasm32", target_os = "unknown"))
            ))]
            ClockSource::Native => "native",
            ClockSource::Custom(_) => "custom",
        };
        f.debug_struct("TimeBudget")
            .field("duration", &self.duration)
            .field("clock", &clock)
            .finish()
    }
}

/// Active per-call deadline combining an optional outer `Stop` (for hard
/// cancellation) with a `TimeBudget`.
pub(crate) struct ActiveDeadline<'a> {
    outer_stop: Option<&'a dyn Stop>,
    budget: &'a TimeBudget,
    start: ClockInstant,
    expired: AtomicBool,
}

impl<'a> ActiveDeadline<'a> {
    pub(crate) fn new(budget: &'a TimeBudget, outer_stop: Option<&'a dyn Stop>) -> Self {
        let start = budget.now();
        Self {
            outer_stop,
            budget,
            start,
            expired: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(crate) fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }
}

impl Stop for ActiveDeadline<'_> {
    #[inline]
    fn check(&self) -> Result<(), StopReason> {
        // Hard cancellation from the caller's outer Stop always takes precedence
        // over cooperative time-budget expiry, including during finalization.
        if let Some(outer) = self.outer_stop {
            outer.check()?;
        }
        if self.expired.load(Ordering::Relaxed) {
            return Err(StopReason::TimedOut);
        }
        if self.budget.elapsed_since(&self.start) >= self.budget.duration {
            self.expired.store(true, Ordering::Relaxed);
            return Err(StopReason::TimedOut);
        }
        Ok(())
    }
}

/// Outcome of polling an optional `Stop` inside a compression strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PollAction {
    Continue,
    SoftTimeout,
}

/// Cooperative control context passed through compression strategies.
#[derive(Clone, Copy)]
pub(crate) struct Control<'a> {
    pub(crate) stop: Option<&'a dyn Stop>,
    pub(crate) soft_timeout: bool,
    pub(crate) progress: Option<&'a ByteProgress<'a>>,
}

impl<'a> Control<'a> {
    #[inline]
    pub(crate) const fn new(
        stop: Option<&'a dyn Stop>,
        soft_timeout: bool,
        progress: Option<&'a ByteProgress<'a>>,
    ) -> Self {
        Self {
            stop,
            soft_timeout,
            progress,
        }
    }

    #[inline]
    pub(crate) fn poll(self) -> Result<PollAction, CompressionError> {
        poll_stop(self.stop, self.soft_timeout)
    }

    #[inline]
    pub(crate) fn advance(self, bytes: usize) {
        if let Some(progress) = self.progress {
            progress.advance(bytes);
        }
    }
}

/// Poll `stop` at a strategy boundary.
///
/// - When `stop` is `None` (the no-control path), this returns `Continue` with
///   zero overhead.
/// - When `soft_timeout` is `false`, any stop reason aborts with
///   `CompressionError::Stopped`.
/// - When `soft_timeout` is `true` (active `TimeBudget`), `StopReason::TimedOut`
///   returns `Ok(PollAction::SoftTimeout)` so the strategy finalizes its best
///   complete stream, while `StopReason::Cancelled` still aborts immediately.
#[inline]
pub(crate) fn poll_stop(
    stop: Option<&dyn Stop>,
    soft_timeout: bool,
) -> Result<PollAction, CompressionError> {
    match stop {
        None => Ok(PollAction::Continue),
        Some(s) => match s.check() {
            Ok(()) => Ok(PollAction::Continue),
            Err(reason) if soft_timeout && reason.is_timed_out() => Ok(PollAction::SoftTimeout),
            Err(reason) => Err(CompressionError::Stopped(reason)),
        },
    }
}

/// Bounded input-byte progress reporter backed by an optional `how_far::Pulse`.
///
/// Zero-cost when `pulse` is `None` or cannot report (`NoPulse` / `StopOnly`).
/// Guarantees reported units never exceed `Total::Exact(total)`.
pub(crate) struct ByteProgress<'a> {
    report: Option<&'a dyn how_far::Pulse>,
    total: u64,
    reported: AtomicU64,
}

impl<'a> ByteProgress<'a> {
    pub(crate) fn new(pulse: Option<&'a dyn how_far::Pulse>, total_bytes: usize) -> Self {
        let total = total_bytes as u64;
        let report = pulse.filter(|p| how_far::Report::may_report(*p));
        if let Some(p) = report {
            let _ = p.set_total(how_far::Total::Exact(total));
        }
        Self {
            report,
            total,
            reported: AtomicU64::new(0),
        }
    }

    /// Report up to `bytes` newly completed input bytes, clamped to `total`.
    #[inline]
    pub(crate) fn advance(&self, bytes: usize) {
        let Some(p) = self.report else {
            return;
        };
        let add = bytes as u64;
        if add == 0 {
            return;
        }
        let mut cur = self.reported.load(Ordering::Relaxed);
        loop {
            let remaining = self.total.saturating_sub(cur);
            if remaining == 0 {
                return;
            }
            let delta = add.min(remaining);
            match self.reported.compare_exchange_weak(
                cur,
                cur + delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    p.advance(delta);
                    return;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Report any remaining unreported input bytes upon successful completion.
    #[inline]
    pub(crate) fn finish_remaining(&self) {
        let Some(p) = self.report else {
            return;
        };
        let mut cur = self.reported.load(Ordering::Relaxed);
        loop {
            let remaining = self.total.saturating_sub(cur);
            if remaining == 0 {
                return;
            }
            match self.reported.compare_exchange_weak(
                cur,
                self.total,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    p.advance(remaining);
                    return;
                }
                Err(actual) => cur = actual,
            }
        }
    }
}
