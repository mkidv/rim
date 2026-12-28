// SPDX-License-Identifier: MIT

//! NTFS 3.1 Virtual Filesystem (`NtfsVfs<IO>`) and modular registry driver (`NtfsFsDriver`).

mod mut_ops;
pub(crate) mod read_ops;
#[cfg(test)]
mod tests;

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};

use rimio::{RimIO, RimIOError, RimRead};

use crate::checker::NtfsChecker;
use crate::constant::MFT_RECORD_ROOT;
use crate::core::checker::VerifyReport;
use crate::core::errors::FsError;
use crate::core::resolver::walker::{WalkerDataSource, walk_path};
use crate::core::resolver::{FileAttributes, FsResolverError, FsResolverResult};
use crate::core::vfs::{
    FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, ProbeMatch, VfsCapabilities, VfsDirEntry,
    VfsMutationGuard, VfsStat,
};
use crate::meta::NtfsMeta;
use crate::mft;
use crate::types::NtfsAttributeType;
use crate::upcase::UpcaseHandle;
use crate::view::runlist::NtfsRun;
use read_ops::{CachedDirEntry, NtfsDirEntry, NtfsStreamSpec};

/// Unified generic NTFS 3.1 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for NtfsVfs<IO>`: read-only navigation, cached MFT/dir listing.
/// - `impl<IO: RimIO> FsVfsMut for NtfsVfs<IO>`: full interactive CRUD (`create_dir`, `write_file` with replace, `remove`, `rename`), batch mode, and tree/node imports.
pub struct NtfsVfs<IO> {
    io: IO,
    meta: NtfsMeta,
    writable: bool,
    guard: VfsMutationGuard,
    batch_dirty: bool,
    upcase: UpcaseHandle,
    dir_cache: BTreeMap<u64, Vec<CachedDirEntry>>,
    mft_cache: BTreeMap<u64, Vec<u8>>,
    mft_runs: Vec<NtfsRun>,
}

