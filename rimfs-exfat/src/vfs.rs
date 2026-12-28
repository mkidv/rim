// SPDX-License-Identifier: MIT

//! exFAT Virtual Filesystem (`ExFatVfs<IO>`) and modular registry driver (`ExFatFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};

#[cfg(feature = "std")]
use std::{
    boxed::Box,
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use rimio::{RimIO, RimIOError, RimRead, run::RunList};

use crate::allocator::{ExFatAllocator, ExFatHandle, FsAllocator};
use crate::constant::EXFAT_EOD;
use crate::core::checker::VerifyReport;
use crate::core::cursor::ClusterCursor;
use crate::core::errors::{FsAllocatorError, FsError};
use crate::core::fat::FatDriver;
use crate::core::meta::FsMeta;
use crate::core::resolver::{FileAttributes, FsTreeResolver};
use crate::core::utils::stream_copy::write_stream_to_run_list;
use crate::core::vfs::{
    AbortOutcome, DirEntry, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState,
    ProbeMatch, VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::meta::ExFatMeta;
use crate::resolver::ExFatResolver;
use crate::types::{ExFatEntries, ExFatEodEntry};
use crate::upcase::UpcaseHandle;

#[derive(Debug)]
struct PendingDir {
    name: String,
    attr: FileAttributes,
    first_cluster: u32,
}

#[derive(Debug)]
struct BatchDirContext {
    path: String,
    handle: ExFatHandle,
    buf: Vec<u8>,
    names: BTreeSet<String>,
    pending: Option<PendingDir>,
}

#[derive(Default)]
struct ExFatWriteState {
    writable: bool,
    guard: VfsMutationGuard,
    upcase: Option<UpcaseHandle>,
    bitmap_chain: Option<RunList>,
    next_free_hint: Option<u32>,
    used_clusters: Option<u64>,
    batch_stack: Vec<BatchDirContext>,
    batch_dirty: bool,
}

impl ExFatWriteState {
    fn new(writable: bool) -> Self {
        Self {
            writable,
            guard: VfsMutationGuard::new(),
            upcase: None,
            bitmap_chain: None,
            next_free_hint: None,
            used_clusters: None,
            batch_stack: Vec::new(),
            batch_dirty: false,
        }
    }
}

/// Unified generic exFAT VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for ExFatVfs<IO>`: read-only navigation, native 1-pass `read_dir_entries`, streaming reads.
/// - `impl<IO: RimIO> FsVfsMut for ExFatVfs<IO>`: path-oriented `create_dir`/`write_file` and sequential batch imports.
pub struct ExFatVfs<IO> {
    io: IO,
    meta: ExFatMeta,
    write: ExFatWriteState,
}

impl<IO> ExFatVfs<IO> {
    pub fn new(io: IO, meta: ExFatMeta) -> Self {
        Self {
            io,
            meta,
            write: ExFatWriteState::new(false),
        }
    }

    pub fn new_mut(io: IO, meta: ExFatMeta) -> Self {
        Self {
            io,
            meta,
            write: ExFatWriteState::new(true),
        }
    }

    #[inline]
    pub fn meta(&self) -> &ExFatMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> ExFatVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = ExFatMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }

    pub fn open_mut(mut io: IO) -> FsVfsResult<Self>
    where
        IO: RimIO,
    {
        let meta = ExFatMeta::from_io(&mut io)?;
        Ok(Self::new_mut(io, meta))
    }

    fn ensure_readable(&self) -> FsVfsResult<()> {
        if self.write.guard.is_poisoned() {
            return Err(FsVfsError::Poisoned);
        }
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "Cannot read volume while a batch is active; commit or abort first",
            ));
        }
        Ok(())
    }
}

