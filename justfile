# zenflate development recipes

# Run all tests (safe mode)
test:
    cargo test

# Full cross-API matrix: new/png 0–31 and all libdeflate compatibility levels
# on inputs up to 1 MiB (the default `cargo test` uses smaller inputs)
conformance-full:
    ZENFLATE_CONFORMANCE=full cargo test --release --test conformance

# Run all tests with the deprecated compatibility feature
test-unchecked:
    cargo test --features unchecked

# Check + test every supported feature combination (decode-only, no-simd, no_std)
check-features:
    cargo check --no-default-features
    cargo check --no-default-features --features alloc
    cargo check --no-default-features --features std
    cargo check --no-default-features --features compress
    cargo check --no-default-features --features compress,unchecked
    cargo check --no-default-features --features compress,simd
    cargo check --no-default-features --features simd,avx512,std
    cargo check --no-default-features --features std,unchecked
    cargo test --lib --no-default-features --features std
    cargo test --lib --no-default-features --features compress,std,threads

# Run all benchmarks
bench:
    cargo bench

# Run all benchmarks with the deprecated compatibility feature
bench-unchecked:
    cargo bench --features unchecked

# Smoke-test every benchmark arm (full corpus inputs).
bench-smoke:
    ZENFLATE_BENCH_SMOKE=1 cargo test --release --bench checksum_tiers --bench corpus --bench throughput

# Run clippy (both feature sets)
clippy:
    cargo clippy --all-targets -- -D warnings
    cargo clippy --all-targets --features unchecked -- -D warnings

# Format check + regenerate the public-API surface snapshots (docs/public-api/).
# The snapshot runner lives in the standalone apidoc/ package, so it is never
# built or run by plain `cargo test` or any CI job.
fmt:
    cargo fmt -p zenflate -- --check
    cargo test --manifest-path apidoc/Cargo.toml

# Regenerate the public-API surface snapshots only
api-doc:
    cargo test --manifest-path apidoc/Cargo.toml

# Verify the committed snapshots are current
api-doc-check:
    ZEN_API_DOC=check cargo test --manifest-path apidoc/Cargo.toml

# Format fix
fmt-fix:
    cargo fmt -p zenflate

# Profile compression with callgrind (level and data type)
callgrind level data:
    cargo build --release --features unchecked --example compress_file 2>/dev/null || \
    cargo bench --no-run --features unchecked
    @echo "Running callgrind for L{{level}} {{data}}..."
    mkdir -p "$HOME/tmp"
    valgrind --tool=callgrind --callgrind-out-file="$HOME/tmp/callgrind-L{{level}}-{{data}}.out" \
        cargo bench --features unchecked -- "compress/{{data}}/zenflate/L{{level}}" --profile-time 1

# Profile compression with cachegrind
cachegrind level data:
    @echo "Running cachegrind for L{{level}} {{data}}..."
    mkdir -p "$HOME/tmp"
    valgrind --tool=cachegrind --cachegrind-out-file="$HOME/tmp/cachegrind-L{{level}}-{{data}}.out" \
        cargo bench --features unchecked -- "compress/{{data}}/zenflate/L{{level}}" --profile-time 1

# Check everything (tests + clippy + fmt)
check: fmt clippy test test-unchecked check-features

# Build benchmarks without running (CI verification)
bench-check:
    cargo bench --no-run
    cargo bench --no-run --features unchecked

# Run a specific benchmark group
bench-group group:
    cargo bench --features unchecked -- "{{group}}"

# Run corpus benchmarks (Canterbury, Silesia, photos)
bench-corpus:
    cargo bench --bench corpus --features unchecked

# Download corpus files (Canterbury + Silesia) if not cached
corpus-download:
    #!/usr/bin/env bash
    set -euo pipefail
    CACHE="$HOME/.cache/compression-corpus"
    mkdir -p "$CACHE"
    if [ ! -d "$CACHE/canterbury" ]; then
        echo "Downloading Canterbury corpus..."
        wget -q -O "$CACHE/cantrbry.tar.gz" "https://corpus.canterbury.ac.nz/resources/cantrbry.tar.gz"
        mkdir -p "$CACHE/canterbury"
        tar xzf "$CACHE/cantrbry.tar.gz" -C "$CACHE/canterbury"
        rm "$CACHE/cantrbry.tar.gz"
        echo "Canterbury corpus ready."
    else
        echo "Canterbury corpus already cached."
    fi
    if [ ! -d "$CACHE/silesia" ]; then
        echo "Downloading Silesia corpus (~200MB)..."
        wget -q -O "$CACHE/silesia.zip" "https://sun.aei.polsl.pl//~sdeor/corpus/silesia.zip"
        mkdir -p "$CACHE/silesia"
        cd "$CACHE/silesia" && unzip -o ../silesia.zip && rm ../silesia.zip
        echo "Silesia corpus ready."
    else
        echo "Silesia corpus already cached."
    fi

