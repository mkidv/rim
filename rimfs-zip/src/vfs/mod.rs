// SPDX-License-Identifier: MIT

//! ZIP Virtual Filesystem (`ZipVfs<IO>`) and strict registry driver (`ZipFsDriver`).

pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::ZipChecker;
use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::injector::FsTreeInjector;
use crate::core::normalize_fs_path;
use crate::core::resolver::PathIndex;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::vfs::{
    AbortOutcome, ArchiveMutationState, DEFAULT_STAGING_BUDGET, FsDriver, FsVfs, FsVfsError,
    FsVfsMut, FsVfsResult, MutationState, PayloadStore, ProbeMatch, StagedEntry, VfsCapabilities,
    VfsDirEntry, VfsMutationGuard, VfsStat,
};
use crate::injector::ZipInjector;
use crate::meta::ZipMeta;
use crate::types::ZipEntry;
#[cfg(feature = "deflate")]
use read_ops::DeflateStreamingReader;
use read_ops::{Crc32StoredReader, DEFAULT_PAYLOAD_BUDGET, ZipStreamSpec};

/// Unified generic ZIP archive VFS structure.
///
/// - `ZipVfs::open(io)` / `ZipVfs::new(io, meta)`: read-only archive navigation (`can_read = true`),
///   lazily caching the parsed Central Directory index across calls.
/// - `ZipVfs::new_mut(io, meta)`: sequential batch creation (`can_write = true, can_batch = true`).
/// - `ZipVfs::open_editable(io)` / `ZipVfs::open_mut_into(io, dst)`: full CRUD editing on an
///   existing ZIP archive with bounded staging, read-your-own-writes in `Ready` state, `O(k)`
///   batch abort, and non-destructive streaming [`ZipVfs::rebuild_to`] that copies unchanged
///   compressed payloads without recompression.
pub struct ZipVfs<IO> {
    io: IO,
    meta: ZipMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<ZipEntry>>,
    staging: Option<ArchiveMutationState<'static, ZipEntry>>,
    output: Option<Box<dyn RimIO>>,
    last_rebuilt_size: Option<u64>,
    payload_budget: usize,
}

impl<IO> ZipVfs<IO> {
    pub fn new(io: IO, meta: ZipMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
            staging: None,
            output: None,
            last_rebuilt_size: None,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
        }
    }

    pub fn new_mut(io: IO, meta: ZipMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: true,
            guard: VfsMutationGuard::new(),
            cached_index: None,
            staging: None,
            output: None,
            last_rebuilt_size: None,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
        }
    }

    /// Limits the maximum declared uncompressed payload size allowed when opening Deflate entries.
    pub fn with_payload_budget(mut self, payload_budget: usize) -> Self {
        self.payload_budget = payload_budget;
        self
    }

    /// Configures the in-memory staging budget in bytes for editable ZIP sessions
    /// (default: [`DEFAULT_STAGING_BUDGET`] = 16 MiB).
    pub fn with_staging_limit(mut self, max_bytes: u64) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = PayloadStore::bounded_mem(max_bytes);
        }
        self
    }

    /// Configures a custom [`PayloadStore`] (e.g. external scratch `RimIO`) for editable ZIP sessions.
    pub fn with_staging_store(mut self, store: PayloadStore<'static>) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = store;
        }
        self
    }

    /// Returns the exact logical archive size written by the last [`ZipVfs::rebuild_to`] or `sync()`.
    #[inline]
    pub fn last_rebuilt_size(&self) -> Option<u64> {
        self.last_rebuilt_size
    }

    #[inline]
    pub fn meta(&self) -> &ZipMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }

    /// Consumes this VFS and returns the attached output backend (if opened via [`ZipVfs::open_mut_into`]).
    #[inline]
    pub fn into_output(self) -> Option<Box<dyn RimIO>> {
        self.output
    }
}

