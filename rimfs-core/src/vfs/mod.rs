// SPDX-License-Identifier: MIT

//! Unified Virtual Filesystem (VFS) contracts and modular driver registry.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

#[cfg(feature = "std")]
use std::{boxed::Box, string::String, vec::Vec};

use rimio::RimRead;

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::resolver::node::{FsNode, FsNodeCounts};
use crate::utils::path_utils::{extract_name_from_path, is_wildcard, join_paths, strip_wildcard};

pub mod errors;
pub mod path;
pub mod registry;
#[cfg(feature = "std")]
pub mod std_vfs;
pub mod types;

pub use errors::{FsVfsError, FsVfsResult};
pub use path::{is_ancestor_or_same_dir, normalize_vfs_path, split_parent_and_name};
pub use registry::{FsDriver, FsRegistry};
#[cfg(feature = "std")]
pub use std_vfs::StdVfs;
pub use types::{
    AbortOutcome, DirEntry, MutationState, ProbeMatch, VfsCapabilities, VfsMutationGuard, VfsStat,
};

/// Lightweight zero-copy bridge exposing any `&mut dyn FsVfs` as an [`crate::resolver::FsTreeResolver`]
/// during the transition period so existing streaming injectors can import directly from any VFS.
pub struct VfsAsResolver<'a>(pub &'a mut dyn FsVfs);

impl crate::resolver::FsTreeResolver for VfsAsResolver<'_> {
    fn read_attributes(&mut self, path: &str) -> crate::errors::FsResolverResult<FileAttributes> {
        self.0.stat(path).map(|s| s.attr).map_err(|e| match e {
            FsVfsError::NotFound => crate::errors::FsResolverError::NotFound,
            FsVfsError::IO(io) => crate::errors::FsResolverError::IO(io),
            FsVfsError::Unsupported(_) => crate::errors::FsResolverError::Unsupported,
            _ => crate::errors::FsResolverError::Invalid(e.msg()),
        })
    }

    fn read_dir(&mut self, path: &str) -> crate::errors::FsResolverResult<Vec<String>> {
        self.0.read_dir(path).map_err(|e| match e {
            FsVfsError::NotFound => crate::errors::FsResolverError::NotFound,
            FsVfsError::IO(io) => crate::errors::FsResolverError::IO(io),
            FsVfsError::Unsupported(_) => crate::errors::FsResolverError::Unsupported,
            _ => crate::errors::FsResolverError::Invalid(e.msg()),
        })
    }

    fn open_file<'b>(
        &'b mut self,
        path: &str,
    ) -> crate::errors::FsResolverResult<Box<dyn RimRead + 'b>> {
        self.0.open_file(path).map_err(|e| match e {
            FsVfsError::NotFound => crate::errors::FsResolverError::NotFound,
            FsVfsError::IO(io) => crate::errors::FsResolverError::IO(io),
            FsVfsError::Unsupported(_) => crate::errors::FsResolverError::Unsupported,
            _ => crate::errors::FsResolverError::Invalid(e.msg()),
        })
    }

    fn read_link(&mut self, path: &str) -> crate::errors::FsResolverResult<String> {
        self.0.read_link(path).map_err(|e| match e {
            FsVfsError::NotFound => crate::errors::FsResolverError::NotFound,
            FsVfsError::IO(io) => crate::errors::FsResolverError::IO(io),
            FsVfsError::Unsupported(_) => crate::errors::FsResolverError::Unsupported,
            _ => crate::errors::FsResolverError::Invalid(e.msg()),
        })
    }
}

/// Unified read-only Virtual Filesystem contract (object-safe, `no_std + alloc`).
pub trait FsVfs {
    /// Static identifier of this filesystem (e.g. `"FAT32"`, `"RimFAT"`, `"HOST"`).
    fn identifier(&self) -> &'static str;

    /// Real runtime capabilities of this opened instance.
    fn capabilities(&self) -> VfsCapabilities;

