// SPDX-License-Identifier: MIT

//! Bounded payload staging and O(k)-undo mutable index state for archive VFS engines
//! (`rimfs-zip`, `rimfs-tar`, `rimfs-iso`).
//!
//! 100% `no_std + alloc`, `u64`-clean offsets/sizes, zero whole-archive RAM materialization.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

#[cfg(feature = "std")]
use std::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use rimio::prelude::{BoundedRimRead, RimIO, RimRead, SliceRimIO};

use crate::resolver::PathIndex;
use crate::resolver::attr::FileAttributes;
use crate::utils::path_utils::normalize_fs_path;
use crate::vfs::{
    AbortOutcome, FsVfsError, FsVfsResult, MutationState, VfsMutationGuard, split_parent_and_name,
};

/// Default in-memory staging budget (16 MiB).
pub const DEFAULT_STAGING_BUDGET: u64 = 16 * 1024 * 1024;

/// A byte range within a [`PayloadStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedSlice {
    pub offset: u64,
    pub len: u64,
}

/// Bounded storage for newly written / replaced file payloads before archive reconstruction.
///
/// Supports either:
/// - [`PayloadStore::bounded_mem`]: in-memory buffer strictly capped at `max_bytes` (default 16 MiB).
/// - [`PayloadStore::external`]: caller-provided scratch [`RimIO`] (e.g., temporary file or sparse
///   pool) for staging payloads larger than RAM without whole-file allocation.
///
/// Failed writes and aborted batches rewind the store cursor so the budget is always reclaimed.
pub enum PayloadStore<'a> {
    BoundedMem {
        data: Vec<u8>,
        max_bytes: u64,
    },
    External {
        io: Box<dyn RimIO + 'a>,
        cursor: u64,
        capacity: u64,
    },
}

impl Default for PayloadStore<'_> {
    fn default() -> Self {
        Self::bounded_mem(DEFAULT_STAGING_BUDGET)
    }
}

impl<'a> PayloadStore<'a> {
    /// Creates an in-memory staging store capped at `max_bytes`.
    pub fn bounded_mem(max_bytes: u64) -> Self {
        Self::BoundedMem {
            data: Vec::new(),
            max_bytes,
        }
    }

    /// Creates a staging store backed by an external scratch [`RimIO`].
    pub fn external(mut io: Box<dyn RimIO + 'a>) -> FsVfsResult<Self> {
        let capacity = io.total_size().map_err(FsVfsError::IO)?;
        Ok(Self::External {
            io,
            cursor: 0,
            capacity,
        })
    }

    /// Returns the number of bytes currently staged.
    #[inline]
    pub fn used_bytes(&self) -> u64 {
        match self {
            Self::BoundedMem { data, .. } => data.len() as u64,
            Self::External { cursor, .. } => *cursor,
        }
    }

    /// Returns the maximum capacity in bytes of this store.
    #[inline]
    pub fn capacity(&self) -> u64 {
        match self {
            Self::BoundedMem { max_bytes, .. } => *max_bytes,
            Self::External { capacity, .. } => *capacity,
        }
    }

    /// Captures the current staging offset for later rollback via [`PayloadStore::rewind`].
    #[inline]
    pub fn mark(&self) -> u64 {
        self.used_bytes()
    }

    /// Rewinds the staging store back to `mark`, reclaiming budget immediately.
    pub fn rewind(&mut self, mark: u64) {
        match self {
            Self::BoundedMem { data, .. } => {
                if let Ok(len) = usize::try_from(mark)
                    && len <= data.len()
                {
                    data.truncate(len);
                }
            }
            Self::External { cursor, .. } => {
                if mark <= *cursor {
                    *cursor = mark;
                }
            }
        }
    }

