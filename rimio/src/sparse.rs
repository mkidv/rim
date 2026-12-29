// SPDX-License-Identifier: MIT

//! Sparse in-memory overlay and copy-on-write storage implementation.

#[cfg(feature = "alloc")]
use alloc::{boxed::Box, collections::BTreeMap};
#[cfg(feature = "alloc")]
use core::borrow::{Borrow, BorrowMut};

#[cfg(feature = "alloc")]
use crate::{RimIO, RimIOError, RimIOResult, RimIOSetLen, RimRead, RimWrite};

/// Default allocation granularity for [`SparseRimIO`].
#[cfg(feature = "alloc")]
pub const DEFAULT_SPARSE_PAGE_SIZE: usize = 4096;

pub type SparseRimIO = SparseRimIOImpl<DEFAULT_SPARSE_PAGE_SIZE>;

pub type PagedSparseRimIO<const PAGE_SIZE: usize> = SparseRimIOImpl<PAGE_SIZE>;

pub type OverlayRimIO<R> = OverlayRimIOImpl<R, DEFAULT_SPARSE_PAGE_SIZE>;

pub type PagedOverlayRimIO<R, const PAGE_SIZE: usize> = OverlayRimIOImpl<R, PAGE_SIZE>;

#[cfg(feature = "alloc")]
pub type BorrowedOverlayRimIO<'p, R, const PAGE_SIZE: usize = DEFAULT_SPARSE_PAGE_SIZE> =
    OverlayRimIOImpl<R, PAGE_SIZE, &'p mut BTreeMap<u64, Box<[u8]>>>;

/// Sparse in-memory implementation of [`RimIO`].
///
/// Represents a potentially very large logical storage while allocating
/// memory only for pages containing non-zero data.
///
/// Unallocated regions read back as zeroes.
///
/// This is useful for:
/// - large virtual disks,
/// - image-generation dry runs,
/// - filesystem/GPT geometry tests,
/// - fuzzing large address spaces.
///
/// `PAGE_SIZE` controls the allocation granularity. 4 KiB is a sensible
/// default for disk-image workloads.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
pub struct SparseRimIOImpl<const PAGE_SIZE: usize = DEFAULT_SPARSE_PAGE_SIZE> {
    pages: BTreeMap<u64, Box<[u8]>>,
    partition_offset: u64,
    logical_len: u64,
}

#[cfg(feature = "alloc")]
impl<const PAGE_SIZE: usize> SparseRimIOImpl<PAGE_SIZE> {
    /// Create an empty sparse storage with the given logical size.
    ///
    /// No backing pages are allocated by this operation.
    pub fn new(logical_len: u64) -> Self {
        assert!(PAGE_SIZE > 0, "SparseRimIO page size must be non-zero");

        Self {
            pages: BTreeMap::new(),
            partition_offset: 0,
            logical_len,
        }
    }

    /// Create sparse storage with an initial partition offset.
    pub fn new_with_offset(logical_len: u64, partition_offset: u64) -> Self {
        assert!(PAGE_SIZE > 0, "SparseRimIO page size must be non-zero");

        Self {
            pages: BTreeMap::new(),
            partition_offset,
            logical_len,
        }
    }

    /// Absolute logical length of the backing storage.
    #[inline]
    pub const fn logical_len(&self) -> u64 {
        self.logical_len
    }

    /// Number of currently allocated sparse pages.
    #[inline]
    pub fn allocated_pages(&self) -> usize {
        self.pages.len()
    }

    /// Approximate payload bytes currently resident in sparse pages.
    ///
    /// This does not include `BTreeMap` / allocation metadata overhead.
    #[inline]
    pub fn allocated_bytes(&self) -> u64 {
        (self.pages.len() as u64).saturating_mul(PAGE_SIZE as u64)
    }

