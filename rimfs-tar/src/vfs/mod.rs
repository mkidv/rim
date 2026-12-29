// SPDX-License-Identifier: MIT

//! POSIX USTAR TAR Virtual Filesystem (`TarVfs<IO>`) and strict registry driver (`TarFsDriver`).

pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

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
    AbortOutcome, ArchiveMutationState, DEFAULT_STAGING_BUDGET, FsDriver, FsVfs, FsVfsError,
    FsVfsMut, FsVfsResult, MutationState, PayloadStore, ProbeMatch, StagedEntry, VfsCapabilities,
    VfsDirEntry, VfsMutationGuard, VfsStat,
};
use crate::injector::TarInjector;
use crate::meta::TarMeta;
use crate::types::{TAR_BLOCK_SIZE, TarEntry, USTAR_MAGIC, UstarHeader, parse_octal};

/// Unified generic TAR archive VFS structure.
///
/// - `TarVfs::open(io)` / `TarVfs::new(io, meta)`: read-only archive navigation (`can_read = true`).
/// - `TarVfs::new_mut(io, meta)`: sequential batch creation (`can_write = true, can_batch = true`).
/// - `TarVfs::open_editable(io)` / `TarVfs::open_mut_into(io, dst)`: full CRUD editing on an
///   existing TAR archive with bounded staging, read-your-own-writes in `Ready` state, `O(k)`
///   batch abort, and non-destructive streaming [`TarVfs::rebuild_to`].
pub struct TarVfs<IO> {
    io: IO,
    meta: TarMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<TarEntry<'static>>>,
    staging: Option<ArchiveMutationState<'static, TarEntry<'static>>>,
    output: Option<Box<dyn RimIO>>,
    last_rebuilt_size: Option<u64>,
}

impl<IO> TarVfs<IO> {
    pub fn new(io: IO, meta: TarMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: false,
            guard: VfsMutationGuard::new(),
            cached_index: None,
            staging: None,
            output: None,
            last_rebuilt_size: None,
        }
    }

    pub fn new_mut(io: IO, meta: TarMeta) -> Self {
        Self {
            io,
            meta,
            create_mode: true,
            guard: VfsMutationGuard::new(),
            cached_index: None,
            staging: None,
            output: None,
            last_rebuilt_size: None,
        }
    }

    /// Configures the in-memory staging budget in bytes for editable TAR sessions
    /// (default: [`DEFAULT_STAGING_BUDGET`] = 16 MiB).
    pub fn with_staging_limit(mut self, max_bytes: u64) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = PayloadStore::bounded_mem(max_bytes);
        }
        self
    }

    /// Configures a custom [`PayloadStore`] (e.g. external scratch `RimIO`) for editable TAR sessions.
    pub fn with_staging_store(mut self, store: PayloadStore<'static>) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = store;
        }
        self
    }

    /// Returns the exact logical archive size written by the last [`TarVfs::rebuild_to`] or `sync()`.
    #[inline]
    pub fn last_rebuilt_size(&self) -> Option<u64> {
        self.last_rebuilt_size
    }

    #[inline]
    pub fn meta(&self) -> &TarMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }

    /// Consumes this VFS and returns the attached output backend (if opened via [`TarVfs::open_mut_into`]).
    #[inline]
    pub fn into_output(self) -> Option<Box<dyn RimIO>> {
        self.output
    }
}