    /// Streams `size` bytes from `src` into the staging store using a bounded 64 KiB scratch buffer.
    ///
    /// Enforces the budget strictly before writing, and rewinds on any read/write failure so
    /// failed writes never leak staging capacity.
    pub fn append_from_reader(
        &mut self,
        src: &mut dyn RimRead,
        size: u64,
    ) -> FsVfsResult<StagedSlice> {
        let start = self.mark();
        let end = start.checked_add(size).ok_or(FsVfsError::OutOfSpace)?;
        if end > self.capacity() {
            return Err(FsVfsError::OutOfSpace);
        }
        if size == 0 {
            return Ok(StagedSlice {
                offset: start,
                len: 0,
            });
        }

        let chunk_len = (64 * 1024usize).min(usize::try_from(size).unwrap_or(64 * 1024));
        let mut scratch = vec![0u8; chunk_len];
        let mut copied = 0u64;

        match self {
            Self::BoundedMem { data, .. } => {
                let target_len = usize::try_from(end).map_err(|_| FsVfsError::OutOfSpace)?;
                data.reserve(target_len.saturating_sub(data.len()));
                while copied < size {
                    let to_read = (size - copied).min(scratch.len() as u64) as usize;
                    if let Err(err) = src.read_at(copied, &mut scratch[..to_read]) {
                        self.rewind(start);
                        return Err(FsVfsError::IO(err));
                    }
                    data.extend_from_slice(&scratch[..to_read]);
                    copied += to_read as u64;
                }
            }
            Self::External { io, cursor, .. } => {
                while copied < size {
                    let to_read = (size - copied).min(scratch.len() as u64) as usize;
                    if let Err(err) = src.read_at(copied, &mut scratch[..to_read]) {
                        *cursor = start;
                        return Err(FsVfsError::IO(err));
                    }
                    if let Err(err) = io.write_at(start + copied, &scratch[..to_read]) {
                        *cursor = start;
                        return Err(FsVfsError::IO(err));
                    }
                    copied += to_read as u64;
                    *cursor = start + copied;
                }
            }
        }

        Ok(StagedSlice {
            offset: start,
            len: size,
        })
    }

    /// Opens a streaming [`RimRead`] over a previously staged slice without copying its payload.
    pub fn open_slice<'b>(&'b mut self, slice: StagedSlice) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        if slice.len == 0 {
            return Ok(Box::new(SliceRimIO::new(&[])));
        }
        match self {
            Self::BoundedMem { data, .. } => {
                let start = usize::try_from(slice.offset)
                    .map_err(|_| FsVfsError::InvalidState("staged offset out of range"))?;
                let end = usize::try_from(
                    slice
                        .offset
                        .checked_add(slice.len)
                        .ok_or(FsVfsError::InvalidState("staged slice overflow"))?,
                )
                .map_err(|_| FsVfsError::InvalidState("staged slice out of range"))?;
                let bytes = data
                    .get(start..end)
                    .ok_or(FsVfsError::InvalidState("staged slice out of bounds"))?;
                Ok(Box::new(SliceRimIO::new(bytes)))
            }
            Self::External { io, .. } => Ok(Box::new(BoundedRimRead::new(
                io.as_mut(),
                slice.offset,
                slice.len,
            ))),
        }
    }
}

/// Entry stored inside a mutable archive [`PathIndex`].
#[derive(Debug, Clone)]
pub enum StagedEntry<Base> {
    /// Unmodified entry backed by the original source archive.
    Existing(Base),
    /// Newly created or replaced regular file whose bytes live in [`PayloadStore`].
    File {
        slice: StagedSlice,
        attr: FileAttributes,
    },
    /// Newly created directory.
    Dir { attr: FileAttributes },
    /// Newly created symbolic link.
    Symlink {
        target: String,
        attr: FileAttributes,
    },
}

impl<Base> StagedEntry<Base> {
    #[inline]
    pub fn is_staged_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }
}

enum UndoOp<Base> {
    RemoveInserted {
        path: String,
    },
    RestoreEntry {
        path: String,
        entry: Option<StagedEntry<Base>>,
        was_dir: bool,
    },
    UndoRename {
        from: String,
        to: String,
    },
}

/// Shared mutable index + bounded payload staging + O(k) batch undo log for archive VFS engines.
///
/// - In [`MutationState::Ready`]: reads immediately observe staged mutations (*read-your-own-writes*).
/// - In [`MutationState::BatchActive`]: reads are rejected by [`VfsMutationGuard::ensure_readable`]
///   with [`FsVfsError::InvalidState`], matching FAT/ExFAT/EXT/NTFS.
/// - On [`ArchiveMutationState::abort_batch`]: replays the `O(k)` undo log and rewinds the
///   [`PayloadStore`] cursor, returning [`AbortOutcome::Clean`] without cloning the whole `PathIndex`.
pub struct ArchiveMutationState<'a, Base> {
    pub index: PathIndex<StagedEntry<Base>>,
    pub store: PayloadStore<'a>,
    pub guard: VfsMutationGuard,
    dirty: bool,
    batch_store_mark: Option<u64>,
    batch_dirty_before: bool,
    batch_undo: Vec<UndoOp<Base>>,
}

