// SPDX-License-Identifier: MIT

//! NTFS 3.1 Virtual Filesystem (`NtfsVfs<IO>`) and modular registry driver (`NtfsFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::resolver::FsTreeResolver;
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsStat,
};
use crate::meta::NtfsMeta;
use crate::resolver::NtfsResolver;

/// Unified generic NTFS 3.1 VFS structure.
pub struct NtfsVfs<IO> {
    io: IO,
    meta: NtfsMeta,
}

impl<IO> NtfsVfs<IO> {
    pub fn new(io: IO, meta: NtfsMeta) -> Self {
        Self { io, meta }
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
}

impl<IO: RimRead> FsVfs for NtfsVfs<IO> {
    fn identifier(&self) -> &'static str {
        "NTFS"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(false, false)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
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
        let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let bytes = {
            let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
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
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "NTFS mutable VFS not yet implemented",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = NtfsMeta::from_io(io)?;
        let mut checker = crate::checker::NtfsChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
