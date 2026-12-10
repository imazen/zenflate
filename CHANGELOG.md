# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/zenflate/latest?style=flat-square)](https://github.com/imazen/zenflate/releases)

## [Unreleased]

### QUEUED BREAKING CHANGES

(none)

## [0.6.1] - 2026-12-10

### Fixed

- **Atomic incremental rollback on failure:** `Compressor::deflate_compress_incremental` now restores compressor state when returning `InsufficientSpace` or `Stopped`, preventing a failed retry from leaving a slid `incremental_base_offset` or forward hash-chain entries behind (with zero snapshotting overhead for `Unstoppable` calls given a bound-sized output slice).
- **Streaming gzip headers over 32 KiB:** `StreamDecompressor::gzip` now streams arbitrary-size RFC 1952 `FEXTRA`, `FNAME`, `FCOMMENT`, and `FHCRC` header fields instead of failing when a header exceeds the input staging buffer, with cooperative `Stop` polling during header consumption.
- **Full-optimal match-cache skip-hash replay:** Record iteration-0 long-repetition (`same > 516`) shortcut positions and replay exact 258-byte jumps on cached full-optimal iterations instead of falling through to a stale hash chain.
- **Full-optimal cancellation responsiveness:** Tighten cooperative `Stop` and `TimeBudget` polling across greedy/DP passes (128-position stride, closing `< 16 KiB` cached DP blind spots), match-cache warmup (8,192 positions), exhaustive block-split search (every 16 probes), and between emitted blocks and sub-blocks.
- **Incremental & streaming edge guards:** Reject `data.len() < incremental_pos` on final `deflate_compress_incremental` calls instead of panicking, validate compression-level parity in `Compressor::restore`, treat `maxblocks == 0` as unlimited in LZ77 block splitting, harden `flush_bits!` overflow state reset, and tighten checked overread bit-buffer purging in `StreamDecompressor`.

### Documentation & Testing

- Update `TimeBudget` full-optimal polling granularity docs and `CompressionLevel::png` incremental doc notes.
- Add regression tests for `> 32 KiB` run-embedded skip-hash replay, `< 16 KiB` cached DP cancellation, incremental `InsufficientSpace`/`Stopped` rollback, `RAW -> CMP` multi-block transitions, `> 32 KiB` streaming gzip headers, and expanded `fuzz_api` coverage.

## [0.6.0] - 2026-12-09

### Breaking changes

- **`png::StripCompressor` & `png::StripDecoder` type-safe framing:**
  - Added [`png::StripKind`] (`NonFinal`, `Final`, with `from_is_last` / `is_final`) and [`png::StripHistory<'_>`] (`new` / `as_bytes`).
  - Changed `StripCompressor::compress` / `compress_with_checkpoint` to take `(strip, output, kind: StripKind, stop, ...)` (replacing the positional `bool` between `strip` and `output`).
  - Changed `StripCompressor::compress_with_history` / `compress_with_history_and_checkpoint` to take `(history: StripHistory<'_>, strip, output, kind: StripKind, stop, ...)` (replacing the single concatenated slice + `strip_start: usize` + `bool`).
  - Replaced `StripDecoder::new(source, is_first, capacity)` with explicit constructors `StripDecoder::first_strip(source)` and `StripDecoder::continuation_strip(source)`, plus builder methods `.with_capacity(usize)` (default 64 KiB, lazily allocated) and `.with_history(StripHistory<'_>)` for independent decoding of primed continuation strips.
- **`Adler32Hasher` twin symmetry with `Crc32Hasher`:**
  - Renamed `Adler32Hasher::{write, finish, from_checksum}` to `update`, `finalize`, and `new_with_initial`, and added `Adler32Hasher::hash(&[u8]) -> u32` and `INITIAL = 1` (plus `Crc32Hasher::INITIAL = 0`). The `core::hash::Hasher` trait implementation is unchanged.
- **Remove the deprecated no-op `unchecked` Cargo feature** (all builds unconditionally forbid unsafe code).

### Added

