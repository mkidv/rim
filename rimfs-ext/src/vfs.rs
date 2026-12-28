// SPDX-License-Identifier: MIT

//! ext2/3/4 Virtual Filesystem (`ExtVfs<IO>`) and modular registry driver (`ExtFsDriver`).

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
use crate::meta::ExtMeta;
use crate::resolver::ExtResolver;

/// Unified generic ext2/3/4 VFS structure.
pub struct ExtVfs<IO> {
    io: IO,
    meta: ExtMeta,
}

impl<IO> ExtVfs<IO> {
    pub fn new(io: IO, meta: ExtMeta) -> Self {
        Self { io, meta }
    }

    #[inline]
    pub fn meta(&self) -> &ExtMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> ExtVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = ExtMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }
}

impl<IO: RimRead> FsVfs for ExtVfs<IO> {
    fn identifier(&self) -> &'static str {
        if self.meta.features.has_extents {
            "EXT4"
        } else if self.meta.features.has_journal {
            "EXT3"
        } else {
            "EXT2"
        }
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(true, true)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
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
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let bytes = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_link(path)?)
    }
}

/// Modular [`FsDriver`] implementation for ext2/3/4.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExtFsDriver;

impl ExtFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for ExtFsDriver {
    fn identifier(&self) -> &'static str {
        "EXT"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        // Superblock sits at byte offset 1024; magic 0xEF53 is at offset +56 (1080).
        let mut magic = [0u8; 2];
        match io.read_at(1024 + 56, &mut magic) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if u16::from_le_bytes(magic) != 0xEF53 {
            return Ok(ProbeMatch::NoMatch);
        }
        match ExtMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated ext superblock"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid ext superblock")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(ExtVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "EXT mutable VFS not yet implemented",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ExtMeta::from_io(io)?;
        let mut checker = crate::checker::ExtChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
