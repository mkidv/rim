// SPDX-License-Identifier: MIT

//! ISO 9660 Virtual Filesystem (`IsoVfs<IO>`) and strict registry driver (`IsoFsDriver`).

pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

pub use read_ops::{ElToritoBootEntry, IsoResolvedEntry};

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::IsoChecker;
use crate::core::checker::VerifyReport;
use crate::core::injector::FsTreeInjector;
use crate::core::normalize_fs_path;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::resolver::path_index::PathIndex;
use crate::core::vfs::{
    AbortOutcome, ArchiveMutationState, DEFAULT_STAGING_BUDGET, FsDriver, FsVfs, FsVfsError,
    FsVfsMut, FsVfsResult, MutationState, PayloadStore, ProbeMatch, StagedEntry, VfsCapabilities,
    VfsDirEntry, VfsMutationGuard, VfsStat,
};
use crate::injector::IsoInjector;
use crate::meta::IsoMeta;
use crate::types::{ISO_SECTOR_SIZE, ISO_STANDARD_ID, VD_PRIMARY};

/// Unified generic ISO 9660 / Joliet / Rock Ridge VFS structure.
///
/// - `IsoVfs::open(io)` / `IsoVfs::new(io, meta)`: read-only image navigation (`can_read = true`).
/// - `IsoVfs::new_mut(io, meta)`: global-layout batch mastering (`can_write = true, can_batch = true`).
/// - `IsoVfs::open_editable(io)` / `IsoVfs::open_mut_into(io, dst)`: full CRUD remastering on an
///   existing ISO 9660 / Joliet / Rock Ridge / El Torito (BIOS/EFI) image with bounded staging,
///   read-your-own-writes in `Ready` state, `O(k)` batch abort, fail-closed refusal of hybrid
///   MBR/GPT or unsupported boot layouts, and non-destructive streaming [`IsoVfs::rebuild_to`].
pub struct IsoVfs<IO> {
    io: IO,
    meta: IsoMeta,
    create_mode: bool,
    guard: VfsMutationGuard,
    cached_index: Option<PathIndex<IsoResolvedEntry>>,
    staging: Option<ArchiveMutationState<'static, IsoResolvedEntry>>,
    output: Option<Box<dyn RimIO>>,
    last_rebuilt_size: Option<u64>,
}

impl<IO> IsoVfs<IO> {
    pub fn new(io: IO, meta: IsoMeta) -> Self {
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

    pub fn new_mut(io: IO, meta: IsoMeta) -> Self {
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

    /// Configures the in-memory staging budget in bytes for editable ISO sessions
    /// (default: [`DEFAULT_STAGING_BUDGET`] = 16 MiB).
    pub fn with_staging_limit(mut self, max_bytes: u64) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = PayloadStore::bounded_mem(max_bytes);
        }
        self
    }

    /// Configures a custom [`PayloadStore`] (e.g. external scratch `RimIO`) for editable ISO sessions.
    pub fn with_staging_store(mut self, store: PayloadStore<'static>) -> Self {
        if let Some(staging) = self.staging.as_mut() {
            staging.store = store;
        }
        self
    }

    /// Returns the exact logical ISO image size written by the last [`IsoVfs::rebuild_to`] or `sync()`.
    #[inline]
    pub fn last_rebuilt_size(&self) -> Option<u64> {
        self.last_rebuilt_size
    }

    #[inline]
    pub fn meta(&self) -> &IsoMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }

    /// Consumes this VFS and returns the attached output backend (if opened via [`IsoVfs::open_mut_into`]).
    #[inline]
    pub fn into_output(self) -> Option<Box<dyn RimIO>> {
        self.output
    }
}

