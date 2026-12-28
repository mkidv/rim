// SPDX-License-Identifier: MIT

//! Unified FAT Virtual Filesystem (`FatVfs<IO>`) and modular registry driver (`FatFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead, RimReadStructExt};

use crate::checker::FatChecker;
use crate::constant::{FAT_OEM_NAME, FAT_SIGNATURE};
use crate::core::checker::{FsChecker, VerifyReport};
use crate::core::cursor::ClusterCursor;
use crate::core::errors::{FsError, FsResolverResult};
use crate::core::meta::FsMeta;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::walker::{WalkerDataSource, walk_path};
use crate::core::vfs::{
    DirEntry, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities,
    VfsStat,
};
use crate::meta::FatMeta;
use crate::resolver::{find_in_dir, read_dir_entries as raw_read_dir_entries};
use crate::types::{FatEntries, FatVbr};

/// Unified generic FAT VFS structure.
///
/// Works on any owned or borrowed `IO` backend (`SliceRimIO<'a>`, `MemRimIO<'a>`,
/// `BoundedRimIO<'a>`, `&'a mut T`, `Box<dyn RimRead + 'a>`, `Box<dyn RimIO + 'a>`).
///
/// - `impl<IO: RimRead> FsVfs for FatVfs<IO>` provides read-only navigation and streaming.
/// - `impl<IO: RimIO> FsVfsMut for FatVfs<IO>` will be added in Jalon 1B on the same struct.
pub struct FatVfs<IO> {
    io: IO,
    meta: FatMeta,
}

impl<IO> FatVfs<IO> {
    /// Creates a `FatVfs` from an already-parsed [`FatMeta`] and I/O backend.
    pub fn new(io: IO, meta: FatMeta) -> Self {
        Self { io, meta }
    }

    /// Returns the parsed FAT volume metadata.
    #[inline]
    pub fn meta(&self) -> &FatMeta {
        &self.meta
    }

    /// Returns a shared reference to the underlying I/O backend.
    #[inline]
    pub fn io(&self) -> &IO {
        &self.io
    }

    /// Returns a mutable reference to the underlying I/O backend.
    #[inline]
    pub fn io_mut(&mut self) -> &mut IO {
        &mut self.io
    }

    /// Consumes the `FatVfs` and returns the underlying I/O backend.
    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> FatVfs<IO> {
    /// Parses FAT volume metadata from `io` and opens a `FatVfs`.
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = FatMeta::from_io(&mut io)?;
        Ok(Self { io, meta })
    }

    fn resolve_entry_info(&mut self, path: &str) -> FsVfsResult<(bool, u32, usize)> {
        match walk_path(self, path)? {
            Some(entry) => Ok((entry.is_dir(), entry.first_cluster(), entry.size())),
            None => Ok((true, self.meta.root_unit(), 0)),
        }
    }
}

impl<IO: RimRead> WalkerDataSource for FatVfs<IO> {
    type Entry = FatEntries;
    type NodeId = u32;

    fn root_node(&self) -> Self::NodeId {
        self.meta.root_unit()
    }

    fn find_entry(
        &mut self,
        dir_cluster: Self::NodeId,
        name: &str,
    ) -> FsResolverResult<Option<Self::Entry>> {
        find_in_dir(&mut self.io, &self.meta, dir_cluster, name)
    }

    fn is_dir(&self, entry: &Self::Entry) -> bool {
        entry.is_dir()
    }

    fn entry_node(&self, entry: &Self::Entry) -> Self::NodeId {
        entry.first_cluster()
    }
}