impl<IO: RimRead> FsVfs for ExFatVfs<IO> {
    fn identifier(&self) -> &'static str {
        "ExFAT"
    }

    fn capabilities(&self) -> VfsCapabilities {
        if self.write.writable {
            VfsCapabilities {
                can_read: true,
                can_write: true,
                can_delete: false,
                can_rename: false,
                can_replace: false,
                can_batch: true,
                case_sensitive: false,
                supports_symlinks: false,
            }
        } else {
            VfsCapabilities::read_only(false, false)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        self.ensure_readable()?;
        let trimmed = path.trim().trim_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed == "." {
            return Ok(VfsStat::new_dir(FileAttributes::new_dir()));
        }
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        let entry = resolver.resolve_entry(path)?;
        let attr = entry.attr();
        if entry.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else {
            Ok(VfsStat::new_file(entry.size() as u64, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.ensure_readable()?;
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        self.ensure_readable()?;
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        let entries = resolver.read_dir_entries_raw(path)?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry.name()?;
            let attr = entry.attr();
            let stat = if entry.is_dir() {
                VfsStat::new_dir(attr)
            } else {
                VfsStat::new_file(entry.size() as u64, attr)
            };
            out.push(DirEntry { name, stat });
        }
        Ok(out)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.ensure_readable()?;
        let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
        let (is_dir, first_cluster, size) = resolver.resolve_entry_info(path)?;
        if is_dir {
            return Err(FsVfsError::IsADirectory);
        }
        if size == 0 {
            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
        }
        let mut extents = Vec::new();
        let cs = self.meta.bytes_per_cluster as u64;
        let total_size = size as u64;
        let entry = resolver.resolve_entry(path)?;
        drop(resolver);

        if entry.stream.is_contiguous() {
            let phys = self.meta.unit_offset(first_cluster);
            extents.push(rimio::extent::IoExtent {
                logical_offset: 0,
                source_offset: Some(phys),
                len: total_size,
            });
        } else {
            let mut logical_offset = 0u64;
            let mut cur = ClusterCursor::new_safe(&self.meta, first_cluster);
            cur.for_each_run(&mut self.io, |_io, start, len| {
                if logical_offset >= total_size {
                    return Ok(());
                }
                let phys = self.meta.unit_offset(start);
                let run_bytes = (len as u64) * cs;
                let extent_len = core::cmp::min(run_bytes, total_size - logical_offset);
                extents.push(rimio::extent::IoExtent {
                    logical_offset,
                    source_offset: Some(phys),
                    len: extent_len,
                });
                logical_offset += extent_len;
                Ok(())
            })?;
        }

        Ok(Box::new(rimio::extent::ExtentRimRead::new(
            &mut self.io,
            extents,
            total_size,
        )))
    }
}

fn normalize_path(path: &str) -> FsVfsResult<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(FsVfsError::InvalidPath("Empty path"));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(FsVfsError::InvalidPath(
                    "Parent traversal '..' is not permitted",
                ));
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        let mut out = String::new();
        for p in parts {
            out.push('/');
            out.push_str(p);
        }
        Ok(out)
    }
}

fn split_parent_and_name(path: &str) -> FsVfsResult<(String, String)> {
    let norm = normalize_path(path)?;
    if norm == "/" {
        return Err(FsVfsError::InvalidPath(
            "Operation cannot target root directory",
        ));
    }
    let idx = norm.rfind('/').unwrap_or(0);
    let parent = if idx == 0 {
        "/".to_string()
    } else {
        norm[..idx].to_string()
    };
    let name = norm[idx + 1..].to_string();
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsVfsError::InvalidPath("Invalid entry name"));
    }
    if name.encode_utf16().count() > 255 {
        return Err(FsVfsError::InvalidPath(
            "exFAT entry name exceeds 255 UTF-16 code units",
        ));
    }
    Ok((parent, name))
}

fn is_ancestor_or_same_dir(ancestor: &str, descendant: &str) -> bool {
    if ancestor == "/" {
        return true;
    }
    if ancestor.eq_ignore_ascii_case(descendant) {
        return true;
    }
    descendant.len() > ancestor.len()
        && descendant.as_bytes()[ancestor.len()] == b'/'
        && descendant[..ancestor.len()].eq_ignore_ascii_case(ancestor)
}

