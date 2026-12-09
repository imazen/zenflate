# zenflate benchmarks — methodology & reproduction

How to run zenflate's comparisons fairly, and how to read the committed result
files in this directory. The numbers in result files are tied to a specific
commit, host, and command (recorded in each file's header) — reproduce against
that commit, not `main`.

## Fairness guarantees

The comparisons are built so the numbers mean something:

- **Interleaved (paired) measurement.** The `throughput` bench runs on
  [zenbench](https://github.com/imazen/zenbench)'s criterion-compat harness,
  which interleaves contenders (A,B,A,B…) rather than "all of A, then all of B."
  Both libraries see the same thermal state, turbo residency, and OS scheduling,
  so the paired difference cancels systematic drift.
- **No I/O in the timed region.** Inputs are generated (synthetic) or read from
  the corpus cache into `Vec<u8>` *before* timing starts; the timed closure only
  calls compress/decompress on the in-RAM buffer. No file open/read/write is
  measured. Output is consumed so it isn't optimized away.
- **Single-thread vs single-thread.** The core compress/decompress comparison is
  one call on the calling thread for every contender. Parallel gzip
  (`gzip_compress_parallel`) is measured separately and labelled with its thread
  count — never compare a thread-pooled run against a single-threaded one.
- **No `-C target-cpu=native`.** All builds use runtime SIMD dispatch (archmage
  `incant!`), which is what ships. Native builds bake in ISA extensions and give
  misleading numbers.
- **Apples-to-apples inputs.** Same bytes, same format (raw DEFLATE or zlib, as
  noted per file), and levels compared at matched *ratio* — not just matched
  level number — where the level scales differ (see `zenflate_vs_zlibrs_2026-06-13.md`).
- **Build features.** Every current zenflate build uses
  `#![forbid(unsafe_code)]`. The deprecated `unchecked` feature has no effect.
  To reproduce a historical `safe` or `unchecked` result, use the commit and
  feature flags recorded with that result.

## Competitor versions

The current benchmark dependencies are resolved in `Cargo.lock`.
Historical runs record the versions used for those measurements.

| Competitor | Version | Notes |
|-----------|---------|-------|
| [`libdeflater`](https://crates.io/crates/libdeflater) | 1.26.1 | C libdeflate bindings (pinned to 1.26.1 for portable Windows MSVC and i686 CI toolchains; historical Dec 5 runs below used 1.27.0) |
| [`flate2`](https://crates.io/crates/flate2) | 1.1.11 | built with the `zlib-rs` backend (≈ zlib-rs, ~zero wrapper overhead) |
| [`zlib-rs`](https://crates.io/crates/zlib-rs) | 0.6.9 | benched without the opt-in `avx512`/`vpclmulqdq` features |
| [`miniz_oxide`](https://crates.io/crates/miniz_oxide) | 0.9 | direct |
| [`fdeflate`](https://crates.io/crates/fdeflate) | 0.3 | decompression comparison |

## Reproduce

The PNG effort 12 release comparison uses the fixed image selection in
[`png-release-inputs.tsv`](png-release-inputs.tsv). Paths are relative to
the `png-v3/` directory at [the pinned Imazen-26 render revision](https://github.com/imazen/imazen-26/tree/114a91bcaebd493458ba4d47db6f7be78c65c622/png-v3).
Concatenate each PNG's IDAT payloads in chunk order and inflate them as
one zlib stream. The fixture hashes identify the resulting filtered
scanlines, including the filter byte at the start of each row. Feed
those bytes to `CompressionLevel::png(12)` and compare encode CPU and
complete zlib stream size per image. Independently inflate each output
and check it against the input scanlines.

The selection covers a small web screenshot, two mobile screenshots,
a plot, clipart, a scan, an SDR photo, and two 16-bit HDR photos. Run the
general-purpose corpora below for coverage of non-image DEFLATE workloads.

### Effort and output size on 16-bit PNG scanlines

These are complete prefiltered inputs from the selection above. Each number
is the median per-process CPU time from four shuffled rounds on Apple M6
with Rust 1.100.1, default target features, and zenflate at `c10ba14`. Each
invocation includes reading the filtered rows, encoding once, and writing the
zlib stream. The peer uses the bundled C libdeflate 1.27 from
`libdeflater` 1.27.0. The stream sizes include the zlib wrapper.

| Preset | HDR 1231 CPU / bytes | HDR 1232 CPU / bytes |
|--------|---------------------|---------------------|
| zenflate `png(9)` | 66.73 ms / 44,913,728 | 317.31 ms / 41,020,305 |
| zenflate `png(12)` | 433.12 ms / 44,920,386 | 451.11 ms / 38,671,453 |
| libdeflate level 7 | 388.32 ms / 45,320,478 | 439.69 ms / 38,958,243 |

Effort 9 used the least CPU on both inputs. On HDR 1232, effort 12
saved 2,348,852 bytes compared with effort 9.

### Fixed efforts near libdeflate level 7

This December 5, 2026 comparison uses Zenflate `afe2f07`, bundled C
libdeflate 1.27, and complete filtered scanlines. Changes below are relative
to libdeflate level 7. The 5900XT and M6 use median CPU time over four
interleaved batches with encoder reuse. The 9950X3D uses six exploratory
Zenbench Iterate blocks with fresh encoders and unverified CPU placement.
Encoded streams matched across hosts and decoded to the pinned rows.

| Input and preset | CPU change on 5900XT / 9950X3D / M6 | Difference in zlib bytes |
|---|---:|---:|
| HDR 1232, `png(9)` | −24.2% / −25.7% / −32.0% | +2,062,062 |
| HDR 1232, `png(10)` | +5.0% / +7.1% / +2.8% | −139,509 |
| Mobile 8030, `png(9)` | −48.9% / −50.9% / −47.4% | +107,601 |
| Mobile 8030, `png(10)` | −2.5% / −4.4% / −4.3% | +330 |

```sh
git clone https://github.com/imazen/zenflate && cd zenflate
git checkout <commit>          # the commit named in the result file you're reproducing

# Interleaved synthetic throughput vs the whole ecosystem (1 MB synthetic):
cargo bench --bench throughput

# Standard corpora (Canterbury / Silesia / gb82 photos), throughput + ratio:
cargo bench --bench corpus

# Real-corpus ratio + wall-clock vs zlib-rs (compress & decompress):
cargo run --release --example zlib_rs_ratio

# Image-DEFLATE corpus (PNG/TIFF residual byte streams):
IMG_PER_CLASS=4 cargo run --release --example image_deflate_corpus
```

The `corpus` bench expects Canterbury and Silesia under
`~/.cache/compression-corpus/` and gb82 photos under
`~/.cache/codec-corpus/v1/gb82/`. Set `COMPRESSION_CORPUS_CACHE`
to the parent of `compression-corpus` to override the Canterbury
and Silesia location. Build **without** `-C target-cpu=native`.

### Decode original PNG streams

Each row measures one-shot zlib decompression of a PNG's original IDAT
stream. The decoder and destination buffer are reused within each batch,
and every arm's output is checked against the pinned filtered rows. Times
are medians of six interleaved process CPU measurements per host in ms
per decode. The reference for the copy change is commit `6e4ad72`.

| Host and input | Prior safe build | Bulk match copies |
|---|---:|---:|
| Ryzen 9 5900XT, plot 7089 | 0.444 | 0.381 |
| Ryzen 9 5900XT, HDR 1232 | 136.264 | 138.271 |
| Apple M6, plot 7089 | 0.228 | 0.213 |
| Apple M6, HDR 1232 | 89.067 | 87.999 |

The x86-64 refill follow-up cut one-shot CPU by 0.95–2.24% across five
original PNG streams on Ryzen 9 5900XT versus `60fdf9c`. Streaming
decode using a 256 KiB buffer and `fill`/`advance` changed by
−0.84% to +0.15% across four of those streams. Apple M6 emitted
identical instructions for the two builds.

The December 5, 2026 release comparison used commit `cff8e5e`, the
published Zenflate releases with default features, and `libdeflater`
1.27.0 with bundled C libdeflate 1.27. Both hosts decoded the original
IDAT streams from `png-release-inputs.tsv` with checksum verification
enabled. Values are median CPU milliseconds per decode over six
interleaved batches. Repeating the identical candidate executable
changed medians by up to 1.34% on the 5900XT and 4.08% on M6.

| Host and input | 0.5.1 candidate | 0.4.0 | 0.4.1 | 0.5.0 | libdeflate 1.27 |
|---|---:|---:|---:|---:|---:|
| Ryzen 9 5900XT, HDR 1232 | 135.515 | 136.991 | 142.604 | 140.290 | 115.156 |
| Ryzen 9 5900XT, HDR 1231 | 107.602 | 112.756 | 117.009 | 116.385 | 105.955 |
| Ryzen 9 5900XT, plot 7089 | 0.375 | 0.378 | 0.449 | 0.443 | 0.349 |
| Ryzen 9 5900XT, mobile 8030 | 12.665 | 15.762 | 15.367 | 14.264 | 12.016 |
| Ryzen 9 5900XT, web 8297 | 0.418 | 0.551 | 0.484 | 0.461 | 0.359 |
| Apple M6, HDR 1232 | 106.989 | 129.063 | 110.558 | 108.004 | 91.426 |
| Apple M6, HDR 1231 | 79.825 | 89.097 | 86.011 | 85.406 | 77.516 |
| Apple M6, plot 7089 | 0.294 | 0.323 | 0.325 | 0.318 | 0.269 |
| Apple M6, mobile 8030 | 10.494 | 13.826 | 12.486 | 11.502 | 9.686 |
| Apple M6, web 8297 | 0.323 | 0.530 | 0.361 | 0.346 | 0.285 |

### AVX-512 follow-up and published-release comparison

Six interleaved batches on December 5, 2026 decoded original PNG IDAT
streams with checksums enabled. Each timed batch reused the decoder and
destination buffer. Both hosts verified all filtered row bytes against
independently decoded digests. The Ryzen used Zenbench Iterate with
task affinity and unverified placement. The geometric mean CPU difference
between identical binaries was below 0.4% on both hosts.

Each cell lists CPU milliseconds per decode for Zenflate 0.5.1 candidate
`69151e4`, the fastest published Zenflate, and C libdeflate 1.27,
in that order. Both hosts used published Zenflate 0.4.0, 0.4.1,
and 0.5.0 with default features. The Ryzen also included release builds
with `unchecked` enabled when selecting the fastest published Zenflate.
The peer panel included zlib-rs 0.6.9, zlib-ng via libz-ng-sys 1.1.33,
fdeflate 0.3.7, and miniz_oxide 0.9.1. Libdeflate had the lowest time
among those five peers on each image.

| Input | Ryzen 9 9950X3D | Apple M6 |
|---|---:|---:|
| Line plot 7089 | 0.260 / 0.275 / 0.222 | 0.208 / 0.229 / 0.208 |
| Chart 7097 | 0.202 / 0.212 / 0.198 | 0.181 / 0.195 / 0.181 |
| Box plot 7107 | 0.153 / 0.161 / 0.152 | 0.139 / 0.148 / 0.143 |
| Web screenshot 8297 | 0.313 / 0.354 / 0.267 | 0.249 / 0.270 / 0.233 |
| Mobile screenshot 8030 | 9.87 / 11.10 / 8.75 | 9.12 / 10.22 / 8.38 |
| HDR 1232 | 102.19 / 106.03 / 84.90 | 87.57 / 91.48 / 76.86 |
| HDR 1231 | 80.19 / 82.61 / 71.01 | 73.63 / 78.07 / 69.68 |

### Effect of stream structure on decode cost

On HDR 1232, decoding the same filtered rows can have different costs
depending on the zlib stream. Three Zenflate presets and the original
PNG all decode to the same 72,004,000 bytes. These medians use five
interleaved Ryzen 9 5900XT batches per stream, Zenflate at `0e0d950`
and C libdeflate 1.27.

| Stream | Compressed bytes | Zenflate / libdeflate CPU per decode |
|---|---:|---:|
| Original IDAT | 41,914,265 | 138.64 / 117.59 ms |
| zenflate `png(2)` | 65,627,151 | 142.87 / 144.66 ms |
| zenflate `png(9)` | 41,020,305 | 116.17 / 104.21 ms |
| zenflate `png(12)` | 38,671,453 | 118.66 / 101.46 ms |

The original has 7,467,371 matches and 17,466,401 bytes in
stored blocks. The `png(2)` stream has 1 match and
49,973,192 bytes in stored blocks. Decode comparisons depend
on the stream as well as the image.

## Result files

- `baseline.csv` includes seven PNG effort 11 cases measured on Ryzen 9
  9950X3D on December 5, 2026 at `9de23bd`. The case suffix gives the ZenPNG
  row-filter strategy. The measurements use five shuffled task-CPU
  batches per fixture and compare the same co-optimized scanlines
  against published 0.5.0 with `unchecked` enabled. Each batch reads
  the filtered rows once and reuses the input and compressor for the
  recorded number of encodes. The zlib sizes come from independently
  decoded outputs. [ZenPNG revision](https://github.com/imazen/zenpng/tree/64f626b8085df693d4ed8a6d7cef049580feaef6)
- The effort 9 rows in `baseline.csv` measure `b8e64a3` on the
  Ryzen 9 9950X3D using the same row-filter setup. Seven interleaved
  batches compare two manuscripts and a 16-bit HDR image with
  published 0.5.0 plus `unchecked`. Both builds emit identical zlib
  streams on all three inputs.
- The PNG effort 12 rows in `baseline.csv` compare zenflate 0.5.1
  against published 0.5.0 with `unchecked` enabled. On the two mobile
  screenshots, the web screenshot, plot, and SDR photo, commit
  `b6e6adf` ran in four interleaved task-CPU batches per fixture.
  The clipart, scan, and HDR photo retain the five-batch Zenbench
  measurements at `fc971c5`. The two Ryzen 9 9950X3D HDR rows use
  commit `c10ba14` in six interleaved Zenbench Iterate blocks at
  each image size, with a repeated baseline in every block. The
  effort 6 rows retain the earlier four-image comparison on Ryzen 9
  5900XT and Apple M6. CPU includes
  startup, reading the input, and writing one output per batch.
  An independent zlib decoder checked the outputs against the
  filtered scanlines.
- `zenflate_vs_zlibrs_2026-06-13.md` — zenflate 0.3.6 vs zlib-rs 0.6, raw DEFLATE,
  compared at **matched ratio** (the headline frontier comparison).
- `throughput_interleaved_2026-06-18.txt` — single interleaved zenbench pass,
  zenflate vs zlib-rs / flate2 / libdeflate / miniz_oxide on 1 MB synthetic data.
- `zlib_rs_compare_2026-06-18.txt` — `zlib_rs_ratio` example output: ratio +
  throughput, compress & decompress, on real corpora + synthetic.
- `image_deflate_corpus_2026-06-18.txt` — zenflate vs zlib-rs on PNG/TIFF
  predictor/filter residual streams (the imazen-26 PNG set).
- `image_deflate_safe_vs_unchecked_2026-06-18.txt` — the same image-DEFLATE
  corpus, `safe` (default) vs `unchecked`, with the zlib-rs fairness note.
- `deflate_rust_ecosystem_2026-07-13.md` — zenflate 0.4.0 vs the full Rust
  ecosystem (libdeflater, flate2/zlib-rs, miniz_oxide, fdeflate, libflate, yazi,
  zune-inflate), per-host on Hetzner train-1 (CCX63 x86) and arm-big (CAX31
  aarch64) plus WSL2, with a fast-end dickens reality check.
- `rd_sweep_train1_2026-07-13.csv` — 120 roundtrip-verified rate/distortion
  points (every library × level: size, adaptive median time, zenflate decode)
  from the CCX63 box; backs `examples/rd_sweep.rs`.
- `avx512_checksum_ab_2026-07-13.md` — does the `avx512` feature earn default-on?
  A/B of the 512-bit checksum tiers (v4x) vs AVX2 (v3): standalone CRC-32 4.3×,
  Adler-32 1.1–1.6×, but gzip pipeline only 0–10%; +0 crates / +1% build / +0 MSRV
  to keep on. Raw 5-round data + harness sources in `harnesses/`.

Do not commit numbers you didn't generate, and don't extrapolate one size or
machine to another — measure each. Memory claims need heaptrack / `time -v`, not
estimates.

## Charts (what to plot for which decision)

| Question | Chart |
|----------|-------|
| "Which library is fastest?" | horizontal **bar**, sorted by throughput (MiB/s); single-thread bars only, unless a parallel series is explicitly labelled |
| "Speed vs ratio across levels?" | **scatter / line**: x = ratio (or bytes), y = throughput, one line per library swept across levels; compare at matched ratio, not matched level number |
| "Is the A/B delta real / how noisy?" | **violin** or PDF of per-call times, or the paired CI the interleaved zenbench run prints |
| "How does it scale with input size?" | **line**, x = bytes (log); fit `total = α + β·bytes` and report both the fixed overhead and the per-byte slope |

For new comparison charts, prefer [zenbench](https://github.com/imazen/zenbench)
— it does the interleaving for you and emits a sorted throughput bar chart, a
self-contained SVG report (`--format=html`), and violin/PDF/regression plots.