- Add `StreamDecompressor::{input_consumed, output_written}` and matching `png::StripDecoder::{input_consumed, output_written}` exact byte accounting (preserving unread post-footer bytes on concatenated streams).
- Add `png::StripDecoder::with_history(StripHistory<'_>)` so primed continuation strips from `StripCompressor::compress_with_history` can be decoded independently while keeping `adler32()` and `output_written()` scoped to the strip itself.
- Add `CompressionLevel::from_effort(u32)` as an explicit alias for `CompressionLevel::new(u32)`.

- Add cooperative `TimeBudget` (`Compressor::with_time_budget`,
  `set_time_budget`, `time_budget_expired`, and `png::StripCompressor`
  equivalents) with native `Instant` and custom `no_std`/WASM monotonic clock
  support. On expiry, compression finalizes the best complete stream built so
  far within documented compress bounds and wrapper checksums.
- Integrate `how-far` (`0.1.0`, gated on `alloc` so pure `no_std` builds keep a
  single dependency `enough`): add `*_with_pulse` bounded progress methods on
  `Compressor` (raw DEFLATE, zlib, gzip, parallel gzip), `Decompressor`,
  `StreamDecompressor::fill_with_pulse`, `png::StripDecoder::fill_with_pulse`,
  and count-only `deflate_scan_with_pulse` / `zlib_scan_with_pulse`.
- Implement `enough::AsStopReason` on `CompressionError`, `DecompressionError`,
  `StreamError`, and `ScanError`.
- Add zero-overhead-when-unused lazy progressive checkpoint callbacks
  (`Checkpoint`, `CheckpointAction`) on `Compressor`
  (`{deflate,zlib,gzip}_compress_with_checkpoint`) and `png::StripCompressor`
  (`compress_with_checkpoint`, `compress_with_history_and_checkpoint`),
  offering O(1) size/stagnation inspection (`deflate_bytes`, `zlib_bytes`,
  `gzip_bytes`, `exact_bits`, `improved`, `stagnant_passes`), on-demand
  serialization (`write_deflate_to`, `write_zlib_to`, `write_zlib_with_adler32`,
  `write_gzip_to`), and bit-exact early finalization (`Finish`) or pruning
  (`Cancel`) for parallel PNG filter co-optimization.

### Changed

- All builds now unconditionally forbid unsafe code.
- Make `Turbo` efforts `1..=4` progressive via distinct skip-update limits
  (`3/8/16/48`) instead of producing identical output across `e1..=4`.
- Separate byte-identical `CompressionLevel::libdeflate(10..=12)` from native
  `NearOptimal` (`e23..=30` and `png(19..=30)`), adding multi-trajectory DP
  refinement scored by exact dynamic/static/stored block bits.
- Upgrade `FullOptimal` (`e31..=200` and `png(31..=200)`) with a unified smooth
  iteration ramp (`3` at `e31` → `15` at `e43` → `184` at `e200`), authentic
  upstream Zopfli RLE histogram smoothing across sparse zero counts, a
  dual-scored standard Zopfli search trajectory paired with expanded 32-combo
  precode/multi-strategy Huffman selection, 8-combo auto-type block splitting,
  small-block fixed-Huffman DP re-optimization, and a runs-only guard.
- Reduce full-optimal encode time in the match-cost loop, memory-bounded match
  cache, and Huffman header search while preserving parse costs and tie order.
- Speed up distance decoding for large whole-buffer inputs on Apple Silicon.
- Reduce distance extra-bit decoding work in the large AVX-512 inflate path.
- Reduce first-call allocation and speed up greedy and lazy compression
  on x86-64 and Apple Silicon, especially for inputs up to one DEFLATE
  window. Large-input greedy encodes batch parsing and defer distance and
  block-split tallies. Lazy searches reuse allocated hash chains and skip
  rejected candidates in groups.
- Speed up long libdeflate-compatible level 5 encodes on x86-64 using
  packed hash chains when the input has few repeated words.
- Remove unused block-split counts from incremental hash-chain compression,
  including the path used to evaluate PNG row filters.
- Speed up near-optimal compression with reusable parse costs and literal
  histograms, bounded binary-tree searches, and a SIMD match-cost reduction
  when `simd` is enabled. The SIMD implementation uses `magetypes`.
- Speed up whole-buffer decompression by overlapping symbol lookup and
  refill, and decoding eligible literal and length pairs in one lookup.