    /// Drop all allocated pages while preserving the logical size.
    ///
    /// The whole storage subsequently reads as zeroes.
    #[inline]
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    #[inline]
    fn absolute_offset(&self, offset: u64) -> RimIOResult<u64> {
        self.partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)
    }

    #[inline]
    fn check_bounds(&self, absolute_offset: u64, len: usize) -> RimIOResult {
        let len = u64::try_from(len).map_err(|_| RimIOError::OutOfBounds)?;

        let end = absolute_offset
            .checked_add(len)
            .ok_or(RimIOError::OutOfBounds)?;

        if end > self.logical_len {
            return Err(RimIOError::OutOfBounds);
        }

        Ok(())
    }

    #[inline]
    fn page_size_u64() -> u64 {
        PAGE_SIZE as u64
    }

    #[inline]
    fn new_page() -> Box<[u8]> {
        alloc::vec![0u8; PAGE_SIZE].into_boxed_slice()
    }
}

#[cfg(feature = "alloc")]
impl<const PAGE_SIZE: usize> RimRead for SparseRimIOImpl<PAGE_SIZE> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        let absolute_offset = self.absolute_offset(offset)?;
        self.check_bounds(absolute_offset, buf.len())?;

        // Sparse holes read as zero.
        buf.fill(0);

        let page_size = Self::page_size_u64();
        let mut dst_pos = 0usize;

        while dst_pos < buf.len() {
            let absolute = absolute_offset + dst_pos as u64;
            let page_index = absolute / page_size;
            let page_offset = (absolute % page_size) as usize;

            let chunk_len = (PAGE_SIZE - page_offset).min(buf.len() - dst_pos);

            if let Some(page) = self.pages.get(&page_index) {
                buf[dst_pos..dst_pos + chunk_len]
                    .copy_from_slice(&page[page_offset..page_offset + chunk_len]);
            }

            dst_pos += chunk_len;
        }

        Ok(())
    }

    #[inline]
    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.logical_len.saturating_sub(self.partition_offset))
    }
}

#[cfg(feature = "alloc")]
impl<const PAGE_SIZE: usize> RimWrite for SparseRimIOImpl<PAGE_SIZE> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        let absolute_offset = self.absolute_offset(offset)?;
        self.check_bounds(absolute_offset, data.len())?;

        let page_size = Self::page_size_u64();
        let mut src_pos = 0usize;

        while src_pos < data.len() {
            let absolute = absolute_offset + src_pos as u64;
            let page_index = absolute / page_size;
            let page_offset = (absolute % page_size) as usize;

            let chunk_len = (PAGE_SIZE - page_offset).min(data.len() - src_pos);
            let chunk = &data[src_pos..src_pos + chunk_len];

            let is_zero = chunk.iter().all(|&byte| byte == 0);

            if is_zero {
                // A full zero page simply becomes a hole.
                if page_offset == 0 && chunk_len == PAGE_SIZE {
                    self.pages.remove(&page_index);
                } else {
                    let remove_page = if let Some(page) = self.pages.get_mut(&page_index) {
                        page[page_offset..page_offset + chunk_len].fill(0);
                        page.iter().all(|&byte| byte == 0)
                    } else {
                        false
                    };

                    if remove_page {
                        self.pages.remove(&page_index);
                    }
                }
            } else {
                let page = self.pages.entry(page_index).or_insert_with(Self::new_page);

                page[page_offset..page_offset + chunk_len].copy_from_slice(chunk);
            }

            src_pos += chunk_len;
        }

        Ok(())
    }

    fn zero_at(&mut self, offset: u64, len: u64) -> RimIOResult {
        if len == 0 {
            return Ok(());
        }

        let start = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;

        let end = start.checked_add(len).ok_or(RimIOError::OutOfBounds)?;

        if end > self.logical_len {
            return Err(RimIOError::OutOfBounds);
        }

        let page_size = PAGE_SIZE as u64;
        let first_page = start / page_size;
        let last_page = (end - 1) / page_size;

        // Avoid mutating BTreeMap while iterating its range.
        let affected: alloc::vec::Vec<u64> = self
            .pages
            .range(first_page..=last_page)
            .map(|(&index, _)| index)
            .collect();

        for page_index in affected {
            let page_start = page_index * page_size;
            let page_end = page_start + page_size;

            let zero_start = start.max(page_start);
            let zero_end = end.min(page_end);

            let local_start = (zero_start - page_start) as usize;
            let local_end = (zero_end - page_start) as usize;

            if local_start == 0 && local_end == PAGE_SIZE {
                self.pages.remove(&page_index);
                continue;
            }

            let remove = if let Some(page) = self.pages.get_mut(&page_index) {
                page[local_start..local_end].fill(0);
                page.iter().all(|&byte| byte == 0)
            } else {
                false
            };

            if remove {
                self.pages.remove(&page_index);
            }
        }

        Ok(())
    }

    #[inline]
    fn flush(&mut self) -> RimIOResult {
        Ok(())
    }
}

