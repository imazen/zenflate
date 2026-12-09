# zenflate [![CI](https://img.shields.io/github/actions/workflow/status/imazen/zenflate/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zenflate/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/zenflate?style=flat-square)](https://crates.io/crates/zenflate) [![lib.rs](https://img.shields.io/crates/v/zenflate?style=flat-square&label=lib.rs&color=blue)](https://lib.rs/crates/zenflate) [![docs.rs](https://img.shields.io/docsrs/zenflate?style=flat-square)](https://docs.rs/zenflate) [![Fuzz](https://img.shields.io/github/actions/workflow/status/imazen/zenflate/fuzz.yml?branch=main&style=flat-square&label=fuzz)](https://github.com/imazen/zenflate/actions/workflows/fuzz.yml) [![Downloads](https://img.shields.io/crates/d/zenflate?style=flat-square)](https://crates.io/crates/zenflate) [![Coverage](https://codecov.io/gh/imazen/zenflate/branch/main/graph/badge.svg)](https://codecov.io/gh/imazen/zenflate) [![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue?style=flat-square)](#license) [![MSRV](https://img.shields.io/badge/MSRV-1.89-blue?style=flat-square)](https://doc.rust-lang.org/cargo/reference/manifest.html#the-rust-version-field)

Pure Rust DEFLATE / zlib / gzip. Compression spans effort levels 0–200 (with a separate C libdeflate compatibility mode), with whole-buffer and streaming decompression plus SIMD Adler-32 / CRC-32. The crate supports `no_std` and forbids unsafe code in every build. Compression and streaming decompression require `alloc`, and whole-buffer decompression works without it. With `std`, the fixed-Huffman table cache allocates once per process.

## Quick start

```toml
[dependencies]
zenflate = "0.6.0"
```

```rust
use zenflate::{CompressionLevel, gzip_compress, gzip_decompress};

let data = b"the quick brown fox jumps over the lazy dog, again and again";

let packed = gzip_compress(data, CompressionLevel::balanced()).unwrap();
let restored = gzip_decompress(&packed, 1024 * 1024).unwrap();
assert_eq!(restored, data);
```