# Fuzz decompression with arbitrary input (default 60s)
fuzz-decompress seconds="60":
    cargo +nightly fuzz run fuzz_decompress -- -max_total_time={{seconds}} -max_len=65536

# Fuzz compress+decompress round-trip (default 60s)
fuzz-roundtrip seconds="60":
    cargo +nightly fuzz run fuzz_roundtrip -- -max_total_time={{seconds}} -max_len=65536

# Differential inflate, round-trip, or API fuzzing with caller-owned corpus storage.
fuzz-review target corpus artifacts seconds="300":
    cargo +nightly fuzz run {{target}} {{corpus}} -- -max_total_time={{seconds}} -max_len=65536 -rss_limit_mb=2048 -artifact_prefix={{artifacts}}/

# Check checksum result lifetimes when a decoder is reused.
test-checksum-reuse:
    cargo test --test checksum_reuse

# Build fuzz targets without running
fuzz-check:
    cargo +nightly fuzz build

# Primed strips: levels, independent readers, dictionary boundaries and recovery.
test-strip-history:
    cargo test --release --lib history

# Exact match-copy semantics across chunk boundaries and the full DEFLATE window.
test-match-copy:
    cargo test --lib chunked_copy_matches_bytewise_back_references

# Documentation links must work with and without allocation support.
check-docs:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features

# Interpret the dynamic-header regression while retaining its Rust assertions
miri-header:
    cargo +nightly miri test --features unchecked --lib dynamic_header_with_every_precode_symbol_decodes

# PNG ladder through whole-buffer, incremental, segmented and reuse checks.
test-conformance-png:
    cargo test --release --test conformance png_levels

# Bounded unsafe byte access and compression caller checks (also in native tests).
miri-focused:
    cargo +nightly miri test --no-default-features --features std,compress,unchecked --lib miri_tests:: -- --nocapture
    cargo +nightly miri test --no-default-features --features std,compress,unchecked --lib dynamic_header_with_every_precode_symbol_decodes

# Required local publication checks; packaging verifies the distributable crate.
release-check:
    ZENFLATE_BENCH_SMOKE=1 cargo test --all-targets --release
    cargo test --doc
    cargo semver-checks --baseline-version 0.4.1
    cargo package

# Repeatable safe/unchecked comparison on a fixed subset of vs_png inputs.
compare-unchecked inputs results:
    bash scripts/compare-unchecked.sh {{inputs}} {{results}}

# Aggregate paired timings and verify every expected input and encoded size.
summarize-unchecked results:
    python3 scripts/summarize-unchecked.py {{results}}

# Shared table builders; independent miniz stop-position oracle and original regressions.
metadata-scan-check:
    cargo test --features scan --test scan --test fuzz_regression -- --nocapture
    cargo test --features scan --doc
    cargo check --no-default-features --features scan
    cargo check --no-default-features --features scan --target wasm32-wasip1
    cargo clippy --all-targets --features scan -- -D warnings

metadata-scan-portability:
    CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_RUNNER=env cargo test --features scan --target i686-unknown-linux-gnu --test scan --test fuzz_regression
    cargo check --manifest-path fuzz/Cargo.toml --bin fuzz_scan

metadata-scan-api:
    just api-doc
    cargo semver-checks check-release -p zenflate --baseline-version 0.4.0 --all-features

# Explicit corpus paths work even when the automatic cache is unavailable.
metadata-scan-cross-corpus corpus:
    CODEC_CORPUS_CACHE=/proc/zenflate-cache-unwritable ZENFLATE_SCAN_CORPUS="{{corpus}}" CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_RUNNER=env cargo test --features scan --target i686-unknown-linux-gnu --test scan scan_matches_decode_on_corpus_idat -- --nocapture

# Expected compiler failure in the unmodified released source; never a CI correctness gate.
reproduce-wasm-036 scratch toolchain="1.99.0" workaround="original":
    bash scripts/reproduce-wasm-036.sh {{scratch}} {{toolchain}} {{workaround}}

# Execute optimized browser-target WASM against independent oracles and scalar bytes.
test-wasm toolchain="stable" mode="normal":
    bash scripts/test-wasm.sh {{toolchain}} {{mode}}

# Validate the owner-requested archmage beta constraint update.
beta-check:
    cargo fmt --check
    cargo clippy --locked --lib -- -D warnings
    cargo test --locked --lib
