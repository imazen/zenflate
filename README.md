# <img src="https://raw.githubusercontent.com/imazen/zenflate/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zenflate

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zenflate/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zenflate/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zenflate?style=flat-square)](https://crates.io/crates/zenflate)
[![docs.rs](https://img.shields.io/docsrs/zenflate/latest?style=flat-square)](https://docs.rs/zenflate/latest/zenflate/)
[![deps.rs](https://deps.rs/crate/zenflate/latest/status.svg?style=flat-square)](https://deps.rs/repo/github/imazen/zenflate)
[![MSRV](https://img.shields.io/badge/MSRV-1.89-52525b?style=flat-square)](https://github.com/imazen/zenflate/blob/main/Cargo.toml)
[![fuzzing](https://img.shields.io/badge/fuzzing-continuous-0f766e?style=flat-square)](#license--support)
[![codecov](https://img.shields.io/codecov/c/github/imazen/zenflate/main?style=flat-square)](https://codecov.io/gh/imazen/zenflate)
[![crates.io downloads](https://img.shields.io/crates/d/zenflate?style=flat-square)](https://crates.io/crates/zenflate)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zenflate-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zenflate-light.svg">
    <img alt="Imazen-Supported zenflate spec plate" src="https://www.imazen.io/badges/zenflate.svg">
  </picture>
</a>

Fast, 100% safe pure-Rust **gzip, zlib, and raw DEFLATE** compression and decompression — covering everything from sub-millisecond real-time compression to Zopfli-grade archival squeezing in one library, with zero C dependencies.

Most Rust codebases end up stitching together separate crates for fast online compression, PNG-filtered scanlines, and slow offline Zopfli optimization. `zenflate` puts the entire speed-to-size spectrum behind one reusable buffer-to-buffer `Compressor`, paired with fast whole-buffer and bounded streaming decompression, cooperative deadlines, and SIMD-accelerated Adler-32 / CRC-32 checksums.

`#![forbid(unsafe_code)]` · `no_std` (decode without `alloc`; encode & stream decode with `alloc`) · MSRV 1.89 · x86-64 / ARM64 / WASM SIMD · MIT OR Apache-2.0

## Quick start

```toml
[dependencies]
zenflate = "0.6.0"
```

Compress and decompress an in-memory buffer in two lines (`zlib_compress` / `zlib_decompress` have the exact same signature):

```rust
use zenflate::{CompressionLevel, gzip_compress, gzip_decompress};

let data = b"the quick brown fox jumps over the lazy dog, again and again";

let packed = gzip_compress(data, CompressionLevel::balanced())?;
// Second argument caps decoded length in bytes to protect against decompression bombs.
let restored = gzip_decompress(&packed, 16 * 1024 * 1024)?;
assert_eq!(restored, data);
```

For hot loops, servers, codecs, or raw DEFLATE, reuse a [`Compressor`](https://docs.rs/zenflate/latest/zenflate/struct.Compressor.html) and [`Decompressor`](https://docs.rs/zenflate/latest/zenflate/struct.Decompressor.html) across buffers with zero steady-state allocations:

```rust
use zenflate::{CompressionLevel, Compressor, Decompressor, Unstoppable};

let data = b"Hello, World! Hello, World! Hello, World!";

// Compress into a caller-owned buffer (raw DEFLATE; zlib_* and gzip_* match this shape).
let mut compressor = Compressor::new(CompressionLevel::balanced());
let mut packed = vec![0u8; Compressor::deflate_compress_bound(data.len())];
let packed_len = compressor.deflate_compress(data, &mut packed, Unstoppable)?;

// Decompress into a caller-sized buffer — its length is your hard output ceiling.
let mut out = vec![0u8; 1024 * 1024];
let res = Decompressor::new()
    .deflate_decompress(&packed[..packed_len], &mut out, Unstoppable)?;
assert_eq!(&out[..res.output_written], data);
```

*Note:* one-shot `Decompressor` methods may use up to ~32 bytes past `res.output_written` inside `out` as fast-loop scratch space, so treat `out[res.output_written..]` as unspecified.

## Status

- **Preview (`0.x`, Imazen Tier 1 — Core Production):** Powers [`zenpng`](https://github.com/imazen/zenpng) in production. Breaking API changes happen only in `0.N` minor bumps (see [`CHANGELOG.md`](https://github.com/imazen/zenflate/blob/main/CHANGELOG.md)). Verified across x86-64, ARM64, i686, and WebAssembly against C `libdeflate` and `miniz_oxide`, backed by continuous `cargo-fuzz`.
- **When to reach for something else (Not supported):**
  - **Unbounded `std::io::Write` streaming compression:** Compression operates on in-memory buffers (plus [`CompressorSnapshot`](https://docs.rs/zenflate/latest/zenflate/struct.CompressorSnapshot.html) branching, parallel gzip chunking, and parallel PNG strips). If you need to compress a multi-gigabyte stream through a `Write` pipe in constant memory without buffering chunks, [`flate2`](https://crates.io/crates/flate2) (`zlib-rs` or `miniz_oxide` backend) is a great fit. *(Streaming **decompression** in bounded memory is built in via `StreamDecompressor`.)*
  - **Multi-member one-shot `gzip_decompress`:** `zenflate::gzip_decompress` decodes a single gzip member. For concatenated multi-member `.gz` files, use `StreamDecompressor::gzip` or loop `Decompressor::gzip_decompress` advancing by `res.input_consumed`.

## Choosing a compression level

Start with `CompressionLevel::balanced()` (the `Default`), or pick a preset / numeric effort from `0` to `200`:

| Preset / Constructor | Effort | When to use it |
|---|---|---|
| `CompressionLevel::none()` | `0` | Stored blocks (no compression, framing + checksum only) |
| `CompressionLevel::fastest()` | `1` | Real-time / transient payloads where latency dominates |
| `CompressionLevel::fast()` | `10` | Fast greedy compression (`zlib` level 1–3 class) |
| `CompressionLevel::balanced()` | `15` | Everyday general default (`Default`; `libdeflate` level 6 class) |
| `CompressionLevel::high()` | `22` | Deeper double-lazy matching for smaller responses or caches |
| `CompressionLevel::best()` | `30` | Multi-trajectory near-optimal parsing |
| `CompressionLevel::from_effort(31..=200)` | `31–200` | Zopfli-class iterative full-optimal squeeze (offline assets, release bundles, archival PNGs) |
| `CompressionLevel::png(1..=200)` | `1–200` | Tuned specifically for PNG-filtered image scanlines |
| `CompressionLevel::libdeflate(0..=12)` | `0–12` | Byte-for-byte identical output with C `libdeflate` |

## Streaming decompression

For inputs that arrive from files, sockets, or don't fit in memory at once, [`StreamDecompressor`](https://docs.rs/zenflate/latest/zenflate/struct.StreamDecompressor.html) decompresses raw DEFLATE, zlib, or gzip in bounded memory. It works on `&[u8]` in `no_std + alloc`, or wraps any `std::io::BufRead` via [`BufReadSource`](https://docs.rs/zenflate/latest/zenflate/struct.BufReadSource.html) (and implements `Read + BufRead`).

```rust
use zenflate::{DEFAULT_CAPACITY, StreamDecompressor};

let mut stream = StreamDecompressor::gzip(compressed_slice, DEFAULT_CAPACITY)
    .with_max_output_size(Some(64 * 1024 * 1024)); // reject decompression bombs past 64 MiB

while !stream.is_done() {
    let chunk = stream.fill()?;
    // process chunk...
    let n = chunk.len();
    stream.advance(n);
}
// Exact byte accounting (safe for concatenated streams):
let (_in_bytes, _out_bytes) = (stream.input_consumed(), stream.output_written());
```

A built-in stall guard also rejects malicious streams that emit thousands of empty blocks without making progress.

## Deadlines, cancellation, progress & checkpoints

- **Hard cancellation (`enough::Stop`):** Every compression and whole-buffer decode call takes a `Stop` token (pass `Unstoppable` when unused) and aborts cooperatively with `Stopped(StopReason::Cancelled)` while leaving the compressor reusable.
- **Soft time budgets (`TimeBudget`):** Attach a per-call budget via `Compressor::with_time_budget` (native `Instant`, or a custom monotonic clock for `no_std` and browser WASM). On expiry, compression finalizes the best complete stream built so far within the documented output bound instead of failing, and `time_budget_expired()` reports `true`.
- **Bounded progress (`how_far::Pulse`):** Use `*_with_pulse` across compression, one-shot decode, streaming decode (`StreamDecompressor::fill_with_pulse`), PNG strip decode, and count-only stream scans.
- **Progressive best-result callbacks (`Checkpoint`):** Iterative efforts expose `{deflate,zlib,gzip}_compress_with_checkpoint` and `StripCompressor::compress*_with_checkpoint` with zero overhead when unused — inspect exact sizes and stagnation in O(1), serialize intermediate snapshots on demand, or return `CheckpointAction::Finish` / `Cancel` to prune dominated candidates early.

See the [full usage guide](https://github.com/imazen/zenflate/blob/main/docs/usage.md) for code examples of every mode.

## PNG strips, filter branching & parallel gzip

- **Parallel PNG strips (`zenflate::png`):** [`StripCompressor`](https://docs.rs/zenflate/latest/zenflate/png/struct.StripCompressor.html) (`StripKind`, `StripHistory`) and [`StripDecoder`](https://docs.rs/zenflate/latest/zenflate/png/struct.StripDecoder.html) (`first_strip`, `continuation_strip`, `with_history`) compress and decode independent or history-primed strips that concatenate into one standard zlib stream (PNG `iDOT` layout).
- **Filter branching (`CompressorSnapshot`):** Snapshot and restore incremental compressor state to evaluate competing PNG row filters from the same history point.
- **Parallel gzip (`threads` feature):** `Compressor::gzip_compress_parallel` splits large buffers across threads with 32 KiB dictionary overlap and combines CRC-32 checksums into one valid gzip stream.

## Checksums

Adler-32 and CRC-32 are available standalone with runtime-dispatched SIMD (AVX2 / AVX-512 / PCLMULQDQ on x86-64, NEON / PMULL on ARM64, `simd128` on WASM):

- One-shot and streaming: `adler32`, `crc32`, [`Adler32Hasher`](https://docs.rs/zenflate/latest/zenflate/struct.Adler32Hasher.html), [`Crc32Hasher`](https://docs.rs/zenflate/latest/zenflate/struct.Crc32Hasher.html), plus `adler32_combine` / `crc32_combine` for parallel chunking.
- Decoder checksum control: `with_checksum(ChecksumPolicy::Verify | Report | Ignore)` on both `Decompressor` and `StreamDecompressor` (`Verify` is the default).

## Cargo features

| Feature | Default | Effect |
|---|:---:|---|
| `std` | yes | `std::io::{Read, BufRead}` (`BufReadSource`), native `TimeBudget::new` |
| `alloc` | yes | Streaming decompression (`StreamDecompressor`, `png::StripDecoder`), `how-far` progress |
| `compress` | yes | `Compressor`, `CompressionLevel`, `TimeBudget`, `Checkpoint`, `png::StripCompressor` |
| `simd` | yes | Runtime-dispatched SIMD checksums, matchfinders, and near-optimal parsing |
| `avx512` | yes | AVX-512 SIMD tiers (implies `simd`) |
| `threads` | yes | `gzip_compress_parallel` (disable for single-threaded `wasm32`) |
| `scan` | no | Count-only DEFLATE/zlib stream inspection without materializing decoded bytes |
| `unchecked` | no | Deprecated no-op compatibility flag; every build uses safe Rust |

For a minimal, fast-to-compile decode-only build (two tiny pure-Rust dependencies: `enough` and `how-far`; no proc macros, no SIMD):

```toml
[dependencies]
zenflate = { version = "0.6.0", default-features = false, features = ["std"] }
```

Pure `no_std` without `alloc` (`default-features = false`) supports stack-allocated whole-buffer decompression and scalar checksums with a single dependency (`enough`).

<!-- crates.io:skip-start -->
## Benchmarks

Performance depends on input, effort, CPU, and enabled features. Reproducible harnesses, pinned peer crate versions, and measured results across x86-64, Apple Silicon, and WASM live in **[benchmarks/README.md](https://github.com/imazen/zenflate/blob/main/benchmarks/README.md)**.

```sh
cargo bench --bench throughput
cargo bench --bench checksum_tiers
```
<!-- crates.io:skip-end -->

## Acknowledgments

`zenflate` started as a port of Eric Biggers' [`libdeflate`](https://github.com/ebiggers/libdeflate) and has grown into an independent pure-Rust implementation drawing on ideas from several projects:

- **[libdeflate](https://github.com/ebiggers/libdeflate)** (Eric Biggers) — core decompressor, matchfinders, Huffman construction, block splitting, near-optimal parser, and checksum algorithms.
- **[Zopfli](https://github.com/google/zopfli)** (Lode Vandevenne & Jyrki Alakuijala) and **[zenzop](https://github.com/imazen/zenzop)** — iterative full-optimal parsing, Katajainen bounded package-merge, and RLE histogram smoothing.
- **[Brotli](https://github.com/google/brotli)** (Jyrki Alakuijala & Zoltán Szabadka) — frequency smoothing for Huffman RLE encoding.
- **[pigz](https://zlib.net/pigz/)** (Mark Adler) — parallel gzip chunking with 32 KiB dictionary overlap.
- **[fdeflate](https://github.com/image-rs/fdeflate)** (`image-rs`) — PNG ultra-fast, runs-only, and greedy strategies, double-literal decode tables, and chunked match copies.

## AI-Generated Code Notice

Developed with AI coding assistance. Not all code has been manually line-reviewed; review critical paths before production use.

## License & Support

Licensed under **MIT OR Apache-2.0**, at your option ([LICENSE-MIT](https://github.com/imazen/zenflate/blob/main/LICENSE-MIT) / [LICENSE-APACHE](https://github.com/imazen/zenflate/blob/main/LICENSE-APACHE)). Upstream code derived from `libdeflate` is MIT-licensed; see [LICENSE-LIBDEFLATE](https://github.com/imazen/zenflate/blob/main/LICENSE-LIBDEFLATE).

**Imazen-Supported:** Tier 1 — Core Production · **API (Semver):** Evolving

**Engineering & QA:** `#![forbid(unsafe_code)]`, `no_std`, continuous `cargo-fuzz`, x86-64 / ARM64 / i686 / WASM CI, `cargo semver-checks`.

Sustainably maintained by [Imazen](https://www.imazen.io). Our business, for the last 15 years, has been entirely focused on providing reliable OSS libraries, tools, and imaging servers to developers. Need our dual-licensed codecs or imaging servers in closed-source or SaaS projects? One [All Products Pack](https://www.imazen.io/pricing) commercial-permissive license covers all of them (starting at $1 for qualifying startups/OSS).

### Production Supply Chain

Non-dev (`[dependencies]`) graph: **12 crates** (4 direct, 8 transitive) — dev/test/bench dependencies excluded.

- **Imazen-maintained (6):** [`enough`](https://crates.io/crates/enough) (sole dependency in pure `no_std`), [`how-far`](https://crates.io/crates/how-far) (`alloc`), [`archmage`](https://crates.io/crates/archmage) and [`magetypes`](https://crates.io/crates/magetypes) (`simd`, never exposed in `zenflate`'s public API); transitive: `archmage-macros`, `winarm-cpufeatures`.
- **Audited external (6, `simd` feature only):** `safe_unaligned_simd` (`no_std` safe unaligned SIMD load/store wrapper) and dtolnay compile-time proc-macro crates (`proc-macro2`, `quote`, `rustversion`, `syn`, `unicode-ident`).
- Zero C dependencies, zero build scripts in `zenflate`, zero third-party codecs in `[dependencies]`.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · **zenflate** · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