impl<'a, Base> ArchiveMutationState<'a, Base> {
    /// Creates a new mutation state from an existing archive index and a [`PayloadStore`].
    pub fn new(index: PathIndex<StagedEntry<Base>>, store: PayloadStore<'a>) -> Self {
        Self {
            index,
            store,
            guard: VfsMutationGuard::new(),
            dirty: false,
            batch_store_mark: None,
            batch_dirty_before: false,
            batch_undo: Vec::new(),
        }
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[inline]
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    #[inline]
    pub fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    #[inline]
    pub fn ensure_readable(&self) -> FsVfsResult<()> {
        self.guard.ensure_readable()
    }

    #[inline]
    pub fn poison(&mut self) {
        self.guard.poison();
    }

    fn ensure_parent_dir(&self, norm_path: &str) -> FsVfsResult<()> {
        let (parent, _) = split_parent_and_name(norm_path)?;
        let parent_norm = normalize_fs_path(&parent);
        if !parent_norm.is_empty() && !self.index.is_dir(parent_norm) {
            if self.index.contains_path(parent_norm) {
                return Err(FsVfsError::NotADirectory);
            }
            return Err(FsVfsError::NotFound);
        }
        Ok(())
    }

    pub fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let norm = normalize_fs_path(path).trim_end_matches('/').to_string();
        if norm.is_empty() {
            return Err(FsVfsError::AlreadyExists);
        }
        self.ensure_parent_dir(&norm)?;
        if self.index.contains_path(&norm) {
            return Err(FsVfsError::AlreadyExists);
        }

        let mut dir_attr = attr.clone();
        dir_attr.kind = crate::resolver::attr::NodeKind::Directory;
        self.index
            .insert_with_kind(&norm, StagedEntry::Dir { attr: dir_attr }, true);
        if self.guard.is_batch_active() {
            self.batch_undo.push(UndoOp::RemoveInserted { path: norm });
        }
        self.dirty = true;
        Ok(())
    }

    pub fn write_file(
        &mut self,
        path: &str,
        source: &mut dyn RimRead,
        size: u64,
        attr: &FileAttributes,
        overwrite: bool,
    ) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let norm = normalize_fs_path(path).trim_end_matches('/').to_string();
        if norm.is_empty() {
            return Err(FsVfsError::IsADirectory);
        }
        self.ensure_parent_dir(&norm)?;

        let existed = self.index.contains_path(&norm);
        if existed {
            if self.index.is_dir(&norm) {
                return Err(FsVfsError::IsADirectory);
            }
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
        }

        let slice = self.store.append_from_reader(source, size)?;
        let prev = if existed {
            self.index.remove_entry(&norm).ok().flatten()
        } else {
            None
        };

        let mut file_attr = attr.clone();
        file_attr.kind = crate::resolver::attr::NodeKind::Regular;
        self.index.insert_with_kind(
            &norm,
            StagedEntry::File {
                slice,
                attr: file_attr,
            },
            false,
        );