fn map_alloc_err(e: FsAllocatorError) -> FsVfsError {
    match e {
        FsAllocatorError::IO(io) => FsVfsError::IO(io),
        FsAllocatorError::OutOfBlocks => FsVfsError::OutOfSpace,
        FsAllocatorError::InvalidSize => FsVfsError::InvalidPath("Invalid allocation size"),
        FsAllocatorError::Other(msg) => FsVfsError::Corrupted(msg),
    }
}

impl<IO: RimIO> ExFatVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.write.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.write.guard.ensure_not_poisoned()
    }

    fn ensure_write_resources(&mut self) -> FsVfsResult<()> {
        if self.write.upcase.is_none() {
            let upcase = UpcaseHandle::from_io(&mut self.io, &self.meta)?;
            self.write.upcase = Some(upcase);
        }
        if self.write.bitmap_chain.is_none()
            || self.write.next_free_hint.is_none()
            || self.write.used_clusters.is_none()
        {
            let alloc = ExFatAllocator::from_io(&mut self.io, &self.meta).map_err(map_alloc_err)?;
            self.write.bitmap_chain = Some(alloc.bitmap_chain);
            self.write.next_free_hint = Some(alloc.next_free_hint);
            self.write.used_clusters = Some(alloc.used_clusters);
        }
        Ok(())
    }

    fn allocate_clusters(&mut self, count: u64) -> FsVfsResult<ExFatHandle> {
        self.ensure_write_resources()?;
        let mut allocator = ExFatAllocator {
            meta: &self.meta,
            bitmap_chain: self.write.bitmap_chain.take().unwrap(),
            next_free_hint: self.write.next_free_hint.unwrap(),
            used_clusters: self.write.used_clusters.unwrap(),
        };
        let res = allocator.allocate(&mut self.io, count);
        self.write.bitmap_chain = Some(allocator.bitmap_chain);
        self.write.next_free_hint = Some(allocator.next_free_hint);
        self.write.used_clusters = Some(allocator.used_clusters);
        res.map_err(|e| {
            if matches!(e, FsAllocatorError::IO(_)) {
                self.write.guard.poison();
            }
            map_alloc_err(e)
        })
    }

    fn read_dir_raw(&mut self, dir_cluster: u32) -> FsVfsResult<(ExFatHandle, Vec<u8>)> {
        let mut chain_clusters = Vec::new();
        let mut cursor = ClusterCursor::new(&self.meta, dir_cluster);
        cursor.for_each_cluster(&mut self.io, |_io, c| {
            chain_clusters.push(c);
            Ok(())
        })?;
        let cs = self.meta.unit_size() as usize;
        let mut buf = vec![0u8; chain_clusters.len() * cs];
        for (i, &c) in chain_clusters.iter().enumerate() {
            let off = self.meta.unit_offset(c);
            self.io.read_at(off, &mut buf[i * cs..(i + 1) * cs])?;
        }
        let eod_pos = buf
            .chunks_exact(32)
            .position(|entry| entry[0] == EXFAT_EOD)
            .unwrap_or(buf.len() / 32);
        buf.truncate(eod_pos * 32);
        let handle = ExFatHandle::from_chain(RunList::from_units(&chain_clusters));
        Ok((handle, buf))
    }

    fn write_dir_raw(&mut self, handle: &mut ExFatHandle, buf: &mut Vec<u8>) -> FsVfsResult<()> {
        if buf.is_empty() || buf[buf.len() - 32] != EXFAT_EOD {
            ExFatEodEntry::new().to_raw_buffer(buf);
        }
        let cs = self.meta.unit_size() as usize;
        let need_clusters = buf.len().div_ceil(cs).max(1) as u64;
        let cur_clusters = handle.cluster_chain.total_units();
        if cur_clusters < need_clusters {
            let extra = self.allocate_clusters(need_clusters - cur_clusters)?;
            handle.cluster_chain.extend(&extra.cluster_chain);
        }

        let mut buf_offset = 0usize;
        for run in handle.cluster_chain.iter() {
            let run_offset = self.meta.unit_offset(run.start as u32);
            let run_bytes = (run.length * self.meta.unit_size()) as usize;
            if buf_offset < buf.len() {
                let chunk_len = (buf.len() - buf_offset).min(run_bytes);
                self.io
                    .write_at(run_offset, &buf[buf_offset..buf_offset + chunk_len])?;
                if chunk_len < run_bytes {
                    self.io.zero_at(
                        run_offset + chunk_len as u64,
                        (run_bytes - chunk_len) as u64,
                    )?;
                }
                buf_offset += chunk_len;
            } else {
                self.io.zero_at(run_offset, run_bytes as u64)?;
            }
        }
        let mut fd = FatDriver::new(&self.meta);
        fd.write_run_list(&mut self.io, &handle.cluster_chain)?;
        Ok(())
    }

    fn flush_top_batch_dir(&mut self) -> FsVfsResult<()> {
        if let Some(mut ctx) = self.write.batch_stack.pop() {
            self.write.batch_dirty = true;
            if let Err(e) = self.write_dir_raw(&mut ctx.handle, &mut ctx.buf) {
                self.write.guard.poison();
                return Err(e);
            }
            if let Some(pd) = ctx.pending
                && let Some(parent) = self.write.batch_stack.last_mut()
            {
                let cluster_size = self.meta.unit_size();
                let data_len = (ctx.buf.len() as u64).div_ceil(cluster_size) * cluster_size;
                let upcase = self.write.upcase.as_ref().unwrap();
                ExFatEntries::dir_with_len(&pd.name, pd.first_cluster, &pd.attr, data_len, upcase)?
                    .to_raw_buffer(&mut parent.buf);
            }
        }
        Ok(())
    }

    fn ensure_batch_parent(&mut self, parent_path: &str) -> FsVfsResult<()> {
        while let Some(top) = self.write.batch_stack.last() {
            if top.path.eq_ignore_ascii_case(parent_path) {
                return Ok(());
            }
            if is_ancestor_or_same_dir(&top.path, parent_path) {
                break;
            }
            self.flush_top_batch_dir()?;
        }

        if self
            .write
            .batch_stack
            .last()
            .is_none_or(|top| !top.path.eq_ignore_ascii_case(parent_path))
        {
            while !self.write.batch_stack.is_empty() {
                self.flush_top_batch_dir()?;
            }
            let (is_dir, cluster, _) = {
                let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
                resolver.resolve_entry_info(parent_path)?
            };
            if !is_dir {
                return Err(FsVfsError::NotADirectory);
            }
            let existing_names: BTreeSet<String> = {
                let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
                resolver
                    .read_dir(parent_path)?
                    .into_iter()
                    .map(|n| n.to_ascii_lowercase())
                    .collect()
            };
            let (handle, buf) = self.read_dir_raw(cluster)?;
            self.write.batch_stack.push(BatchDirContext {
                path: parent_path.to_string(),
                handle,
                buf,
                names: existing_names,
                pending: None,
            });
        }
        Ok(())
    }
}

