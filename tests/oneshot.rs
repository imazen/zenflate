#![cfg(all(feature = "alloc", not(target_arch = "wasm32")))]

use std::io::Write;

use flate2::{Compression, write};
use zenflate::{DecompressionError, gzip_decompress, zlib_decompress};

#[test]
fn decompression_enforces_output_limit() {
    let data = [0; 100];
    let mut gzip = write::GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&data).unwrap();
    let gzip = gzip.finish().unwrap();
    let mut zlib = write::ZlibEncoder::new(Vec::new(), Compression::default());
    zlib.write_all(&data).unwrap();
    let zlib = zlib.finish().unwrap();

    assert_eq!(gzip_decompress(&gzip, data.len()).unwrap(), data);
    let decoded = zlib_decompress(&zlib, data.len()).unwrap();
    assert_eq!(decoded, data);
    assert_eq!(decoded.capacity(), data.len());
    assert_eq!(
        gzip_decompress(&gzip, data.len() - 1),
        Err(DecompressionError::OutputLimitExceeded)
    );
    assert_eq!(
        zlib_decompress(&zlib, data.len() - 1),
        Err(DecompressionError::OutputLimitExceeded)
    );
}

#[test]
fn decompression_checks_wrapper_checksum() {
    let mut encoder = write::ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(b"wrapper checksum").unwrap();
    let mut compressed = encoder.finish().unwrap();
    *compressed.last_mut().unwrap() ^= 1;
    assert_eq!(
        zlib_decompress(&compressed, 128),
        Err(DecompressionError::ChecksumMismatch)
    );
}

#[cfg(feature = "compress")]
#[test]
fn compression_round_trips_with_independent_decoder() {
    use std::io::Read;

    use flate2::read::{GzDecoder, ZlibDecoder};
    use zenflate::{CompressionLevel, gzip_compress, zlib_compress};

    let data = b"gzip and zlib one-shot round trip";
    let level = CompressionLevel::balanced();
    let gzip = gzip_compress(data, level).unwrap();
    let zlib = zlib_compress(data, level).unwrap();
    let mut decoded = Vec::new();
    GzDecoder::new(&gzip[..]).read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, data);
    decoded.clear();
    ZlibDecoder::new(&zlib[..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, data);
}