impl<IO: RimRead> ZipVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let total_size = io.total_size().map_err(FsVfsError::IO)?;
        let meta = ZipMeta::new(total_size, None)?;
        let index = read_ops::load_index(&mut io)?;
        Ok(Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: Some(index),
            staging: None,
            output: None,
            last_rebuilt_size: None,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
        })
    }

    /// Opens an existing ZIP archive in editable mode (full CRUD in bounded staging +
    /// read-your-own-writes in `Ready` state). Call [`ZipVfs::rebuild_to`] to persist the
    /// modified archive non-destructively to a destination backend.
    pub fn open_editable(mut io: IO) -> FsVfsResult<Self> {
        let total_size = io.total_size().map_err(FsVfsError::IO)?;
        let meta = ZipMeta::new(total_size, None)?;
        let base_index = read_ops::load_index(&mut io)?;

        let mut staged_index = PathIndex::new();
        for (path, entry) in base_index.iter() {
            let is_dir = entry.is_directory();
            staged_index.insert_with_kind(path, StagedEntry::Existing(entry.clone()), is_dir);
        }

        Ok(Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
            staging: Some(ArchiveMutationState::new(
                staged_index,
                PayloadStore::bounded_mem(DEFAULT_STAGING_BUDGET),
            )),
            output: None,
            last_rebuilt_size: None,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
        })
    }

    /// Opens an existing ZIP archive in dual-IO editable mode where `sync()` and `commit_batch()`
    /// non-destructively rebuild the modified archive into `dst` without touching `io`.
    pub fn open_mut_into(io: IO, dst: Box<dyn RimIO>) -> FsVfsResult<Self> {
        let mut vfs = Self::open_editable(io)?;
        vfs.output = Some(dst);
        Ok(vfs)
    }

    fn ensure_index(&mut self) -> FsVfsResult<()> {
        if self.cached_index.is_none() {
            self.cached_index = Some(read_ops::load_index(&mut self.io)?);
        }
        Ok(())
    }

    /// Rebuilds the current logical ZIP tree (original entries + staged mutations) into `dst`.
    ///
    /// Unchanged entries are streamed directly from the source archive via `rimio::copy_range`
    /// **without decompressing or recompressing** their payloads.
    ///
    /// Returns the exact logical size in bytes written to `dst`.
    pub fn rebuild_to(&mut self, dst: &mut dyn RimIO) -> FsVfsResult<u64> {
        if self.staging.is_none() {
            return Err(FsVfsError::Unsupported(
                "rebuild_to requires an editable ZIP session (open_editable / open_mut_into)",
            ));
        }
        let staging = self.staging.as_mut().unwrap();
        staging.guard.ensure_not_poisoned()?;

        let write_result = rebuild_staged_zip(&mut self.io, &self.meta, staging, dst);
        match write_result {
            Ok(written) => {
                staging.clear_dirty();
                self.last_rebuilt_size = Some(written);
                Ok(written)
            }
            Err(err) => {
                staging.poison();
                Err(err)
            }
        }
    }
}

fn entry_stat_from_zip(entry: &ZipEntry) -> VfsStat {
    let mut attr = if entry.is_directory() {
        FileAttributes::new_dir()
    } else if entry.is_symbolic_link() {
        FileAttributes::new_symlink()
    } else {
        FileAttributes::new_file()
    };
    attr.mode = entry.unix_mode;
    attr.uid = entry.uid;
    attr.gid = entry.gid;
    attr.modified = entry.timestamp;

    if entry.is_directory() {
        VfsStat::new_dir(attr)
    } else if entry.is_symbolic_link() {
        VfsStat::new_symlink(Some(entry.uncompressed_size), attr)
    } else {
        VfsStat::new_file(entry.uncompressed_size, attr)
    }
}

fn entry_stat_from_staged(entry: &StagedEntry<ZipEntry>) -> VfsStat {
    match entry {
        StagedEntry::Existing(z) => entry_stat_from_zip(z),
        StagedEntry::Dir { attr } => VfsStat::new_dir(attr.clone()),
        StagedEntry::File { slice, attr } => VfsStat::new_file(slice.len, attr.clone()),
        StagedEntry::Symlink { target, attr } => {
            VfsStat::new_symlink(Some(target.len() as u64), attr.clone())
        }
    }
}

fn rebuild_staged_zip<IO: RimRead>(
    src_io: &mut IO,
    meta: &ZipMeta,
    staging: &mut ArchiveMutationState<'_, ZipEntry>,
    dst: &mut dyn RimIO,
) -> FsVfsResult<u64> {
    let mut injector = ZipInjector::new(dst, meta)?;

    // Collect keys in deterministic sorted order so we can borrow `staging.store` mutably per entry.
    let keys: Vec<String> = staging.index.entries().keys().cloned().collect();
    for path in keys {
        let entry = staging
            .index
            .get(&path)
            .cloned()
            .ok_or(FsVfsError::InvalidState(
                "missing staged entry during rebuild",
            ))?;

        match entry {
            StagedEntry::Existing(zip_entry) => {
                if zip_entry.is_directory() {
                    injector.copy_raw_entry(&path, &zip_entry, src_io, 0)?;
                } else {
                    let (data_offset, _) = read_ops::get_data_location(src_io, &zip_entry)?;
                    injector.copy_raw_entry(&path, &zip_entry, src_io, data_offset)?;
                }
            }
            StagedEntry::Dir { attr } => {
                injector.write_dir(&path, &attr)?;
                injector.flush_current()?;
            }
            StagedEntry::File { slice, attr } => {
                let mut reader = staging.store.open_slice(slice)?;
                injector.write_file(&path, reader.as_mut(), slice.len, &attr)?;
            }
            StagedEntry::Symlink { target, attr } => {
                injector.write_symlink(&path, &target, &attr)?;
            }
        }
    }

    injector.flush()?;
    Ok(injector.archive_end())
}

