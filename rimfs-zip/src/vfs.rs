// SPDX-License-Identifier: MIT

//! ZIP Virtual Filesystem (`ZipVfs<IO>`) and strict registry driver (`ZipFsDriver`).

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
use crate::meta::ZipMeta;
use crate::resolver::ZipResolver;

/// Unified generic ZIP archive VFS structure (read-only).
pub struct ZipVfs<IO> {
    io: IO,
    meta: ZipMeta,
}

impl<IO> ZipVfs<IO> {
    pub fn new(io: IO, meta: ZipMeta) -> Self {
        Self { io, meta }
    }

    #[inline]
    pub fn meta(&self) -> &ZipMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> ZipVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = ZipMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }
}

impl<IO: RimRead> FsVfs for ZipVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ZIP"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(true, true)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let mut resolver = ZipResolver::try_new(&mut self.io, &self.meta)?;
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
        let mut resolver = ZipResolver::try_new(&mut self.io, &self.meta)?;
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let bytes = {
            let mut resolver = ZipResolver::try_new(&mut self.io, &self.meta)?;
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let mut resolver = ZipResolver::try_new(&mut self.io, &self.meta)?;
        Ok(resolver.read_link(path)?)
    }
}

/// Modular [`FsDriver`] implementation for ZIP archives.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZipFsDriver;

impl ZipFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for ZipFsDriver {
    fn identifier(&self) -> &'static str {
        "ZIP"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let mut sig = [0u8; 4];
        match io.read_at(0, &mut sig) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        // Standard ZIP archives start with PK\x03\x04 (local header), PK\x05\x06 (empty EOCD), or PK\x07\x08.
        let has_pk_sig = &sig == b"PK\x03\x04" || &sig == b"PK\x05\x06" || &sig == b"PK\x07\x08";
        match ZipMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                if has_pk_sig {
                    Ok(ProbeMatch::Corrupted("Truncated ZIP archive"))
                } else {
                    Ok(ProbeMatch::NoMatch)
                }
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => {
                if has_pk_sig {
                    Ok(ProbeMatch::Corrupted(msg))
                } else {
                    Ok(ProbeMatch::NoMatch)
                }
            }
            Err(_) => Ok(ProbeMatch::NoMatch),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(ZipVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "ZIP archives are sequential write-once; interactive mutations are unsupported",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ZipMeta::from_io(io)?;
        let mut checker = crate::checker::ZipChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
