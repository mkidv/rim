// SPDX-License-Identifier: MIT

//! Host filesystem [`FsVfs`] and [`FsVfsMut`] implementation backed by `std::fs`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rimio::RimRead;
use rimio::prelude::ReadOnlyFileRimIO;

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::utils::path_utils::clean_and_normalize_path;
use crate::utils::time_utils::systemtime_to_offsetdatetime;
use crate::vfs::errors::{FsVfsError, FsVfsResult};
use crate::vfs::types::{
    AbortOutcome, DirEntry, MutationState, VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::vfs::{FsVfs, FsVfsMut};

/// Host filesystem VFS backed by `std::fs`.
///
/// Can operate either rooted under a base directory (`StdVfs::rooted(dir)` /
/// `StdVfs::rooted_mut(dir)`) or unrooted (`StdVfs::new()` / `StdVfs::new_mut()`).
#[derive(Debug, Clone, Default)]
pub struct StdVfs {
    root: Option<PathBuf>,
    writable: bool,
    guard: VfsMutationGuard,
}

impl StdVfs {
    /// Creates an unrooted read-only host VFS accepting direct host paths.
    pub fn new() -> Self {
        Self {
            root: None,
            writable: false,
            guard: VfsMutationGuard::new(),
        }
    }

    /// Creates an unrooted read-write host VFS accepting direct host paths.
    pub fn new_mut() -> Self {
        Self {
            root: None,
            writable: true,
            guard: VfsMutationGuard::new(),
        }
    }

    /// Creates a read-only host VFS rooted at `root`. VFS paths like `"/foo/bar"` resolve
    /// relative to `root`.
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
            writable: false,
            guard: VfsMutationGuard::new(),
        }
    }

    /// Creates a read-write host VFS rooted at `root`.
    pub fn rooted_mut(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
            writable: true,
            guard: VfsMutationGuard::new(),
        }
    }

    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()
    }

    fn is_root_path(path: &str) -> bool {
        let trimmed = path.trim().trim_matches(['/', '\\']);
        trimmed.is_empty() || trimmed == "."
    }

    fn resolve_host_path(&self, path: &str) -> FsVfsResult<PathBuf> {
        if let Some(root) = &self.root {
            let trimmed = path.trim().trim_start_matches(['/', '\\']);
            let mut resolved = root.clone();
            for comp in trimmed.split(['/', '\\']) {
                match comp {
                    "" | "." => continue,
                    ".." => {
                        return Err(FsVfsError::InvalidPath(
                            "Parent traversal '..' is not permitted in rooted StdVfs",
                        ));
                    }
                    part => resolved.push(part),
                }
            }
            Ok(resolved)
        } else {
            let norm = clean_and_normalize_path(path);
            Ok(PathBuf::from(norm))
        }
    }

    fn metadata_to_stat(path: &Path, meta: &fs::Metadata) -> VfsStat {
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            NodeKind::Directory
        } else if file_type.is_symlink() {
            NodeKind::Symlink
        } else if file_type.is_file() {
            NodeKind::Regular
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if file_type.is_fifo() {
                    NodeKind::Fifo
                } else if file_type.is_socket() {
                    NodeKind::Socket
                } else if file_type.is_char_device() {
                    NodeKind::CharDevice
                } else if file_type.is_block_device() {
                    NodeKind::BlockDevice
                } else {
                    NodeKind::Regular
                }
            }
            #[cfg(not(unix))]
            {
                NodeKind::Regular
            }
        };

        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        #[cfg(unix)]
        let (mode, uid, gid) = {
            use std::os::unix::fs::MetadataExt;
            (Some(meta.mode()), Some(meta.uid()), Some(meta.gid()))
        };
        #[cfg(not(unix))]
        let (mode, uid, gid) = (None, None, None);

        let attr = FileAttributes {
            read_only: meta.permissions().readonly(),
            hidden: name.starts_with('.'),
            system: false,
            archive: kind.is_file(),
            kind,
            created: meta.created().ok().map(systemtime_to_offsetdatetime),
            modified: meta.modified().ok().map(systemtime_to_offsetdatetime),
            accessed: meta.accessed().ok().map(systemtime_to_offsetdatetime),
            contiguous: false,
            mode,
            uid,
            gid,
        };

        let size = if kind.is_file() {
            Some(meta.len())
        } else {
            None
        };

        VfsStat { size, attr }
    }
}

