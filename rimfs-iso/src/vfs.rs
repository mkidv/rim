// SPDX-License-Identifier: MIT

//! ISO 9660 Virtual Filesystem (`IsoVfs<IO>`) and strict registry driver (`IsoFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::core::checker::VerifyReport;
use crate::core::resolver::FsTreeResolver;
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsStat,
};
use crate::meta::IsoMeta;
use crate::resolver::IsoResolver;
use crate::types::{ISO_SECTOR_SIZE, ISO_STANDARD_ID, VD_PRIMARY};

/// Unified generic ISO 9660 / Joliet / Rock Ridge VFS structure (read-only).
pub struct IsoVfs<IO> {
    io: IO,
    meta: IsoMeta,
}

impl<IO> IsoVfs<IO> {
    pub fn new(io: IO, meta: IsoMeta) -> Self {
        Self { io, meta }
    }

    #[inline]
    pub fn meta(&self) -> &IsoMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> IsoVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let len = io.total_size().unwrap_or(0);
        let meta = IsoMeta::new(len, None)?;
        // Validate PVD and tree eagerly on open
        let _ = IsoResolver::try_new(&mut io, &meta)?;
        Ok(Self::new(io, meta))
    }
}

impl<IO: RimRead> FsVfs for IsoVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ISO9660"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(false, true)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let mut resolver = IsoResolver::try_new(&mut self.io, &self.meta)?;
        let attr = resolver.read_attributes(path)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            let target_len = resolver.read_link(path).ok().map(|s| s.len() as u64);
            Ok(VfsStat::new_symlink(target_len, attr))
        } else {
            let mut f = resolver.open_file(path)?;
            let size = f.total_size().map_err(FsVfsError::IO)?;
            Ok(VfsStat::new_file(size, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let mut resolver = IsoResolver::try_new(&mut self.io, &self.meta)?;
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let bytes = {
            let mut resolver = IsoResolver::try_new(&mut self.io, &self.meta)?;
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let mut resolver = IsoResolver::try_new(&mut self.io, &self.meta)?;
        Ok(resolver.read_link(path)?)
    }
}

/// Modular [`FsDriver`] implementation for ISO 9660 images.
#[derive(Debug, Default, Clone, Copy)]
pub struct IsoFsDriver;

impl IsoFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for IsoFsDriver {
    fn identifier(&self) -> &'static str {
        "ISO9660"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        // Primary Volume Descriptor sits at sector 16 (byte offset 32768).
        let pvd_offset = 16u64 * ISO_SECTOR_SIZE as u64;
        let mut header = [0u8; 7];
        match io.read_at(pvd_offset, &mut header) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if &header[1..6] != ISO_STANDARD_ID {
            return Ok(ProbeMatch::NoMatch);
        }
        if header[0] != VD_PRIMARY || header[6] != 1 {
            return Ok(ProbeMatch::Corrupted(
                "Invalid ISO 9660 Primary Volume Descriptor",
            ));
        }
        Ok(ProbeMatch::Matched)
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(IsoVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "ISO 9660 is a read-only mastering format; interactive mutations are unsupported",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let len = io.total_size().unwrap_or(0);
        let meta = IsoMeta::new(len, None)?;
        let mut checker = crate::checker::IsoChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