- Fill repeated-byte runs and copy long non-overlapping matches in bulk
  when decompressing, reducing CPU time on run-heavy PNG streams.
- Fill short repeated-byte runs with fixed-size stores in the x86-64
  and AArch64 whole-buffer decoders.
- Copy three-byte repeats in larger chunks in the whole-buffer decoder.
- Decode eligible 258-byte repeated runs in one Huffman lookup in the
  AVX-512 whole-buffer decoder.
- Use 16-byte match copies for whole-buffer decompression starting at
  24 MiB of compressed input on x86-64 and 30 MiB on AArch64.
- Reduce CPU time spent refilling the inflate bit buffer on x86-64.
- Avoid unnecessary bit-buffer refills for direct match offsets in the
  large-buffer AVX-512 decoder.
- Track the remaining compressed slice during large whole-buffer
  decompression to reduce refill overhead on x86-64.
- Reduce matchfinder overhead when skipping positions after an accepted
  match. Restore interleaved literal histogram updates in PNG compression.
- Record literal runs once per match in the lazy parser, reducing writes
  while encoding PNG scanlines.
- Reuse literal frequencies when comparing PNG parses on literal-heavy
  blocks. Match selection and compressed output stay the same.
- Size the runs-only comparison buffer to the PNG blocks that use it,
  reducing scratch memory for short inputs and fresh compressors.
- Reduce encoding time at PNG effort 9 and the lazy PNG efforts by spacing
  out runs-only comparisons after repeated losses. Some inputs produce
  slightly larger DEFLATE streams.
- Speed up PNG hash searches by folding the key shift into the hash
  multiplier. The hash buckets and encoded output are unchanged.
- Speed up `png(12)` on x86-64 by using packed hash-chain links for
  deeper searches on filtered scanlines.
- Speed up PNG block splitting by scanning repeated bytes one word at a time.
- Limit lazy lookahead to four candidates at `png(10)` and `png(11)`.
  This reduces encoding CPU and can produce slightly larger streams.
- Reduce search depth and lookahead work at `png(12)` for faster encoding.
  Some images produce slightly larger streams.
- Use fixed 128 KiB blocks at PNG efforts 10–18 to reduce encoding CPU.
  Compressed size can change with the new block boundaries.
- Use 256 KiB blocks for run-heavy PNG data at efforts 2–9 to reduce
  Huffman table overhead. Each effort uses the same block boundaries.
- Allocate sequence storage for PNG efforts 2–9 when the input size
  and block length are known.
- Reduce search depth and lookahead work at `png(13)`. This speeds up
  encoding and can produce slightly larger streams.
- Speed up run-heavy `png(10)` and `png(11)` on x86-64 and Apple Silicon by
  batching history updates for long repeated-byte matches.
- Sample additional parts of filtered PNG data to recognize run-heavy
  inputs at `png(10)` and `png(11)`.
- Batch hash-chain updates for long repeated-byte matches in run-heavy
  `png(12)` and `png(13)` encodes on x86-64 and Apple Silicon.
  Write these hash-chain entries in pairs on x86-64.

## [0.5.0] - 2026-12-04

### Added

- Whole-buffer `gzip_compress`, `zlib_compress`, `gzip_decompress`, and
  `zlib_decompress` helpers return an owned buffer. The decompression helpers
  require an explicit maximum output size. The gzip helper decodes one
  member per call.

### Changed

- License zenflate under `MIT OR Apache-2.0`.
- Reduce streaming inflate overhead on multi-block streams by refilling input
  staging only when a block header needs more bytes and building double-literal
  entries during dynamic Huffman table construction.
- Simplify the matchfinder's lookahead and skip checks at low compression
  efforts, including effort 7.
- Reduce overhead in the PNG parser by resolving optional cancellation before
  parsing, simplifying small-block literal counting, and reusing the final
  input word when extending runs.
- Skip unused Huffman symbols when building decode tables and make the
  primary literal lookup bound explicit in both decoders.
- Reduce the amount of generated code for custom cancellation tokens across
  compression, decompression and scanning. The public `Stop` signatures remain
  the same.
- Update the minimum versions of `archmage` to 0.9.33 and `enough` to 0.4.5.

