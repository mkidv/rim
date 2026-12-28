// SPDX-License-Identifier: MIT

//! ZIP Virtual Filesystem (`ZipVfs<IO>`) and strict registry driver (`ZipFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::ZipChecker;
use crate::core::checker::VerifyReport;
use crate::core::errors::{FsError, FsResolverResult};
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::resolver::{FsTreeResolver, PathIndex};
use crate::core::vfs::{
    AbortOutcome, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState, ProbeMatch,
    VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::injector::ZipInjector;
use crate::meta::ZipMeta;
#[cfg(feature = "deflate")]
use crate::resolver::DeflateStreamingReader;
use crate::resolver::{Crc32StoredReader, ZipResolver, ZipStreamSpec};
use crate::types::ZipEntry;

/// Unified generic ZIP archive VFS structure.
///
/// - `ZipVfs::open(io)` / `ZipVfs::new(io, meta)`: read-only archive navigation (`can_read = true`),
///   lazily caching the parsed Central Directory index across calls.
/// - `ZipVfs::new_mut(io, meta)`: sequential batch creation (`can_write = true, can_batch = true`).
pub struct ZipVfs<IO> {
    io: IO,
    meta: ZipMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<ZipEntry>>,
}

impl<IO> ZipVfs<IO> {
    pub fn new(io: IO, meta: ZipMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
    }

    pub fn new_mut(io: IO, meta: ZipMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: true,
            guard: VfsMutationGuard::new(),
            cached_index: None,
        }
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

    fn with_resolver<T>(
        &mut self,
        f: impl FnOnce(&mut ZipResolver<'_, IO>) -> FsResolverResult<T>,
    ) -> FsVfsResult<T> {
        let mut resolver = match self.cached_index.take() {
            Some(idx) => ZipResolver::from_index(&mut self.io, &self.meta, idx),
            None => ZipResolver::try_new(&mut self.io, &self.meta)?,
        };
        let res = f(&mut resolver);
        self.cached_index = Some(resolver.into_index());
        Ok(res?)
    }
}

impl<IO: RimRead> FsVfs for ZipVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ZIP"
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
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        let (attr, size) = self.with_resolver(|r| r.stat_cached(path))?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            Ok(VfsStat::new_symlink(size, attr))
        } else {
            Ok(VfsStat::new_file(size.unwrap_or(0), attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        self.with_resolver(|r| r.read_dir(path))
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        let spec = self.with_resolver(|r| r.file_stream_spec(path))?;
        match spec {
            ZipStreamSpec::Empty => Ok(Box::new(rimio::SliceRimIO::new(&[]))),
            ZipStreamSpec::Stored {
                data_offset,
                size,
                crc32,
            } => Ok(Box::new(Crc32StoredReader::new(
                &mut self.io,
                data_offset,
                size,
                crc32,
            ))),
            #[cfg(feature = "deflate")]
            ZipStreamSpec::Deflate {
                data_offset,
                compressed_size,
                uncompressed_size,
                crc32,
            } => Ok(Box::new(DeflateStreamingReader::new(
                &mut self.io,
                data_offset,
                compressed_size,
                uncompressed_size,
                crc32,
            ))),
        }
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        self.with_resolver(|r| r.read_link(path))
    }
}

impl<IO: RimIO> FsVfsMut for ZipVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, _path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ZIP archives are sequential write-once; use import_tree/import_node",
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
            "ZIP archives are sequential write-once; use import_tree/import_node",
        ))
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ZIP archives do not support in-place removal",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "ZIP archives do not support in-place rename",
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
            "Use import_tree/import_node for sequential ZIP creation",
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
        let mut injector = ZipInjector::new(&mut self.io, &self.meta)?;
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
        let mut injector = ZipInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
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
            "ZIP archives are sequential write-once; use ZipVfs::new_mut for creation",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ZipMeta::from_io(io)?;
        let mut checker = ZipChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