#[cfg(feature = "alloc")]
impl<const PAGE_SIZE: usize> RimIO for SparseRimIOImpl<PAGE_SIZE> {
    #[inline]
    fn set_offset(&mut self, partition_offset: u64) -> u64 {
        self.partition_offset = partition_offset;
        partition_offset
    }

    #[inline]
    fn partition_offset(&self) -> u64 {
        self.partition_offset
    }
}

#[cfg(feature = "alloc")]
impl<const PAGE_SIZE: usize> RimIOSetLen for SparseRimIOImpl<PAGE_SIZE> {
    fn set_len(&mut self, new_len: u64) -> RimIOResult {
        let new_absolute_len = self
            .partition_offset
            .checked_add(new_len)
            .ok_or(RimIOError::OutOfBounds)?;

        if new_absolute_len < self.logical_len {
            let page_size = Self::page_size_u64();

            let boundary_page = new_absolute_len / page_size;
            let boundary_offset = (new_absolute_len % page_size) as usize;

            // Everything strictly after the final partially retained page
            // can be discarded in one operation.
            let first_dead_page = if boundary_offset == 0 {
                boundary_page
            } else {
                boundary_page + 1
            };

            drop(self.pages.split_off(&first_dead_page));

            // If the new end sits inside a page, bytes beyond the logical
            // end must become zero. Otherwise shrinking and then extending
            // would resurrect old data.
            if boundary_offset != 0 {
                let remove_page = if let Some(page) = self.pages.get_mut(&boundary_page) {
                    page[boundary_offset..].fill(0);
                    page.iter().all(|&byte| byte == 0)
                } else {
                    false
                };

                if remove_page {
                    self.pages.remove(&boundary_page);
                }
            }
        }

        // Extending is free: new space is implicitly sparse/zero-filled.
        self.logical_len = new_absolute_len;

        Ok(())
    }
}

/// Sparse in-memory Copy-On-Write overlay implementation of [`RimIO`].
///
/// Wraps an underlying read-only [`RimRead`] storage and routes all modifications
/// to in-memory sparse pages. Unmodified regions transparently read through to
/// the underlying base storage.
///
/// This is useful for:
/// - dry-run filesystem mutations without modifying the on-disk image,
/// - non-destructive inspection and repairs,
/// - disposable working sessions on read-only block devices.
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct OverlayRimIOImpl<
    R,
    const PAGE_SIZE: usize = DEFAULT_SPARSE_PAGE_SIZE,
    P = BTreeMap<u64, Box<[u8]>>,
