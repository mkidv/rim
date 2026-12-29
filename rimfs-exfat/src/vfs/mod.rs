// SPDX-License-Identifier: MIT

//! exFAT Virtual Filesystem (`ExFatVfs<IO>`) and modular registry driver (`ExFatFsDriver`).

mod mut_ops;
pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, collections::BTreeSet, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, collections::BTreeSet, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead, run::RunList};

use crate::allocator::ExFatHandle;
use crate::checker::ExFatChecker;
use crate::core::checker::VerifyReport;
use crate::core::cursor::ClusterCursor;
use crate::core::errors::FsError;
use crate::core::meta::FsMeta;
use crate::core::resolver::FileAttributes;
use crate::core::resolver::FsResolverResult;
use crate::core::resolver::walker::{WalkerDataSource, walk_path};
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsDirEntry,
    VfsMutationGuard, VfsStat,
};
use crate::meta::ExFatMeta;
use crate::types::ExFatEntries;
use crate::upcase::UpcaseHandle;
use read_ops::{find_in_dir, read_dir_entries};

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
    read_upcase: Option<UpcaseHandle>,
    dir_streams: Vec<(u32, bool, u64)>,
}

impl<IO> ExFatVfs<IO> {
    pub fn new(io: IO, meta: ExFatMeta) -> Self {
        Self {
            io,
            meta,
            write: ExFatWriteState::new(false),
            read_upcase: None,
            dir_streams: Vec::new(),
        }
    }

    pub fn new_mut(io: IO, meta: ExFatMeta) -> Self {
        Self {
            io,
            meta,
            write: ExFatWriteState::new(true),
            read_upcase: None,
            dir_streams: Vec::new(),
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

    fn ensure_read_upcase(&mut self) -> FsVfsResult<()> {
        if self.read_upcase.is_none() {
            let upcase = UpcaseHandle::from_io(&mut self.io, &self.meta)?;
            self.read_upcase = Some(upcase);
        }
        Ok(())
    }

    pub(crate) fn resolve_entry(&mut self, path: &str) -> FsVfsResult<ExFatEntries> {
        self.ensure_read_upcase()?;
        self.dir_streams.clear();
        let entry = walk_path(self, path)?.ok_or(FsVfsError::InvalidPath(
            "Cannot resolve file entry for root",
        ))?;
        Ok(entry)
    }

    pub(crate) fn resolve_entry_info(&mut self, path: &str) -> FsVfsResult<(bool, u32, u64)> {
        self.ensure_read_upcase()?;
        self.dir_streams.clear();
        let trimmed = path.trim().trim_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed == "." {
            return Ok((true, self.meta.root_unit(), 0));
        }
        let entry = walk_path(self, path)?.ok_or(FsVfsError::NotFound)?;
        Ok((
            entry.is_dir(),
            entry.first_cluster(),
            entry.stream.data_length.get(),
        ))
    }

    pub(crate) fn read_dir_entries_raw(&mut self, path: &str) -> FsVfsResult<Vec<ExFatEntries>> {
        let (is_dir, cluster, _) = self.resolve_entry_info(path)?;
        if !is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (is_contiguous, data_len) = self
            .dir_streams
            .iter()
            .find(|(c, _, _)| *c == cluster)
            .map(|(_, contig, len)| (*contig, *len))
            .unwrap_or((false, 0));
        Ok(read_dir_entries(
            &mut self.io,
            &self.meta,
            cluster,
            is_contiguous,
            data_len,
        )?)
    }

    pub(crate) fn read_dir_names(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        let entries = self.read_dir_entries_raw(path)?;
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            names.push(entry.name()?);
        }
        Ok(names)
    }
}

impl<IO: RimRead> WalkerDataSource for ExFatVfs<IO> {
    type Entry = ExFatEntries;
    type NodeId = u32;

    fn root_node(&self) -> Self::NodeId {
        self.meta.root_unit()
    }

    fn find_entry(
        &mut self,
        dir_cluster: Self::NodeId,
        name: &str,
    ) -> FsResolverResult<Option<Self::Entry>> {
        let (is_contiguous, data_len) = self
            .dir_streams
            .iter()
            .find(|(c, _, _)| *c == dir_cluster)
            .map(|(_, contig, len)| (*contig, *len))
            .unwrap_or((false, 0));
        let res = find_in_dir(
            &mut self.io,
            &self.meta,
            dir_cluster,
            is_contiguous,
            data_len,
            name,
            self.read_upcase.as_ref(),
        )?;
        if let Some(ref e) = res
            && e.is_dir()
        {
            if self.dir_streams.len() >= 256 {
                self.dir_streams.clear();
            }
            self.dir_streams
                .retain(|(cluster, _, _)| *cluster != e.first_cluster());
            self.dir_streams.push((
                e.first_cluster(),
                e.stream.is_contiguous(),
                e.stream.data_length.get(),
            ));
        }
        Ok(res)
    }

    fn is_dir(&self, entry: &Self::Entry) -> bool {
        entry.is_dir()
    }

    fn entry_node(&self, entry: &Self::Entry) -> Self::NodeId {
        entry.first_cluster()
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
                can_delete: true,
                can_rename: true,
                can_replace: true,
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
        let entry = self.resolve_entry(path)?;
        let attr = entry.attr();
        if entry.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else {
            Ok(VfsStat::new_file(entry.size() as u64, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.ensure_readable()?;
        self.read_dir_names(path)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<VfsDirEntry>> {
        self.ensure_readable()?;
        let entries = self.read_dir_entries_raw(path)?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry.name()?;
            let attr = entry.attr();
            let stat = if entry.is_dir() {
                VfsStat::new_dir(attr)
            } else {
                VfsStat::new_file(entry.size() as u64, attr)
            };
            out.push(VfsDirEntry { name, stat });
        }
        Ok(out)
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.ensure_readable()?;
        let entry = self.resolve_entry(path)?;
        if entry.is_dir() {
            return Err(FsVfsError::IsADirectory);
        }
        let size = entry.stream.data_length.get();
        if size == 0 {
            return Ok(Box::new(rimio::SliceRimIO::new(&[])));
        }
        let first_cluster = entry.first_cluster();
        let mut extents = Vec::new();
        let cs = self.meta.bytes_per_cluster as u64;
        let total_size = size;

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
        let mut checker = ExFatChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
