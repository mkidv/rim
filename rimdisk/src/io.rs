// SPDX-License-Identifier: MIT

//! Internal partition-slicing and owned in-memory I/O wrappers for [`crate::DiskSession`].

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::vec::Vec;
#[cfg(feature = "std")]
use std::vec::Vec;

use rimio::RimIOError;
use rimio::prelude::{RimIO, RimIOResult, RimRead, RimWrite};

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

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.buf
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
