// SPDX-License-Identifier: MIT

//! Host filesystem [`FsVfs`] and [`FsVfsMut`] implementation backed by `std::fs`.

use std::fs::{self, FileTimes, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rimio::RimRead;
use rimio::prelude::ReadOnlyFileRimIO;

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::utils::path_utils::clean_and_normalize_path;
use crate::utils::time_utils::systemtime_to_offsetdatetime;
use crate::vfs::errors::{FsVfsError, FsVfsResult};
use crate::vfs::types::{
    AbortOutcome, MutationState, VfsCapabilities, VfsDirEntry, VfsMutationGuard, VfsStat,
};
use crate::vfs::{FsVfs, FsVfsMut};

/// Host filesystem VFS backed by `std::fs`.
///
/// Can operate either rooted under a base directory (`StdVfs::rooted(dir)` /
/// `StdVfs::rooted_mut(dir)`) or unrooted (`StdVfs::new()` / `StdVfs::new_mut()`).
///
/// In rooted mode, strict confinement is enforced:
/// - Rejects `..`, NUL bytes, colons (`:` / Windows ADS / drive prefixes), and non-normal components.
/// - Rejects traversing through any existing symlink in intermediate directory segments.
/// - Verifies canonical paths never escape the rooted directory boundary.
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
    /// relative to `root` with strict symlink and root-escape confinement.
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        let root_path = root.into();
        let canonical = root_path.canonicalize().unwrap_or(root_path);
        Self {
            root: Some(canonical),
            writable: false,
            guard: VfsMutationGuard::new(),
        }
    }

    /// Creates a read-write host VFS rooted at `root` with strict symlink and root-escape confinement.
    pub fn rooted_mut(root: impl Into<PathBuf>) -> Self {
        let root_path = root.into();
        let canonical = root_path.canonicalize().unwrap_or(root_path);
        Self {
            root: Some(canonical),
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

    /// Resolves `path` into a host `PathBuf`.
    ///
    /// When `allow_leaf_symlink` is `false`, also rejects if the final target itself
    /// is an existing symlink or resolves outside `root`.
    fn resolve_host_path(&self, path: &str, allow_leaf_symlink: bool) -> FsVfsResult<PathBuf> {
        if path.contains('\0') {
            return Err(FsVfsError::InvalidPath("Path cannot contain NUL bytes"));
        }

        if let Some(root) = &self.root {
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let trimmed = path.trim().trim_start_matches(['/', '\\']);

            let mut segments = Vec::new();
            for comp in trimmed.split(['/', '\\']) {
                match comp {
                    "" | "." => continue,
                    ".." => {
                        return Err(FsVfsError::InvalidPath(
                            "Parent traversal '..' is not permitted in rooted StdVfs",
                        ));
                    }
                    part => {
                        if part.contains(':') {
                            return Err(FsVfsError::InvalidPath(
                                "Entry name cannot contain colon or stream prefixes",
                            ));
                        }
                        for c in Path::new(part).components() {
                            if !matches!(c, Component::Normal(_)) {
                                return Err(FsVfsError::InvalidPath(
                                    "Non-normal path component rejected in rooted StdVfs",
                                ));
                            }
                        }
                        segments.push(part);
                    }
                }
            }

            let mut current = canonical_root.clone();
            let last_idx = segments.len().saturating_sub(1);
            for (idx, seg) in segments.iter().enumerate() {
                current.push(seg);
                let is_leaf = idx == last_idx;

                if let Ok(meta) = fs::symlink_metadata(&current) {
                    if meta.is_symlink() {
                        if !is_leaf || !allow_leaf_symlink {
                            return Err(FsVfsError::InvalidPath(
                                "Cannot traverse or follow symlink across rooted StdVfs boundary",
                            ));
                        }
                    } else if let Ok(canon) = current.canonicalize()
                        && !canon.starts_with(&canonical_root)
                    {
                        return Err(FsVfsError::InvalidPath(
                            "Root escape detected: resolved path leaves rooted StdVfs directory",
                        ));
                    }
                }
            }

            // Final ancestor containment check when target does not yet exist
            if !segments.is_empty()
                && let Some(parent) = current.parent()
                && let Ok(canon_parent) = parent.canonicalize()
                && !canon_parent.starts_with(&canonical_root)
            {
                return Err(FsVfsError::InvalidPath(
                    "Root escape detected: parent directory resolves outside root",
                ));
            }

            Ok(current)
        } else {
            let norm = clean_and_normalize_path(path);
            Ok(PathBuf::from(norm))
        }
    }

    fn offset_datetime_to_system_time(dt: time::OffsetDateTime) -> Option<SystemTime> {
        let secs = dt.unix_timestamp();
        let nanos = dt.nanosecond();
        if secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(secs.unsigned_abs(), 0))
        }
    }

    fn apply_file_metadata(file: &fs::File, path: &Path, attr: &FileAttributes) -> FsVfsResult<()> {
        // Restore timestamps (modified / accessed)
        let mut times = FileTimes::new();
        let mut has_times = false;
        if let Some(m) = attr.modified.and_then(Self::offset_datetime_to_system_time) {
            times = times.set_modified(m);
            has_times = true;
        }
        if let Some(a) = attr.accessed.and_then(Self::offset_datetime_to_system_time) {
            times = times.set_accessed(a);
            has_times = true;
        }
        if has_times {
            let _ = file.set_times(times);
        }

        // Restore POSIX mode on Unix
        #[cfg(unix)]
        if let Some(mode) = attr.mode {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(mode & 0o7777);
            let _ = fs::set_permissions(path, perms);
        }

        // Apply read-only flag last so we can still write/set times first
        if attr.read_only {
            let mut perms = file.metadata()?.permissions();
            perms.set_readonly(true);
            fs::set_permissions(path, perms)?;
        }
        Ok(())
    }

    fn apply_dir_metadata(path: &Path, attr: &FileAttributes) -> FsVfsResult<()> {
        #[cfg(unix)]
        if let Some(mode) = attr.mode {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(mode & 0o7777);
            let _ = fs::set_permissions(path, perms);
        }

        if attr.read_only {
            let mut perms = fs::metadata(path)?.permissions();
            perms.set_readonly(true);
            let _ = fs::set_permissions(path, perms);
        }
        Ok(())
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
        let host_path = self.resolve_host_path(path, true)?;
        let meta = fs::symlink_metadata(&host_path)?;
        Ok(Self::metadata_to_stat(&host_path, &meta))
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let host_path = self.resolve_host_path(path, false)?;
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

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<VfsDirEntry>> {
        let host_path = self.resolve_host_path(path, false)?;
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
            entries.push(VfsDirEntry { name, stat });
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        let host_path = self.resolve_host_path(path, false)?;
        let meta = fs::symlink_metadata(&host_path)?;
        if meta.is_dir() {
            return Err(FsVfsError::IsADirectory);
        }
        let file = fs::File::open(&host_path)?;
        let io = ReadOnlyFileRimIO::from_file(file)?;
        Ok(Box::new(io))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        let host_path = self.resolve_host_path(path, true)?;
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

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::AlreadyExists);
        }
        let host_path = self.resolve_host_path(path, false)?;
        if let Ok(existing) = fs::symlink_metadata(&host_path) {
            if existing.is_symlink() {
                return Err(FsVfsError::InvalidPath(
                    "Cannot traverse or replace existing symlink",
                ));
            }
            return Err(FsVfsError::AlreadyExists);
        }
        fs::create_dir(&host_path)?;
        Self::apply_dir_metadata(&host_path, attr)?;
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
        let host_path = self.resolve_host_path(path, false)?;

        if let Ok(existing) = fs::symlink_metadata(&host_path) {
            if existing.is_symlink() {
                return Err(FsVfsError::InvalidPath("Cannot overwrite existing symlink"));
            }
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

        Self::apply_file_metadata(&file, &host_path, attr)?;
        Ok(())
    }

    fn write_symlink(
        &mut self,
        path: &str,
        target: &str,
        _attr: &FileAttributes,
    ) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::InvalidPath(
                "Cannot create symlink at root directory",
            ));
        }
        let host_path = self.resolve_host_path(path, true)?;
        if fs::symlink_metadata(&host_path).is_ok() {
            return Err(FsVfsError::AlreadyExists);
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, &host_path)?;
            Ok(())
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(target, &host_path) {
                Ok(()) => Ok(()),
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(1314) =>
                {
                    Err(FsVfsError::Unsupported(
                        "Windows symlink creation requires Developer Mode or elevated privileges",
                    ))
                }
                Err(e) => Err(FsVfsError::from(e)),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = target;
            Err(FsVfsError::Unsupported(
                "Symbolic links are not supported on this platform",
            ))
        }
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.root.is_some() && Self::is_root_path(path) {
            return Err(FsVfsError::InvalidPath("Cannot remove root directory"));
        }
        let host_path = self.resolve_host_path(path, true)?;
        let meta = fs::symlink_metadata(&host_path)?;
        if meta.is_dir() && !meta.is_symlink() {
            fs::remove_dir(&host_path)?;
        } else {
            if !meta.is_symlink() && meta.permissions().readonly() {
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
        let src_path = self.resolve_host_path(from, true)?;
        let dst_path = self.resolve_host_path(to, false)?;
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