impl<IO> NtfsVfs<IO> {
    pub fn new(io: IO, meta: NtfsMeta) -> Self {
        let upcase = UpcaseHandle::from_flavor(&meta.upcase_flavor);
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
            upcase,
            dir_cache: BTreeMap::new(),
            mft_cache: BTreeMap::new(),
            mft_runs: Vec::new(),
        }
    }

    pub fn new_mut(io: IO, meta: NtfsMeta) -> Self {
        let upcase = UpcaseHandle::from_flavor(&meta.upcase_flavor);
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
            upcase,
            dir_cache: BTreeMap::new(),
            mft_cache: BTreeMap::new(),
            mft_runs: Vec::new(),
        }
    }

    pub(crate) fn invalidate_read_cache(&mut self) {
        self.dir_cache.clear();
        self.mft_cache.clear();
        self.mft_runs.clear();
    }

    #[inline]
    pub fn meta(&self) -> &NtfsMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> NtfsVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = NtfsMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }

    pub fn open_mut(mut io: IO) -> FsVfsResult<Self>
    where
        IO: RimIO,
    {
        let meta = NtfsMeta::from_io(&mut io)?;
        Ok(Self::new_mut(io, meta))
    }

    pub(crate) fn read_mft_record(&mut self, record_number: u64) -> FsResolverResult<Vec<u8>> {
        if let Some(cached) = self.mft_cache.get(&record_number) {
            return Ok(cached.clone());
        }

        if self.mft_runs.is_empty() {
            let rec0 = mft::read_record_direct(&mut self.io, &self.meta, 0)?;
            self.mft_runs = mft::extract_mft_runs(&rec0)?;
            if self.mft_runs.is_empty() {
                return Err(FsResolverError::Invalid("Missing MFT runs"));
            }
            self.mft_cache.insert(0, rec0.clone());
            if record_number == 0 {
                return Ok(rec0);
            }
        }
        let record =
            mft::read_record_from_runs(&mut self.io, &self.meta, record_number, &self.mft_runs)?;

        if self.mft_cache.len() >= 128 {
            self.mft_cache.retain(|&k, _| k == 0);
        }
        self.mft_cache.insert(record_number, record.clone());
        Ok(record)
    }

    pub(crate) fn read_file_stream(
        &mut self,
        record_number: u64,
        stream_name: Option<&str>,
    ) -> FsResolverResult<Vec<u8>> {
        let record = self.read_mft_record(record_number)?;
        let attr = read_ops::find_attribute_named(&record, NtfsAttributeType::Data, stream_name)?
            .ok_or(FsResolverError::NotFound)?;

        if attr.is_resident() {
            let content = read_ops::get_resident_attribute_content(attr)?;
            Ok(content.to_vec())
        } else {
            read_ops::get_non_resident_attribute_content(&mut self.io, &self.meta, attr)
        }
    }

    pub(crate) fn get_non_resident_attribute_content(
        &mut self,
        attr: crate::view::attr_view::AttrRef<'_>,
    ) -> FsResolverResult<Vec<u8>> {
        read_ops::get_non_resident_attribute_content(&mut self.io, &self.meta, attr)
    }

    pub(crate) fn load_directory_entries(&mut self, record_number: u64) -> FsResolverResult<()> {
        if self.dir_cache.contains_key(&record_number) {
            return Ok(());
        }
        let record = self.read_mft_record(record_number)?;
        let entries =
            read_ops::load_directory_entries_from_record(&mut self.io, &self.meta, &record)?;
        if self.dir_cache.len() >= 128 {
            self.dir_cache.clear();
        }
        self.dir_cache.insert(record_number, entries);
        Ok(())
    }

    pub(crate) fn read_directory_entries(
        &mut self,
        record_number: u64,
    ) -> FsResolverResult<Vec<(String, u64, FileAttributes)>> {
        self.load_directory_entries(record_number)?;
        Ok(self
            .dir_cache
            .get(&record_number)
            .map(|entries| {
                entries
                    .iter()
                    .map(|(name, mft_num, attr, _)| (name.clone(), *mft_num, attr.clone()))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub(crate) fn resolve_path_internal(
        &mut self,
        path: &str,
    ) -> FsResolverResult<(bool, u64, usize)> {
        match walk_path(self, path) {
            Ok(Some(entry)) => Ok((true, entry.mft_num, 0)),
            Ok(None) => Ok((true, MFT_RECORD_ROOT, 0)),
            Err(FsResolverError::NotFound) => Ok((false, 0, 0)),
            Err(e) => Err(e),
        }
    }
}

impl<IO: RimRead> WalkerDataSource for NtfsVfs<IO> {
    type Entry = NtfsDirEntry;
    type NodeId = u64;

    fn root_node(&self) -> Self::NodeId {
        MFT_RECORD_ROOT
    }

    fn find_entry(
        &mut self,
        dir_mft: Self::NodeId,
        name: &str,
    ) -> FsResolverResult<Option<Self::Entry>> {
        self.load_directory_entries(dir_mft)?;

        let target_u16: Vec<u16> = name.encode_utf16().collect();
        if let Some(entries) = self.dir_cache.get(&dir_mft) {
            for (entry_name, mft_num, attr, _) in entries {
                if read_ops::eq_utf8_to_utf16_upcase(entry_name, &target_u16, &self.upcase) {
                    return Ok(Some(NtfsDirEntry {
                        mft_num: *mft_num,
                        is_dir: attr.is_dir(),
                    }));
                }
            }
        }
        Ok(None)
    }

    fn is_dir(&self, entry: &Self::Entry) -> bool {
        entry.is_dir
    }

    fn entry_node(&self, entry: &Self::Entry) -> Self::NodeId {
        entry.mft_num
    }
}

impl<IO: RimRead> FsVfs for NtfsVfs<IO> {
    fn identifier(&self) -> &'static str {
        "NTFS"
    }

    fn capabilities(&self) -> VfsCapabilities {
        if self.writable {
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
        self.guard.ensure_not_poisoned()?;
        let (found, mft_num, _) = self.resolve_path_internal(path)?;
        if !found {
            return Err(FsVfsError::NotFound);
        }
        let record = self.read_mft_record(mft_num)?;
        let attr = read_ops::parse_mft_attributes(&record)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else {
            let size = match read_ops::build_file_stream_spec(&mut self.io, &self.meta, &record)? {
                NtfsStreamSpec::Empty => 0,
                NtfsStreamSpec::Resident(bytes) => bytes.len() as u64,
                NtfsStreamSpec::NonResident { total_size, .. } => total_size,
            };
            Ok(VfsStat::new_file(size, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.guard.ensure_not_poisoned()?;
        let (found, mft_num, _) = self.resolve_path_internal(path)?;
        if !found {
            return Err(FsVfsError::NotFound);
        }
        self.load_directory_entries(mft_num)?;
        let entries = self.dir_cache.get(&mft_num).unwrap();
        Ok(entries.iter().map(|(name, _, _, _)| name.clone()).collect())
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<VfsDirEntry>> {
        self.guard.ensure_not_poisoned()?;
        let (found, mft_num, _) = self.resolve_path_internal(path)?;
        if !found {
            return Err(FsVfsError::NotFound);
        }
        self.load_directory_entries(mft_num)?;
        Ok(self
            .dir_cache
            .get(&mft_num)
            .map(|entries| {
                entries
                    .iter()
                    .map(|(name, _, attr, size)| VfsDirEntry {
                        name: name.clone(),
                        stat: VfsStat {
                            size: *size,
                            attr: attr.clone(),
                        },
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.guard.ensure_not_poisoned()?;
        let (found, mft_num, _) = self.resolve_path_internal(path)?;
        if !found {
            return Err(FsVfsError::NotFound);
        }
        let record = self.read_mft_record(mft_num)?;
        let spec = read_ops::build_file_stream_spec(&mut self.io, &self.meta, &record)?;
        match spec {
            NtfsStreamSpec::Empty => Ok(Box::new(rimio::SliceRimIO::new(&[]))),
            NtfsStreamSpec::Resident(bytes) => Ok(Box::new(rimio::prelude::VecRimIO::new(bytes))),
            NtfsStreamSpec::NonResident {
                extents,
                total_size,
            } => Ok(Box::new(rimio::extent::ExtentRimRead::new(
                &mut self.io,
                extents,
                total_size,
            ))),
        }
    }
}

/// Modular [`FsDriver`] implementation for NTFS 3.1.
#[derive(Debug, Default, Clone, Copy)]
pub struct NtfsFsDriver;

impl NtfsFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for NtfsFsDriver {
    fn identifier(&self) -> &'static str {
        "NTFS"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        let mut header = [0u8; 16];
        match io.read_at(0, &mut header) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if &header[3..11] != b"NTFS    " {
            return Ok(ProbeMatch::NoMatch);
        }
        match NtfsMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated NTFS VBR"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid NTFS volume")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(NtfsVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Ok(Box::new(NtfsVfs::open_mut(io)?))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = NtfsMeta::from_io(io)?;
        let mut checker = NtfsChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}