    /// Returns metadata and byte size (when applicable) for `path`.
    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat>;

    /// Lists immediate entry names in directory `path` (without path separators).
    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>>;

    /// Lists immediate entries with their [`VfsStat`] metadata.
    ///
    /// Drivers that can read metadata in a single directory scan (FAT, EXT, NTFS, Host)
    /// should override this to avoid N+1 path traversals.
    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        let names = self.read_dir(path)?;
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            let child_path = join_paths(path, &name);
            let stat = self.stat(&child_path)?;
            entries.push(DirEntry { name, stat });
        }
        Ok(entries)
    }

    /// Opens `path` for streaming read without materializing the full file in RAM.
    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>>;

    /// Materializes the entire file content into a `Vec<u8>`.
    ///
    /// Prefer [`FsVfs::open_file`] for large files or bounded-memory pipelines.
    fn read_file(&mut self, path: &str) -> FsVfsResult<Vec<u8>> {
        let mut stream = self.open_file(path)?;
        let size = usize::try_from(stream.total_size().map_err(FsVfsError::IO)?)
            .map_err(|_| FsVfsError::InvalidPath("File is too large to materialize"))?;
        let mut buf = vec![0u8; size];
        stream.read_at(0, &mut buf).map_err(FsVfsError::IO)?;
        Ok(buf)
    }

    /// Returns the target of a symbolic link at `path`.
    fn read_link(&mut self, _path: &str) -> FsVfsResult<String> {
        Err(FsVfsError::Unsupported("symlinks"))
    }

    /// Checks whether `path` exists, distinguishing `NotFound` from real I/O or corruption errors.
    fn try_exists(&mut self, path: &str) -> FsVfsResult<bool> {
        match self.stat(path) {
            Ok(_) => Ok(true),
            Err(FsVfsError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Convenience helper returning `true` only if `path` exists without error.
    #[inline]
    fn exists(&mut self, path: &str) -> bool {
        self.stat(path).is_ok()
    }

    /// Convenience helper returning `true` only if `path` is a directory.
    #[inline]
    fn is_dir(&mut self, path: &str) -> bool {
        self.stat(path).map(|s| s.is_dir()).unwrap_or(false)
    }

    /// Convenience helper returning `true` only if `path` is a regular file.
    #[inline]
    fn is_file(&mut self, path: &str) -> bool {
        self.stat(path).map(|s| s.is_file()).unwrap_or(false)
    }

    /// Materializes an entry or directory tree into an owned [`FsNode`] snapshot.
    fn resolve_node<'node>(&mut self, path: &str, recurse: bool) -> FsVfsResult<FsNode<'node>> {
        if is_wildcard(path) {
            let base_path = strip_wildcard(path);
            let mut children = vec![];
            for entry in self.read_dir(base_path)? {
                let entry_path = join_paths(base_path, &entry);
                children.push(self.resolve_node(&entry_path, recurse)?);
            }
            children.sort_by_key(|c| c.name().to_ascii_lowercase());
            Ok(FsNode::Container {
                children,
                attr: FileAttributes::new_dir(),
            })
        } else {
            let stat = self.stat(path)?;
            match stat.attr.kind {
                NodeKind::Directory => {
                    let mut children = vec![];
                    if recurse {
                        for entry in self.read_dir(path)? {
                            let entry_path = join_paths(path, &entry);
                            children.push(self.resolve_node(&entry_path, recurse)?);
                        }
                        children.sort_by_key(|c| c.name().to_ascii_lowercase());
                    }
                    Ok(FsNode::Dir {
                        name: extract_name_from_path(path).to_string(),
                        children,
                        attr: stat.attr,
                    })
                }
                NodeKind::Symlink => {
                    let target = self.read_link(path)?;
                    Ok(FsNode::Symlink {
                        name: extract_name_from_path(path).to_string(),
                        target,
                        attr: stat.attr,
                    })
                }
                _ => {
                    let bytes = self.read_file(path)?;
                    Ok(FsNode::File {
                        name: extract_name_from_path(path).to_string(),
                        source: Box::new(rimio::prelude::VecRimIO::new(bytes)),
                        attr: stat.attr,
                    })
                }
            }
        }
    }

    /// Resolves an entire directory tree starting from `path`.
    #[inline]
    fn resolve_tree<'node>(&mut self, path: &str) -> FsVfsResult<FsNode<'node>> {
        self.resolve_node(path, true)
    }
}

/// Mutable Virtual Filesystem contract (path-oriented mutations + batch streaming, object-safe).
///
/// State, sync, and batch methods have no silent `Ok(())` defaults so every driver must
/// explicitly define its lifecycle guarantees or return [`FsVfsError::Unsupported`].
pub trait FsVfsMut: FsVfs {
    /// Current lifecycle state of this mutable session.
    fn mutation_state(&self) -> MutationState;

    /// Returns `true` if a critical error has poisoned this session.
    #[inline]
    fn is_poisoned(&self) -> bool {
        matches!(self.mutation_state(), MutationState::Poisoned)
    }

    /// Creates a directory at `path`.
    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()>;

    /// Writes a regular file at `path` by streaming `size` bytes from `source`.
    ///
    /// `overwrite` is a low-level primitive permission; higher-level policies
    /// (`Error / Skip / Replace`) belong in the generic copy engine.
    fn write_file(
        &mut self,
        path: &str,
        source: &mut dyn RimRead,
        size: u64,
        attr: &FileAttributes,
        overwrite: bool,
    ) -> FsVfsResult<()>;

    /// Creates a symbolic link at `path` pointing to `target`.
    fn write_symlink(
        &mut self,
        _path: &str,
        _target: &str,
        _attr: &FileAttributes,
    ) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported("symlinks"))
    }

    /// Removes a single entry (file, symlink, or empty directory) at `path` without implicit recursion.
    fn remove(&mut self, path: &str) -> FsVfsResult<()>;

    /// Renames or moves `from` to `to` within the same volume.
    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()>;

    /// Flushes cached metadata and propagates underlying I/O flush errors.
    fn sync(&mut self) -> FsVfsResult<()>;

    /// Begins a batch session for high-throughput sequential/streaming imports.
    fn begin_batch(&mut self) -> FsVfsResult<()>;

    /// Finalizes and flushes an active batch session.
    fn commit_batch(&mut self) -> FsVfsResult<()>;

    /// Aborts an active batch session. Does **not** imply rollback of already-written disk blocks.
    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome>;

    /// Imports an entire tree from `src` into `dst_path` using streaming I/O
    /// (at most one source file stream alive at a time).
    ///
    /// Drivers with global layout plans (e.g. ISO 9660) may override this method.
    fn import_tree(
        &mut self,
        src: &mut dyn FsVfs,
        src_path: &str,
        dst_path: &str,
    ) -> FsVfsResult<FsNodeCounts> {
        self.begin_batch()?;
        let res = import_tree_recursive(self, src, src_path, dst_path);
        match res {
            Ok(counts) => {
                if let Err(commit_err) = self.commit_batch() {
                    let _ = self.abort_batch();
                    return Err(commit_err);
                }
                Ok(counts)
            }
            Err(err) => {
                let _ = self.abort_batch();
                Err(err)
            }
        }
    }

    /// Imports an in-memory [`FsNode`] tree into `dst_path`.
    fn import_node(&mut self, node: &mut FsNode<'_>, dst_path: &str) -> FsVfsResult<FsNodeCounts> {
        self.begin_batch()?;
        let res = import_node_recursive(self, node, dst_path);
        match res {
            Ok(counts) => {
                if let Err(commit_err) = self.commit_batch() {
                    let _ = self.abort_batch();
                    return Err(commit_err);
                }
                Ok(counts)
            }
            Err(err) => {
                let _ = self.abort_batch();
                Err(err)
            }
        }
    }
}