> {
    base: R,
    pages: P,
    partition_offset: u64,
    logical_len: u64,
    max_bytes: Option<u64>,
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize> OverlayRimIOImpl<R, PAGE_SIZE> {
    /// Creates a new overlay wrapping `base` with the specified logical length.
    pub fn new(base: R, logical_len: u64) -> Self {
        assert!(PAGE_SIZE > 0, "OverlayRimIO page size must be non-zero");

        Self {
            base,
            pages: BTreeMap::new(),
            partition_offset: 0,
            logical_len,
            max_bytes: None,
        }
    }

    /// Creates a new overlay wrapping `base` with an initial partition offset.
    pub fn new_with_offset(base: R, logical_len: u64, partition_offset: u64) -> Self {
        assert!(PAGE_SIZE > 0, "OverlayRimIO page size must be non-zero");

        Self {
            base,
            pages: BTreeMap::new(),
            partition_offset,
            logical_len,
            max_bytes: None,
        }
    }
}

#[cfg(feature = "alloc")]
impl<'p, R: RimRead, const PAGE_SIZE: usize>
    OverlayRimIOImpl<R, PAGE_SIZE, &'p mut BTreeMap<u64, Box<[u8]>>>
{
    /// Creates an overlay backed by an externally owned page table, allowing dirty pages
    /// to persist across multiple views or sessions.
    pub fn new_borrowed(
        base: R,
        logical_len: u64,
        pages: &'p mut BTreeMap<u64, Box<[u8]>>,
    ) -> Self {
        assert!(PAGE_SIZE > 0, "OverlayRimIO page size must be non-zero");

        Self {
            base,
            pages,
            partition_offset: 0,
            logical_len,
            max_bytes: None,
        }
    }
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize, P> OverlayRimIOImpl<R, PAGE_SIZE, P>
where
    P: Borrow<BTreeMap<u64, Box<[u8]>>> + BorrowMut<BTreeMap<u64, Box<[u8]>>>,
{
    /// Configures an optional upper bound in bytes for dirty overlay pages.
    #[inline]
    pub fn with_max_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Returns the configured memory limit for dirty overlay pages, if any.
    #[inline]
    pub const fn max_bytes(&self) -> Option<u64> {
        self.max_bytes
    }

    /// Absolute logical length of the overlay storage.
    #[inline]
    pub const fn logical_len(&self) -> u64 {
        self.logical_len
    }

    /// Number of modified sparse pages allocated in memory.
    #[inline]
    pub fn allocated_pages(&self) -> usize {
        self.pages.borrow().len()
    }

    /// Approximate payload bytes allocated in memory.
    #[inline]
    pub fn allocated_bytes(&self) -> u64 {
        (self.pages.borrow().len() as u64).saturating_mul(PAGE_SIZE as u64)
    }

    /// Reference to the underlying base storage.
    #[inline]
    pub fn base(&self) -> &R {
        &self.base
    }

    /// Mutable reference to the underlying base storage.
    #[inline]
    pub fn base_mut(&mut self) -> &mut R {
        &mut self.base
    }

    /// Drops the overlay and returns the underlying base storage.
    #[inline]
    pub fn into_base(self) -> R {
        self.base
    }

    /// Discards all in-memory modifications, reverting the overlay to match `base`.
    #[inline]
    pub fn clear(&mut self) {
        self.pages.borrow_mut().clear();
    }

    #[inline]
    fn check_page_budget(&self) -> RimIOResult {
        if let Some(limit) = self.max_bytes {
            let next_bytes = ((self.pages.borrow().len() as u64).saturating_add(1))
                .saturating_mul(PAGE_SIZE as u64);
            if next_bytes > limit {
                return Err(RimIOError::Other("Overlay memory limit exceeded"));
            }
        }
        Ok(())
    }

    #[inline]
    fn absolute_offset(&self, offset: u64) -> RimIOResult<u64> {
        self.partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)
    }

    #[inline]
    fn check_bounds(&self, absolute_offset: u64, len: usize) -> RimIOResult {
        let len = u64::try_from(len).map_err(|_| RimIOError::OutOfBounds)?;

        let end = absolute_offset
            .checked_add(len)
            .ok_or(RimIOError::OutOfBounds)?;

        if end > self.logical_len {
            return Err(RimIOError::OutOfBounds);
        }

        Ok(())
    }

    #[inline]
    fn page_size_u64() -> u64 {
        PAGE_SIZE as u64
    }

    #[inline]
    fn new_page() -> Box<[u8]> {
        alloc::vec![0u8; PAGE_SIZE].into_boxed_slice()
    }

    fn load_base_page(&mut self, base_offset: u64, valid_len: usize) -> RimIOResult<Box<[u8]>>
    where
        R: RimRead,
    {
        let mut page = Self::new_page();
        if valid_len > 0 {
            self.base.read_at(base_offset, &mut page[..valid_len])?;
        }
        Ok(page)
    }
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize, P> RimRead for OverlayRimIOImpl<R, PAGE_SIZE, P>
where
    P: Borrow<BTreeMap<u64, Box<[u8]>>> + BorrowMut<BTreeMap<u64, Box<[u8]>>>,
{
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        let absolute_offset = self.absolute_offset(offset)?;
        self.check_bounds(absolute_offset, buf.len())?;

        let page_size = Self::page_size_u64();
        let mut dst_pos = 0usize;

        while dst_pos < buf.len() {
            let absolute = absolute_offset + dst_pos as u64;
            let page_index = absolute / page_size;
            let page_offset = (absolute % page_size) as usize;

            let chunk_len = (PAGE_SIZE - page_offset).min(buf.len() - dst_pos);

            if let Some(page) = self.pages.borrow().get(&page_index) {
                buf[dst_pos..dst_pos + chunk_len]
                    .copy_from_slice(&page[page_offset..page_offset + chunk_len]);
            } else {
                self.base
                    .read_at(absolute, &mut buf[dst_pos..dst_pos + chunk_len])?;
            }

            dst_pos += chunk_len;
        }

        Ok(())
    }

    #[inline]
    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.logical_len.saturating_sub(self.partition_offset))
    }
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize, P> RimWrite for OverlayRimIOImpl<R, PAGE_SIZE, P>
where
    P: Borrow<BTreeMap<u64, Box<[u8]>>> + BorrowMut<BTreeMap<u64, Box<[u8]>>>,
{
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        let absolute_offset = self.absolute_offset(offset)?;
        self.check_bounds(absolute_offset, data.len())?;

        let page_size = Self::page_size_u64();
        let mut src_pos = 0usize;

        while src_pos < data.len() {
            let absolute = absolute_offset + src_pos as u64;
            let page_index = absolute / page_size;
            let page_offset = (absolute % page_size) as usize;

            let chunk_len = (PAGE_SIZE - page_offset).min(data.len() - src_pos);

            if !self.pages.borrow().contains_key(&page_index) {
                self.check_page_budget()?;
                let base_offset = page_index
                    .checked_mul(page_size)
                    .ok_or(RimIOError::OutOfBounds)?;
                let valid_len =
                    self.logical_len.saturating_sub(base_offset).min(page_size) as usize;
                let new_page = if chunk_len < valid_len {
                    self.load_base_page(base_offset, valid_len)?
                } else {
                    Self::new_page()
                };
                self.pages.borrow_mut().insert(page_index, new_page);
            }

            let page = self.pages.borrow_mut().get_mut(&page_index).unwrap();
            page[page_offset..page_offset + chunk_len]
                .copy_from_slice(&data[src_pos..src_pos + chunk_len]);

            src_pos += chunk_len;
        }

        Ok(())
    }

    fn zero_at(&mut self, offset: u64, len: u64) -> RimIOResult {
        if len == 0 {
            return Ok(());
        }

        let start = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;

        let end = start.checked_add(len).ok_or(RimIOError::OutOfBounds)?;

        if end > self.logical_len {
            return Err(RimIOError::OutOfBounds);
        }

        let page_size = PAGE_SIZE as u64;
        let first_page = start / page_size;
        let last_page = (end - 1) / page_size;

        for page_index in first_page..=last_page {
            let page_start = page_index * page_size;
            let page_end = page_start + page_size;

            let zero_start = start.max(page_start);
            let zero_end = end.min(page_end);

            let local_start = (zero_start - page_start) as usize;
            let local_end = (zero_end - page_start) as usize;

            if !self.pages.borrow().contains_key(&page_index) {
                self.check_page_budget()?;
                let valid_len = self.logical_len.saturating_sub(page_start).min(page_size) as usize;
                let new_page = if local_start > 0 || local_end < valid_len {
                    self.load_base_page(page_start, valid_len)?
                } else {
                    Self::new_page()
                };
                self.pages.borrow_mut().insert(page_index, new_page);
            }

            let page = self.pages.borrow_mut().get_mut(&page_index).unwrap();
            page[local_start..local_end].fill(0);
        }

        Ok(())
    }

    #[inline]
    fn flush(&mut self) -> RimIOResult {
        Ok(())
    }
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize, P> RimIO for OverlayRimIOImpl<R, PAGE_SIZE, P>
where
    P: Borrow<BTreeMap<u64, Box<[u8]>>> + BorrowMut<BTreeMap<u64, Box<[u8]>>>,
{
    #[inline]
    fn set_offset(&mut self, partition_offset: u64) -> u64 {
        self.partition_offset = partition_offset;
        partition_offset
    }

    #[inline]
    fn partition_offset(&self) -> u64 {
        self.partition_offset
    }
}

