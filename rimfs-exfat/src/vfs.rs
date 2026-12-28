// SPDX-License-Identifier: MIT

//! exFAT Virtual Filesystem (`ExFatVfs<IO>`) and modular registry driver (`ExFatFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::resolver::{FileAttributes, FsTreeResolver};
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsStat,
};
use crate::meta::ExFatMeta;
use crate::resolver::ExFatResolver;

/// Unified generic exFAT VFS structure.
pub struct ExFatVfs<IO> {
    io: IO,
    meta: ExFatMeta,
}

impl<IO> ExFatVfs<IO> {
    pub fn new(io: IO, meta: ExFatMeta) -> Self {
        Self { io, meta }
    }

    #[inline]
    pub fn meta(&self) -> &ExFatMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> ExFatVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = ExFatMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }
}

impl<IO: RimRead> FsVfs for ExFatVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ExFAT"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(false, false)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let trimmed = path.trim().trim_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed == "." {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        let entry = resolver.resolve_entry(path)?;
        let attr = entry.attr();
        if entry.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else {
            Ok(VfsStat::new_file(entry.size() as u64, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        let (is_dir, first_cluster, size) = resolver.resolve_entry_info(path)?;
        if is_dir {
            return Err(FsVfsError::IsADirectory);
        }
        if size == 0 {
            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
        }
        // Re-open streaming extents directly on &mut self.io
        let mut extents = Vec::new();
        let cs = self.meta.bytes_per_cluster as u64;
        let total_size = size as u64;
        let entry = resolver.resolve_entry(path)?;
        drop(resolver);

        if entry.stream.is_contiguous() {
            let phys = crate::core::meta::FsMeta::unit_offset(&self.meta, first_cluster);
            extents.push(rimio::extent::IoExtent {
                logical_offset: 0,
                source_offset: Some(phys),
                len: total_size,
            });
        } else {
            let mut logical_offset = 0u64;
            let mut cur = crate::core::cursor::ClusterCursor::new_safe(&self.meta, first_cluster);
            cur.for_each_run(&mut self.io, |_io, start, len| {
                if logical_offset >= total_size {
                    return Ok(());
                }
                let phys = crate::core::meta::FsMeta::unit_offset(&self.meta, start);
                let run_bytes = (len as u64) * cs;
                let extent_len = core::cmp::min(run_bytes, total_size - logical_offset);
                extents.push(rimio::extent::IoExtent {
                    logical_offset,
                    source_offset: Some(phys),
                    len: extent_len,
                });
                logical_offset += extent_len;
                Ok(())
            })?;
        }

        Ok(Box::new(rimio::extent::ExtentRimRead::new(
            &mut self.io,
            extents,
            total_size,
        )))
    }
}

/// Modular [`FsDriver`] implementation for exFAT.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExFatFsDriver;

impl ExFatFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for ExFatFsDriver {
    fn identifier(&self) -> &'static str {
        "ExFAT"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let mut header = [0u8; 16];
        match io.read_at(0, &mut header) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if &header[3..11] != b"EXFAT   " {
            return Ok(ProbeMatch::NoMatch);
        }
        match ExFatMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated exFAT VBR"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid exFAT volume")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(ExFatVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "exFAT mutable VFS not yet implemented",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ExFatMeta::from_io(io)?;
        let mut checker = crate::checker::ExFatChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