impl<IO: RimIO> FsVfsMut for ExFatVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.write.guard.state()
    }

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.ensure_write_resources()?;
        let norm_path = normalize_path(path)?;
        let (parent_path, name) = split_parent_and_name(&norm_path)?;

        if self.write.guard.is_batch_active() {
            self.ensure_batch_parent(&parent_path)?;
            let name_lower = name.to_ascii_lowercase();
            if self
                .write
                .batch_stack
                .last()
                .unwrap()
                .names
                .contains(&name_lower)
            {
                return Err(FsVfsError::AlreadyExists);
            }
            let child_handle = self.allocate_clusters(1)?;
            self.write.batch_dirty = true;
            self.write
                .batch_stack
                .last_mut()
                .unwrap()
                .names
                .insert(name_lower);
            self.write.batch_stack.push(BatchDirContext {
                path: norm_path,
                handle: child_handle.clone(),
                buf: Vec::new(),
                names: BTreeSet::new(),
                pending: Some(PendingDir {
                    name,
                    attr: attr.clone(),
                    first_cluster: child_handle.cluster_id,
                }),
            });
            return Ok(());
        }

        // Interactive create_dir
        let (parent_is_dir, parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            if resolver
                .read_dir(&parent_path)?
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&name))
            {
                return Err(FsVfsError::AlreadyExists);
            }
        }
        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let mut child_handle = self.allocate_clusters(1)?;
        let mut child_buf = Vec::new();
        let res = (|| -> FsVfsResult<()> {
            self.write_dir_raw(&mut child_handle, &mut child_buf)?;
            let cs = self.meta.unit_size();
            let upcase = self.write.upcase.as_ref().unwrap();
            ExFatEntries::dir_with_len(&name, child_handle.cluster_id, attr, cs, upcase)?
                .to_raw_buffer(&mut parent_buf);
            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;
            self.io.flush()?;
            Ok(())
        })();
        if let Err(e) = res {
            self.write.guard.poison();
            return Err(e);
        }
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
        if overwrite {
            return Err(FsVfsError::Unsupported(
                "In-place file replacement is not yet implemented on exFAT",
            ));
        }
        self.ensure_write_resources()?;
        let norm_path = normalize_path(path)?;
        let (parent_path, name) = split_parent_and_name(&norm_path)?;

        if self.write.guard.is_batch_active() {
            self.ensure_batch_parent(&parent_path)?;
            let name_lower = name.to_ascii_lowercase();
            if self
                .write
                .batch_stack
                .last()
                .unwrap()
                .names
                .contains(&name_lower)
            {
                return Err(FsVfsError::AlreadyExists);
            }
            let handle = if size == 0 {
                None
            } else {
                let need = size.div_ceil(self.meta.unit_size());
                Some(self.allocate_clusters(need)?)
            };
            if let Some(ref h) = handle {
                self.write.batch_dirty = true;
                if let Err(e) = write_stream_to_run_list(
                    &mut self.io,
                    &self.meta,
                    source,
                    &h.cluster_chain,
                    size,
                ) {
                    self.write.guard.poison();
                    return Err(FsVfsError::IO(e));
                }
            }
            let upcase = self.write.upcase.as_ref().unwrap();
            let entry = match handle {
                None => ExFatEntries::file(&name, 0, 0, attr, upcase)?,
                Some(h) if h.cluster_chain.is_contiguous() => {
                    ExFatEntries::file_contiguous(&name, h.cluster_id, size, attr, upcase)?
                }
                Some(h) => ExFatEntries::file(&name, h.cluster_id, size, attr, upcase)?,
            };
            let parent_ctx = self.write.batch_stack.last_mut().unwrap();
            entry.to_raw_buffer(&mut parent_ctx.buf);
            parent_ctx.names.insert(name_lower);
            return Ok(());
        }

        // Interactive write_file (non-overwrite)
        let (parent_is_dir, parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            if resolver
                .read_dir(&parent_path)?
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&name))
            {
                return Err(FsVfsError::AlreadyExists);
            }
        }
        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let handle = if size == 0 {
            None
        } else {
            let need = size.div_ceil(self.meta.unit_size());
            Some(self.allocate_clusters(need)?)
        };
        let res = (|| -> FsVfsResult<()> {
            if let Some(ref h) = handle {
                write_stream_to_run_list(&mut self.io, &self.meta, source, &h.cluster_chain, size)?;
            }
            let upcase = self.write.upcase.as_ref().unwrap();
            let entry = match handle {
                None => ExFatEntries::file(&name, 0, 0, attr, upcase)?,
                Some(h) if h.cluster_chain.is_contiguous() => {
                    ExFatEntries::file_contiguous(&name, h.cluster_id, size, attr, upcase)?
                }
                Some(h) => ExFatEntries::file(&name, h.cluster_id, size, attr, upcase)?,
            };
            entry.to_raw_buffer(&mut parent_buf);
            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;
            self.io.flush()?;
            Ok(())
        })();
        if let Err(e) = res {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn remove(&mut self, _path: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "remove() is not yet implemented on exFAT",
        ))
    }

    fn rename(&mut self, _from: &str, _to: &str) -> FsVfsResult<()> {
        Err(FsVfsError::Unsupported(
            "rename() is not yet implemented on exFAT",
        ))
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "Use commit_batch() to finalize an active batch",
            ));
        }
        if let Err(e) = self.io.flush() {
            self.write.guard.poison();
            return Err(FsVfsError::IO(e));
        }
        Ok(())
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.ensure_write_resources()?;
        self.write.guard.begin_batch()?;
        self.write.batch_stack.clear();
        self.write.batch_dirty = false;
        Ok(())
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if !self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState("No active batch to commit"));
        }
        let res = (|| -> FsVfsResult<()> {
            while !self.write.batch_stack.is_empty() {
                self.flush_top_batch_dir()?;
            }
            self.io.flush()?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.write.batch_dirty = false;
                self.write.guard.commit_batch()
            }
            Err(e) => {
                self.write.guard.poison();
                Err(e)
            }
        }
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        if !self.write.writable {
            return Err(FsVfsError::ReadOnly);
        }
        if !self.write.guard.is_batch_active() && !self.write.guard.is_poisoned() {
            return Err(FsVfsError::InvalidState("No active batch to abort"));
        }
        self.write.batch_stack.clear();
        let coherent = !self.write.batch_dirty && !self.write.guard.is_poisoned();
        self.write.batch_dirty = false;
        Ok(self.write.guard.finish_abort(coherent))
    }
}