#[cfg(feature = "alloc")]
impl<R: RimRead, const PAGE_SIZE: usize, P> RimIOSetLen for OverlayRimIOImpl<R, PAGE_SIZE, P>
where
    P: Borrow<BTreeMap<u64, Box<[u8]>>> + BorrowMut<BTreeMap<u64, Box<[u8]>>>,
{
    fn set_len(&mut self, new_len: u64) -> RimIOResult {
        let new_absolute_len = self
            .partition_offset
            .checked_add(new_len)
            .ok_or(RimIOError::OutOfBounds)?;

        let page_size = Self::page_size_u64();
        let first_removed_page = new_absolute_len.div_ceil(page_size);
        self.pages.borrow_mut().split_off(&first_removed_page);

        self.logical_len = new_absolute_len;
        Ok(())
    }
}

#[test]
fn test_sparse_rimio_large_logical_disk() {
    const TIB: u64 = 1024 * 1024 * 1024 * 1024;

    let mut io = SparseRimIOImpl::<4096>::new(TIB);

    assert_eq!(io.total_size().unwrap(), TIB);
    assert_eq!(io.allocated_pages(), 0);

    let data = [0xAB; 512];
    io.write_at(TIB - 512, &data).unwrap();

    assert_eq!(io.allocated_pages(), 1);

    let mut out = [0u8; 512];
    io.read_at(TIB - 512, &mut out).unwrap();

    assert_eq!(out, data);
}