### Deprecated

- Deprecate the `unchecked` feature. Remove it from your dependency's feature
  list to use the safe implementation. The feature remains available in 0.5.0
  for existing users.

### Fixed

- Fix corrupt compressed output on big-endian systems when `unchecked` is
  enabled.
- Allocate turbo and hash-table matchfinder storage directly on the heap and
  keep the hash-chain tables together. This avoids stack overflows when
  constructing compressors on threads with small stacks.
- Restore builds with the optional `scan` feature after the cancellation refactor.
- Make the decode-only rustdoc examples work with the features they document.

### Development

- Enable release-tag CI, guard jobs by repository owner and verify the crate
  archive in CI. Keep the i686 container compatible with current hosts.
- Ship a smaller crate archive by excluding developer examples. Move advanced
  usage into a dedicated guide and document the `scan` feature in the README.
- Update the benchmark harness to zenbench 0.1.12 and omit its CLI from the
  development dependency graph.

## [0.4.1] - 2026-10-13

### Added

- Optimized browser-target WASM execution in CI, including shared-memory SIMD, independent codec/checksum oracles and exact scalar encoded-byte parity (869620d).
- Reproducible optimized WASM compiler-crash investigation for released 0.3.6, including validation of the existing SIMD module workaround (2e5e0f7, b5f9125).
- Default-off `scan`: `deflate_scan`, `zlib_scan`, `ScanOutcome`, and `ScanError` for codec inventory; shared Huffman tables and decoder/miniz differential checks synchronize framing, and errors retain cancellation reason and progress (6da03be).
- PNG-specific compression effort ladder via `CompressionLevel::png`, with runs-only guards and input-derived block boundaries (d2a5963).
- Independent PNG strip compression and streaming decoding via `png::StripCompressor` and `png::StripDecoder`, for caller-scheduled iDOT processing (1fa63f7).
- `StripCompressor::compress_with_history` uses up to 32 KiB of preceding input; the resulting strips require sequential decoding and are unsuitable for independent iDOT decoding. Efforts above 30 ignore history (766a3b9).
- `ChecksumPolicy::{Verify, Report, Ignore}` and `with_checksum` builders; existing `with_skip_checksum` behavior remains available (abe4371).

### Changed

- Inflate uses double-literal tables, chunked match copies and runtime-dispatched x86 loops. One-shot decoding may overwrite bytes beyond `output_written` within the supplied output slice; callers needing to preserve a tail must exclude it from that slice (f919db3, 3945e3e, 55f8045, b2b4f1e).
- Streaming decode reuses tables on reset and grows input staging as needed; std builds cache fixed-Huffman tables (e12cd06, db75796).
- Dependency floors updated to `archmage` 0.9.30 and `enough` 0.4.4; archmage 0.9.30 fixes a dispatch-disable race relevant to tier tests (35c2ccd, 3fe99b2f).

### Fixed

- Seed WASM Adler-32 SIMD sums from the first input pair to avoid the current-nightly LLVM InstCombine crash while retaining optimized shared-memory SIMD and exact output (963ae1e).
- Scanner corpus tests accept a caller-provided directory without initializing the optional download cache, retaining cross-container coverage when home is not writable (6da03be).
- Focus Miri on bounded unchecked-memory and caller tests so the soundness gate completes; broad native coverage remains unchanged (060b7f2f).
- Primed-strip and parallel-gzip near-optimal output no longer depends on compressor reuse (766a3b9).
- Reused decoders clear stale `checksum_matched()` results before raw decode and early wrapper errors (d837ae11).
- Incremental compression emits all input, carries partial bytes across calls, and terminates empty final calls correctly (74f2884).
- Compressors remain reusable after cooperative cancellation (7e6e6e3).
- Parallel gzip supports full-optimal efforts through a serial fallback, and near-optimal chunk dictionaries survive window slides (19e4a38, 5b8b04f).
- Full-optimal compression splits oversized literal stores before packed sequence counts overflow (505445f).
- Full-optimal parsing polls cancellation inside greedy parsing, dynamic programming and block splitting; timeouts retain the best parse found (2551b6b, 1d62cb7, 07036d6).
- Restore no_std+compress+unchecked builds and wasm32 simd128 builds without the simd feature (0ec14f8e, 874088c).
- Preserve native C-oracle checks while keeping Rust assertions under Miri, and expand cross-API PNG conformance through effort 31 (e830112d, 08525433).

