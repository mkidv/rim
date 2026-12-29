// SPDX-License-Identifier: MIT

//! Sector-aligned block I/O adapter for raw physical devices (`FILE_FLAG_NO_BUFFERING`, `O_DIRECT`, etc.).
//!
//! Translates arbitrary byte-offset `read_at` / `write_at` calls into strictly `sector_size`-aligned
//! I/O operations on the underlying `RimIO` using a heap-allocated aligned bounce buffer, performing
//! read-modify-write automatically only for unaligned head/tail sectors.

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use core::ptr::NonNull;

use crate::{RimIO, RimIOError, RimIOResult, RimRead, RimWrite, checked_add_offset};

/// Default bounce-buffer chunk size (64 KiB, multiple of both 512 B and 4096 B).
const DEFAULT_BOUNCE_BYTES: usize = 64 * 1024;

/// Heap buffer whose base pointer is guaranteed to be aligned to `align` (a power of two).
struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: `AlignedBuf` uniquely owns its heap allocation just like `Vec<u8>`.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    fn new(len: usize, align: usize) -> RimIOResult<Self> {
        if len == 0 || !align.is_power_of_two() || !len.is_multiple_of(align) {
            return Err(RimIOError::Invalid(
                "AlignedBuf: invalid length or alignment",
            ));
        }
        let layout = Layout::from_size_align(len, align)
            .map_err(|_| RimIOError::Invalid("AlignedBuf: layout error"))?;
        // SAFETY: `layout.size() > 0` and `align` is a power of two.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or(RimIOError::Other("AlignedBuf: allocation failed"))?;
        Ok(Self { ptr, layout })
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.layout.size()` initialized bytes.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is uniquely owned and valid for `self.layout.size()` bytes.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }

    #[inline]
    fn len(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `self.layout` via `alloc_zeroed`.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// Wraps any sector-aligned `RimIO` backend so arbitrary unaligned byte reads and writes
/// are transparently translated into `sector_size`-aligned, buffer-aligned block transfers.
pub struct AlignedBlockRimIO<IO> {
    inner: IO,
    sector_size: usize,
    total_bytes: u64,
    partition_offset: u64,
    bounce: AlignedBuf,
}

impl<IO: RimIO> AlignedBlockRimIO<IO> {
    /// Creates a new `AlignedBlockRimIO` with `sector_size` (must be a power of two >= 512)
    /// and known `total_bytes` capacity (must be a multiple of `sector_size`).
    pub fn new(inner: IO, sector_size: usize, total_bytes: u64) -> RimIOResult<Self> {
        if sector_size < 512 || !sector_size.is_power_of_two() {
            return Err(RimIOError::Invalid(
                "AlignedBlockRimIO: sector_size must be a power of two >= 512",
            ));
        }
        let bounce_len = DEFAULT_BOUNCE_BYTES.max(sector_size);
        let bounce = AlignedBuf::new(bounce_len, sector_size)?;
        Ok(Self {
            inner,
            sector_size,
            total_bytes,
            partition_offset: 0,
            bounce,
        })
    }

    #[inline]
    pub fn sector_size(&self) -> usize {
        self.sector_size
    }

    #[inline]
    pub fn inner(&self) -> &IO {
        &self.inner
    }

    #[inline]
    pub fn inner_mut(&mut self) -> &mut IO {
        &mut self.inner
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.inner
    }

    fn abs_range(&self, offset: u64, len: usize) -> RimIOResult<(u64, u64)> {
        let start = checked_add_offset(self.partition_offset, offset)?;
        let end = checked_add_offset(start, len as u64)?;
        if end > self.total_bytes {
            return Err(RimIOError::OutOfBounds);
        }
        Ok((start, end))
    }
}

impl<IO: RimIO> RimRead for AlignedBlockRimIO<IO> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        if buf.is_empty() {
            return Ok(());
        }
        let (abs_start, abs_end) = self.abs_range(offset, buf.len())?;
        let ss = self.sector_size as u64;
        let aligned_start = (abs_start / ss) * ss;
        let aligned_end = abs_end.div_ceil(ss) * ss;

        let mut cur_aligned = aligned_start;
        let mut out_pos = 0usize;

        while cur_aligned < aligned_end {
            let max_chunk = self.bounce.len() as u64;
            let chunk_bytes = (aligned_end - cur_aligned).min(max_chunk) as usize;
            let bounce_slice = &mut self.bounce.as_mut_slice()[..chunk_bytes];
            self.inner.read_at(cur_aligned, bounce_slice)?;

            let chunk_end = cur_aligned + chunk_bytes as u64;
            let copy_start = abs_start.max(cur_aligned);
            let copy_end = abs_end.min(chunk_end);
            if copy_end > copy_start {
                let src_off = (copy_start - cur_aligned) as usize;
                let copy_len = (copy_end - copy_start) as usize;
                buf[out_pos..out_pos + copy_len]
                    .copy_from_slice(&self.bounce.as_slice()[src_off..src_off + copy_len]);
                out_pos += copy_len;
            }

            cur_aligned = chunk_end;
        }

        Ok(())
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.total_bytes.saturating_sub(self.partition_offset))
    }
}

impl<IO: RimIO> RimWrite for AlignedBlockRimIO<IO> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        if data.is_empty() {
            return Ok(());
        }
        let (abs_start, abs_end) = self.abs_range(offset, data.len())?;
        let ss = self.sector_size as u64;
        let aligned_start = (abs_start / ss) * ss;
        let aligned_end = abs_end.div_ceil(ss) * ss;

        let mut cur_aligned = aligned_start;
        let mut in_pos = 0usize;

        while cur_aligned < aligned_end {
            let max_chunk = self.bounce.len() as u64;
            let chunk_bytes = (aligned_end - cur_aligned).min(max_chunk) as usize;
            let chunk_end = cur_aligned + chunk_bytes as u64;

            let partial_head = cur_aligned < abs_start;
            let partial_tail = chunk_end > abs_end;

            if partial_head || partial_tail {
                // Only read-modify-write the partial boundary sectors, not the whole chunk.
                if partial_head && partial_tail && chunk_bytes == self.sector_size {
                    let bounce_slice = &mut self.bounce.as_mut_slice()[..self.sector_size];
                    self.inner.read_at(cur_aligned, bounce_slice)?;
                } else {
                    if partial_head {
                        let head_slice = &mut self.bounce.as_mut_slice()[..self.sector_size];
                        self.inner.read_at(cur_aligned, head_slice)?;
                    }
                    if partial_tail {
                        let tail_off = chunk_bytes - self.sector_size;
                        let tail_slice = &mut self.bounce.as_mut_slice()[tail_off..chunk_bytes];
                        self.inner
                            .read_at(cur_aligned + tail_off as u64, tail_slice)?;
                    }
                }
            }

            let copy_start = abs_start.max(cur_aligned);
            let copy_end = abs_end.min(chunk_end);
            if copy_end > copy_start {
                let dst_off = (copy_start - cur_aligned) as usize;
                let copy_len = (copy_end - copy_start) as usize;
                self.bounce.as_mut_slice()[dst_off..dst_off + copy_len]
                    .copy_from_slice(&data[in_pos..in_pos + copy_len]);
                in_pos += copy_len;
            }

            let write_slice = &self.bounce.as_slice()[..chunk_bytes];
            self.inner.write_at(cur_aligned, write_slice)?;

            cur_aligned = chunk_end;
        }

        Ok(())
    }

    fn flush(&mut self) -> RimIOResult {
        self.inner.flush()
    }
}

impl<IO: RimIO> RimIO for AlignedBlockRimIO<IO> {
    fn set_offset(&mut self, partition_offset: u64) -> u64 {
        let prev = self.partition_offset;
        self.partition_offset = partition_offset;
        prev
    }

    fn partition_offset(&self) -> u64 {
        self.partition_offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// Mock backend that fails immediately if ANY read/write offset, length, or buffer pointer
    /// is not strictly aligned to `sector_size`.
    struct StrictAlignedMock {
        data: Vec<u8>,
        sector_size: usize,
    }

    impl StrictAlignedMock {
        fn new(size: usize, sector_size: usize) -> Self {
            Self {
                data: vec![0xAA; size],
                sector_size,
            }
        }

        fn check_alignment(&self, offset: u64, ptr: *const u8, len: usize) -> RimIOResult {
            if !offset.is_multiple_of(self.sector_size as u64)
                || !len.is_multiple_of(self.sector_size)
                || !(ptr as usize).is_multiple_of(self.sector_size)
            {
                return Err(RimIOError::Invalid("unaligned I/O rejected"));
            }
            if offset as usize + len > self.data.len() {
                return Err(RimIOError::OutOfBounds);
            }
            Ok(())
        }
    }

    impl RimRead for StrictAlignedMock {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
            self.check_alignment(offset, buf.as_ptr(), buf.len())?;
            buf.copy_from_slice(&self.data[offset as usize..offset as usize + buf.len()]);
            Ok(())
        }

        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(self.data.len() as u64)
        }
    }

    impl RimWrite for StrictAlignedMock {
        fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
            self.check_alignment(offset, data.as_ptr(), data.len())?;
            self.data[offset as usize..offset as usize + data.len()].copy_from_slice(data);
            Ok(())
        }

        fn flush(&mut self) -> RimIOResult {
            Ok(())
        }
    }

    impl RimIO for StrictAlignedMock {
        fn set_offset(&mut self, _partition_offset: u64) -> u64 {
            0
        }

        fn partition_offset(&self) -> u64 {
            0
        }
    }

    #[test]
    fn aligned_block_handles_unaligned_512_and_4096_io() {
        for ss in [512usize, 4096usize] {
            let total = 256 * 1024;
            let mock = StrictAlignedMock::new(total, ss);
            let mut io = AlignedBlockRimIO::new(mock, ss, total as u64).unwrap();

            // Unaligned single-sector write
            let msg = b"Hello Reboot Aligned!";
            io.write_at(13, msg).unwrap();
            let mut out = vec![0u8; msg.len()];
            io.read_at(13, &mut out).unwrap();
            assert_eq!(&out, msg);
            // Surrounding untouched bytes stay 0xAA
            let mut around = [0u8; 4];
            io.read_at(0, &mut around).unwrap();
            assert_eq!(around, [0xAA; 4]);

            // Multi-chunk unaligned write crossing 64 KiB bounce boundary
            let big: Vec<u8> = (0..(90 * 1024)).map(|i| (i % 251) as u8).collect();
            io.write_at(ss as u64 + 77, &big).unwrap();
            let mut big_out = vec![0u8; big.len()];
            io.read_at(ss as u64 + 77, &mut big_out).unwrap();
            assert_eq!(big_out, big);

            // Partition offset support
            io.set_offset(4096);
            io.write_at(5, b"PART").unwrap();
            let mut part_out = [0u8; 4];
            io.read_at(5, &mut part_out).unwrap();
            assert_eq!(&part_out, b"PART");
            assert_eq!(io.total_size().unwrap(), (total - 4096) as u64);
        }
    }
}
