//! Progressive best-checkpoint callbacks for iterative compression.
//!
//! Zero-overhead when unused: non-callback compression methods pass `None`
//! internally and never compute checkpoint sizes or materialize intermediate
//! streams. When a callback is supplied, checkpoints borrow the compressor's
//! existing best parse in-place and only serialize compressed bytes if the
//! caller explicitly invokes [`Checkpoint::write_deflate_to`],
//! [`Checkpoint::write_zlib_to`], [`Checkpoint::write_zlib_with_adler32`], or
//! [`Checkpoint::write_gzip_to`] — or ends refinement early with
//! [`CheckpointAction::Finish`].

use core::fmt;

use crate::checksum::{adler32, crc32};
use crate::error::CompressionError;

use super::CompressionLevel;
use super::bitstream::OutputBitstream;
use super::block::{
    BlockOutput, DeflateCodes, DeflateFreqs, flush_block, flush_block_best,
    write_uncompressed_blocks,
};
use super::full_optimal::{LitLen, encode_full_optimal_blocks};
use super::katajainen::HuffmanScratch;

/// Control decision returned by a checkpoint callback.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckpointAction {
    /// Continue refining the compression.
    #[default]
    Continue,
    /// Stop refining now and emit this checkpoint as the final compressed
    /// output.
    ///
    /// No further callbacks are invoked for the current compression call.
    /// The returned bytes are identical to calling
    /// [`Checkpoint::write_deflate_to`] (or `write_zlib_to` / `write_gzip_to`
    /// for the matching container method) on this checkpoint.
    Finish,
    /// Abort compression immediately with
    /// [`CompressionError::Stopped`]`(`[`enough::StopReason::Cancelled`]`)`.
    ///
    /// No further callbacks are invoked, and the compressor remains reusable.
    Cancel,
}

/// Internal representation of a borrowed checkpoint.
///
/// Holds only immutable borrows and scalars so [`Checkpoint`] automatically
/// implements `Send`, `Sync`, `Unpin`, `UnwindSafe`, and `RefUnwindSafe`.
pub(crate) enum CheckpointKind<'a> {
    Finalized {
        deflate_bytes: &'a [u8],
    },
    NearOptimal {
        prefix_bytes: &'a [u8],
        prefix_bitbuf: u64,
        prefix_bitcount: u32,
        block_begin: &'a [u8],
        block_length: usize,
        items: &'a [u32],
        offset_slot_full: &'a [u8],
        freqs: &'a DeflateFreqs,
        codes: &'a DeflateCodes,
        static_codes: &'a DeflateCodes,
        use_best_precode: bool,
        tail: &'a [u8],
    },
    FullOptimal {
        input: &'a [u8],
        completed_litlens: &'a [LitLen],
        completed_splits: &'a [usize],
        current_litlens: Option<&'a [LitLen]>,
        seed_litlens: &'a [LitLen],
        remaining_seed_splits: &'a [usize],
        static_codes: &'a DeflateCodes,
    },
}

/// A lazy view of the best compressed stream available at an iterative
/// refinement pass.
///
/// Inspecting sizes and progress counters (`deflate_bytes`, `zlib_bytes`,
/// `gzip_bytes`, `exact_bits`, `improved`, `stagnant_passes`, `pass`,
/// `blocks_done`, `blocks_total`) is O(1) and performs zero serialization or
/// allocation. Call [`write_deflate_to`](Self::write_deflate_to),
/// [`write_zlib_to`](Self::write_zlib_to),
/// [`write_zlib_with_adler32`](Self::write_zlib_with_adler32), or
/// [`write_gzip_to`](Self::write_gzip_to) only when you want the compressed
/// bytes materialized (for example, after confirming this candidate beats a
/// shared incumbent size).
pub struct Checkpoint<'a> {
    pub(crate) kind: CheckpointKind<'a>,
    pub(crate) level: CompressionLevel,
    pub(crate) raw_input: &'a [u8],
    pub(crate) is_last_segment: bool,
    pub(crate) exact_bits: Option<u64>,
    pub(crate) deflate_bytes: usize,
    pub(crate) pass: u32,
    pub(crate) stagnant_passes: u32,
    pub(crate) blocks_done: usize,
    pub(crate) blocks_total: usize,
}

impl fmt::Debug for Checkpoint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Checkpoint")
            .field("pass", &self.pass)
            .field("improved", &self.improved())
            .field("stagnant_passes", &self.stagnant_passes)
            .field("exact_bits", &self.exact_bits)
            .field("deflate_bytes", &self.deflate_bytes)
            .field("zlib_bytes", &self.zlib_bytes())
            .field("gzip_bytes", &self.gzip_bytes())
            .field("blocks_done", &self.blocks_done)
            .field("blocks_total", &self.blocks_total)
            .field("is_last_segment", &self.is_last_segment)
            .finish()
    }
}