## [0.4.0] - 2026-07-14

### Changed

- **BREAKING (0.4.0):** compression is now behind the `compress` feature
  (on by default, implies `alloc`). `default-features = false` consumers that
  used `Compressor`/`CompressionLevel` via `alloc`/`std` must add `compress`;
  benches and examples declare `required-features = ["compress"]` (2e68e1f).
- **BREAKING (0.4.0):** SIMD is now behind the `simd` feature (on by default);
  archmage is an optional dependency. Without `simd`, Adler-32/CRC-32 use the
  scalar paths (identical output, verified by the C parity suite) and the
  matchfinder init/rebase helpers drop `#[autoversion]` multiversioning.
  `avx512` now implies `simd`; `threads` now implies `compress` (b5f9125).
- Compress-only code is module-gated rather than attr-gated: checksum SIMD
  tiers live in `mod simd`, compress-only byte helpers in
  `fast_bytes::compress_only`, and Compressor-dependent decompression tests in
  gated sibling test modules. Decompression tests that compress via libdeflater
  (C) now run in decode-only builds — 105 decode-only lib tests, up from a
  would-have-been 72 (86db58d).
- Docs: effort range corrected to 0-200 everywhere (31-200 = Zopfli-style
  FullOptimal, `iterations = effort − 16`); README/lib.rs gained a feature
  table, decode-only build guide, and 0.3→0.4 migration note.
- `CompressionError`, `DecompressionError`, and `StreamError` now implement
  [`core::error::Error`] instead of `std::error::Error` (a re-export of it
  since Rust 1.81; MSRV is 1.89). The two whole-buffer errors implement it
  **unconditionally** — available in `no_std` builds, not just under `std`;
  `StreamError`'s impl tracks its own `alloc` gate. The `std` feature now
  gates only the `std::io::{Read, BufRead}` integration (`BufReadSource`).
  Additive — `cargo semver-checks` reports no new break (787f05a).

### Removed

- **BREAKING (0.4.0):** the `libm` dependency. `std` builds use `f64::log2`;
  `no_std` builds use a local deterministic `log2_series` (exact exponent +
  atanh-series mantissa, ~1e-8 bits absolute error, accuracy-tested against
  `f64::log2`). Only call sites were the Zopfli entropy estimate's two log2
  calls — cost-model setup, not a hot loop (a4e9a97).

### Fixed

- README streaming-decompression example used non-existent constructors
  (`StreamDecompressor::new_deflate`/`new_gzip`) and a non-idiomatic loop. It
  now matches the real API: `StreamDecompressor::deflate(source, DEFAULT_CAPACITY)`
  (and `gzip`/`zlib`) driven by `while !is_done() { fill()?; peek(); advance(n) }`,
  plus a new untrusted-input note on `with_max_output_size` bomb defense. Docs only.
- Two `DecompressionError::OutputLimitExceeded` intra-doc links
  (`Decompressor`/`StreamDecompressor::with_max_output_size`) were bare and
  unresolvable from `error.rs`'s scope; now fully-qualified `crate::` targets so
  docs.rs renders them. `cargo doc` is clean under `-D warnings` (787f05a).

### Changed (earlier, docs/infra)

- README/onboarding refresh: standardized badge row (CI/crates.io/lib.rs/docs.rs/MSRV/license, all `flat-square`, no `branch=`), added a copy-paste `## Quick start` round-trip, documented the `threads` feature, wrapped the heavy benchmark tables in `crates.io:skip` markers behind an honest v0.3.1-provenance note, refreshed the crosslink footer, and made License links absolute. crates.io now ships a generated `README.crates.md` (`readme = "README.crates.md"`); added `benchmarks/README.md` (methodology + repro). Docs only.
- Trimmed `.gitignore`, `UPSTREAM-AUDIT.md`, `benches/`, and `tests/` from the published package tarball via `exclude`; no behaviour change.

