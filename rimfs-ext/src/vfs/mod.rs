// SPDX-License-Identifier: MIT

//! ext2/3/4 Virtual Filesystem (`ExtVfs<IO>`) and modular registry driver (`ExtFsDriver`).

mod mut_ops;
pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::ExtChecker;
use crate::constant::EXT_ROOT_INODE;
use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::resolver::walker::{WalkerDataSource, walk_path};
use crate::core::resolver::{FileAttributes, FsResolverResult};
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsDirEntry,
    VfsMutationGuard, VfsStat,
};
use crate::meta::ExtMeta;
use read_ops::ExtDirEntry;

/// Unified generic ext2/3/4 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for ExtVfs<IO>`: read-only navigation, streaming, symlinks.
/// - `impl<IO: RimIO> FsVfsMut for ExtVfs<IO>`: full interactive CRUD (`create_dir`, `write_file` with replace, `remove`, `rename`), batch mode, and tree/node imports.
pub struct ExtVfs<IO> {
    io: IO,
    meta: ExtMeta,
    writable: bool,
    guard: VfsMutationGuard,
    batch_dirty: bool,
}

impl<IO> ExtVfs<IO> {
    pub fn new(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
        }
    }

    pub fn new_mut(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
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

    pub(crate) fn resolve_entry_info(&mut self, path: &str) -> FsVfsResult<(bool, u32, usize)> {
        match walk_path(self, path)? {
            Some(entry) => {
                let inode_buf = read_ops::read_inode(&mut self.io, &self.meta, entry.inode)?;
                let size = read_ops::inode_size(&inode_buf) as usize;
                Ok((entry.is_dir(), entry.inode, size))
            }
            None => Ok((true, EXT_ROOT_INODE, 0)),
        }
    }
}

impl<IO: RimRead> WalkerDataSource for ExtVfs<IO> {
    type Entry = ExtDirEntry;
    type NodeId = u32;

    fn root_node(&self) -> Self::NodeId {
        EXT_ROOT_INODE
    }

    fn find_entry(
        &mut self,
        dir_inode: Self::NodeId,
        name: &str,
    ) -> FsResolverResult<Option<Self::Entry>> {
        read_ops::find_in_dir(&mut self.io, &self.meta, dir_inode, name)
    }

    fn is_dir(&self, entry: &Self::Entry) -> bool {
        entry.is_dir()
    }

    fn entry_node(&self, entry: &Self::Entry) -> Self::NodeId {
        entry.inode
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
                can_delete: true,
                can_rename: true,
                can_replace: true,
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
        let Some(entry) = walk_path(self, path)? else {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        };
        let inode_buf = read_ops::read_inode(&mut self.io, &self.meta, entry.inode)?;
        let attr = read_ops::parse_attributes(&inode_buf, entry.is_dir());
        let size = read_ops::inode_size(&inode_buf);
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            Ok(VfsStat::new_symlink(Some(size), attr))
        } else {
            Ok(VfsStat::new_file(size, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.guard.ensure_not_poisoned()?;
        let (is_dir, inode, _) = self.resolve_entry_info(path)?;
        if !is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let entries = read_ops::read_dir_entries(&mut self.io, &self.meta, inode)?;
        Ok(entries.into_iter().map(|e| e.name).collect())
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<VfsDirEntry>> {
        self.guard.ensure_not_poisoned()?;
        let (is_dir, inode, _) = self.resolve_entry_info(path)?;
        if !is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let entries = read_ops::read_dir_entries(&mut self.io, &self.meta, inode)?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let inode_buf = read_ops::read_inode(&mut self.io, &self.meta, entry.inode)?;
            let attr = read_ops::parse_attributes(&inode_buf, entry.is_dir());
            let size = if attr.is_dir() {
                None
            } else {
                Some(read_ops::inode_size(&inode_buf))
            };
            out.push(VfsDirEntry {
                name: entry.name,
                stat: VfsStat { size, attr },
            });
        }
        Ok(out)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.guard.ensure_not_poisoned()?;
        let (is_dir, inode, size) = self.resolve_entry_info(path)?;
        if is_dir {
            return Err(FsVfsError::IsADirectory);
        }
        if size == 0 {
            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
        }
        let inode_buf = read_ops::read_inode(&mut self.io, &self.meta, inode)?;
        let total_size = size as u64;
        let extents = read_ops::inode_extents(&mut self.io, &self.meta, &inode_buf, total_size)?;
        Ok(Box::new(rimio::extent::ExtentRimRead::new(
            &mut self.io,
            extents,
            total_size,
        )))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        self.guard.ensure_not_poisoned()?;
        let entry = walk_path(self, path)?.ok_or(FsVfsError::NotFound)?;
        Ok(read_ops::read_link_inode(
            &mut self.io,
            &self.meta,
            entry.inode,
        )?)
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
        let mut checker = ExtChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