impl<IO: RimRead> FsVfs for ZipVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ZIP"
    }

    fn capabilities(&self) -> VfsCapabilities {
        if self.staging.is_some() {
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
        } else if self.create_mode {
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
        if let Some(staging) = self.staging.as_ref() {
            staging.ensure_readable()?;
            let norm = normalize_fs_path(path);
            let trimmed = norm.trim_end_matches('/');
            if trimmed.is_empty() {
                return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
            }
            if let Some(entry) = staging.index.get(trimmed) {
                return Ok(entry_stat_from_staged(entry));
            }
            if staging.index.is_dir(trimmed) {
                return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
            }
            return Err(FsVfsError::NotFound);
        }

        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        self.ensure_index()?;
        let (attr, size) = read_ops::stat_cached(self.cached_index.as_ref().unwrap(), path)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            Ok(VfsStat::new_symlink(size, attr))
        } else {
            Ok(VfsStat::new_file(size.unwrap_or(0), attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        if let Some(staging) = self.staging.as_ref() {
            staging.ensure_readable()?;
            let clean = normalize_fs_path(path);
            let trimmed = clean.trim_end_matches('/');
            if !trimmed.is_empty() && !staging.index.is_dir(trimmed) {
                if staging.index.contains_path(trimmed) {
                    return Err(FsVfsError::NotADirectory);
                }
                return Err(FsVfsError::NotFound);
            }
            return staging.index.children(trimmed).ok_or(FsVfsError::NotFound);
        }

        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        self.ensure_index()?;
        Ok(read_ops::read_dir(
            self.cached_index.as_ref().unwrap(),
            path,
        )?)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<VfsDirEntry>> {
        if let Some(staging) = self.staging.as_ref() {
            staging.ensure_readable()?;
            let clean = normalize_fs_path(path);
            let trimmed = clean.trim_end_matches('/');
            if !trimmed.is_empty() && !staging.index.is_dir(trimmed) {
                if staging.index.contains_path(trimmed) {
                    return Err(FsVfsError::NotADirectory);
                }
                return Err(FsVfsError::NotFound);
            }
            let names = staging
                .index
                .children(trimmed)
                .ok_or(FsVfsError::NotFound)?;
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let child_path = if trimmed.is_empty() {
                    name.clone()
                } else {
                    alloc::format!("{trimmed}/{name}")
                };
                let stat = if let Some(entry) = staging.index.get(&child_path) {
                    entry_stat_from_staged(entry)
                } else {
                    VfsStat::new_dir(FileAttributes::new_dir())
                };
                out.push(VfsDirEntry { name, stat });
            }
            return Ok(out);
        }

        let names = self.read_dir(path)?;
        let clean = normalize_fs_path(path);
        let trimmed = clean.trim_end_matches('/');
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let child_path = if trimmed.is_empty() {
                name.clone()
            } else {
                alloc::format!("{trimmed}/{name}")
            };
            let stat = self.stat(&child_path)?;
            out.push(VfsDirEntry { name, stat });
        }
        Ok(out)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        match self.staging.as_mut() {
            Some(staging) => {
                staging.ensure_readable()?;
                let clean = normalize_fs_path(path);
                let trimmed = clean.trim_end_matches('/');
                if trimmed.is_empty() {
                    return Err(FsVfsError::IsADirectory);
                }
                let entry = match staging.index.get(trimmed) {
                    Some(e) => e.clone(),
                    None => {
                        if staging.index.is_dir(trimmed) {
                            return Err(FsVfsError::IsADirectory);
                        }
                        return Err(FsVfsError::NotFound);
                    }
                };
                match entry {
                    StagedEntry::Dir { .. } => Err(FsVfsError::IsADirectory),
                    StagedEntry::File { slice, .. } => staging.store.open_slice(slice),
                    StagedEntry::Symlink { target, .. } => {
                        Ok(Box::new(rimio::prelude::VecRimIO::new(target.into_bytes())))
                    }
                    StagedEntry::Existing(zip_entry) => {
                        if zip_entry.is_directory() {
                            return Err(FsVfsError::IsADirectory);
                        }
                        if zip_entry.uncompressed_size == 0 {
                            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
                        }
                        let (data_offset, _) =
                            read_ops::get_data_location(&mut self.io, &zip_entry)?;
                        match zip_entry.compression_method {
                            crate::types::METHOD_STORE => Ok(Box::new(Crc32StoredReader::new(
                                &mut self.io,
                                data_offset,
                                zip_entry.uncompressed_size,
                                zip_entry.crc32,
                            ))),
                            #[cfg(feature = "deflate")]
                            crate::types::METHOD_DEFLATE => {
                                if zip_entry.uncompressed_size > self.payload_budget as u64 {
                                    return Err(FsVfsError::Unsupported(
                                        "ZIP deflate entry exceeds payload budget",
                                    ));
                                }
                                Ok(Box::new(DeflateStreamingReader::new(
                                    &mut self.io,
                                    data_offset,
                                    zip_entry.compressed_size,
                                    zip_entry.uncompressed_size,
                                    zip_entry.crc32,
                                )))
                            }
                            _ => Err(FsVfsError::Unsupported(
                                "Unsupported ZIP compression method",
                            )),
                        }
                    }
                }
            }
            None => {
                if self.create_mode {
                    return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
                }
                if self.cached_index.is_none() {
                    self.cached_index = Some(read_ops::load_index(&mut self.io)?);
                }
                let spec = read_ops::file_stream_spec(
                    &mut self.io,
                    self.cached_index.as_ref().unwrap(),
                    path,
                    self.payload_budget,
                )?;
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
        }
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        if let Some(staging) = self.staging.as_mut() {
            staging.ensure_readable()?;
            let clean = normalize_fs_path(path);
            let trimmed = clean.trim_end_matches('/');
            let entry = staging
                .index
                .get(trimmed)
                .cloned()
                .ok_or(FsVfsError::NotFound)?;
            return match entry {
                StagedEntry::Symlink { target, .. } => Ok(target),
                StagedEntry::Existing(zip_entry) => {
                    if !zip_entry.is_symbolic_link() {
                        return Err(FsVfsError::InvalidPath("Entry is not a symlink"));
                    }
                    let mut tmp_idx = PathIndex::new();
                    tmp_idx.insert_with_kind(trimmed, zip_entry, false);
                    Ok(read_ops::read_link(
                        &mut self.io,
                        &tmp_idx,
                        trimmed,
                        self.payload_budget,
                    )?)
                }
                _ => Err(FsVfsError::InvalidPath("Entry is not a symlink")),
            };
        }

        if self.create_mode {
            return Err(FsVfsError::Unsupported("ZIP create-only VFS cannot read"));
        }
        self.ensure_index()?;
        Ok(read_ops::read_link(
            &mut self.io,
            self.cached_index.as_ref().unwrap(),
            path,
            self.payload_budget,
        )?)
    }
}

impl<IO: RimIO> FsVfsMut for ZipVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        if let Some(staging) = self.staging.as_ref() {
            staging.mutation_state()
        } else {
            self.guard.state()
        }
    }

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ZIP archives require open_editable/open_mut_into for incremental create_dir",
            ));
        };
        staging.create_dir(path, attr)
    }

    fn write_file(
        &mut self,
        path: &str,
        source: &mut dyn RimRead,
        size: u64,
        attr: &FileAttributes,
        overwrite: bool,
    ) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ZIP archives require open_editable/open_mut_into for incremental write_file",
            ));
        };
        staging.write_file(path, source, size, attr, overwrite)
    }

    fn write_symlink(
        &mut self,
        path: &str,
        target: &str,
        attr: &FileAttributes,
    ) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ZIP archives require open_editable/open_mut_into for incremental write_symlink",
            ));
        };
        staging.write_symlink(path, target, attr)
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ZIP archives require open_editable/open_mut_into for removal",
            ));
        };
        staging.remove(path)
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ZIP archives require open_editable/open_mut_into for rename",
            ));
        };
        staging.rename(from, to)
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        if self.staging.is_some() {
            let Some(mut dst) = self.output.take() else {
                let staging = self.staging.as_ref().unwrap();
                staging.guard.ensure_not_poisoned()?;
                return Ok(());
            };
            let res = self.rebuild_to(dst.as_mut());
            self.output = Some(dst);
            res.map(|_| ())
        } else if self.create_mode {
            self.guard.ensure_not_poisoned()?;
            self.io.flush().map_err(FsVfsError::IO)
        } else {
            Err(FsVfsError::ReadOnly)
        }
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "Use open_editable/open_mut_into or import_tree/import_node for ZIP batching",
            ));
        };
        staging.begin_batch()
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        if self.staging.is_none() {
            return Err(FsVfsError::InvalidState("No active batch to commit"));
        }
        {
            let staging = self.staging.as_ref().unwrap();
            if staging.guard.is_poisoned() {
                return Err(FsVfsError::Poisoned);
            }
            if !staging.guard.is_batch_active() {
                return Err(FsVfsError::InvalidState("No active batch to commit"));
            }
        }
        if self.output.is_some() {
            self.sync()?;
        }
        self.staging.as_mut().unwrap().finish_batch_commit()
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::InvalidState("No active batch to abort"));
        };
        staging.abort_batch()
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
            "ZIP archives require a separate output backend; use ZipVfs::open_mut_into / rebuild_to",
        ))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ZipMeta::from_io(io)?;
        let mut checker = ZipChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
