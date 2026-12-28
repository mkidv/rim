// SPDX-License-Identifier: MIT

//! POSIX USTAR TAR Virtual Filesystem (`TarVfs<IO>`) and strict registry driver (`TarFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead, RimReadStructExt};

use crate::core::checker::VerifyReport;
use crate::core::resolver::FsTreeResolver;
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsStat,
};
use crate::meta::TarMeta;
use crate::resolver::TarResolver;
use crate::types::{TAR_BLOCK_SIZE, USTAR_MAGIC, UstarHeader, parse_octal};

/// Unified generic TAR archive VFS structure (read-only).
pub struct TarVfs<IO> {
    io: IO,
    meta: TarMeta,
}

impl<IO> TarVfs<IO> {
    pub fn new(io: IO, meta: TarMeta) -> Self {
        Self { io, meta }
    }

    #[inline]
    pub fn meta(&self) -> &TarMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> TarVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let len = io.total_size().unwrap_or(0);
        let meta = TarMeta::new(len, None)?;
        Ok(Self::new(io, meta))
    }
}

impl<IO: RimRead> FsVfs for TarVfs<IO> {
    fn identifier(&self) -> &'static str {
        "TAR"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(true, true)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let mut resolver = TarResolver::new(&mut self.io, &self.meta);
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
        let mut resolver = TarResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let bytes = {
            let mut resolver = TarResolver::new(&mut self.io, &self.meta);
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let mut resolver = TarResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_link(path)?)
    }
}

/// Modular [`FsDriver`] implementation for POSIX USTAR / GNU TAR archives.
///
/// Strictly validates USTAR magic and header checksum so unknown, zeroed, or
/// unrelated volumes are never falsely identified as TAR.
#[derive(Debug, Default, Clone, Copy)]
pub struct TarFsDriver;

impl TarFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for TarFsDriver {
    fn identifier(&self) -> &'static str {
        "TAR"
    }

    fn probe(&self, io: &mut dyn RimRead, hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let header: UstarHeader = match io.read_struct(0) {
            Ok(h) => h,
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        };

        if header.is_zero() {
            // An all-zero block is ambiguous; only treat as an empty TAR archive
            // when an explicit "tar" hint is provided AND the second 512-byte trailer block is zero.
            if hint.is_some_and(|h| h.eq_ignore_ascii_case("tar")) {
                let mut trailer = [0u8; TAR_BLOCK_SIZE];
                match io.read_at(TAR_BLOCK_SIZE as u64, &mut trailer) {
                    Ok(()) if trailer.iter().all(|&b| b == 0) => return Ok(ProbeMatch::Matched),
                    Ok(()) => return Ok(ProbeMatch::Corrupted("Invalid empty TAR trailer")),
                    Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
                    Err(e) => return Err(FsVfsError::IO(e)),
                }
            }
            return Ok(ProbeMatch::NoMatch);
        }

        let is_ustar_magic = &header.magic == USTAR_MAGIC || &header.magic == b"ustar ";
        let checksum_ok = header.calculate_checksum() as u64 == parse_octal(&header.checksum);

        if is_ustar_magic {
            if checksum_ok {
                Ok(ProbeMatch::Matched)
            } else {
                Ok(ProbeMatch::Corrupted("TAR header checksum mismatch"))
            }
        } else if hint.is_some_and(|h| h.eq_ignore_ascii_case("tar")) && checksum_ok {
            // Legacy v7 TAR archive without ustar magic, accepted with explicit hint + valid checksum.
            Ok(ProbeMatch::Matched)
        } else {
            Ok(ProbeMatch::NoMatch)
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(TarVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "TAR archives are sequential write-once; interactive mutations are unsupported",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let len = io.total_size().unwrap_or(0);
        let meta = TarMeta::new(len, None)?;
        let mut checker = crate::checker::TarChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
