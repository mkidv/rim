// SPDX-License-Identifier: MIT

//! Simulated host destination VFS for dry-run copy validation (`DryRunVfs`).

use std::path::{Component, Path, PathBuf};

use rimfs_core::resolver::attr::FileAttributes;
use rimfs_core::vfs::{
    AbortOutcome, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState, StdVfs, VfsCapabilities,
    VfsMutationGuard, VfsStat, normalize_vfs_path,
};
use rimio::RimRead;

/// In-memory simulation [`FsVfsMut`] for Host destinations in dry-run mode.
///
/// Validates path confinement, existing destination entries, overwrite semantics,
/// and source streaming integrity without creating or modifying anything on disk.
pub struct DryRunVfs {
    root_path: PathBuf,
    guard: VfsMutationGuard,
}

impl DryRunVfs {
    pub fn new(root_path: impl AsRef<Path>) -> Self {
        let root = root_path.as_ref();
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        Self {
            root_path: canonical_root,
            guard: VfsMutationGuard::new(),
        }
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    fn resolve_confined_path(&self, path: &str) -> FsVfsResult<PathBuf> {
        let norm = normalize_vfs_path(path)?;
        let rel = norm.trim_start_matches('/');
        let mut target = self.root_path.clone();
        for seg in rel.split('/') {
            if seg.is_empty() {
                continue;
            }
            if seg.contains('\0') || seg.contains(':') {
                return Err(FsVfsError::InvalidPath("Invalid entry name character"));
            }
            for comp in Path::new(seg).components() {
                if !matches!(comp, Component::Normal(_)) {
                    return Err(FsVfsError::InvalidPath(
                        "Non-normal path component rejected",
                    ));
                }
            }
            target.push(seg);
        }

        if let Ok(canon) = target.canonicalize()
            && !canon.starts_with(&self.root_path)
        {
            return Err(FsVfsError::InvalidPath(
                "Root escape detected: target resolves outside root",
            ));
        }
        Ok(target)
    }
}

impl FsVfs for DryRunVfs {
    fn identifier(&self) -> &'static str {
        "HostDryRun"
    }

    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities {
            can_read: true,
            can_write: true,
            can_delete: true,
            can_rename: true,
            can_replace: true,
            can_batch: false,
            case_sensitive: cfg!(unix) && !cfg!(target_os = "macos"),
            supports_symlinks: true,
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        StdVfs::rooted(&self.root_path).stat(path)
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        StdVfs::rooted(&self.root_path).read_dir(path)
    }

    fn open_file<'a>(&'a mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'a>> {
        let target = self.resolve_confined_path(path)?;
        let file = std::fs::File::open(&target).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => FsVfsError::NotFound,
            _ => FsVfsError::IO(rimio::RimIOError::Other("Failed to open host file")),
        })?;
        let ro = rimio::prelude::ReadOnlyFileRimIO::from_file(file)?;
        Ok(Box::new(ro))
    }
}

impl FsVfsMut for DryRunVfs {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let target = self.resolve_confined_path(path)?;
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if meta.is_symlink() {
                return Err(FsVfsError::InvalidPath(
                    "Cannot traverse through existing symlink",
                ));
            }
            if meta.is_file() {
                return Err(FsVfsError::AlreadyExists);
            }
            return Err(FsVfsError::AlreadyExists);
        }
        Ok(())
    }

    fn write_file(
        &mut self,
        path: &str,
        source: &mut dyn RimRead,
        size: u64,
        _attr: &FileAttributes,
        overwrite: bool,
    ) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let target = self.resolve_confined_path(path)?;
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if meta.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
        }
        // Drain source in 64 KiB chunks to verify stream integrity and fire progress callbacks
        let mut buf = [0u8; 64 * 1024];
        let mut offset = 0u64;
        while offset < size {
            let chunk = ((size - offset) as usize).min(buf.len());
            source.read_at(offset, &mut buf[..chunk])?;
            offset += chunk as u64;
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let _ = self.resolve_confined_path(path)?;
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let _ = self.resolve_confined_path(from)?;
        let _ = self.resolve_confined_path(to)?;
        Ok(())
    }

    fn write_symlink(
        &mut self,
        path: &str,
        _target: &str,
        _attr: &FileAttributes,
    ) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()?;
        let target_path = self.resolve_confined_path(path)?;
        if std::fs::symlink_metadata(&target_path).is_ok() {
            return Err(FsVfsError::AlreadyExists);
        }
        Ok(())
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.guard.ensure_not_poisoned()
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.guard.begin_batch()
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        self.guard.commit_batch()
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        Ok(self.guard.finish_abort(true))
    }
}