impl Checkpoint<'_> {
    /// Returns `true` if this checkpoint strictly improved the best compressed
    /// size compared to every earlier checkpoint in this call.
    #[inline]
    #[must_use]
    pub fn improved(&self) -> bool {
        self.stagnant_passes == 0
    }

    /// Exact total bit count of the raw DEFLATE stream that
    /// [`write_deflate_to`](Self::write_deflate_to) would produce, when all
    /// blocks are represented by compressed parses (`FullOptimal`, single-block
    /// or last-block `NearOptimal`, and finalized checkpoints).
    ///
    /// Returns `None` during earlier blocks of a multi-block `NearOptimal` run
    /// where subsequent blocks have not been match-found yet and would be
    /// flushed uncompressed if finalized now.
    #[inline]
    #[must_use]
    pub fn exact_bits(&self) -> Option<u64> {
        self.exact_bits
    }

    /// Exact byte length that [`write_deflate_to`](Self::write_deflate_to)
    /// writes.
    #[inline]
    #[must_use]
    pub fn deflate_bytes(&self) -> usize {
        self.deflate_bytes
    }

    /// Exact byte length that [`write_zlib_to`](Self::write_zlib_to) and
    /// [`write_zlib_with_adler32`](Self::write_zlib_with_adler32) write.
    ///
    /// For non-final [`png::StripCompressor`](crate::png::StripCompressor)
    /// segments (`is_last = false`), includes the 5-byte empty final stored
    /// block needed to produce a standalone valid zlib stream.
    #[inline]
    #[must_use]
    pub fn zlib_bytes(&self) -> usize {
        self.deflate_bytes + 6 + if self.is_last_segment { 0 } else { 5 }
    }

    /// Exact byte length that [`write_gzip_to`](Self::write_gzip_to) writes.
    ///
    /// For non-final [`png::StripCompressor`](crate::png::StripCompressor)
    /// segments (`is_last = false`), includes the 5-byte empty final stored
    /// block needed to produce a standalone valid gzip stream.
    #[inline]
    #[must_use]
    pub fn gzip_bytes(&self) -> usize {
        self.deflate_bytes + 18 + if self.is_last_segment { 0 } else { 5 }
    }

    /// 0-based or 1-based pass counter for this call.
    ///
    /// Full-optimal runs emit pass `0` for the initial block-split seed parse
    /// before iterative DP refinement (`1, 2, ...`). Near-optimal and
    /// single-pass runs start at pass `1`.
    #[inline]
    #[must_use]
    pub fn pass(&self) -> u32 {
        self.pass
    }

    /// Number of consecutive passes (including this one) that did not strictly
    /// reduce the total compressed bit count.
    ///
    /// Zero whenever [`improved`](Self::improved) is `true`. Useful for early
    /// pruning of stagnating PNG filter candidates via
    /// [`CheckpointAction::Cancel`].
    #[inline]
    #[must_use]
    pub fn stagnant_passes(&self) -> u32 {
        self.stagnant_passes
    }

    /// Number of blocks completed so far.
    #[inline]
    #[must_use]
    pub fn blocks_done(&self) -> usize {
        self.blocks_done
    }

    /// Total number of blocks in this compression call.
    ///
    /// Exact from pass `0` for full-optimal levels; for streaming/on-the-fly
    /// block splitters (`NearOptimal`), this is a lower-bound estimate until
    /// the final block.
    #[inline]
    #[must_use]
    pub fn blocks_total(&self) -> usize {
        self.blocks_total
    }

    /// Serialize the current best checkpoint as raw DEFLATE bytes into
    /// `output`.
    ///
    /// Writes exactly [`deflate_bytes`](Self::deflate_bytes) bytes. For
    /// non-final [`png::StripCompressor`](crate::png::StripCompressor)
    /// segments (`is_last = false`), the output ends with a non-final
    /// sync-flush marker (`00 00 ff ff`), matching `StripCompressor::compress`.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionError::InsufficientSpace`] if
    /// `output.len() < self.deflate_bytes()`.
    pub fn write_deflate_to(&self, output: &mut [u8]) -> Result<usize, CompressionError> {
        if output.len() < self.deflate_bytes {
            return Err(CompressionError::InsufficientSpace);
        }

        match self.kind {
            CheckpointKind::Finalized { deflate_bytes } => {
                output[..deflate_bytes.len()].copy_from_slice(deflate_bytes);
                debug_assert_eq!(deflate_bytes.len(), self.deflate_bytes);
                Ok(deflate_bytes.len())
            }
            CheckpointKind::NearOptimal {
                prefix_bytes,
                prefix_bitbuf,
                prefix_bitcount,
                block_begin,
                block_length,
                items,
                offset_slot_full,
                freqs,
                codes,
                static_codes,
                use_best_precode,
                tail,
            } => {
                output[..prefix_bytes.len()].copy_from_slice(prefix_bytes);
                let mut os = OutputBitstream::new(output);
                os.pos = prefix_bytes.len();
                os.bitbuf = prefix_bitbuf;
                os.bitcount = prefix_bitcount;

                let is_final_block = self.is_last_segment && tail.is_empty();
                let block_output = BlockOutput::Optimum {
                    items,
                    block_length,
                    offset_slot_full,
                };
                if use_best_precode {
                    flush_block_best(
                        &mut os,
                        block_begin,
                        block_length,
                        block_output,
                        freqs,
                        codes,
                        static_codes,
                        is_final_block,
                    );
                } else {
                    flush_block(
                        &mut os,
                        block_begin,
                        block_length,
                        block_output,
                        freqs,
                        codes,
                        static_codes,
                        is_final_block,
                    );
                }

                if !tail.is_empty() {
                    write_uncompressed_blocks(&mut os, tail, self.is_last_segment);
                }

                finish_segment_trailer(&mut os, self.is_last_segment)?;
                debug_assert_eq!(os.pos, self.deflate_bytes);
                Ok(os.pos)
            }
            CheckpointKind::FullOptimal {
                input,
                completed_litlens,
                completed_splits,
                current_litlens,
                seed_litlens,
                remaining_seed_splits,
                static_codes,
            } => {
                let mut os = OutputBitstream::new(output);
                let mut scratch = HuffmanScratch::new();
                encode_full_optimal_blocks(
                    &mut os,
                    input,
                    completed_litlens,
                    completed_splits,
                    current_litlens,
                    seed_litlens,
                    remaining_seed_splits,
                    static_codes,
                    &mut scratch,
                    self.is_last_segment,
                );
                finish_segment_trailer(&mut os, self.is_last_segment)?;
                debug_assert_eq!(os.pos, self.deflate_bytes);
                Ok(os.pos)
            }
        }
    }

    /// Serialize the current best checkpoint as a standalone zlib stream into
    /// `output`, reusing a caller-precomputed Adler-32 checksum `adler`.
    ///
    /// Writes exactly [`zlib_bytes`](Self::zlib_bytes) bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionError::InsufficientSpace`] if
    /// `output.len() < self.zlib_bytes()`.
    pub fn write_zlib_with_adler32(
        &self,
        output: &mut [u8],
        adler: u32,
    ) -> Result<usize, CompressionError> {
        let total = self.zlib_bytes();
        if output.len() < total {
            return Err(CompressionError::InsufficientSpace);
        }
        output[..2].copy_from_slice(&super::zlib_header(self.level));
        let n = self.write_deflate_to(&mut output[2..])?;
        let mut pos = 2 + n;
        if !self.is_last_segment {
            output[pos..pos + 5].copy_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
            pos += 5;
        }
        output[pos..pos + 4].copy_from_slice(&adler.to_be_bytes());
        pos += 4;
        debug_assert_eq!(pos, total);
        Ok(pos)
    }

    /// Serialize the current best checkpoint as a standalone zlib stream into
    /// `output`.
    ///
    /// Writes exactly [`zlib_bytes`](Self::zlib_bytes) bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionError::InsufficientSpace`] if
    /// `output.len() < self.zlib_bytes()`.
    pub fn write_zlib_to(&self, output: &mut [u8]) -> Result<usize, CompressionError> {
        if output.len() < self.zlib_bytes() {
            return Err(CompressionError::InsufficientSpace);
        }
        let adler = adler32(1, self.raw_input);
        self.write_zlib_with_adler32(output, adler)
    }

    /// Serialize the current best checkpoint as a standalone gzip stream into
    /// `output`.
    ///
    /// Writes exactly [`gzip_bytes`](Self::gzip_bytes) bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionError::InsufficientSpace`] if
    /// `output.len() < self.gzip_bytes()`.
    pub fn write_gzip_to(&self, output: &mut [u8]) -> Result<usize, CompressionError> {
        let total = self.gzip_bytes();
        if output.len() < total {
            return Err(CompressionError::InsufficientSpace);
        }
        output[..10].copy_from_slice(&super::gzip_header(self.level));
        let n = self.write_deflate_to(&mut output[10..])?;
        let mut pos = 10 + n;
        if !self.is_last_segment {
            output[pos..pos + 5].copy_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
            pos += 5;
        }
        let crc = crc32(0, self.raw_input);
        output[pos..pos + 4].copy_from_slice(&crc.to_le_bytes());
        output[pos + 4..pos + 8].copy_from_slice(&(self.raw_input.len() as u32).to_le_bytes());
        pos += 8;
        debug_assert_eq!(pos, total);
        Ok(pos)
    }
}