impl<IO: RimRead> IsoVfs<IO> {
    /// Opens an ISO 9660 image lazily by validating only the Primary Volume Descriptor (sector 16).
    ///
    /// The full directory tree index is built on demand on the first lookup (`stat`, `read_dir`,
    /// `open_file`, or `read_link`).
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let len = io.total_size().unwrap_or(0);
        let meta = IsoMeta::new(len, None)?;
        read_ops::validate_pvd(&mut io)?;
        Ok(Self::new(io, meta))
    }

    /// Opens an existing ISO 9660 image in editable remastering mode.
    ///
    /// Inspects volume descriptors and El Torito boot entries to preserve Joliet, Rock Ridge,
    /// and standard BIOS/EFI no-emulation boot images. Fails closed (`FsVfsError::Unsupported`)
    /// on hybrid MBR/GPT boot layouts or unpreservable boot catalogs (never strips boot silently).
    pub fn open_editable(mut io: IO) -> FsVfsResult<Self> {
        let meta = read_ops::inspect_editable_iso(&mut io)?;
        let base_index = read_ops::load_index(&mut io)?;

        let mut staged_index = PathIndex::new();
        for (path, entry) in base_index.iter() {
            staged_index.insert_with_kind(path, StagedEntry::Existing(entry.clone()), entry.is_dir);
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

    /// Opens an existing ISO 9660 image in dual-IO editable mode where `sync()` and `commit_batch()`
    /// non-destructively remaster the modified tree into `dst` without modifying `io`.
    pub fn open_mut_into(io: IO, dst: Box<dyn RimIO>) -> FsVfsResult<Self> {
        let mut vfs = Self::open_editable(io)?;
        vfs.output = Some(dst);
        Ok(vfs)
    }

    fn ensure_index(&mut self) -> FsVfsResult<&PathIndex<IsoResolvedEntry>> {
        if self.cached_index.is_none() {
            self.cached_index = Some(read_ops::load_index(&mut self.io)?);
        }
        Ok(self.cached_index.as_ref().unwrap())
    }

    /// Locates the EFI boot entry in the El Torito Boot Catalog if present.
    pub fn el_torito_efi_boot_entry(&mut self) -> FsVfsResult<Option<ElToritoBootEntry>> {
        Ok(read_ops::el_torito_efi_boot_entry(&mut self.io)?)
    }

    /// Opens the EFI El Torito boot image as a lazy streaming `RimRead` without whole-image memory allocation.
    pub fn open_el_torito_efi_image(&mut self) -> FsVfsResult<Option<Box<dyn RimRead + '_>>> {
        Ok(read_ops::open_el_torito_efi_image(&mut self.io)?)
    }

    /// Remasters the current logical ISO tree (original entries + staged mutations + preserved
    /// Joliet/Rock Ridge/El Torito boot images) into `dst` in streaming mode.
    ///
    /// Returns the exact logical size in bytes written to `dst`.
    pub fn rebuild_to(&mut self, dst: &mut dyn RimIO) -> FsVfsResult<u64> {
        if self.staging.is_none() {
            return Err(FsVfsError::Unsupported(
                "rebuild_to requires an editable ISO session (open_editable / open_mut_into)",
            ));
        }
        let staging = self.staging.as_mut().unwrap();
        staging.guard.ensure_not_poisoned()?;

        let mut meta = self.meta.clone();
        meta.total_size = dst.total_size().unwrap_or(0);
        let res = {
            let mut view = StagedIsoVfsView {
                src: &mut self.io,
                staging,
            };
            let mut injector = IsoInjector::new(dst, &meta)?;
            injector
                .inject_tree_from_vfs_with_size(&mut view, "/*")
                .map_err(FsVfsError::from)
        };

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

fn entry_stat_from_iso(entry: &IsoResolvedEntry) -> VfsStat {
    let mut attr = if entry.is_dir {
        FileAttributes::new_dir()
    } else if entry.is_symlink {
        FileAttributes::new_symlink()
    } else {
        FileAttributes::new_file()
    };
    attr.hidden = entry.is_hidden;
    attr.mode = entry.mode;
    attr.uid = entry.uid;
    attr.gid = entry.gid;
    attr.modified = entry.modified;

    if entry.is_dir {
        VfsStat::new_dir(attr)
    } else if entry.is_symlink {
        VfsStat::new_symlink(entry.symlink_target.as_ref().map(|s| s.len() as u64), attr)
    } else {
        VfsStat::new_file(entry.size, attr)
    }
}

fn entry_stat_from_staged(entry: &StagedEntry<IsoResolvedEntry>) -> VfsStat {
    match entry {
        StagedEntry::Existing(iso) => entry_stat_from_iso(iso),
        StagedEntry::Dir { attr } => VfsStat::new_dir(attr.clone()),
        StagedEntry::File { slice, attr } => VfsStat::new_file(slice.len, attr.clone()),
        StagedEntry::Symlink { target, attr } => {
            VfsStat::new_symlink(Some(target.len() as u64), attr.clone())
        }
    }
}

/// Internal read-only VFS view over `ArchiveMutationState` used by `IsoInjector::inject_tree_from_vfs`
/// during `rebuild_to` / `commit_batch` (bypasses `BatchActive` read guard safely).
struct StagedIsoVfsView<'a, IO: RimRead> {
    src: &'a mut IO,
    staging: &'a mut ArchiveMutationState<'static, IsoResolvedEntry>,
}

impl<IO: RimRead> FsVfs for StagedIsoVfsView<'_, IO> {
    fn identifier(&self) -> &'static str {
        "ISO9660-STAGED"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(false, true)
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let norm = normalize_fs_path(path);
        let trimmed = norm.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        if let Some(entry) = self.staging.index.get(trimmed) {
            return Ok(entry_stat_from_staged(entry));
        }
        if self.staging.index.is_dir(trimmed) {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        Err(FsVfsError::NotFound)
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let clean = normalize_fs_path(path);
        let trimmed = clean.trim_end_matches('/');
        if !trimmed.is_empty() && !self.staging.index.is_dir(trimmed) {
            if self.staging.index.contains_path(trimmed) {
                return Err(FsVfsError::NotADirectory);
            }
            return Err(FsVfsError::NotFound);
        }
        self.staging
            .index
            .children(trimmed)
            .ok_or(FsVfsError::NotFound)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let clean = normalize_fs_path(path);
        let trimmed = clean.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsVfsError::IsADirectory);
        }
        let entry = self
            .staging
            .index
            .get(trimmed)
            .cloned()
            .ok_or(FsVfsError::NotFound)?;
        match entry {
            StagedEntry::Dir { .. } => Err(FsVfsError::IsADirectory),
            StagedEntry::File { slice, .. } => self.staging.store.open_slice(slice),
            StagedEntry::Symlink { target, .. } => {
                Ok(Box::new(rimio::prelude::VecRimIO::new(target.into_bytes())))
            }
            StagedEntry::Existing(iso) => {
                if iso.is_dir {
                    return Err(FsVfsError::IsADirectory);
                }
                let phys_off = (iso.lba as u64)
                    .checked_mul(ISO_SECTOR_SIZE as u64)
                    .ok_or(FsVfsError::InvalidState("ISO LBA overflow"))?;
                Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
                    &mut *self.src,
                    phys_off,
                    iso.size,
                )))
            }
        }
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let clean = normalize_fs_path(path);
        let trimmed = clean.trim_end_matches('/');
        let entry = self
            .staging
            .index
            .get(trimmed)
            .ok_or(FsVfsError::NotFound)?;
        match entry {
            StagedEntry::Symlink { target, .. } => Ok(target.clone()),
            StagedEntry::Existing(iso) => iso
                .symlink_target
                .clone()
                .ok_or(FsVfsError::InvalidPath("Entry is not a symlink")),
            _ => Err(FsVfsError::InvalidPath("Entry is not a symlink")),
        }
    }
}