#[test]
fn test_sparse_rimio_holes_read_zero() {
    let mut io = SparseRimIOImpl::<4096>::new(1024 * 1024);

    io.write_at(128 * 1024, b"RIM").unwrap();

    let mut hole = [0xFF; 128];
    io.read_at(512 * 1024, &mut hole).unwrap();

    assert!(hole.iter().all(|&b| b == 0));
}

#[test]
fn test_sparse_rimio_cross_page_write() {
    let mut io = SparseRimIOImpl::<4096>::new(16 * 1024);

    let data = [0xCD; 32];
    io.write_at(4096 - 16, &data).unwrap();

    assert_eq!(io.allocated_pages(), 2);

    let mut out = [0u8; 32];
    io.read_at(4096 - 16, &mut out).unwrap();

    assert_eq!(out, data);
}

#[test]
fn test_sparse_rimio_zero_write_reclaims_page() {
    let mut io = SparseRimIOImpl::<4096>::new(8192);

    io.write_at(0, &[0xAA; 4096]).unwrap();
    assert_eq!(io.allocated_pages(), 1);

    io.write_at(0, &[0u8; 4096]).unwrap();
    assert_eq!(io.allocated_pages(), 0);
}

#[test]
fn test_sparse_rimio_shrink_does_not_resurrect_data() {
    let mut io = SparseRimIOImpl::<4096>::new(8192);

    io.write_at(5000, b"SECRET").unwrap();

    io.set_len(4096).unwrap();
    io.set_len(8192).unwrap();

    let mut out = [0xFF; 6];
    io.read_at(5000, &mut out).unwrap();

    assert_eq!(out, [0; 6]);
}