/// Write either the final partial byte (`is_last_segment`) or the non-final
/// sync-flush marker (`!is_last_segment`) onto `os`.
pub(crate) fn finish_segment_trailer(
    os: &mut OutputBitstream<'_>,
    is_last_segment: bool,
) -> Result<(), CompressionError> {
    if os.overflow {
        return Err(CompressionError::InsufficientSpace);
    }
    if !is_last_segment {
        os.add_bits(0, 3); // BFINAL=0 + BTYPE=00
        os.flush_bits();
        if os.bitcount > 0 {
            os.write_byte(os.bitbuf as u8);
            os.bitbuf = 0;
            os.bitcount = 0;
        }
        os.write_le16(0x0000);
        os.write_le16(0xFFFF);
    } else if os.bitcount > 0 {
        os.write_byte(os.bitbuf as u8);
        os.bitbuf = 0;
        os.bitcount = 0;
    }
    if os.overflow {
        return Err(CompressionError::InsufficientSpace);
    }
    Ok(())
}

/// Type-erased per-call checkpoint delivery session.
pub(crate) struct CheckpointSession<'cb> {
    cb: &'cb mut dyn FnMut(&Checkpoint<'_>) -> CheckpointAction,
    pub(crate) level: CompressionLevel,
    pub(crate) raw_input: &'cb [u8],
    pub(crate) is_last_segment: bool,
    pub(crate) pass: u32,
    pub(crate) stagnant_passes: u32,
    pub(crate) best_bits: u64,
    pub(crate) blocks_done_final: usize,
    pub(crate) finished_early: bool,
}

