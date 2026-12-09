# Compression tuning and advanced usage

### Compression levels

Pick a preset or dial in a specific effort from 0 to 200:

```rust
use zenflate::CompressionLevel;

// Named presets
CompressionLevel::none()      // effort 0  — store (no compression)
CompressionLevel::fastest()   // effort 1  — turbo hash table
CompressionLevel::fast()      // effort 10 — greedy hash chains
CompressionLevel::balanced()  // effort 15 — lazy matching (default)
CompressionLevel::high()      // effort 22 — double-lazy matching
CompressionLevel::best()      // effort 30 — near-optimal parsing

// Fine-grained control (0-200, clamped)
CompressionLevel::new(12)     // lazy matching, mid-range
CompressionLevel::new(25)     // near-optimal, fast end
CompressionLevel::new(43)     // Zopfli-style full-optimal, 15 iterations

// Byte-identical C libdeflate compatibility (0-12)
CompressionLevel::libdeflate(6)
```

| Preset | Effort | Strategy | Description |
|--------|--------|----------|-------------|
| `none()` | 0 | Store | Framing only, no compression |
| `fastest()` | 1 | Turbo | Low-effort preset |
| `fast()` | 10 | Greedy | Hash chains |
| `balanced()` | 15 | Lazy | Lazy matching — good default |
| `high()` | 22 | Lazy2 | Double-lazy matching |
| `best()` | 30 | Near-optimal | Near-optimal preset |

Effort levels map to seven strategies:

| Effort | Strategy | Notes |
|--------|----------|-------|
| 0 | Store | No compression |
| 1-4 | Turbo | Single-entry hash table, fastest |
| 5-9 | FastHt | 2-entry hash table, increasing match length |
| 10 | Greedy | Hash chains with greedy matching |
| 11-17 | Lazy | Hash chains with lazy matching |
| 18-22 | Lazy2 | Double-lazy matching |
| 23-30 | Near-optimal | Near-optimal parsing via binary trees |
| 31-200 | FullOptimal | Zopfli-style iterative optimal parsing (ramps smoothly from 3 iterations at `e31` to 15 at `e43` and 184 at `e200`; `e60..=200` add dual-scored Zopfli trajectory + expanded 32-combo precode/Huffman selection, 8-combo auto-type block splitting, and small-block fixed-Huffman re-optimization) |

Higher effort within a strategy increases search depth and match quality.
Strategy transitions (e.g. e9→e10, e10→e11) can occasionally produce
slightly larger output on specific inputs due to algorithmic differences.
Use `CompressionLevel::monotonicity_fallback()` to detect and handle these
transitions — it returns the previous strategy's max effort so you can
compare both and pick the smaller result.

Reuse `Compressor` and `Decompressor` across calls to avoid re-initialization.

#### Recommended effort levels

For most uses, `balanced()` (effort 15) is a good default. Use `fast()` (effort 10)
to spend less time searching for matches.

### PNG image data

`CompressionLevel::png(effort)` is tuned for PNG IDAT streams: filtered
scanlines with long byte runs and literal-heavy residuals.

| Effort | Encoder |
|--------|---------|
| `png(1)` | Ultra-fast: literals and zero runs, one Huffman table per stream |
| `png(2)` | Runs only, exact Huffman tables per block |
| `png(3)` | Runs + hashed repeats of 8+ bytes |
| `png(4..=9)` | Runs + hashed repeats of 5+ bytes, hash chains of growing depth |
| `png(10..=18)` | Lazy matching, search depth 16 → 800 |
| `png(19..=22)` | Multi-trajectory near-optimal parsing with exact block-bit scoring, search depth 16 → 35 |
| `png(23..=30)` | `new(23..=30)`'s multi-trajectory exact-scored near-optimal settings |
| `png(31..)` | Same as `new(31..)` (full optimal parsing) |

From `png(3)` through `png(30)` a runs-only guard compares selected blocks
against a runs-only parse and writes the cheaper Huffman encoding. The guard
can skip comparisons after losses. This helps on flat-colour art, and
`png(2)` can still produce a smaller stream.
From `png(10)` through `png(26)` target block boundaries come from the input
alone; near-optimal parsing can still end a block early if its match cache
fills. `png(27..=30)` can also split inside those input-derived segments;
higher effort does not guarantee smaller output. `monotonicity_fallback()` names the lower level
to compare against at each change of algorithm.

```rust
use zenflate::{Compressor, CompressionLevel, Unstoppable};

let mut compressor = Compressor::new(CompressionLevel::png(6));
let mut idat = vec![0u8; Compressor::zlib_compress_bound(filtered_rows.len())];
let size = compressor.zlib_compress(&filtered_rows, &mut idat, Unstoppable)?;
```

