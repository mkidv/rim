// SPDX-License-Identifier: MIT

//! Core VFS types: capabilities, metadata stats, directory entries, probe results, and mutation state.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::string::String;

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::vfs::errors::{FsVfsError, FsVfsResult};

/// Actual runtime capabilities of an opened VFS instance.
///
/// Drivers must populate these fields according to the **opened instance**
/// (e.g. a FAT volume opened read-only must report `can_write = false`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VfsCapabilities {
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
    pub can_rename: bool,
    pub can_replace: bool,
    pub can_batch: bool,
    pub case_sensitive: bool,
    pub supports_symlinks: bool,
}

impl VfsCapabilities {
    /// Convenience constructor for a read-only VFS instance.
    pub const fn read_only(case_sensitive: bool, supports_symlinks: bool) -> Self {
        Self {
            can_read: true,
            can_write: false,
            can_delete: false,
            can_rename: false,
            can_replace: false,
            can_batch: false,
            case_sensitive,
            supports_symlinks,
        }
    }
}

/// Complete entry metadata returned by [`crate::vfs::FsVfs::stat`].
///
/// `size` distinguishes an empty regular file (`Some(0)`) from an entry whose
/// byte size is not applicable or unknown (`None`, e.g. directories).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfsStat {
    /// Byte length for regular files (`Some(0)` for empty files), or `None` when
    /// not applicable / unknown (such as directories).
    pub size: Option<u64>,
    pub attr: FileAttributes,
}

impl VfsStat {
    pub fn new_dir(attr: FileAttributes) -> Self {
        Self { size: None, attr }
    }

    pub fn new_file(size: u64, attr: FileAttributes) -> Self {
        Self {
            size: Some(size),
            attr,
        }
    }

    pub fn new_symlink(target_len: Option<u64>, attr: FileAttributes) -> Self {
        Self {
            size: target_len,
            attr,
        }
    }

    #[inline]
    pub fn kind(&self) -> NodeKind {
        self.attr.kind
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        self.attr.is_dir()
    }

    #[inline]
    pub fn is_file(&self) -> bool {
        self.attr.is_file()
    }

    #[inline]
    pub fn is_symlink(&self) -> bool {
        self.attr.is_symlink()
    }
}

/// Enriched directory entry returned by [`crate::vfs::FsVfs::read_dir_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfsDirEntry {
    /// Immediate entry name (no path separators).
    pub name: String,
    pub stat: VfsStat,
}

/// Result of a strictly read-only filesystem signature probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMatch {
    /// Volume does not match this driver's format.
    NoMatch,
    /// Structural signature matches this driver's format.
    Matched,
    /// Signature is specific to this format, but on-disk structures are corrupted or invalid.
    Corrupted(&'static str),
}

/// Lifecycle state of a mutable VFS session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MutationState {
    #[default]
    Ready,
    BatchActive,
    Poisoned,
}

/// Outcome of [`crate::vfs::FsVfsMut::abort_batch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortOutcome {
    /// Batch state was cleared and volume invariants remain coherent.
    /// Note: does **not** imply that already-flushed disk writes were rolled back.
    Clean,
    /// Volume or caches may be inconsistent; the session is now poisoned and requires inspection.
    Poisoned,
}

/// Shared helper to centralize [`MutationState`] transitions and poison guards
/// across [`crate::vfs::FsVfsMut`] implementations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VfsMutationGuard {
    state: MutationState,
}

impl VfsMutationGuard {
    pub const fn new() -> Self {
        Self {
            state: MutationState::Ready,
        }
    }

    #[inline]
    pub fn state(&self) -> MutationState {
        self.state
    }

    #[inline]
    pub fn is_poisoned(&self) -> bool {
        matches!(self.state, MutationState::Poisoned)
    }

    #[inline]
    pub fn is_batch_active(&self) -> bool {
        matches!(self.state, MutationState::BatchActive)
    }

    /// Rejects operations if the session is poisoned.
    #[inline]
    pub fn ensure_not_poisoned(&self) -> FsVfsResult<()> {
        if self.is_poisoned() {
            Err(FsVfsError::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Rejects reads when the session is poisoned or has an active uncommitted batch.
    #[inline]
    pub fn ensure_readable(&self) -> FsVfsResult<()> {
        match self.state {
            MutationState::Ready => Ok(()),
            MutationState::BatchActive => Err(FsVfsError::InvalidState(
                "Cannot read while a batch is active",
            )),
            MutationState::Poisoned => Err(FsVfsError::Poisoned),
        }
    }

    /// Marks the session as poisoned (terminal state).
    #[inline]
    pub fn poison(&mut self) {
        self.state = MutationState::Poisoned;
    }

    /// Transitions `Ready -> BatchActive`. Rejects nested batches or poisoned sessions.
    pub fn begin_batch(&mut self) -> FsVfsResult<()> {
        match self.state {
            MutationState::Ready => {
                self.state = MutationState::BatchActive;
                Ok(())
            }
            MutationState::BatchActive => Err(FsVfsError::InvalidState("Batch is already active")),
            MutationState::Poisoned => Err(FsVfsError::Poisoned),
        }
    }

    /// Transitions `BatchActive -> Ready`. Rejects commit without active batch or poisoned sessions.
    pub fn commit_batch(&mut self) -> FsVfsResult<()> {
        match self.state {
            MutationState::BatchActive => {
                self.state = MutationState::Ready;
                Ok(())
            }
            MutationState::Ready => Err(FsVfsError::InvalidState("No active batch to commit")),
            MutationState::Poisoned => Err(FsVfsError::Poisoned),
        }
    }

    /// Transitions out of `BatchActive` on abort.
    pub fn finish_abort(&mut self, coherent: bool) -> AbortOutcome {
        if self.is_poisoned() || !coherent {
            self.state = MutationState::Poisoned;
            AbortOutcome::Poisoned
        } else {
            self.state = MutationState::Ready;
            AbortOutcome::Clean
        }
    }
}
