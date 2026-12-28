// SPDX-License-Identifier: MIT

//! NTFS 3.1 Virtual Filesystem (`NtfsVfs<IO>`) and modular registry driver (`NtfsFsDriver`).

mod mut_ops;
#[cfg(test)]
mod tests;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::resolver::FsTreeResolver;
use crate::core::vfs::{
    DirEntry, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities,
    VfsMutationGuard, VfsStat,
};
use crate::meta::NtfsMeta;
use crate::resolver::NtfsResolver;

/// Unified generic NTFS 3.1 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for NtfsVfs<IO>`: read-only navigation, cached MFT/dir listing.
/// - `impl<IO: RimIO> FsVfsMut for NtfsVfs<IO>`: full interactive CRUD (`create_dir`, `write_file` with replace, `remove`, `rename`), batch mode, and tree/node imports.
pub struct NtfsVfs<IO> {
    io: IO,
    meta: NtfsMeta,
    writable: bool,
    guard: VfsMutationGuard,
    batch_dirty: bool,
}

impl<IO> NtfsVfs<IO> {
    pub fn new(io: IO, meta: NtfsMeta) -> Self {
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
        }
    }

    pub fn new_mut(io: IO, meta: NtfsMeta) -> Self {
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
        }
    }

    #[inline]
    pub fn meta(&self) -> &NtfsMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> NtfsVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = NtfsMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }

    pub fn open_mut(mut io: IO) -> FsVfsResult<Self>
    where
        IO: RimIO,
    {
        let meta = NtfsMeta::from_io(&mut io)?;
        Ok(Self::new_mut(io, meta))
    }
}

impl<IO: RimRead> FsVfs for NtfsVfs<IO> {
    fn identifier(&self) -> &'static str {
        "NTFS"
    }

    fn capabilities(&self) -> VfsCapabilities {
        if self.writable {
            VfsCapabilities {
                can_read: true,
                can_write: true,
                can_delete: true,
                can_rename: true,
                can_replace: true,
                can_batch: true,
                case_sensitive: false,
                supports_symlinks: false,
            }
        } else {
            VfsCapabilities::read_only(false, false)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
        let attr = resolver.read_attributes(path)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else {
            let mut f = resolver.open_file(path)?;
            let size = f.total_size().map_err(FsVfsError::IO)?;
            Ok(VfsStat::new_file(size, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
        let raw = resolver.stat_dir_entries(path)?;
        Ok(raw
            .into_iter()
            .map(|(name, attr, size)| DirEntry {
                name,
                stat: VfsStat { size, attr },
            })
            .collect())
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.guard.ensure_not_poisoned()?;
        let spec = {
            let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
            resolver.file_stream_spec(path)?
        };
        match spec {
            crate::resolver::NtfsStreamSpec::Empty => Ok(Box::new(rimio::SliceRimIO::new(&[]))),
            crate::resolver::NtfsStreamSpec::Resident(bytes) => {
                Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
            }
            crate::resolver::NtfsStreamSpec::NonResident {
                extents,
                total_size,
            } => Ok(Box::new(rimio::extent::ExtentRimRead::new(
                &mut self.io,
                extents,
                total_size,
            ))),
        }
    }
}

/// Modular [`FsDriver`] implementation for NTFS 3.1.
#[derive(Debug, Default, Clone, Copy)]
pub struct NtfsFsDriver;

impl NtfsFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for NtfsFsDriver {
    fn identifier(&self) -> &'static str {
        "NTFS"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let mut header = [0u8; 16];
        match io.read_at(0, &mut header) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if &header[3..11] != b"NTFS    " {
            return Ok(ProbeMatch::NoMatch);
        }
        match NtfsMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated NTFS VBR"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid NTFS volume")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(NtfsVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Ok(Box::new(NtfsVfs::open_mut(io)?))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = NtfsMeta::from_io(io)?;
        let mut checker = crate::checker::NtfsChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