/// Modular [`FsDriver`] implementation for exFAT.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExFatFsDriver;

impl ExFatFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for ExFatFsDriver {
    fn identifier(&self) -> &'static str {
        "ExFAT"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let mut header = [0u8; 16];
        match io.read_at(0, &mut header) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if &header[3..11] != b"EXFAT   " {
            return Ok(ProbeMatch::NoMatch);
        }
        match ExFatMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated exFAT VBR"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid exFAT volume")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(ExFatVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Ok(Box::new(ExFatVfs::open_mut(io)?))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ExFatMeta::from_io(io)?;
        let mut checker = crate::checker::ExFatChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExFatFormatter;
    use crate::core::formatter::FsFormatter;
    use crate::core::resolver::FsNode;
    use rimio::{MemRimIO, SliceRimIO};

    #[test]
    fn exfat_vfs_mut_batch_interactive_and_single_pass_listing() {
        let meta = ExFatMeta::new(16 * 1024 * 1024, Some("EXVFS")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            ExFatFormatter::new(&mut io, &meta).format(false).unwrap();
        }

        // Batch import_node
        let mut tree = FsNode::Container {
            children: vec![
                FsNode::new_file("readme.txt", b"hello exfat".to_vec()),
                FsNode::Dir {
                    name: "docs".to_string(),
                    children: vec![FsNode::new_file("spec.md", vec![0x42u8; 4096])],
                    attr: FileAttributes::new_dir(),
                },
            ],
            attr: FileAttributes::new_dir(),
        };
        {
            let mut vfs = ExFatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
            let counts = vfs.import_node(&mut tree, "/").unwrap();
            assert_eq!(counts.files, 2);
            assert_eq!(vfs.mutation_state(), MutationState::Ready);

            // Interactive create_dir & write_file
            vfs.create_dir("/extra", &FileAttributes::new_dir())
                .unwrap();
            let mut data = SliceRimIO::new(b"interactive");
            vfs.write_file(
                "/extra/note.txt",
                &mut data,
                11,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();

            // Native single-pass read_dir_entries
            let entries = vfs.read_dir_entries("/").unwrap();
            assert_eq!(entries.len(), 3);
            let readme = entries.iter().find(|e| e.name == "readme.txt").unwrap();
            assert_eq!(readme.stat.size, Some(11));
            assert_eq!(vfs.read_file("/extra/note.txt").unwrap(), b"interactive");
        }

        // Strictly read-only integrity check
        let driver = ExFatFsDriver::new();
        let rep = driver.check(&mut SliceRimIO::new(&buf), None).unwrap();
        assert!(!rep.has_error(), "exFAT check failed: {rep:?}");
    }
}