impl<'cb> CheckpointSession<'cb> {
    pub(crate) fn new(
        cb: &'cb mut dyn FnMut(&Checkpoint<'_>) -> CheckpointAction,
        level: CompressionLevel,
        raw_input: &'cb [u8],
        is_last_segment: bool,
    ) -> Self {
        Self {
            cb,
            level,
            raw_input,
            is_last_segment,
            pass: 0,
            stagnant_passes: 0,
            best_bits: u64::MAX,
            blocks_done_final: 1,
            finished_early: false,
        }
    }

    /// Update best/stagnation counters and deliver a checkpoint to the caller.
    ///
    /// Returns `Ok(true)` if the caller requested [`CheckpointAction::Finish`],
    /// `Ok(false)` for [`CheckpointAction::Continue`], or
    /// `Err(CompressionError::Stopped(StopReason::Cancelled))` for
    /// [`CheckpointAction::Cancel`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn deliver(
        &mut self,
        kind: CheckpointKind<'_>,
        total_bits: u64,
        exact_bits: Option<u64>,
        deflate_bytes: usize,
        increment_pass: bool,
        blocks_done: usize,
        blocks_total: usize,
    ) -> Result<bool, CompressionError> {
        if increment_pass {
            self.pass = self.pass.saturating_add(1);
        }
        if total_bits < self.best_bits {
            self.best_bits = total_bits;
            self.stagnant_passes = 0;
        } else {
            self.stagnant_passes = self.stagnant_passes.saturating_add(1);
        }

        let ckpt = Checkpoint {
            kind,
            level: self.level,
            raw_input: self.raw_input,
            is_last_segment: self.is_last_segment,
            exact_bits,
            deflate_bytes,
            pass: self.pass,
            stagnant_passes: self.stagnant_passes,
            blocks_done,
            blocks_total,
        };
        match (self.cb)(&ckpt) {
            CheckpointAction::Continue => Ok(false),
            CheckpointAction::Finish => {
                self.finished_early = true;
                Ok(true)
            }
            CheckpointAction::Cancel => {
                Err(CompressionError::Stopped(enough::StopReason::Cancelled))
            }
        }
    }

    /// Deliver the already-encoded final DEFLATE buffer unless the caller
    /// already terminated refinement early with [`CheckpointAction::Finish`].
    pub(crate) fn deliver_finalized(
        &mut self,
        deflate_slice: &[u8],
        final_bits: u64,
    ) -> Result<(), CompressionError> {
        if self.finished_early {
            return Ok(());
        }
        let blocks = self.blocks_done_final.max(1);
        let _ = self.deliver(
            CheckpointKind::Finalized {
                deflate_bytes: deflate_slice,
            },
            final_bits,
            Some(final_bits),
            deflate_slice.len(),
            true,
            blocks,
            blocks,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Checkpoint, CheckpointAction};
    use core::fmt::Debug;
    use core::panic::{RefUnwindSafe, UnwindSafe};

    fn assert_auto_traits<T: Send + Sync + Unpin + UnwindSafe + RefUnwindSafe + Debug>() {}

    #[test]
    fn checkpoint_types_implement_all_auto_traits() {
        assert_auto_traits::<CheckpointAction>();
        assert_auto_traits::<Checkpoint<'static>>();
    }
}