impl FsVfs for StdVfs {
    fn identifier(&self) -> &'static str {
        "HOST"
    }

    fn capabilities(&self) -> VfsCapabilities {
        let case_sensitive = cfg!(target_os = "linux");
        if self.writable {
            VfsCapabilities {
                can_read: true,
                can_write: true,
                can_delete: true,
                can_rename: true,
                can_replace: true,
                can_batch: true,
                case_sensitive,
                supports_symlinks: true,
            }
        } else {
            VfsCapabilities::read_only(case_sensitive, true)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        let host_path = self.resolve_host_path(path)?;
        let meta = fs::symlink_metadata(&host_path)?;
        Ok(Self::metadata_to_stat(&host_path, &meta))
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let host_path = self.resolve_host_path(path)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&host_path)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| FsVfsError::Unsupported("Non-UTF-8 host entry name"))?;
            names.push(name);
        }
        names.sort_unstable();
        Ok(names)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        let host_path = self.resolve_host_path(path)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&host_path)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| FsVfsError::Unsupported("Non-UTF-8 host entry name"))?;
            let entry_path = entry.path();
            let meta = fs::symlink_metadata(&entry_path)?;
            let stat = Self::metadata_to_stat(&entry_path, &meta);
            entries.push(DirEntry { name, stat });
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let host_path = self.resolve_host_path(path)?;
        let meta = fs::symlink_metadata(&host_path)?;
        if meta.is_dir() {
            return Err(FsVfsError::IsADirectory);
        }
        let file = fs::File::open(&host_path)?;
        let io = ReadOnlyFileRimIO::from_file(file)?;
        Ok(Box::new(io))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let host_path = self.resolve_host_path(path)?;
        let target = fs::read_link(&host_path)?;
        target
            .into_os_string()
            .into_string()
            .map_err(|_| FsVfsError::InvalidPath("Symlink target is not valid UTF-8"))
    }
}

impl FsVfsMut for StdVfs {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, path: &str, _attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::AlreadyExists);
        }
        let host_path = self.resolve_host_path(path)?;
        fs::create_dir(&host_path)?;
        Ok(())
    }

    fn write_file(
        &mut self,
        path: &str,
        source: &mut dyn RimRead,
        size: u64,
        attr: &FileAttributes,
        overwrite: bool,
    ) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::IsADirectory);
        }
        let host_path = self.resolve_host_path(path)?;

        if let Ok(existing) = fs::symlink_metadata(&host_path) {
            if existing.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
            if existing.permissions().readonly() {
                let mut perms = existing.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                fs::set_permissions(&host_path, perms)?;
            }
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&host_path)?;

        let mut buf = [0u8; 65536];
        let mut offset = 0u64;
        while offset < size {
            let chunk = ((size - offset) as usize).min(buf.len());
            source.read_at(offset, &mut buf[..chunk])?;
            file.write_all(&buf[..chunk])?;
            offset += chunk as u64;
        }
        file.flush()?;

        if attr.read_only {
            let mut perms = file.metadata()?.permissions();
            perms.set_readonly(true);
            fs::set_permissions(&host_path, perms)?;
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::InvalidPath("Cannot remove root directory"));
        }
        let host_path = self.resolve_host_path(path)?;
        let meta = fs::symlink_metadata(&host_path)?;
        if meta.is_dir() {
            fs::remove_dir(&host_path)?;
        } else {
            if meta.permissions().readonly() {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                fs::set_permissions(&host_path, perms)?;
            }
            fs::remove_file(&host_path)?;
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && (Self::is_root_path(from) || Self::is_root_path(to)) {
            return Err(FsVfsError::InvalidPath("Cannot rename root directory"));
        }
        let src_path = self.resolve_host_path(from)?;
        let dst_path = self.resolve_host_path(to)?;
        if dst_path.starts_with(&src_path) && dst_path != src_path {
            return Err(FsVfsError::InvalidPath(
                "Cannot move directory into its own descendant",
            ));
        }
        fs::rename(&src_path, &dst_path)?;
        Ok(())
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.guard.begin_batch()
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.guard.commit_batch()
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        if !self.guard.is_batch_active() && !self.guard.is_poisoned() {
            return Err(FsVfsError::InvalidState("No active batch to abort"));
        }
        Ok(self.guard.finish_abort(true))
    }
}
