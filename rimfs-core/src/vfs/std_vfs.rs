// SPDX-License-Identifier: MIT

//! Host filesystem [`FsVfs`] implementation backed by `std::fs`.

use std::fs;
use std::path::{Path, PathBuf};

use rimio::RimRead;
use rimio::prelude::ReadOnlyFileRimIO;

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::utils::path_utils::clean_and_normalize_path;
use crate::utils::time_utils::systemtime_to_offsetdatetime;
use crate::vfs::FsVfs;
use crate::vfs::errors::{FsVfsError, FsVfsResult};
use crate::vfs::types::{DirEntry, VfsCapabilities, VfsStat};

/// Host filesystem VFS backed by `std::fs`.
///
/// Can operate either rooted under a base directory (`StdVfs::rooted(dir)`)
/// or unrooted (`StdVfs::new()`) for direct host paths.
#[derive(Debug, Clone, Default)]
pub struct StdVfs {
    root: Option<PathBuf>,
}

impl StdVfs {
    /// Creates an unrooted host VFS accepting direct host paths.
    pub fn new() -> Self {
        Self { root: None }
    }

    /// Creates a host VFS rooted at `root`. VFS paths like `"/foo/bar"` resolve
    /// relative to `root`.
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
        }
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
        // Jalon 1A: StdVfs read-only; mutations are added in Jalon 1B.
        VfsCapabilities::read_only(cfg!(target_os = "linux"), true)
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
            // `entry.metadata()` does not follow symlinks on all platforms consistently;
            // use `symlink_metadata` for parity with `stat()`.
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