fn import_tree_recursive<T: FsVfsMut + ?Sized>(
    dst: &mut T,
    src: &mut dyn FsVfs,
    src_path: &str,
    dst_path: &str,
) -> FsVfsResult<FsNodeCounts> {
    if is_wildcard(src_path) {
        let base_path = strip_wildcard(src_path);
        let mut counts = FsNodeCounts::default();
        for entry in src.read_dir(base_path)? {
            let child_src = join_paths(base_path, &entry);
            let child_dst = join_paths(dst_path, &entry);
            let c = import_tree_recursive(dst, src, &child_src, &child_dst)?;
            counts.dirs += c.dirs;
            counts.files += c.files;
            counts.symlinks += c.symlinks;
            counts.bytes += c.bytes;
        }
        return Ok(counts);
    }

    let stat = src.stat(src_path)?;
    let mut counts = FsNodeCounts::default();
    match stat.attr.kind {
        NodeKind::Directory => {
            counts.dirs += 1;
            if !dst_path.is_empty() && dst_path != "/" {
                dst.create_dir(dst_path, &stat.attr)?;
            }
            for entry in src.read_dir(src_path)? {
                let child_src = join_paths(src_path, &entry);
                let child_dst = join_paths(dst_path, &entry);
                let c = import_tree_recursive(dst, src, &child_src, &child_dst)?;
                counts.dirs += c.dirs;
                counts.files += c.files;
                counts.symlinks += c.symlinks;
                counts.bytes += c.bytes;
            }
        }
        NodeKind::Regular => {
            let mut stream = src.open_file(src_path)?;
            let size = stream.total_size().map_err(FsVfsError::IO)?;
            dst.write_file(dst_path, stream.as_mut(), size, &stat.attr, false)?;
            counts.files += 1;
            counts.bytes += size;
        }
        NodeKind::Symlink => {
            let target = src.read_link(src_path)?;
            dst.write_symlink(dst_path, &target, &stat.attr)?;
            counts.symlinks += 1;
        }
        _ => return Err(FsVfsError::Unsupported("Unsupported entry kind for import")),
    }
    Ok(counts)
}

