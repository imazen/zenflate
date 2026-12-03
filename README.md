# <img src="https://raw.githubusercontent.com/imazen/zenflate/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zenflate

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zenflate/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zenflate/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zenflate?style=flat-square)](https://crates.io/crates/zenflate)
[![docs.rs](https://img.shields.io/docsrs/zenflate/latest?style=flat-square)](https://docs.rs/zenflate/latest/zenflate/)
[![deps.rs](https://deps.rs/crate/zenflate/latest/status.svg?style=flat-square)](https://deps.rs/crate/zenflate)
[![MSRV](https://img.shields.io/badge/MSRV-1.89-52525b?style=flat-square)](https://github.com/imazen/zenflate/blob/main/Cargo.toml)
[![fuzzing](https://img.shields.io/badge/fuzzing-continuous-0f766e?style=flat-square)](#license--support)
[![crates.io downloads](https://img.shields.io/crates/d/zenflate?style=flat-square)](https://crates.io/crates/zenflate)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zenflate-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zenflate-light.svg">
    <img alt="Imazen-Supported zenflate spec plate" src="https://www.imazen.io/badges/zenflate.svg">
  </picture>
</a>

Pure Rust DEFLATE / zlib / gzip. Compression spans effort levels 0–200 (with a separate C libdeflate compatibility mode), with whole-buffer and streaming decompression plus SIMD Adler-32 / CRC-32. `#![forbid(unsafe_code)]` by default (with an opt-in `unchecked` fast path) and `no_std`-friendly: compression and streaming decompression require `alloc`, while whole-buffer decompression works without `alloc`. With `std`, the fixed-Huffman table cache allocates once per process.

## Quick start

```toml
[dependencies]
zenflate = "0.5.0"
```

```rust
use zenflate::{CompressionLevel, gzip_compress, gzip_decompress};

let data = b"the quick brown fox jumps over the lazy dog, again and again";

let packed = gzip_compress(data, CompressionLevel::balanced()).unwrap();
let restored = gzip_decompress(&packed, 1024 * 1024).unwrap();
assert_eq!(restored, data);
```

The second argument to `gzip_decompress` caps the decoded length in bytes.
`zlib_compress` and `zlib_decompress` have the same shape. The APIs below
cover caller-owned buffers, raw DEFLATE, streaming, and cancellation.

## Usage

### Compress

```rust
use zenflate::{Compressor, CompressionLevel, Unstoppable};

let data = b"Hello, World! Hello, World! Hello, World!";
let mut compressor = Compressor::new(CompressionLevel::balanced());

let bound = Compressor::deflate_compress_bound(data.len());
let mut compressed = vec![0u8; bound];
let compressed_len = compressor
    .deflate_compress(data, &mut compressed, Unstoppable)
    .unwrap();
let compressed = &compressed[..compressed_len];
```

### Decompress

```rust
use zenflate::{Decompressor, Unstoppable};

let mut decompressor = Decompressor::new();
let mut output = vec![0u8; original_len];
let result = decompressor
    .deflate_decompress(compressed, &mut output, Unstoppable)
    .unwrap();
// result.input_consumed — bytes of compressed data consumed
// result.output_written — bytes of decompressed data produced
```

For gzip and zlib, use `gzip_decompress` / `zlib_decompress` (identical shape).

The one-shot decoders may overwrite up to about 32 bytes of `output` past
`output_written` when the buffer is larger than the decoded data (the fast
loop copies matches in fixed-size chunks). Bytes past `output_written` are not
preserved, so don't decode into part of a buffer whose tail you need.

**Server safety — bound the output.** The one-shot decompressors write into the
`&mut [u8]` you pass, so **that buffer is the size cap**: for untrusted input you
don't know the decompressed length up front (the gzip trailer is attacker-
controlled), so size `output` to your maximum and decompression returns an error
rather than over-allocating. If you instead use the streaming
[`StreamDecompressor`](#streaming-decompression) (which manages its own buffer),
limit total decoded output with `.with_max_output_size(Some(max_bytes))`.

```rust
// gzip into a hard-capped buffer (rejects anything larger):
let mut out = vec![0u8; 100 * 1024 * 1024]; // 100 MiB ceiling
match Decompressor::new().gzip_decompress(gzip_bytes, &mut out, Unstoppable) {
    Ok(r) => { /* r.output_written bytes are valid */ }
    Err(e) => { /* malformed input or output exceeds the 100 MiB ceiling */ }
}
```

### Streaming decompression

For inputs that don't fit in memory or arrive incrementally. Works with
`&[u8]` or any `std::io::BufRead` via `BufReadSource`.

Construct with `deflate`/`zlib`/`gzip` (each takes the source plus an output
buffer capacity — `DEFAULT_CAPACITY` is 64 KiB), then drive the
`fill` → `peek` → `advance` loop until `is_done()`:

```rust
use zenflate::{StreamDecompressor, DEFAULT_CAPACITY};

// From a slice (`&[u8]` is an input source):
let mut stream = StreamDecompressor::deflate(compressed_data, DEFAULT_CAPACITY);
while !stream.is_done() {
    stream.fill()?;             // pull from source, decompress into the buffer
    let chunk = stream.peek();  // borrow the available decompressed output
    // process chunk...
    let n = chunk.len();
    stream.advance(n);          // mark consumed, freeing buffer space
}

// From a BufRead (std only):
use zenflate::BufReadSource;
let file = std::io::BufReader::new(std::fs::File::open("data.gz").unwrap());
let mut stream = StreamDecompressor::gzip(BufReadSource::new(file), DEFAULT_CAPACITY);
// stream also implements Read + BufRead
```

**Untrusted input / decompression bombs.** The whole-buffer `Decompressor`
is naturally bounded by the output slice you pass it. The streaming API
produces output incrementally, so for untrusted data cap the total with
`with_max_output_size` (decoding errors when total output would exceed the
cap); a stall guard also rejects streams that emit thousands of empty blocks
without progress:

```rust
let mut stream = StreamDecompressor::gzip(compressed_data, DEFAULT_CAPACITY)
    .with_max_output_size(Some(64 * 1024 * 1024)); // DecompressionError::OutputLimitExceeded past 64 MiB
```

### Checksum policy

Zlib and gzip decoding verify checksums by default. Both decoder types accept
`with_checksum(policy)`, with `ChecksumPolicy::Verify`, `Report` or `Ignore`.
`Report` computes the
checksum and exposes the comparison through `checksum_matched()` without
rejecting a mismatch. `Ignore` avoids checksum computation and comparison;
gzip's uncompressed-length check still applies. `with_skip_checksum(true)`
retains its existing meaning: `Report`.

### Formats

All three DEFLATE-based formats are supported:

```rust
// Raw DEFLATE
compressor.deflate_compress(data, &mut out, Unstoppable)?;
decompressor.deflate_decompress(compressed, &mut out, Unstoppable)?;

// zlib (2-byte header + DEFLATE + Adler-32)
compressor.zlib_compress(data, &mut out, Unstoppable)?;
decompressor.zlib_decompress(compressed, &mut out, Unstoppable)?;

// gzip (10-byte header + DEFLATE + CRC-32)
compressor.gzip_compress(data, &mut out, Unstoppable)?;
decompressor.gzip_decompress(compressed, &mut out, Unstoppable)?;
```

### Advanced usage

- [Compression levels](https://github.com/imazen/zenflate/blob/main/docs/usage.md#compression-levels) covers presets, effort 0–200 and libdeflate compatibility.
- [PNG image data](https://github.com/imazen/zenflate/blob/main/docs/usage.md#png-image-data) and [PNG strips](https://github.com/imazen/zenflate/blob/main/docs/usage.md#png-strips-for-parallel-encode-and-decode) cover filtered rows, parallel strips and history.
- [Parallel gzip](https://github.com/imazen/zenflate/blob/main/docs/usage.md#parallel-gzip-compression) and [cooperative cancellation](https://github.com/imazen/zenflate/blob/main/docs/usage.md#cancellation) cover long-running operations.

## Features

| Feature | Default | Effect |
|---------|---------|--------|
| `std` | yes | `std::io::{Read, BufRead}` integration (`BufReadSource`) |
| `alloc` | yes (via `std`) | Streaming decompression |
| `compress` | yes | `Compressor` / `CompressionLevel` (implies `alloc`) |
| `simd` | yes | Runtime-dispatched SIMD checksums and matchfinder multiversioning (via archmage); without it, scalar paths |
| `avx512` | yes | AVX-512 SIMD tiers (implies `simd`) |
| `threads` | yes | Parallel gzip (`gzip_compress_parallel`, implies `compress`); disable for thread-less `wasm32` |
| `scan` | no | Count-only DEFLATE and zlib stream inspection without materializing decoded bytes |
| `unchecked` | no | Elide bounds checks in compression hot paths |

Decompression works in `no_std` without `alloc`; all state is stack-allocated.

For a minimal, fast-to-compile decoder, disable default features:

```toml
zenflate = { version = "0.5.0", default-features = false, features = ["std"] }
```

That decode-only configuration has a single direct
dependency (`enough`) — no proc macros, no SIMD — and still decodes all three
formats with checksum verification (scalar Adler-32/CRC-32).

**Migrating from 0.3:** with `default-features = false`, add `compress` if you
compress and `simd` if you want SIMD checksums; both were previously implied
by `alloc` / always-on.

## Performance

Performance depends on input, effort, CPU and enabled features. The measured
workloads, build settings and commands are in the
[benchmark records](https://github.com/imazen/zenflate/tree/main/benchmarks).

## How it works

zenflate started as a port of Eric Biggers'
[libdeflate](https://github.com/ebiggers/libdeflate) and has grown into its
own implementation. The core decompressor, matchfinders, Huffman construction,
and block splitting trace back to libdeflate. On top of that foundation,
zenflate pulls in techniques from several other projects and adds original work:

- **Effort-based compression (0-200)** with named presets,
  replacing libdeflate's fixed 0-12 levels. Includes two original matchfinder
  designs (turbo, fast HT) for the low-effort range.
- **Full-optimal compression** (Zopfli-style iterative squeeze), ported from
  [zenzop](https://github.com/imazen/zenzop) with Katajainen bounded
  package-merge for optimal length-limited Huffman codes.
- **Multi-strategy Huffman optimization** combining Brotli-inspired frequency
  smoothing, Zopfli-style RLE optimization, and max-bits sweeps to find the
  smallest encoding per block.
- **Parallel gzip compression** using pigz-style chunking with 32KB dictionary
  overlap and combined CRC-32 via GF(2) matrix.
- **Streaming decompression** via a pull-based API that works in `no_std + alloc`.
- **Snapshot/restore** (`CompressorSnapshot`) for branching compression state —
  try different inputs from the same point and pick the best result (designed
  for PNG filter selection).
- **Cancellation** via the `Stop` trait for cooperative interruption.

Safe Rust throughout (`#![forbid(unsafe_code)]` by default), with an opt-in
`unchecked` feature for bounds-check elimination in compression hot paths.
SIMD acceleration for checksums (AVX2/AVX-512/PCLMULQDQ on x86, NEON/PMULL on
aarch64, simd128 on WASM) via [archmage](https://crates.io/crates/archmage)
with zero `unsafe`.

### Acknowledgments

- [libdeflate](https://github.com/ebiggers/libdeflate) by Eric Biggers —
  decompressor, matchfinders (hash table, hash chains, binary trees), Huffman
  construction, block splitting, near-optimal parser, checksum implementations
- [Zopfli](https://github.com/google/zopfli) by Lode Vandevenne and
  Jyrki Alakuijala — full-optimal parsing concept, iterative cost
  refinement, `optimize_huffman_for_rle` (Zopfli-style variant)
- [zenzop](https://github.com/imazen/zenzop) — Rust Zopfli port used as the
  source for katajainen, squeeze, and block splitter modules
- [Brotli](https://github.com/google/brotli) by Jyrki Alakuijala and Zoltán Szabadka — frequency smoothing
  algorithm for Huffman RLE encoding
- [pigz](https://zlib.net/pigz/) by Mark Adler — parallel gzip chunking
  strategy with dictionary overlap
- [fdeflate](https://github.com/image-rs/fdeflate) (image-rs) — the PNG
  ultra-fast, runs-only and greedy compressors that `png(1..=9)` adapt, and
  the double-literal decode tables and chunked match copy in the inflate loop

## MSRV

The minimum supported Rust version is **1.89**.

## AI-Generated Code Notice

Developed with assistance from Claude (Anthropic) and Codex (OpenAI). Not all code manually reviewed. Review critical paths before production use.

## License & Support
**Imazen-Supported:** Tier 1 — Core Production · **API (Semver):** Evolving

Sustainably maintained by [Imazen](https://www.imazen.io). Our business, for the last 15 years, has been entirely focused on providing reliable OSS libraries, tools, and imaging servers to developers. Your support, through commercial licenses and support plans, enables this.

Dual-licensed under a [commercial permissive license](https://github.com/imazen/zenflate/blob/main/LICENSE-COMMERCIAL) or [AGPL-3.0](https://github.com/imazen/zenflate/blob/main/LICENSE-AGPL3):

- **Commercial permissive — All Products Pack ($1+):** For as little as $1 (startup/OSS tiers, sliding scale by org size, 40% off for charities), buy a permissive-style (Apache-ish) license to use **ALL** of our products — every `zen*` crate, [Imageflow](https://github.com/imazen/imageflow), and [ImageResizer](https://github.com/imazen/resizer) — in closed-source and SaaS projects with no source-sharing requirement. [Pricing & 60-day free trial →](https://www.imazen.io/pricing)
- **AGPL-3.0:** Free for open use; requires sharing source if you distribute or serve over a network/SaaS.

Zenflate is available under either the [MIT license](https://github.com/imazen/zenflate/blob/main/LICENSE-MIT) or the
[Apache License, Version 2.0](https://github.com/imazen/zenflate/blob/main/LICENSE-APACHE), at your option.

Upstream code from [ebiggers/libdeflate](https://github.com/ebiggers/libdeflate) is licensed under MIT.
The upstream copyright and permission notice is included in [LICENSE-LIBDEFLATE](https://github.com/imazen/zenflate/blob/main/LICENSE-LIBDEFLATE).

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · [ultrahdr] |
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
[ultrahdr]: https://github.com/imazen/ultrahdr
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