The second argument to `gzip_decompress` caps the decoded length in bytes.
`zlib_compress` and `zlib_decompress` have the same shape. The gzip helper
decodes one member. For concatenated gzip members, use
`Decompressor::gzip_decompress` and advance the input by `input_consumed`
after each member. The APIs below cover caller-owned buffers, raw DEFLATE,
streaming, and cancellation.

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
- [Parallel gzip](https://github.com/imazen/zenflate/blob/main/docs/usage.md#parallel-gzip-compression) and [cancellation, time budgets, checkpoints, and `how-far` progress](https://github.com/imazen/zenflate/blob/main/docs/usage.md#cancellation-time-budgets-and-how-far-progress) cover cooperative `TimeBudget` (`with_time_budget`), lazy progressive best-checkpoint callbacks (`*_compress_with_checkpoint`, `Checkpoint`, `CheckpointAction`), `enough::Stop`, and `how_far::Pulse` (`*_with_pulse`) for long-running operations.

## Features

| Feature | Default | Effect |
|---------|---------|--------|
| `std` | yes | `std::io::{Read, BufRead}` integration (`BufReadSource`) |
| `alloc` | yes (via `std`) | Streaming decompression |
| `compress` | yes | `Compressor` / `CompressionLevel` (implies `alloc`) |
| `simd` | yes | Runtime-dispatched SIMD for checksums, matchfinders, and near-optimal parsing |
| `avx512` | yes | AVX-512 SIMD tiers (implies `simd`) |
| `threads` | yes | Parallel gzip (`gzip_compress_parallel`, implies `compress`); disable for thread-less `wasm32` |
| `scan` | no | Count-only DEFLATE and zlib stream inspection without materializing decoded bytes |
| `unchecked` | no | Deprecated compatibility feature. All builds use the safe implementation. |

Decompression works in `no_std` without `alloc`; all state is stack-allocated.

For a minimal, fast-to-compile decoder, disable default features:

```toml
zenflate = { version = "0.6.0", default-features = false, features = ["std"] }
```

That decode-only configuration has two minimal pure-Rust direct dependencies
(`enough` and `how-far`) — no proc macros, no SIMD — and still decodes all
three formats with checksum verification (scalar Adler-32/CRC-32) and
streaming/progress support. Pure `no_std` builds without `alloc`
(`default-features = false`) depend solely on `enough`.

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

- **Effort-based compression (0–200)** with named presets, replacing
  libdeflate's fixed 0–12 levels while retaining dedicated byte-identical C
  parity via `CompressionLevel::libdeflate(0..=12)`. Includes progressive
  `Turbo` (`1..=4`) and `FastHt` (`5..=9`) matchfinders, `Greedy`/`Lazy`/`Lazy2`
  hash chains (`10..=22`), and multi-trajectory exact-scored near-optimal
  parsing (`23..=30` and `png(19..=30)`).
- **Full-optimal compression (`31..=200`)** (Zopfli-style iterative forward-DP
  squeeze), ported from [zenzop](https://github.com/imazen/zenzop) with
  Katajainen bounded package-merge for optimal length-limited Huffman codes.
  Ramps smoothly from 3 iterations (`e31`) to 184 iterations (`e200`), using a
  dual-scored standard Zopfli trajectory paired with expanded 32-combo precode
  search, 8-combo auto-type block splitting, small-block fixed-Huffman DP
  re-optimization, and a runs-only guard on flat or filtered blocks.
- **Multi-strategy Huffman optimization** combining raw counts, Brotli-inspired
  frequency smoothing, upstream Zopfli RLE smoothing (`OptimizeHuffmanForRle`),
  and max-bits sweeps (`14..=9`) scored with exact dynamic tree header bit
  counts to pick the smallest encoding per block.
- **Parallel gzip compression** using pigz-style chunking with 32KB dictionary
  overlap and combined CRC-32 via GF(2) matrix.
- **Streaming decompression** via a pull-based API that works in `no_std + alloc`.
- **Snapshot/restore** (`CompressorSnapshot`) for branching compression state —
  try different inputs from the same point and pick the best result (designed
  for PNG filter selection).
- **Cooperative time budgets, cancellation, and progress** via `TimeBudget`
  (native `Instant` or custom `no_std`/WASM monotonic clock, finalizing valid
  best-effort streams within documented bounds on expiry), `enough::Stop`, and
  `how_far::Pulse` (`*_with_pulse`) across whole-buffer encode/decode, parallel
  gzip, streaming decode, PNG strips, and count-only scan.

SIMD acceleration for checksums (AVX2/AVX-512/PCLMULQDQ on x86, NEON/PMULL on
aarch64, simd128 on WASM) uses [archmage](https://crates.io/crates/archmage).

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

## License

Zenflate is available under either the [MIT license](https://github.com/imazen/zenflate/blob/main/LICENSE-MIT) or the
[Apache License, Version 2.0](https://github.com/imazen/zenflate/blob/main/LICENSE-APACHE), at your option.

Upstream code from [ebiggers/libdeflate](https://github.com/ebiggers/libdeflate) is licensed under MIT.
The upstream copyright and permission notice is included in [LICENSE-LIBDEFLATE](https://github.com/imazen/zenflate/blob/main/LICENSE-LIBDEFLATE).

### Production Supply Chain

- [enough] provides cooperative cancellation and is the sole dependency in pure
  `no_std` builds without `alloc`.
- [how-far](https://crates.io/crates/how-far) provides bounded progress and
  cancellation pulses when `alloc` is enabled (including default and `std`
  decode-only builds).
- [archmage] handles runtime SIMD dispatch behind the `simd` feature. Its
  dependency tree includes Rust procedural-macro tooling at build time and
  `safe_unaligned_simd` wrappers around unaligned SIMD intrinsics.
- [magetypes](https://crates.io/crates/magetypes) provides the SIMD vectors used
  in near-optimal parsing when `simd` is enabled.

## Image tech I maintain

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [heic] · [zentiff] · [zenpdf] · [zensvg] · [zenjp2] · [zenraw] · [ultrahdr] |
| Codec internals | [zenrav1e] · [rav1d-safe] · [zenravif] · [zenavif-parse] · [zenavif-serialize] |
| Compression | **zenflate** · [zenzop] · [zenzstd] |
| Processing | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] |
| Pixels & color | [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] |
| Pipeline & framework | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zentract] |
| Metrics | [zensim] · [fast-ssim2] · [butteraugli] · [zenmetrics] · [resamplescope-rs] |
| Pickers & ML | [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] |
| Test corpora | [codec-corpus] · [imazen-26] |
| Products | [Imageflow] image engine ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) |

<sub>¹ pure-Rust, `#![forbid(unsafe_code)]` codecs, as of 2026</sub>

### General Rust awesomeness

[zenbench] · [archmage] · [magetypes] · [enough] · [whereat] · [cargo-copter] · [zenutils]

[Open source](https://www.imazen.io/open-source) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[heic]: https://github.com/imazen/heic
[zentiff]: https://github.com/imazen/zenextras
[zenpdf]: https://github.com/imazen/zenextras
[zensvg]: https://github.com/imazen/zenextras
[zenjp2]: https://github.com/imazen/zenextras
[zenraw]: https://github.com/imazen/zenraw
[ultrahdr]: https://github.com/imazen/ultrahdr
[zenrav1e]: https://github.com/imazen/zenrav1e
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenravif]: https://github.com/imazen/cavif-rs
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenzop]: https://github.com/imazen/zenzop
[zenzstd]: https://github.com/imazen/zenzstd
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
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zentract]: https://github.com/imazen/zentract
[zensim]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenmetrics]: https://github.com/imazen/zenmetrics
[resamplescope-rs]: https://github.com/imazen/resamplescope-rs
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[codec-corpus]: https://github.com/imazen/codec-corpus
[imazen-26]: https://github.com/imazen/imazen-26
[zenbench]: https://github.com/imazen/zenbench
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[whereat]: https://github.com/lilith/whereat
[cargo-copter]: https://github.com/imazen/cargo-copter
[zenutils]: https://github.com/imazen/zenutils
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