#[test]
fn test_overlay_rimio_reads_base_and_captures_writes() {
    let mut base_data = alloc::vec![0x11u8; 8192];
    let mut base_io = crate::MemRimIO::new(&mut base_data);

    let mut overlay = OverlayRimIOImpl::<_, 4096>::new(&mut base_io, 8192);

    // Initial state: reads base, 0 allocated pages
    assert_eq!(overlay.allocated_pages(), 0);
    assert_eq!(overlay.allocated_bytes(), 0);

    let mut buf = [0u8; 16];
    overlay.read_at(100, &mut buf).unwrap();
    assert_eq!(buf, [0x11; 16]);

    // Partial write to page 0
    overlay.write_at(100, &[0x99; 4]).unwrap();
    assert_eq!(overlay.allocated_pages(), 1);
    assert_eq!(overlay.allocated_bytes(), 4096);

    let mut modified = [0u8; 8];
    overlay.read_at(98, &mut modified).unwrap();
    assert_eq!(modified, [0x11, 0x11, 0x99, 0x99, 0x99, 0x99, 0x11, 0x11]);

    // Page 1 remains unmodified and unallocated
    let mut p1_buf = [0u8; 16];
    overlay.read_at(5000, &mut p1_buf).unwrap();
    assert_eq!(p1_buf, [0x11; 16]);
    assert_eq!(overlay.allocated_pages(), 1);

    assert!(base_data.iter().all(|&b| b == 0x11));
}

#[test]
fn test_overlay_rimio_partition_offset() {
    let mut base_data = alloc::vec![0xAAu8; 16384];
    let mut base_io = crate::MemRimIO::new(&mut base_data);

    let mut overlay = OverlayRimIOImpl::<_, 4096>::new(&mut base_io, 16384);
    overlay.set_offset(4096);
    assert_eq!(overlay.partition_offset(), 4096);

    overlay.write_at(0, &[0xBB; 8]).unwrap();

    let mut read_back = [0u8; 8];
    overlay.read_at(0, &mut read_back).unwrap();
    assert_eq!(read_back, [0xBB; 8]);

    // Base data remains untouched
    assert!(base_data.iter().all(|&b| b == 0xAA));
}

#[test]
fn test_overlay_rimio_partial_last_page_preserves_base_bytes() {
    // Non-page-aligned logical length (5000 bytes: page 0 = 4096 B, page 1 = 904 B)
    let mut base_data = alloc::vec![0x5Au8; 5000];
    let mut base_io = crate::MemRimIO::new(&mut base_data);
    let mut overlay = OverlayRimIOImpl::<_, 4096>::new(&mut base_io, 5000);

    // Partial write inside the trailing partial page [4096..5000)
    overlay.write_at(4200, &[0xCC; 16]).unwrap();

    let mut tail = alloc::vec![0u8; 904];
    overlay.read_at(4096, &mut tail).unwrap();
    assert!(tail[..104].iter().all(|&b| b == 0x5A));
    assert!(tail[104..120].iter().all(|&b| b == 0xCC));
    assert!(tail[120..].iter().all(|&b| b == 0x5A));

    // Partial zero_at inside the same trailing partial page must also preserve untouched bytes
    overlay.zero_at(4204, 4).unwrap();
    let mut check = [0u8; 16];
    overlay.read_at(4200, &mut check).unwrap();
    assert_eq!(&check[0..4], &[0xCC; 4]);
    assert_eq!(&check[4..8], &[0x00; 4]);
    assert_eq!(&check[8..16], &[0xCC; 8]);
}

#[test]
fn test_overlay_rimio_propagates_base_read_error_on_partial_write() {
    struct FailingRead;
    impl RimRead for FailingRead {
        fn read_at(&mut self, _offset: u64, _buf: &mut [u8]) -> RimIOResult {
            Err(RimIOError::Other("injected base read failure"))
        }
        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(8192)
        }
    }

    let mut overlay = OverlayRimIOImpl::<_, 4096>::new(FailingRead, 8192);
    let err = overlay.write_at(16, &[0xFF; 4]).unwrap_err();
    assert!(matches!(err, RimIOError::Other(_)));
    assert_eq!(
        overlay.allocated_pages(),
        0,
        "failed base page load must not cache a zeroed page"
    );

    let err_zero = overlay.zero_at(16, 4).unwrap_err();
    assert!(matches!(err_zero, RimIOError::Other(_)));
    assert_eq!(overlay.allocated_pages(), 0);
}
