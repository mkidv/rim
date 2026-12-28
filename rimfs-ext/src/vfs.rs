// SPDX-License-Identifier: MIT

//! ext2/3/4 Virtual Filesystem (`ExtVfs<IO>`) and modular registry driver (`ExtFsDriver`).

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
use crate::injector::ExtInjector;
use crate::meta::ExtMeta;
use crate::resolver::ExtResolver;

/// Unified generic ext2/3/4 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for ExtVfs<IO>`: read-only navigation, streaming, symlinks.
/// - `impl<IO: RimIO> FsVfsMut for ExtVfs<IO>`: batch tree/node imports delegating to `ExtInjector`.
pub struct ExtVfs<IO> {
    io: IO,
    meta: ExtMeta,
    writable: bool,
    guard: VfsMutationGuard,
}

impl<IO> ExtVfs<IO> {
    pub fn new(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
        }
    }

    pub fn new_mut(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
        }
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

    pub fn open_mut(mut io: IO) -> FsVfsResult<Self>
    where
        IO: RimIO,
    {
        let meta = ExtMeta::from_io(&mut io)?;
        Ok(Self::new_mut(io, meta))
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
        if self.writable {
            VfsCapabilities {
                can_read: true,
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
        self.guard.ensure_not_poisoned()?;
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
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        self.guard.ensure_not_poisoned()?;
        // Reuse a single ExtResolver (and its MRU inode cache) across the whole listing.
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        let names = resolver.read_dir(path)?;
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            let child = join_paths(path, &name);
            let attr = resolver.read_attributes(&child)?;
            let stat = if attr.is_dir() {
                VfsStat::new_dir(attr)
            } else if attr.is_symlink() {
                let target_len = resolver.read_link(&child).ok().map(|s| s.len() as u64);
                VfsStat::new_symlink(target_len, attr)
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
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_link(path)?)
    }
}

impl<IO: RimIO> ExtVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()
    }
}

impl<IO: RimIO> FsVfsMut for ExtVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, _path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "Single-path create_dir() is not yet implemented on EXT; use import_tree/import_node",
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
            "Single-path write_file() is not yet implemented on EXT; use import_tree/import_node",
        ))
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "remove() is not yet implemented on EXT",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        Err(FsVfsError::Unsupported(
            "rename() is not yet implemented on EXT",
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
            "Manual begin_batch() is not yet implemented on EXT; use import_tree/import_node",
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
                "EXT batch import currently targets volume root '/'",
            ));
        }
        let mut bridge = VfsAsResolver(src);
        let mut injector = ExtInjector::new(&mut self.io, &self.meta)?;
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
                "EXT batch import currently targets volume root '/'",
            ));
        }
        let mut injector = ExtInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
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
        io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Ok(Box::new(ExtVfs::open_mut(io)?))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ExtMeta::from_io(io)?;
        let mut checker = crate::checker::ExtChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