        if self.guard.is_batch_active() {
            if existed {
                self.batch_undo.push(UndoOp::RestoreEntry {
                    path: norm,
                    entry: prev,
                    was_dir: false,
                });
            } else {
                self.batch_undo.push(UndoOp::RemoveInserted { path: norm });
            }
        }
        self.dirty = true;
        Ok(())
    }

    pub fn write_symlink(
        &mut self,
        path: &str,
        target: &str,
        attr: &FileAttributes,
    ) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let norm = normalize_fs_path(path).trim_end_matches('/').to_string();
        if norm.is_empty() {
            return Err(FsVfsError::InvalidPath("cannot create symlink at root"));
        }
        self.ensure_parent_dir(&norm)?;
        if self.index.contains_path(&norm) {
            return Err(FsVfsError::AlreadyExists);
        }

        let mut link_attr = attr.clone();
        link_attr.kind = crate::resolver::attr::NodeKind::Symlink;
        self.index.insert_with_kind(
            &norm,
            StagedEntry::Symlink {
                target: target.to_string(),
                attr: link_attr,
            },
            false,
        );
        if self.guard.is_batch_active() {
            self.batch_undo.push(UndoOp::RemoveInserted { path: norm });
        }
        self.dirty = true;
        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let norm = normalize_fs_path(path).trim_end_matches('/').to_string();
        if norm.is_empty() {
            return Err(FsVfsError::InvalidPath("cannot remove root directory"));
        }
        let was_dir = self.index.is_dir(&norm);
        let removed = self.index.remove_entry(&norm).map_err(|msg| match msg {
            "not found" => FsVfsError::NotFound,
            "directory not empty" => FsVfsError::DirectoryNotEmpty,
            other => FsVfsError::InvalidPath(other),
        })?;
        if self.guard.is_batch_active() {
            self.batch_undo.push(UndoOp::RestoreEntry {
                path: norm,
                entry: removed,
                was_dir,
            });
        }
        self.dirty = true;
        Ok(())
    }

    pub fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let from_norm = normalize_fs_path(from).trim_end_matches('/').to_string();
        let to_norm = normalize_fs_path(to).trim_end_matches('/').to_string();
        if from_norm == to_norm {
            return Ok(());
        }
        self.index
            .rename_subtree(&from_norm, &to_norm)
            .map_err(|msg| match msg {
                "not found" => FsVfsError::NotFound,
                "destination already exists" => FsVfsError::AlreadyExists,
                "destination parent is not a directory" => FsVfsError::NotFound,
                other => FsVfsError::InvalidPath(other),
            })?;
        if self.guard.is_batch_active() {
            self.batch_undo.push(UndoOp::UndoRename {
                from: from_norm,
                to: to_norm,
            });
        }
        self.dirty = true;
        Ok(())
    }

    /// Starts a batch transaction with an `O(k)` undo log and staging store mark.
    pub fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.guard.begin_batch()?;
        self.batch_store_mark = Some(self.store.mark());
        self.batch_dirty_before = self.dirty;
        self.batch_undo.clear();
        Ok(())
    }

    /// Completes a batch commit after any backing persistence succeeded.
    pub fn finish_batch_commit(&mut self) -> FsVfsResult<()> {
        self.guard.commit_batch()?;
        self.batch_store_mark = None;
        self.batch_undo.clear();
        Ok(())
    }

    /// Aborts an active batch in `O(k)` time and memory, rewinding the staging store budget.
    pub fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        if self.guard.is_poisoned() {
            return Ok(AbortOutcome::Poisoned);
        }
        if !self.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState("No active batch to abort"));
        }

        while let Some(op) = self.batch_undo.pop() {
            match op {
                UndoOp::RemoveInserted { path } => {
                    let _ = self.index.remove_entry(&path);
                }
                UndoOp::RestoreEntry {
                    path,
                    entry,
                    was_dir,
                } => {
                    let _ = self.index.remove_entry(&path);
                    if let Some(prev) = entry {
                        self.index.insert_with_kind(&path, prev, was_dir);
                    }
                }
                UndoOp::UndoRename { from, to } => {
                    let _ = self.index.rename_subtree(&to, &from);
                }
            }
        }
        if let Some(mark) = self.batch_store_mark.take() {
            self.store.rewind(mark);
        }
        self.dirty = self.batch_dirty_before;
        Ok(self.guard.finish_abort(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rimio::prelude::{MemRimIO, RimIOError, RimIOResult};

    struct FailingMidStreamRead {
        fail_after: u64,
    }

    impl RimRead for FailingMidStreamRead {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
            if offset >= self.fail_after {
                return Err(RimIOError::Other("mid-stream read error"));
            }
            buf.fill(0x55);
            Ok(())
        }

        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(256 * 1024)
        }
    }

    #[test]
    fn payload_store_enforces_budget_and_reclaims_on_error_and_abort() {
        let mut store = PayloadStore::bounded_mem(128 * 1024);
        assert_eq!(store.capacity(), 128 * 1024);
        assert_eq!(store.used_bytes(), 0);

        // Oversized write fails before mutating store
        let mut big = SliceRimIO::new(&[0u8; 64]);
        assert_eq!(
            store.append_from_reader(&mut big, 200 * 1024),
            Err(FsVfsError::OutOfSpace)
        );
        assert_eq!(store.used_bytes(), 0);

        // Mid-stream read failure rewinds store so zero budget is leaked
        let mut bad = FailingMidStreamRead {
            fail_after: 64 * 1024,
        };
        assert!(matches!(
            store.append_from_reader(&mut bad, 128 * 1024),
            Err(FsVfsError::IO(_))
        ));
        assert_eq!(store.used_bytes(), 0);

        // Normal write succeeds and is readable via open_slice
        let mut ok = SliceRimIO::new(b"staged payload");
        let slice = store.append_from_reader(&mut ok, 14).unwrap();
        assert_eq!(store.used_bytes(), 14);
        let mut reader = store.open_slice(slice).unwrap();
        let mut out = [0u8; 14];
        reader.read_at(0, &mut out).unwrap();
        assert_eq!(&out, b"staged payload");
    }

    #[test]
    fn payload_store_external_scratch_streams_without_ram_copy() {
        let mut backing = vec![0u8; 4096];
        let mut store = PayloadStore::external(Box::new(MemRimIO::new(&mut backing))).unwrap();
        assert_eq!(store.capacity(), 4096);

        let mut src = SliceRimIO::new(b"external scratch");
        let slice = store.append_from_reader(&mut src, 16).unwrap();
        assert_eq!(store.used_bytes(), 16);

        let mut reader = store.open_slice(slice).unwrap();
        let mut out = [0u8; 16];
        reader.read_at(0, &mut out).unwrap();
        assert_eq!(&out, b"external scratch");
    }

    #[test]
    fn archive_mutation_state_crud_and_ok_batch_undo_reclaims_budget() {
        let mut base = PathIndex::new();
        base.insert_with_kind("orig.txt", StagedEntry::Existing(1u32), false);

        let mut state = ArchiveMutationState::new(base, PayloadStore::bounded_mem(1024));
        assert!(state.ensure_readable().is_ok());

        // Interactive CRUD in Ready state (read-your-own-writes)
        state
            .create_dir("/docs", &FileAttributes::new_dir())
            .unwrap();
        let mut a = SliceRimIO::new(b"alpha");
        state
            .write_file("/docs/a.txt", &mut a, 5, &FileAttributes::new_file(), false)
            .unwrap();
        assert!(state.index.contains_path("/docs/a.txt"));
        assert_eq!(state.store.used_bytes(), 5);

        // Batch: reads rejected with InvalidState, abort_batch rewinds O(k) and reclaims budget
        state.begin_batch().unwrap();
        assert!(matches!(
            state.ensure_readable(),
            Err(FsVfsError::InvalidState(_))
        ));

        let mut b = SliceRimIO::new(b"beta-in-batch");
        state
            .write_file(
                "/docs/b.txt",
                &mut b,
                13,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
        state.rename("/docs/a.txt", "/docs/a_moved.txt").unwrap();
        state.remove("/orig.txt").unwrap();
        assert_eq!(state.store.used_bytes(), 18);

        assert_eq!(state.abort_batch().unwrap(), AbortOutcome::Clean);
        assert_eq!(state.mutation_state(), MutationState::Ready);
        assert!(state.ensure_readable().is_ok());
        assert_eq!(state.store.used_bytes(), 5);
        assert!(state.index.contains_path("/orig.txt"));
        assert!(state.index.contains_path("/docs/a.txt"));
        assert!(!state.index.contains_path("/docs/a_moved.txt"));
        assert!(!state.index.contains_path("/docs/b.txt"));

        // Removing non-empty directory fails with DirectoryNotEmpty
        assert_eq!(state.remove("/docs"), Err(FsVfsError::DirectoryNotEmpty));

        // Moving directory into descendant fails with InvalidPath
        assert!(matches!(
            state.rename("/docs", "/docs/sub"),
            Err(FsVfsError::InvalidPath(_))
        ));
    }
}