impl<IO: RimRead> FsVfs for IsoVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ISO9660"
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
                case_sensitive: false,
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
                case_sensitive: false,
                supports_symlinks: true,
            }
        } else {
            VfsCapabilities::read_only(false, true)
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
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        let attr = read_ops::read_attributes(index, path)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            let target_len = read_ops::read_link(index, path)
                .ok()
                .map(|s| s.len() as u64);
            Ok(VfsStat::new_symlink(target_len, attr))
        } else {
            let (_, size) = read_ops::file_extent(index, path)?;
            Ok(VfsStat::new_file(size, attr))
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
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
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
                    StagedEntry::Existing(iso) => {
                        if iso.is_dir {
                            return Err(FsVfsError::IsADirectory);
                        }
                        let phys_off = (iso.lba as u64)
                            .checked_mul(ISO_SECTOR_SIZE as u64)
                            .ok_or(FsVfsError::InvalidState("ISO LBA overflow"))?;
                        Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
                            &mut self.io,
                            phys_off,
                            iso.size,
                        )))
                    }
                }
            }
            None => {
                if self.create_mode {
                    return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
                }
                if self.cached_index.is_none() {
                    self.cached_index = Some(read_ops::load_index(&mut self.io)?);
                }
                let (phys_offset, size) = {
                    let index = self.cached_index.as_ref().unwrap();
                    read_ops::file_extent(index, path)?
                };
                Ok(Box::new(rimio::extent::ExtentRimRead::from_contiguous(
                    &mut self.io,
                    phys_offset,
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
                StagedEntry::Existing(iso) => iso
                    .symlink_target
                    .clone()
                    .ok_or(FsVfsError::InvalidPath("Entry is not a symlink")),
                _ => Err(FsVfsError::InvalidPath("Entry is not a symlink")),
            };
        }

        if self.create_mode {
            return Err(FsVfsError::Unsupported("ISO create-only VFS cannot read"));
        }
        let index = self.ensure_index()?;
        Ok(read_ops::read_link(index, path)?)
    }
}

impl<IO: RimIO> FsVfsMut for IsoVfs<IO> {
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
                "ISO 9660 requires open_editable/open_mut_into for incremental create_dir",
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
                "ISO 9660 requires open_editable/open_mut_into for incremental write_file",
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
                "ISO 9660 requires open_editable/open_mut_into for incremental write_symlink",
            ));
        };
        staging.write_symlink(path, target, attr)
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ISO 9660 requires open_editable/open_mut_into for removal",
            ));
        };
        staging.remove(path)
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        let Some(staging) = self.staging.as_mut() else {
            return Err(FsVfsError::Unsupported(
                "ISO 9660 requires open_editable/open_mut_into for rename",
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
                "Use open_editable/open_mut_into or import_tree/import_node for ISO batching",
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
            "ISO 9660 requires a separate output backend; use IsoVfs::open_mut_into / rebuild_to",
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
