// SPDX-License-Identifier: MIT

//! Internal partition-slicing and persistent copy-on-write sandbox I/O wrappers.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};
#[cfg(feature = "std")]
use std::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

use rimio::RimIOError;
use rimio::prelude::{RimIO, RimIOResult, RimRead, RimWrite};

pub(crate) const SANDBOX_PAGE_SIZE: usize = 4096;

/// Owned in-memory [`RimIO`] backed by a `Vec<u8>`, usable in `no_std + alloc`.
pub(crate) struct OwnedMemRimIO {
    buf: Vec<u8>,
    partition_offset: u64,
}

impl OwnedMemRimIO {
    pub(crate) fn new(buf: Vec<u8>) -> Self {
        Self {
            buf,
            partition_offset: 0,
        }
    }
}

impl RimRead for OwnedMemRimIO {
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> RimIOResult {
        let abs = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;
        let start = usize::try_from(abs).map_err(|_| RimIOError::OutOfBounds)?;
        let end = start
            .checked_add(out.len())
            .ok_or(RimIOError::OutOfBounds)?;
        if end > self.buf.len() {
            return Err(RimIOError::OutOfBounds);
        }
        out.copy_from_slice(&self.buf[start..end]);
        Ok(())
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok((self.buf.len() as u64).saturating_sub(self.partition_offset))
    }
}

impl RimWrite for OwnedMemRimIO {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        let abs = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;
        let start = usize::try_from(abs).map_err(|_| RimIOError::OutOfBounds)?;
        let end = start
            .checked_add(data.len())
            .ok_or(RimIOError::OutOfBounds)?;
        if end > self.buf.len() {
            return Err(RimIOError::OutOfBounds);
        }
        self.buf[start..end].copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> RimIOResult {
        Ok(())
    }
}

impl RimIO for OwnedMemRimIO {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.partition_offset = offset;
        offset
    }

    fn partition_offset(&self) -> u64 {
        self.partition_offset
    }
}

/// Strictly read-only bounded slice over a `&'a mut dyn RimRead`.
pub(crate) struct BoundedRimRead<'a> {
    inner: &'a mut dyn RimRead,
    offset: u64,
    len: u64,
}

impl<'a> BoundedRimRead<'a> {
    pub(crate) fn new(inner: &'a mut dyn RimRead, offset: u64, len: u64) -> Self {
        Self { inner, offset, len }
    }
}

impl RimRead for BoundedRimRead<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(RimIOError::OutOfBounds)?;
        if end > self.len {
            return Err(RimIOError::OutOfBounds);
        }
        let abs = self
            .offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;
        self.inner.read_at(abs, buf)
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.len)
    }
}

/// Persistent copy-on-write overlay view over a read-only base slice, backed by
/// a `BTreeMap` of dirty 4 KiB pages stored in [`crate::DiskSession`].
pub(crate) struct SessionSandboxIO<'a> {
    base: &'a mut dyn RimRead,
    pages: &'a mut BTreeMap<u64, Box<[u8]>>,
    region_offset: u64,
    region_len: u64,
    partition_offset: u64,
}

impl<'a> SessionSandboxIO<'a> {
    pub(crate) fn new(
        base: &'a mut dyn RimRead,
        pages: &'a mut BTreeMap<u64, Box<[u8]>>,
        region_offset: u64,
        region_len: u64,
    ) -> Self {
        Self {
            base,
            pages,
            region_offset,
            region_len,
            partition_offset: 0,
        }
    }

    fn load_page_from_base(&mut self, page_idx: u64) -> RimIOResult<Box<[u8]>> {
        let mut page = vec![0u8; SANDBOX_PAGE_SIZE].into_boxed_slice();
        let abs_start = page_idx * SANDBOX_PAGE_SIZE as u64;
        let base_total = self.base.total_size().unwrap_or(u64::MAX);
        if abs_start < base_total {
            let avail = (base_total - abs_start).min(SANDBOX_PAGE_SIZE as u64) as usize;
            self.base.read_at(abs_start, &mut page[..avail])?;
        }
        Ok(page)
    }
}

impl RimRead for SessionSandboxIO<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        let rel = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;
        let end = rel
            .checked_add(buf.len() as u64)
            .ok_or(RimIOError::OutOfBounds)?;
        if end > self.region_len {
            return Err(RimIOError::OutOfBounds);
        }

        let mut abs = self
            .region_offset
            .checked_add(rel)
            .ok_or(RimIOError::OutOfBounds)?;
        let mut written = 0usize;
        while written < buf.len() {
            let page_idx = abs / SANDBOX_PAGE_SIZE as u64;
            let in_page = (abs % SANDBOX_PAGE_SIZE as u64) as usize;
            let chunk = (SANDBOX_PAGE_SIZE - in_page).min(buf.len() - written);

            if let Some(page) = self.pages.get(&page_idx) {
                buf[written..written + chunk].copy_from_slice(&page[in_page..in_page + chunk]);
            } else {
                self.base.read_at(abs, &mut buf[written..written + chunk])?;
            }
            abs += chunk as u64;
            written += chunk;
        }
        Ok(())
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.region_len.saturating_sub(self.partition_offset))
    }
}

impl RimWrite for SessionSandboxIO<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        let rel = self
            .partition_offset
            .checked_add(offset)
            .ok_or(RimIOError::OutOfBounds)?;
        let end = rel
            .checked_add(data.len() as u64)
            .ok_or(RimIOError::OutOfBounds)?;
        if end > self.region_len {
            return Err(RimIOError::OutOfBounds);
        }

        let mut abs = self
            .region_offset
            .checked_add(rel)
            .ok_or(RimIOError::OutOfBounds)?;
        let mut read = 0usize;
        while read < data.len() {
            let page_idx = abs / SANDBOX_PAGE_SIZE as u64;
            let in_page = (abs % SANDBOX_PAGE_SIZE as u64) as usize;
            let chunk = (SANDBOX_PAGE_SIZE - in_page).min(data.len() - read);

            if !self.pages.contains_key(&page_idx) {
                let page = self.load_page_from_base(page_idx)?;
                self.pages.insert(page_idx, page);
            }
            let page = self.pages.get_mut(&page_idx).unwrap();
            page[in_page..in_page + chunk].copy_from_slice(&data[read..read + chunk]);

            abs += chunk as u64;
            read += chunk;
        }
        Ok(())
    }

    fn flush(&mut self) -> RimIOResult {
        Ok(())
    }
}

impl RimIO for SessionSandboxIO<'_> {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.partition_offset = offset;
        offset
    }

    fn partition_offset(&self) -> u64 {
        self.partition_offset
    }
}