- `tests/fuzz_regression.rs` now uses the shared `zen-fuzz-regress`
  test-helper crate (DEDUP-J2). Behaviour is unchanged — same
  `fuzz/regression/` seeds, same `Decompressor::{deflate,zlib,gzip}_decompress`
  entry points, same panic-propagation failure semantics. The
  ~50-line in-file scaffolding (`collect_seeds`, walk + skip dotfiles
  + skip `README.md`) is now provided by `RegressionSuite`.

### Added

- Versioned public-API surface snapshot at `docs/public-api/zenflate.txt`,
  regenerated by `tests/public_api_doc.rs` on every `cargo test` run
  (`ZEN_API_DOC=check` verifies in CI's clippy job, `=off` skips elsewhere);
  `just api-doc` / `just api-doc-check` recipes added.

- `tests/fuzz_regression.rs` regression-harness template ported from
  zenwebp (DEDUP-J). Walks `fuzz/regression/` (incl. per-target subdirs)
  and runs every raw-bytes seed through the `Decompressor::{deflate,
  zlib, gzip}_decompress` entry points covered by the `fuzz_decompress`
  fuzz target on the stable toolchain — no nightly required. Created
  `fuzz/regression/README.md` documenting how to add minimized crash
  seeds (and how to extend the harness for `fuzz_roundtrip`'s
  arbitrary-encoded seeds).

## 0.3.2 (2026-03-25)

### Fixed
- **Stack overflow in `Compressor::clone()` with `unchecked` feature.** `NearOptimalState` (~9MB of fixed arrays) was placed on the stack by the derived `Clone`, overflowing the default 8MB thread stack. Downstream crates (zenpng) hit this in beam search filter evaluation.

### Changed
- `NearOptimalState` and `BtMatchfinder` now use `Vec` for large tables regardless of feature flags. The `unchecked` feature controls access patterns (`get_unchecked`, raw pointers), not storage layout. This eliminates the `Box::new_uninit()` construction path and all associated unsafe code.
- Performance benchmarks in the README were measured with 0.3.1. The Vec-based layout may show different performance characteristics at NearOptimal levels (10-12) and should be re-benchmarked.

## 0.3.1 (2026-03-25)

### Fixed
- Cooperative `Stop` checking granularity improved to <10ms in all compression strategy inner loops (was unbounded)
- Added `scalar` fallback tier to `incant!` dispatch in Adler-32 and CRC-32, fixing archmage deprecation warnings

### Changed
- Bumped `archmage` 0.9.9 → 0.9.12
- Bumped `enough` 0.4 → 0.4.2
- Bumped `libm` 0.2 → 0.2.16

### Added
- Corpus benchmarks (Canterbury, Silesia, photos) with fresh measurements and safe-mode columns

## 0.3.0

### Added
- **FullOptimal compression** (Zopfli-style iterative optimization)
  - Katajainen bounded package-merge for optimal Huffman codes
  - Accurate block cost estimation with early-exit max-bits sweep
  - Chunked prefix-sum histograms for O(64) block split cost
  - Lightweight `block_cost_simple` for fast block splitting decisions
  - Squeeze optimizations ported from zenzop
  - Configurable iteration count per effort level
- **Enhanced Huffman optimization**
  - Multi-strategy Huffman code optimization (A2)
  - Exhaustive precode tree header search (A1)
  - Near-optimal parser diversification (A3)
  - `optimize_huffman_for_rle` functions (Brotli-inspired + Zopfli-style)
- `CompressorSnapshot` and cost estimation for incremental API
- `#[must_use]`, `#[non_exhaustive]`, and `Debug` impls on public types
- Byte-identical parity tests for all libdeflate compat levels (0-12) across
  deflate, gzip, and zlib formats with multiple data patterns
- README badges, MSRV section, and AI disclosure

### Fixed
- L1 `compress_fastest`: `next_hash` not persisted across block boundaries,
  causing different output than C libdeflate on multi-block inputs
- gzip header XFL byte not set based on compression level (should be 0x04 for
  fastest, 0x02 for best, matching C libdeflate)
- zlib header FLEVEL mapped level 7 to SLOWEST instead of DEFAULT
- Lazy2 off-by-one in incremental compression skip count
- Hash update guard against OOB in greedy match skip loops
- Swap (dist, length) -> (length, dist) return order from match loop
- `fuse_7` precode encoding counted 8 positions instead of 7
- ECT optimizations suppressed in libdeflate compat mode
- `no_std + alloc` compilation: `f64::log2()` in full-optimal replaced with
  `libm::log2`, unused imports removed

### Changed
- Project description updated: no longer described as "a port of libdeflate"
  but as its own implementation with credited origins
- Module-level doc comments updated to distinguish ported core from extensions
- Removed PNG cost bias from core zenflate (moved to codec layer)
- Reuse `HuffmanScratch` in block splitting, use `FnMut`
- Edition 2024, MSRV 1.89
- Bumped `safe_unaligned_simd` minimum to 0.2.5
- Updated archmage/magetypes to 0.9
- Added `libm` dependency for `no_std` floating-point math
- Removed `safe_unaligned_simd` direct dependency (use archmage prelude re-exports)

## 0.2.1

Fix aarch64 stable compilation (removed nightly-only intrinsics).

## 0.2.0

Initial release.

### Compression (`src/compress/`)
- Bitstream writer, Huffman construction, block flushing (`bitstream.rs`,
  `huffman.rs`, `block.rs`, `sequences.rs`) — ported from libdeflate
- Block splitting with 10-category observation system (`block_split.rs`)
  — ported from libdeflate
- Level 1: `compress_fastest` with ht_matchfinder (`mod.rs`,
  `matchfinder/ht.rs`) — ported from libdeflate
- Levels 2-9: greedy, lazy, lazy2 strategies with hc_matchfinder
  (`mod.rs`, `matchfinder/hc.rs`) — ported from libdeflate
- Levels 10-12: near-optimal parsing with bt_matchfinder
  (`near_optimal.rs`, `matchfinder/bt.rs`) — ported from libdeflate
- Effort-based `CompressionLevel` (0-30) with six strategies and named
  presets replacing libdeflate's fixed 0-12 levels
- Turbo matchfinder (`matchfinder/turbo.rs`) — original, single-entry
  hash with limited skip updates for efforts 1-4
- FastHt matchfinder (`matchfinder/fast_ht.rs`) — original, 2-entry hash
  with limited skip updates for efforts 5-7
- `good_match`/`max_lazy` early-out optimizations
- Parallel gzip compression with pigz-style chunking, 32KB dictionary
  overlap, and CRC-32 combine via GF(2) matrix
- `Clone` for `Compressor` + incremental compression API

### Decompression (`src/decompress/`)
- Core decompressor with decode tables and fastloop (`mod.rs`) — ported
  from libdeflate's `deflate_decompress.c` and `decompress_template.h`
- gzip/zlib wrapper handling with DEFLATE/zlib/gzip format support
- Optimized match copy in fastloop
- `skip_checksum` flag for skipping verification
- Streaming decompression (`streaming.rs`) — original, pull-based API
  with `InputSource` trait, works in `no_std + alloc`
- `BufReadSource` for `std::io::BufRead` integration

### Checksums (`src/checksum/`)
- Adler-32 scalar — ported from libdeflate's `adler32.c`
- Adler-32 SIMD: AVX-512 VNNI, AVX-512, AVX2, NEON, WASM simd128
  — original implementations via archmage
- CRC-32 scalar + slice-by-8 — ported from libdeflate's `crc32.c`
- CRC-32 SIMD: PCLMULQDQ 128-bit, VPCLMULQDQ 512-bit, aarch64 PMULL
  — folding constants from libdeflate, implementations via archmage
- `adler32_combine` and `crc32_combine` for parallel checksum merging
- `Adler32Hasher` and `Crc32Hasher` wrapper structs

### Infrastructure
- `#![forbid(unsafe_code)]` by default, opt-in `unchecked` feature
- `no_std` + `alloc` support (decompression fully stack-allocated)
- `enough` crate integration for `Stop` / cancellation trait
- Criterion benchmarks vs libdeflate, flate2, miniz_oxide, fdeflate, zlib-rs
- GitHub Actions CI with x86_64, i686, aarch64, WASM targets
- Miri CI for unsafe soundness checking
- cargo-fuzz infrastructure
- Justfile and Dockerfile