impl<IO: RimRead> TarVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let len = io.total_size().unwrap_or(0);
        let meta = TarMeta::new(len, None)?;
        Ok(Self::new(io, meta))
    }

    /// Opens an existing TAR archive in editable mode (full CRUD in bounded staging +
    /// read-your-own-writes in `Ready` state). Rejects archives with unpreservable entry types
    /// (PAX extended headers, GNU sparse, hardlinks, device/FIFO nodes).
    pub fn open_editable(mut io: IO) -> FsVfsResult<Self> {
        let len = io.total_size().unwrap_or(0);
        let meta = TarMeta::new(len, None)?;
        let base_index = read_ops::load_index(&mut io)?;

        let mut staged_index = PathIndex::new();
        for (path, entry) in base_index.iter() {
            let is_dir = entry.is_dir();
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
        })
    }

    /// Opens an existing TAR archive in dual-IO editable mode where `sync()` and `commit_batch()`
    /// non-destructively stream the rebuilt archive into `dst` without modifying `io`.
    pub fn open_mut_into(io: IO, dst: Box<dyn RimIO>) -> FsVfsResult<Self> {
        let mut vfs = Self::open_editable(io)?;
        vfs.output = Some(dst);
        Ok(vfs)
    }

    fn ensure_index(&mut self) -> FsVfsResult<&PathIndex<TarEntry<'static>>> {
        if self.cached_index.is_none() {
            self.cached_index = Some(read_ops::load_index(&mut self.io)?);
        }
        Ok(self.cached_index.as_ref().unwrap())
    }

    /// Streams the current logical TAR tree (original entries + staged mutations) into `dst`
    /// without materializing payloads in RAM.
    ///
    /// Returns the exact logical size in bytes written to `dst` (including the 1024-byte trailer).
    pub fn rebuild_to(&mut self, dst: &mut dyn RimIO) -> FsVfsResult<u64> {
        if self.staging.is_none() {
            return Err(FsVfsError::Unsupported(
                "rebuild_to requires an editable TAR session (open_editable / open_mut_into)",
            ));
        }
        let staging = self.staging.as_mut().unwrap();
        staging.guard.ensure_not_poisoned()?;

        let res = rebuild_staged_tar(&mut self.io, &self.meta, staging, dst);
        match res {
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

fn entry_stat_from_tar(entry: &TarEntry<'_>) -> VfsStat {
    let attr = read_ops::entry_attributes(entry);
    if entry.is_dir() {
        VfsStat::new_dir(attr)
    } else if entry.is_symlink() {
        VfsStat::new_symlink(Some(entry.link_name.len() as u64), attr)
    } else {
        VfsStat::new_file(entry.size, attr)
    }
}

fn entry_stat_from_staged(entry: &StagedEntry<TarEntry<'static>>) -> VfsStat {
    match entry {
        StagedEntry::Existing(t) => entry_stat_from_tar(t),
        StagedEntry::Dir { attr } => VfsStat::new_dir(attr.clone()),
        StagedEntry::File { slice, attr } => VfsStat::new_file(slice.len, attr.clone()),
        StagedEntry::Symlink { target, attr } => {
            VfsStat::new_symlink(Some(target.len() as u64), attr.clone())
        }
    }
}

fn rebuild_staged_tar<IO: RimRead>(
    src_io: &mut IO,
    meta: &TarMeta,
    staging: &mut ArchiveMutationState<'_, TarEntry<'static>>,
    dst: &mut dyn RimIO,
) -> FsVfsResult<u64> {
    let mut injector = TarInjector::new(dst, meta)?;
    let keys: Vec<String> = staging.index.entries().keys().cloned().collect();

    for path in keys {
        let entry = staging
            .index
            .get(&path)
            .cloned()
            .ok_or(FsVfsError::InvalidState(
                "missing staged entry during TAR rebuild",
            ))?;
        match entry {
            StagedEntry::Existing(tar_entry) => {
                injector.copy_raw_entry(&path, &tar_entry, src_io)?;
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
    Ok(injector.bytes_written())
}

impl<IO: RimRead> FsVfs for TarVfs<IO> {
    fn identifier(&self) -> &'static str {
        "TAR"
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
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        let norm_path = normalize_fs_path(path);
        let trimmed = norm_path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        if let Some(entry) = index.get(path) {
            return Ok(entry_stat_from_tar(entry));
        }
        if index.is_dir(trimmed) {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        Err(FsVfsError::NotFound)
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
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        Ok(read_ops::read_dir(index, path)?)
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
                    StagedEntry::Existing(tar_entry) => {
                        if tar_entry.is_dir() {
                            return Err(FsVfsError::IsADirectory);
                        }
                        Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
                            &mut self.io,
                            tar_entry.data_offset,
                            tar_entry.size,
                        )))
                    }
                }
            }
            None => {
                if self.create_mode {
                    return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
                }
                if self.cached_index.is_none() {
                    self.cached_index = Some(read_ops::load_index(&mut self.io)?);
                }
                let (data_offset, size) = {
                    let index = self.cached_index.as_ref().unwrap();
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
        }
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        if let Some(staging) = self.staging.as_ref() {
            staging.ensure_readable()?;
            let clean = normalize_fs_path(path);
            let trimmed = clean.trim_end_matches('/');
            let entry = staging.index.get(trimmed).ok_or(FsVfsError::NotFound)?;
            return match entry {
                StagedEntry::Symlink { target, .. } => Ok(target.clone()),
                StagedEntry::Existing(tar_entry) => {
                    if !tar_entry.is_symlink() {
                        return Err(FsVfsError::InvalidPath("Entry is not a symlink"));
                    }
                    Ok(tar_entry.link_name.clone())
                }
                _ => Err(FsVfsError::InvalidPath("Entry is not a symlink")),
            };
        }

        if self.create_mode {
            return Err(FsVfsError::Unsupported("TAR create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        Ok(read_ops::read_link(index, path)?)
    }
}

impl<IO: RimIO> FsVfsMut for TarVfs<IO> {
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
                "TAR archives require open_editable/open_mut_into for incremental create_dir",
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
                "TAR archives require open_editable/open_mut_into for incremental write_file",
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
                "TAR archives require open_editable/open_mut_into for incremental write_symlink",
            ));
        };
        staging.write_symlink(path, target, attr)
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "TAR archives require open_editable/open_mut_into for removal",
            ));
        };
        staging.remove(path)
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "TAR archives require open_editable/open_mut_into for rename",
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
                "Use open_editable/open_mut_into or import_tree/import_node for TAR batching",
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
            "TAR archives require a separate output backend; use TarVfs::open_mut_into / rebuild_to",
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