impl<IO: RimRead> FsVfs for FatVfs<IO> {
    fn identifier(&self) -> &'static str {
        if self.meta.use_integrity {
            "RimFAT"
        } else {
            match self.meta.bits {
                12 => "FAT12",
                16 => "FAT16",
                32 => "FAT32",
                _ => "FAT",
            }
        }
    }

    fn capabilities(&self) -> VfsCapabilities {
        // Jalon 1A: read-only VFS; mutable capabilities are enabled via open_mut in Jalon 1B.
        VfsCapabilities::read_only(false, false)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        match walk_path(self, path)? {
            Some(entry) => {
                let attr = entry.attr();
                if entry.is_dir() {
                    Ok(VfsStat::new_dir(attr))
                } else {
                    Ok(VfsStat::new_file(entry.size() as u64, attr))
                }
            }
            None => Ok(VfsStat::new_dir(FileAttributes::new_dir())),
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let (is_dir, cluster, _) = self.resolve_entry_info(path)?;
        if !is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let entries = raw_read_dir_entries(&mut self.io, &self.meta, cluster)?;
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            names.push(entry.name()?);
        }
        Ok(names)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        let (is_dir, cluster, _) = self.resolve_entry_info(path)?;
        if !is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        // Native single-pass listing: all attributes and sizes are decoded directly
        // from the FAT directory entries with zero N+1 path re-traversals.
        let entries = raw_read_dir_entries(&mut self.io, &self.meta, cluster)?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry.name()?;
            let attr = entry.attr();
            let stat = if entry.is_dir() {
                VfsStat::new_dir(attr)
            } else {
                VfsStat::new_file(entry.size() as u64, attr)
            };
            out.push(DirEntry { name, stat });
        }
        Ok(out)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let (is_dir, first_cluster, size) = self.resolve_entry_info(path)?;
        if is_dir {
            return Err(FsVfsError::IsADirectory);
        }
        if size == 0 {
            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
        }

        let cs = self.meta.unit_size();
        let mut extents = Vec::new();
        let mut logical_offset = 0u64;
        let total_size = size as u64;

        let mut cur = ClusterCursor::new_safe(&self.meta, first_cluster);
        cur.for_each_run(&mut self.io, |_io, start, len| {
            if logical_offset >= total_size {
                return Ok(());
            }
            let phys_offset = self.meta.unit_offset(start);
            let run_bytes = (len as u64) * cs;
            let extent_len = core::cmp::min(run_bytes, total_size - logical_offset);
            extents.push(rimio::extent::IoExtent {
                logical_offset,
                source_offset: Some(phys_offset),
                len: extent_len,
            });
            logical_offset += extent_len;
            Ok(())
        })?;

        Ok(Box::new(rimio::extent::ExtentRimRead::new(
            &mut self.io,
            extents,
            total_size,
        )))
    }
}

/// Modular [`FsDriver`] implementation for FAT12/16/32 and RimFAT.
///
/// Named `FatFsDriver` to avoid colliding with `rimfs_core::fat::FatDriver`
/// (the low-level FAT table sector cache).
#[derive(Debug, Default, Clone, Copy)]
pub struct FatFsDriver;

impl FatFsDriver {
    pub const fn new() -> Self {
        Self
    }

    fn has_explicit_fat_signature(vbr: &FatVbr) -> bool {
        if vbr.bpb.oem_name == *FAT_OEM_NAME {
            return true;
        }
        let fs_type_32 = &vbr.f32().fs_type;
        let fs_type_16 = &vbr.f16().fs_type;
        fs_type_32.starts_with(b"FAT") || fs_type_16.starts_with(b"FAT")
    }
}

impl FsDriver for FatFsDriver {
    fn identifier(&self) -> &'static str {
        "FAT"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let vbr: FatVbr = match io.read_struct(0) {
            Ok(v) => v,
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        };

        if vbr.signature != FAT_SIGNATURE {
            return Ok(ProbeMatch::NoMatch);
        }

        // Exclude NTFS and ExFAT VBRs which also carry 0xAA55 and an x86 jump instruction.
        if &vbr.bpb.oem_name == b"NTFS    " || &vbr.bpb.oem_name == b"EXFAT   " {
            return Ok(ProbeMatch::NoMatch);
        }

        match FatMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => Ok(ProbeMatch::NoMatch),
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => {
                if Self::has_explicit_fat_signature(&vbr) {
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
        let vfs = FatVfs::open(io)?;
        Ok(Box::new(vfs))
    }

    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported(
            "FAT mutable VFS is not yet enabled (planned for Jalon 1B)",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        let meta = FatMeta::from_io(io)?;
        let mut checker = FatChecker::new(io, &meta);
        let report = checker.check_all()?;
        Ok(report)
    }
}