fn import_node_recursive<T: FsVfsMut + ?Sized>(
    dst: &mut T,
    node: &mut FsNode<'_>,
    dst_path: &str,
) -> FsVfsResult<FsNodeCounts> {
    let mut counts = FsNodeCounts::default();
    match node {
        FsNode::Container { children, .. } => {
            for child in children {
                let child_dst = join_paths(dst_path, child.name());
                let c = import_node_recursive(dst, child, &child_dst)?;
                counts.dirs += c.dirs;
                counts.files += c.files;
                counts.symlinks += c.symlinks;
                counts.bytes += c.bytes;
            }
        }
        FsNode::Dir {
            name,
            children,
            attr,
        } => {
            counts.dirs += 1;
            let dir_path = if name.is_empty() {
                dst_path.to_string()
            } else if dst_path.is_empty() || dst_path == "/" {
                join_paths("/", name)
            } else {
                dst_path.to_string()
            };
            if !dir_path.is_empty() && dir_path != "/" {
                dst.create_dir(&dir_path, attr)?;
            }
            for child in children {
                let child_dst = join_paths(&dir_path, child.name());
                let c = import_node_recursive(dst, child, &child_dst)?;
                counts.dirs += c.dirs;
                counts.files += c.files;
                counts.symlinks += c.symlinks;
                counts.bytes += c.bytes;
            }
        }
        FsNode::File { source, attr, .. } => {
            let size = source.total_size().map_err(FsVfsError::IO)?;
            dst.write_file(dst_path, source.as_mut(), size, attr, false)?;
            counts.files += 1;
            counts.bytes += size;
        }
        FsNode::Symlink { target, attr, .. } => {
            dst.write_symlink(dst_path, target, attr)?;
            counts.symlinks += 1;
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::VerifyReport;
    use rimio::{RimIO, RimRead, SliceRimIO};

    #[test]
    fn mutation_guard_transitions_and_poison() {
        let mut guard = VfsMutationGuard::new();
        assert_eq!(guard.state(), MutationState::Ready);
        assert!(!guard.is_poisoned());
        assert!(guard.ensure_not_poisoned().is_ok());

        // Commit without active batch fails
        assert!(matches!(
            guard.commit_batch(),
            Err(FsVfsError::InvalidState(_))
        ));

        // Begin batch -> reject nested -> commit
        assert!(guard.begin_batch().is_ok());
        assert_eq!(guard.state(), MutationState::BatchActive);
        assert!(matches!(
            guard.begin_batch(),
            Err(FsVfsError::InvalidState(_))
        ));
        assert!(guard.commit_batch().is_ok());
        assert_eq!(guard.state(), MutationState::Ready);

        // Clean abort returns to Ready
        assert!(guard.begin_batch().is_ok());
        assert_eq!(guard.finish_abort(true), AbortOutcome::Clean);
        assert_eq!(guard.state(), MutationState::Ready);

        // Incoherent abort poisons session permanently
        assert!(guard.begin_batch().is_ok());
        assert_eq!(guard.finish_abort(false), AbortOutcome::Poisoned);
        assert!(guard.is_poisoned());
        assert_eq!(guard.ensure_not_poisoned(), Err(FsVfsError::Poisoned));
        assert_eq!(guard.begin_batch(), Err(FsVfsError::Poisoned));
        assert_eq!(guard.commit_batch(), Err(FsVfsError::Poisoned));
        assert_eq!(guard.finish_abort(true), AbortOutcome::Poisoned);
    }

    struct CorruptedDriver;
    impl FsDriver for CorruptedDriver {
        fn identifier(&self) -> &'static str {
            "CORRUPT"
        }
        fn probe(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
            Ok(ProbeMatch::Corrupted("damaged header"))
        }
        fn open_read<'a>(
            &self,
            _io: Box<dyn RimRead + 'a>,
            _hint: Option<&str>,
        ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
            Err(FsVfsError::Corrupted("damaged header"))
        }
        fn open_mut<'a>(
            &self,
            _io: Box<dyn RimIO + 'a>,
            _hint: Option<&str>,
        ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
            Err(FsVfsError::Unsupported("ro"))
        }
        fn check(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
            Ok(VerifyReport::default())
        }
    }

    struct AlwaysNoMatchDriver;
    impl FsDriver for AlwaysNoMatchDriver {
        fn identifier(&self) -> &'static str {
            "NOMATCH"
        }
        fn probe(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
            Ok(ProbeMatch::NoMatch)
        }
        fn open_read<'a>(
            &self,
            _io: Box<dyn RimRead + 'a>,
            _hint: Option<&str>,
        ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
            Err(FsVfsError::UnrecognizedFormat)
        }
        fn open_mut<'a>(
            &self,
            _io: Box<dyn RimIO + 'a>,
            _hint: Option<&str>,
        ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
            Err(FsVfsError::UnrecognizedFormat)
        }
        fn check(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
            Err(FsVfsError::UnrecognizedFormat)
        }
    }

    #[test]
    fn registry_stops_on_corrupted_and_errors_when_unrecognized() {
        let data = [0u8; 64];

        let mut reg = FsRegistry::new();
        reg.register(AlwaysNoMatchDriver);
        assert_eq!(
            reg.probe(&mut SliceRimIO::new(&data), None).err(),
            Some(FsVfsError::UnrecognizedFormat)
        );

        reg.register(CorruptedDriver);
        assert_eq!(
            reg.probe(&mut SliceRimIO::new(&data), None).err(),
            Some(FsVfsError::Corrupted("damaged header"))
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn std_vfs_rooted_read_parity_and_safety() {
        use crate::{StdResolver, resolver::FsTreeResolver};

        let root = std::env::temp_dir().join(format!("rim_std_vfs_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("empty.txt"), b"").unwrap();
        std::fs::write(root.join("hello.txt"), b"hello rim").unwrap();
        std::fs::write(root.join("sub").join("nested.bin"), [1u8, 2, 3, 4]).unwrap();

        let mut vfs = StdVfs::rooted(&root);
        let mut resolver = StdResolver::new();

        assert_eq!(vfs.identifier(), "HOST");
        assert!(vfs.capabilities().can_read);
        assert!(!vfs.capabilities().can_write);

        // Empty file has Some(0), directory has None
        let empty_stat = vfs.stat("/empty.txt").unwrap();
        assert_eq!(empty_stat.size, Some(0));
        assert!(empty_stat.is_file());

        let dir_stat = vfs.stat("/sub").unwrap();
        assert_eq!(dir_stat.size, None);
        assert!(dir_stat.is_dir());

        // Single-pass read_dir_entries parity with StdResolver
        let entries = vfs.read_dir_entries("/").unwrap();
        let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        let expected = resolver.read_dir(root.to_str().unwrap()).unwrap();
        assert_eq!(names, expected);

        let hello_entry = entries.iter().find(|e| e.name == "hello.txt").unwrap();
        assert_eq!(hello_entry.stat.size, Some(9));
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"hello rim");

        // try_exists distinguishes NotFound cleanly
        assert!(vfs.try_exists("/hello.txt").unwrap());
        assert!(!vfs.try_exists("/does_not_exist").unwrap());

        // Rooted StdVfs rejects parent traversal
        assert!(matches!(
            vfs.stat("/../escape"),
            Err(FsVfsError::InvalidPath(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "std")]
    #[test]
    fn std_vfs_mut_crud_and_readonly_guard() {
        let root =
            std::env::temp_dir().join(format!("rim_std_vfs_mut_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Read-only instance rejects mutations
        let mut ro = StdVfs::rooted(&root);
        assert_eq!(
            ro.create_dir("/dir", &FileAttributes::new_dir()),
            Err(FsVfsError::ReadOnly)
        );

        let mut rw = StdVfs::rooted_mut(&root);
        assert!(rw.capabilities().can_write);
        assert!(rw.capabilities().can_delete);
        assert!(rw.capabilities().can_rename);
        assert!(rw.capabilities().can_replace);

        rw.create_dir("/sub", &FileAttributes::new_dir()).unwrap();
        let mut payload = SliceRimIO::new(b"v1");
        rw.write_file(
            "/sub/a.txt",
            &mut payload,
            2,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

        // No overwrite -> AlreadyExists
        let mut payload2 = SliceRimIO::new(b"v2-longer");
        assert_eq!(
            rw.write_file(
                "/sub/a.txt",
                &mut payload2,
                9,
                &FileAttributes::new_file(),
                false
            ),
            Err(FsVfsError::AlreadyExists)
        );
        // Overwrite -> replaces cleanly
        rw.write_file(
            "/sub/a.txt",
            &mut payload2,
            9,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();
        assert_eq!(rw.read_file("/sub/a.txt").unwrap(), b"v2-longer");

        // Rename & descendant protection
        rw.rename("/sub/a.txt", "/sub/b.txt").unwrap();
        assert!(!rw.try_exists("/sub/a.txt").unwrap());
        assert_eq!(rw.read_file("/sub/b.txt").unwrap(), b"v2-longer");
        assert!(matches!(
            rw.rename("/sub", "/sub/inside"),
            Err(FsVfsError::InvalidPath(_))
        ));

        // Remove non-empty dir fails, then remove file & empty dir succeeds
        assert!(rw.remove("/sub").is_err());
        rw.remove("/sub/b.txt").unwrap();
        rw.remove("/sub").unwrap();
        assert!(!rw.try_exists("/sub").unwrap());

        let _ = std::fs::remove_dir_all(&root);
    }
}
