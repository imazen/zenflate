//! Little-endian byte load and store helpers.

/// Load a little-endian word at the given byte offset.
#[inline(always)]
pub(crate) fn load_u64_le(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

#[cfg(feature = "compress")]
pub(crate) use compress_only::*;

#[cfg(feature = "compress")]
mod compress_only {
    /// Load a little-endian word at the given byte offset.
    #[inline(always)]
    pub(crate) fn load_u32_le(data: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
    }

    /// Store a little-endian word at the given byte offset.
    #[inline(always)]
    pub(crate) fn store_u64_le(data: &mut [u8], off: usize, val: u64) {
        data[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    #[inline(always)]
    pub(crate) fn get_byte(data: &[u8], idx: usize) -> u8 {
        data[idx]
    }
}
