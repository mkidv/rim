// SPDX-License-Identifier: MIT

//! POSIX USTAR TAR Virtual Filesystem (`TarVfs<IO>`) and strict registry driver (`TarFsDriver`).

pub(crate) mod read_ops;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead, RimReadStructExt};

use crate::checker::TarChecker;
use crate::core::checker::VerifyReport;
use crate::core::injector::FsTreeInjector;
use crate::core::normalize_fs_path;
use crate::core::resolver::PathIndex;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::vfs::{
    AbortOutcome, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState, ProbeMatch,
    VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::injector::TarInjector;
use crate::meta::TarMeta;
use crate::types::{TAR_BLOCK_SIZE, TarEntry, USTAR_MAGIC, UstarHeader, parse_octal};

/// Unified generic TAR archive VFS structure.
///
/// - `TarVfs::open(io)` / `TarVfs::new(io, meta)`: read-only archive navigation (`can_read = true`).
/// - `TarVfs::new_mut(io, meta)`: sequential batch creation (`can_write = true, can_batch = true`).
pub struct TarVfs<IO> {
    io: IO,
    meta: TarMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<TarEntry<'static>>>,
}

impl<IO> TarVfs<IO> {
    pub fn new(io: IO, meta: TarMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
    }

    pub fn new_mut(io: IO, meta: TarMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: true,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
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

    fn ensure_index(&mut self) -> FsVfsResult<&PathIndex<TarEntry<'static>>> {
        if self.cached_index.is_none() {
            self.cached_index = Some(read_ops::load_index(&mut self.io)?);
        }
        Ok(self.cached_index.as_ref().unwrap())
    }
}

impl<IO: RimRead> FsVfs for TarVfs<IO> {
    fn identifier(&self) -> &'static str {
        "TAR"
    }

    fn capabilities(&self) -> VfsCapabilities {
        if self.create_mode {
            VfsCapabilities {
                can_read: false,
                can_write: true,
                can_delete: false,
                can_rename: false,
                can_replace: false,
                can_batch: true,
                case_sensitive: true,
                supports_symlinks: true,
            }
        } else {
            VfsCapabilities::read_only(true, true)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        let norm_path = normalize_fs_path(path);
        let trimmed = norm_path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        if let Some(entry) = index.get(path) {
            let attr = read_ops::entry_attributes(entry);
            return if entry.is_dir() {
                Ok(VfsStat::new_dir(attr))
            } else if entry.is_symlink() {
                Ok(VfsStat::new_symlink(
                    Some(entry.link_name.len() as u64),
                    attr,
                ))
            } else {
                Ok(VfsStat::new_file(entry.size, attr))
            };
        }
        if index.is_dir(trimmed) {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        Err(FsVfsError::NotFound)
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        Ok(read_ops::read_dir(index, path)?)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let (data_offset, size) = {
            let index = self.ensure_index()?;
            let entry = index.get(path).ok_or(FsVfsError::NotFound)?;
            if entry.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            (entry.data_offset, entry.size)
        };
        Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
            &mut self.io,
            data_offset,
            size,
        )))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        Ok(read_ops::read_link(index, path)?)
    }
}

impl<IO: RimIO> FsVfsMut for TarVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, _path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "TAR archives are sequential write-once; use import_tree/import_node",
        ))
    }

    fn write_file(
        &mut self,
        _path: &str,
        _source: &mut dyn RimRead,
        _size: u64,
        _attr: &FileAttributes,
        _overwrite: bool,
    ) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "TAR archives are sequential write-once; use import_tree/import_node",
        ))
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "TAR archives do not support in-place removal",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "TAR archives do not support in-place rename",
        ))
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        if !self.create_mode {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()?;
        self.io.flush().map_err(FsVfsError::IO)
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "Use import_tree/import_node for sequential TAR creation",
        ))
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        Err(FsVfsError::InvalidState("No active batch to commit"))
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        Err(FsVfsError::InvalidState("No active batch to abort"))
    }

    fn import_tree(
        &mut self,
        src: &mut dyn FsVfs,
        src_path: &str,
        _dst_path: &str,
    ) -> FsVfsResult<FsNodeCounts> {
        if !self.create_mode {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()?;
        let mut injector = TarInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree_from_vfs(src, src_path) {
            Ok(counts) => Ok(counts),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
    }

    fn import_node(&mut self, node: &mut FsNode<'_>, _dst_path: &str) -> FsVfsResult<FsNodeCounts> {
        if !self.create_mode {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()?;
        let mut injector = TarInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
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
            "TAR archives are sequential write-once; use TarVfs::new_mut for creation",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let len = io.total_size().unwrap_or(0);
        let meta = TarMeta::new(len, None)?;
        let mut checker = TarChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
