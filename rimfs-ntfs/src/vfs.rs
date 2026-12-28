// SPDX-License-Identifier: MIT

//! NTFS 3.1 Virtual Filesystem (`NtfsVfs<IO>`) and modular registry driver (`NtfsFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::FsTreeResolver;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::utils::path_utils::join_paths;
use crate::core::vfs::{
    AbortOutcome, DirEntry, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState,
    ProbeMatch, VfsAsResolver, VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::injector::NtfsInjector;
use crate::meta::NtfsMeta;
use crate::resolver::NtfsResolver;

/// Unified generic NTFS 3.1 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for NtfsVfs<IO>`: read-only navigation, cached MFT/dir listing.
/// - `impl<IO: RimIO> FsVfsMut for NtfsVfs<IO>`: batch tree/node imports delegating to `NtfsInjector`.
pub struct NtfsVfs<IO> {
    io: IO,
    meta: NtfsMeta,
    writable: bool,
    guard: VfsMutationGuard,
}

impl<IO> NtfsVfs<IO> {
    pub fn new(io: IO, meta: NtfsMeta) -> Self {
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
        }
    }

    pub fn new_mut(io: IO, meta: NtfsMeta) -> Self {
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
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
                can_delete: false,
                can_rename: false,
                can_replace: false,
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
        // Reuse a single NtfsResolver (with MFT & dir B-tree cache) across the listing.
        let mut resolver = NtfsResolver::new(&mut self.io, &self.meta);
        let names = resolver.read_dir(path)?;
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            let child = join_paths(path, &name);
            let attr = resolver.read_attributes(&child)?;
            let stat = if attr.is_dir() {
                VfsStat::new_dir(attr)
            } else {
                let mut f = resolver.open_file(&child)?;
                let size = f.total_size().map_err(FsVfsError::IO)?;
                VfsStat::new_file(size, attr)
            };
            entries.push(DirEntry { name, stat });
        }
        Ok(entries)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.guard.ensure_not_poisoned()?;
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

impl<IO: RimIO> NtfsVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()
    }
}

impl<IO: RimIO> FsVfsMut for NtfsVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, _path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "Single-path create_dir() is not yet implemented on NTFS; use import_tree/import_node",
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
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "Single-path write_file() is not yet implemented on NTFS; use import_tree/import_node",
        ))
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "remove() is not yet implemented on NTFS",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "rename() is not yet implemented on NTFS",
        ))
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if let Err(e) = self.io.flush() {
            self.guard.poison();
            return Err(FsVfsError::IO(e));
        }
        Ok(())
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "Manual begin_batch() is not yet implemented on NTFS; use import_tree/import_node",
        ))
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::InvalidState("No active batch to commit"))
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        Err(FsVfsError::InvalidState("No active batch to abort"))
    }

    fn import_tree(
        &mut self,
        src: &mut dyn FsVfs,
        src_path: &str,
        dst_path: &str,
    ) -> FsVfsResult<FsNodeCounts> {
        self.ensure_writable()?;
        let trimmed = dst_path.trim().trim_matches('/');
        if !trimmed.is_empty() {
            return Err(FsVfsError::Unsupported(
                "NTFS batch import currently targets volume root '/'",
            ));
        }
        let mut bridge = VfsAsResolver(src);
        let mut injector = NtfsInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree_from_resolver(&mut bridge, src_path) {
            Ok(counts) => Ok(counts),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
    }

    fn import_node(&mut self, node: &mut FsNode<'_>, dst_path: &str) -> FsVfsResult<FsNodeCounts> {
        self.ensure_writable()?;
        let trimmed = dst_path.trim().trim_matches('/');
        if !trimmed.is_empty() {
            return Err(FsVfsError::Unsupported(
                "NTFS batch import currently targets volume root '/'",
            ));
        }
        let mut injector = NtfsInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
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