### PNG strips for parallel encode and decode

`zenflate::png::{StripCompressor, StripDecoder}` split one PNG zlib stream into
independent strips of whole rows (PNG's `iDOT` layout). Each strip is
compressed without history from earlier strips, so strips can be compressed
on separate threads, and the concatenation is still one valid zlib stream that
any decoder reads. `StripDecoder` inflates one strip on its own (streaming,
`fill`/`peek`/`advance`) and reports whether it ended where the next strip
begins, so an `iDOT`-aware decoder can inflate strips in parallel and verify
the result against the stream's Adler-32.

```rust
use zenflate::png::{StripCompressor, StripKind};
use zenflate::{Adler32Hasher, CompressionLevel, Unstoppable, adler32_combine};

let mut c = StripCompressor::new(CompressionLevel::png(4));
let mut z = c.zlib_header().to_vec();
let mut adler = Adler32Hasher::INITIAL;
for (k, strip) in strips.iter().enumerate() {
    let mut out = vec![0u8; StripCompressor::bound(strip.len())];
    let kind = StripKind::from_is_last(k + 1 == strips.len());
    let n = c.compress(strip, &mut out, kind, Unstoppable)?;
    z.extend_from_slice(&out[..n]);
    adler = adler32_combine(adler, Adler32Hasher::hash(strip), strip.len());
}
z.extend_from_slice(&adler.to_be_bytes());
```

For primed strips that reference up to 32 KiB of preceding uncompressed bytes,
use `compress_with_history(StripHistory(prev), strip, output, kind, stop)`.
Only `strip` is emitted. Primed strips can be compressed independently and
decoded either sequentially as one zlib stream or independently via
`StripDecoder::continuation_strip(bytes).with_history(StripHistory(prev))`
(do not use primed strips for plain `iDOT` decoders that lack prior-strip
history). Efforts above 30 currently ignore history and compress the strip alone.

### Parallel gzip compression

```rust
use zenflate::{Compressor, CompressionLevel, Unstoppable};

let mut compressor = Compressor::new(CompressionLevel::balanced());
let num_threads = 4;
let bound = Compressor::gzip_compress_bound(data.len()) + num_threads * 5;
let mut compressed = vec![0u8; bound];
let size = compressor
    .gzip_compress_parallel(data, &mut compressed, num_threads, Unstoppable)
    .unwrap();
```

Splits input into chunks with 32KB dictionary overlap, compresses in parallel,
concatenates into a valid gzip stream. Scaling depends on input size and content.

### Cancellation, time budgets, and `how-far` progress

All compression and whole-buffer decompression methods accept a `stop` parameter
implementing the `Stop` trait. Pass `Unstoppable` to disable cancellation, or
implement `Stop` to check a flag periodically:

```rust
use zenflate::{Stop, StopReason, Unstoppable};

// Unstoppable — never cancels
compressor.deflate_compress(data, &mut out, Unstoppable)?;

// Custom cancellation
struct MyStop { cancelled: std::sync::Arc<std::sync::atomic::AtomicBool> }
impl Stop for MyStop {
    fn check(&self) -> Result<(), StopReason> {
        if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            Err(StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
}
```

#### Cooperative time budget

Configure a per-call cooperative time budget on `Compressor` (or
`png::StripCompressor`) with `with_time_budget` / `set_time_budget`. When the
budget expires, raw DEFLATE, zlib, gzip, parallel gzip, and strip compression
finalize the best complete stream built so far (fitting within the documented
compress bound and carrying exact wrapper checksums) and set
`time_budget_expired()` to `true`. Hard cancellation (`StopReason::Cancelled`)
always takes precedence and returns `Err(CompressionError::Stopped(_))`.

- Native `std` targets (and WASI): `TimeBudget::new(Duration::from_millis(25))`
  uses `std::time::Instant`.
- Browser WebAssembly (`wasm32-unknown-unknown`) and `no_std`:
  `TimeBudget::with_clock(duration, || ...)` accepts a caller-provided monotonic
  clock (e.g., wrapping `performance.now()` in a `Duration`).

**Check granularity and minimum finalization work:**

- Block-based LZ strategies (`Store`, `Turbo`, `FastHt`, `HtGreedy`, `Greedy`,
  `Lazy`, `Lazy2`, `Png`, `PngUltra`) poll at each block boundary and every
  16 KiB within a block. On expiry, already-emitted compressed blocks are kept,
  any completed lazy/PNG block awaiting only its runs-only guard is flushed, and
  remaining unparsed bytes are emitted as 64 KiB stored blocks in linear time.
- Near-optimal (`new(23..=30)`, `png(19..=30)`, `libdeflate(10..=12)`) polls
  every 16 KiB during matchfinding and between backward-DP refinement passes,
  flushing the best completed DP parse for the current block (or stored blocks
  if interrupted during matchfinding).
- Full-optimal (`new(31..=200)`, `png(31..=200)`) polls every 16 KiB, every
  1,024 hash-chain steps (32,768 cumulative steps), every block-split probe, and
  every squeeze iteration; on expiry it completes any remaining seed tail as
  literals, skips remaining DP/re-split passes without allocating additional
  match caches, and linearly encodes the resulting blocks.

#### `how-far` integration

`how_far::Pulse` already extends `enough::Stop`, so any `&dyn Pulse`, `Stage`,
`Child`, or `SharedPulse` can be passed directly to existing compression,
decompression, and scan methods. All error types (`CompressionError`,
`DecompressionError`, `StreamError`, and `ScanError`) implement
`enough::AsStopReason` for `finish_phase` / `complete` classification.

For bounded input-byte progress reporting (`Total::Exact(input.len() as u64)`)
with zero overhead when passing `&NoPulse`, use:

- Compression: `Compressor::deflate_compress_with_pulse`,
  `zlib_compress_with_pulse`, `gzip_compress_with_pulse`,
  `gzip_compress_parallel_with_pulse`.
- One-shot decompression (`alloc` feature): `Decompressor::deflate_decompress_with_pulse`,
  `zlib_decompress_with_pulse`, `gzip_decompress_with_pulse` (sets
  `Total::Estimated` from the effective output limit or gzip ISIZE hint, then
  revises to `Total::Exact(output_written)` on `Ok`).
- Streaming decompression (`alloc` feature): `StreamDecompressor::fill_with_pulse`
  and `png::StripDecoder::fill_with_pulse` (checks cancellation per state-machine
  step and advances by newly produced output bytes).
- Count-only scan (`scan` + `alloc` features): `deflate_scan_with_pulse` and
  `zlib_scan_with_pulse`.

#### Progressive best-checkpoint callbacks

Iterative levels (`NearOptimal` `new(23..=30)` / `png(19..=30)` and
`FullOptimal` `new(31..=200)` / `png(31..=200)`) expose a zero-overhead-when-unused
progressive callback API:

- `Compressor`: `deflate_compress_with_checkpoint`,
  `zlib_compress_with_checkpoint`, `gzip_compress_with_checkpoint`.
- `png::StripCompressor`: `compress_with_checkpoint`,
  `compress_with_history_and_checkpoint`.

Fast single-pass levels invoke the callback once upon completion; iterative
levels invoke it after every DP pass (plus pass `0` for the initial
block-split seed parse in `FullOptimal`). Non-callback methods pass `None`
internally and incur zero checkpoint overhead.

Inside the callback, `Checkpoint<'_>` borrows the compressor's existing best
parse in-place:

- **O(1) inspection (zero serialization):** `deflate_bytes()`, `zlib_bytes()`,
  `gzip_bytes()`, `exact_bits()`, `improved()`, `stagnant_passes()`, `pass()`,
  `blocks_done()`, and `blocks_total()`.
- **On-demand serialization:** `write_deflate_to`, `write_zlib_to`,
  `write_zlib_with_adler32` (reusing a caller-precomputed Adler-32), and
  `write_gzip_to`. For non-final `StripCompressor` strips (`StripKind::NonFinal`),
  `write_deflate_to` preserves the strip sync-flush marker (`00 00 ff ff`),
  while `write_zlib_to` / `write_zlib_with_adler32` / `write_gzip_to` append an
  empty final stored block (`+5` bytes) to always produce a standalone valid
  container stream.
- **Control actions (`CheckpointAction`):**
  - `Continue` — keep refining.
  - `Finish` — stop refining immediately and emit the exact same bytes that
    `write_*_to` would write on this checkpoint, with no trailing callbacks.
  - `Cancel` — abort immediately with `CompressionError::Stopped(StopReason::Cancelled)`
    while leaving the compressor reusable.

Because the callback is a per-call borrowed `FnMut(&Checkpoint<'_>) -> CheckpointAction`
(no `'static` requirement), parallel PNG row-filter co-optimization can run
candidates inside `std::thread::scope`, check `ckpt.zlib_bytes()` against a
shared `&AtomicUsize` incumbent without serializing dominated candidates,
materialize only strict wins with `write_zlib_with_adler32`, and prune
stagnating dominated candidates early using `stagnant_passes()` +
`CheckpointAction::Cancel`.
