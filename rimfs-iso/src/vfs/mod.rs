// SPDX-License-Identifier: MIT

//! ISO 9660 Virtual Filesystem (`IsoVfs<IO>`) and strict registry driver (`IsoFsDriver`).

pub(crate) mod read_ops;

pub use read_ops::{ElToritoBootEntry, IsoResolvedEntry};

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::IsoChecker;
use crate::core::checker::VerifyReport;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::resolver::path_index::PathIndex;
use crate::core::vfs::{
    AbortOutcome, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState, ProbeMatch,
    VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::injector::IsoInjector;
use crate::meta::IsoMeta;
use crate::types::{ISO_SECTOR_SIZE, ISO_STANDARD_ID, VD_PRIMARY};
use read_ops::IsoResolver;

/// Unified generic ISO 9660 / Joliet / Rock Ridge VFS structure.
///
/// - `IsoVfs::open(io)` / `IsoVfs::new(io, meta)`: read-only image navigation (`can_read = true`).
/// - `IsoVfs::new_mut(io, meta)`: global-layout batch mastering (`can_write = true, can_batch = true`).
pub struct IsoVfs<IO> {
    io: IO,
    meta: IsoMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<IsoResolvedEntry>>,
}

impl<IO> IsoVfs<IO> {
    pub fn new(io: IO, meta: IsoMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
    }

    pub fn new_mut(io: IO, meta: IsoMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: true,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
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
        let index = IsoResolver::try_new(&mut io, &meta)?.into_index();
        Ok(Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: Some(index),
        })
    }

    /// Runs `f` with a resolver backed by the lazily cached ISO directory index.
    fn with_resolver<T>(
        &mut self,
        f: impl FnOnce(&mut IsoResolver<'_, IO>) -> FsVfsResult<T>,
    ) -> FsVfsResult<T> {
        let mut resolver = match self.cached_index.take() {
            Some(index) => IsoResolver::from_index(&mut self.io, &self.meta, index),
            None => IsoResolver::try_new(&mut self.io, &self.meta)?,
        };
        let res = f(&mut resolver);
        self.cached_index = Some(resolver.into_index());
        res
    }

    /// Locates the EFI boot entry in the El Torito Boot Catalog if present.
    pub fn el_torito_efi_boot_entry(&mut self) -> FsVfsResult<Option<ElToritoBootEntry>> {
        Ok(read_ops::el_torito_efi_boot_entry(&mut self.io)?)
    }

    /// Opens the EFI El Torito boot image as a lazy streaming `RimRead` without whole-image memory allocation.
    pub fn open_el_torito_efi_image(&mut self) -> FsVfsResult<Option<Box<dyn RimRead + '_>>> {
        Ok(read_ops::open_el_torito_efi_image(&mut self.io)?)
    }
}

impl<IO: RimRead> FsVfs for IsoVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ISO9660"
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
                case_sensitive: false,
                supports_symlinks: true,
            }
        } else {
            VfsCapabilities::read_only(false, true)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        self.with_resolver(|resolver| {
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                Ok(VfsStat::new_dir(attr))
            } else if attr.is_symlink() {
                let target_len = resolver.read_link(path).ok().map(|s| s.len() as u64);
                Ok(VfsStat::new_symlink(target_len, attr))
            } else {
                let (_, size) = resolver.file_extent(path)?;
                Ok(VfsStat::new_file(size, attr))
            }
        })
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        self.with_resolver(|resolver| Ok(resolver.read_dir(path)?))
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        let (phys_offset, size) = self.with_resolver(|resolver| Ok(resolver.file_extent(path)?))?;
        Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
            &mut self.io,
            phys_offset,
            size,
        )))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        self.with_resolver(|resolver| Ok(resolver.read_link(path)?))
    }
}

impl<IO: RimIO> FsVfsMut for IsoVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, _path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ISO 9660 mastering requires global layout; use import_tree/import_node",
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
            "ISO 9660 mastering requires global layout; use import_tree/import_node",
        ))
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ISO 9660 does not support in-place removal",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ISO 9660 does not support in-place rename",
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
            "Use import_tree/import_node for ISO 9660 mastering",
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
        let mut injector = IsoInjector::new(&mut self.io, &self.meta)?;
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
        let mut injector = IsoInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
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
            "ISO 9660 is a read-only mastering format; use IsoVfs::new_mut for creation",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let len = io.total_size().unwrap_or(0);
        let meta = IsoMeta::new(len, None)?;
        let mut checker = IsoChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
