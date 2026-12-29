// SPDX-License-Identifier: MIT

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};
#[cfg(feature = "std")]
use std::{
    string::{String, ToString},
    vec,
    vec::Vec,
};

use super::NtfsVfs;
use crate::allocator::NtfsAllocator;
use crate::attr::{NtfsFileAttributes, NtfsFileAttributesExt};
use crate::constant::{
    MFT_RECORD_ROOT, MFT_RECORD_USNJRNL, NTFS_INDX_SIGNATURE, SECURITY_ID_EVERYONE,
};
use crate::core::allocator::FsAllocator;
use crate::core::errors::FsAllocatorError;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::utils::stream_copy::write_stream_to_run_list;
use crate::core::vfs::{
    AbortOutcome, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState, is_ancestor_or_same_dir,
    normalize_vfs_path, split_parent_and_name,
};
use crate::injector::NtfsInjector;
use crate::mft::{self, MftAllocator, parse_mft_reference, system_file_mft_reference};
use crate::types::security::SECURITY_DESCRIPTOR_ROOT;
use crate::types::{
    DirectoryIndexResult, FileNameAttribute, IndexEntryFlags, IndexEntryHeader, IndexNodeHeader,
    IndexTreeBuilder, NtfsAttribute, NtfsAttributeType, NtfsFileNameNamespace, NtfsIndexEntry,
    NtfsMftRecord, StandardInformationHeader,
};
use crate::utils::{
    current_ntfs_time, decode_usa_fixup, determine_file_name_namespace, generate_dos_8_3_name,
    is_valid_dos_8_3,
};
use crate::view::attr_view::AttrView;
use crate::view::mft_view::MftRecordView;
use rimio::{
    RimIO, RimRead,
    run::{Run, RunList},
};
use zerocopy::FromBytes;

fn split_ntfs_parent_and_name(path: &str) -> FsVfsResult<(String, String)> {
    let (parent, name) = split_parent_and_name(path)?;
    if name.encode_utf16().count() > 255 {
        return Err(FsVfsError::InvalidPath(
            "NTFS entry name exceeds 255 UTF-16 code units",
        ));
    }
    Ok((parent, name))
}

fn entry_name_string(entry: &NtfsIndexEntry) -> String {
    String::from_utf16_lossy(&entry.name)
}

fn entry_mft_num(entry: &NtfsIndexEntry) -> u64 {
    parse_mft_reference(entry.file_ref).0
}

fn push_dir_index_entries(
    entries: &mut Vec<NtfsIndexEntry>,
    parent_mft: u64,
    child_mft: u64,
    name: &str,
    attrs: NtfsFileAttributes,
    timestamp: u64,
) {
    let child_ref = system_file_mft_reference(child_mft);
    let parent_ref = system_file_mft_reference(parent_mft);
    if is_valid_dos_8_3(name) {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        entries.push(
            NtfsIndexEntry::new(
                child_ref,
                parent_ref,
                name_utf16,
                attrs,
                IndexEntryFlags::empty(),
                None,
            )
            .with_timestamps(timestamp)
            .with_namespace(NtfsFileNameNamespace::Win32AndDos)
            .with_sizes(0, 0),
        );
    } else {
        let dos_name = generate_dos_8_3_name(name);
        let dos_utf16: Vec<u16> = dos_name.encode_utf16().collect();
        entries.push(
            NtfsIndexEntry::new(
                child_ref,
                parent_ref,
                dos_utf16,
                attrs,
                IndexEntryFlags::empty(),
                None,
            )
            .with_timestamps(timestamp)
            .with_namespace(NtfsFileNameNamespace::Dos)
            .with_sizes(0, 0),
        );
        let win32_utf16: Vec<u16> = name.encode_utf16().collect();
        entries.push(
            NtfsIndexEntry::new(
                child_ref,
                parent_ref,
                win32_utf16,
                attrs,
                IndexEntryFlags::empty(),
                None,
            )
            .with_timestamps(timestamp)
            .with_namespace(NtfsFileNameNamespace::Win32)
            .with_sizes(0, 0),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_file_index_entry(
    entries: &mut Vec<NtfsIndexEntry>,
    parent_mft: u64,
    child_mft: u64,
    name: &str,
    attrs: NtfsFileAttributes,
    size: u64,
    allocated_size: u64,
    timestamp: u64,
) {
    let child_ref = system_file_mft_reference(child_mft);
    let parent_ref = system_file_mft_reference(parent_mft);
    let ns = determine_file_name_namespace(name);
    let name_utf16: Vec<u16> = name.encode_utf16().collect();
    entries.push(
        NtfsIndexEntry::new(
            child_ref,
            parent_ref,
            name_utf16,
            attrs,
            IndexEntryFlags::empty(),
            None,
        )
        .with_timestamps(timestamp)
        .with_namespace(ns)
        .with_sizes(size, allocated_size),
    );
}

struct NtfsDirMeta {
    parent_mft: u64,
    name: String,
    file_attrs: NtfsFileAttributes,
    timestamp: u64,
    existing_runs: Option<RunList>,
}

impl<IO: RimIO> NtfsVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()
    }

    fn ensure_contiguous_mft(&mut self) -> FsVfsResult<()> {
        let rec0 = mft::read_record_direct(&mut self.io, &self.meta, 0)?;
        let runs = mft::extract_mft_runs(&rec0)?;
        if runs.len() != 1 || runs[0].lcn != Some(self.meta.mft_lcn) {
            return Err(FsVfsError::Unsupported(
                "Mutation of fragmented MFT is unsupported",
            ));
        }
        Ok(())
    }

    fn resolve_dir_mft(&mut self, path: &str) -> FsVfsResult<u64> {
        let (found, mft_num, _) = self.resolve_path_internal(path)?;
        if !found {
            return Err(FsVfsError::NotFound);
        }
        let rec = mft::read_record(&mut self.io, &self.meta, mft_num)?;
        let view = MftRecordView::new(&rec)
            .map_err(|_| FsVfsError::Corrupted("Invalid directory MFT record"))?;
        if !view.is_dir() {
            return Err(FsVfsError::NotADirectory);
        }
        Ok(mft_num)
    }

    fn read_dir_record_state(
        &mut self,
        dir_mft: u64,
    ) -> FsVfsResult<(NtfsDirMeta, Vec<NtfsIndexEntry>)> {
        let record = mft::read_record(&mut self.io, &self.meta, dir_mft)?;
        let view = MftRecordView::new(&record)
            .map_err(|_| FsVfsError::Corrupted("Failed to parse directory MFT record"))?;

        // Extract directory metadata from its $FILE_NAME attribute(s)
        let mut parent_mft = MFT_RECORD_ROOT;
        let mut name = ".".to_string();
        let mut file_attrs = NtfsFileAttributes::I30_INDEX;
        let mut timestamp = current_ntfs_time();
        if dir_mft != MFT_RECORD_ROOT {
            for attr_res in view.attrs() {
                let Ok(attr_ref) = attr_res else {
                    continue;
                };
                if attr_ref.ty() == NtfsAttributeType::FileName as u32
                    && let Ok(AttrView::Resident { value, .. }) = attr_ref.as_view()
                    && let Ok((fn_hdr, rest)) = FileNameAttribute::ref_from_prefix(value)
                {
                    let nlen = fn_hdr.filename_length as usize;
                    if rest.len() >= nlen * 2 {
                        let u16s: Vec<u16> = rest[..nlen * 2]
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        let decoded = String::from_utf16_lossy(&u16s);
                        // Prefer non-DOS (Win32 / Win32AndDos / Posix) name
                        if fn_hdr.namespace != NtfsFileNameNamespace::Dos as u8 || name == "." {
                            parent_mft = parse_mft_reference(fn_hdr.parent_directory.get()).0;
                            name = decoded;
                            file_attrs = NtfsFileAttributes::from_bits_truncate(
                                fn_hdr.file_attributes.get(),
                            ) | NtfsFileAttributes::I30_INDEX;
                            timestamp = fn_hdr.creation_time.get();
                        }
                    }
                }
            }
        }

        let mut entries = Vec::new();
        // 1. Resident entries in $INDEX_ROOT
        if let Ok(Some(attr_ref)) = view.find_named(NtfsAttributeType::IndexRoot, Some("$I30"))
            && let Ok(AttrView::Resident { value, .. }) = attr_ref.as_view()
            && value.len() >= 32
        {
            let (node_hdr, _) = IndexNodeHeader::ref_from_prefix(&value[16..])
                .map_err(|_| FsVfsError::Corrupted("Truncated index node header"))?;
            let entries_start = 16 + node_hdr.entries_offset.get() as usize;
            let entries_end = 16 + node_hdr.index_length.get() as usize;
            if entries_start <= entries_end && entries_end <= value.len() {
                let data = &value[entries_start..entries_end];
                let mut off = 0;
                while off + 16 <= data.len() {
                    let (eh, _) = IndexEntryHeader::ref_from_prefix(&data[off..])
                        .map_err(|_| FsVfsError::Corrupted("Truncated index entry header"))?;
                    let elen = eh.entry_length.get() as usize;
                    if (eh.flags & 0x02) != 0 || elen < 16 || off + elen > data.len() {
                        break;
                    }
                    if let Some(entry) = NtfsIndexEntry::from_raw(&data[off..off + elen])
                        && !entries
                            .iter()
                            .any(|e: &NtfsIndexEntry| e.name == entry.name)
                    {
                        entries.push(entry);
                    }
                    off += elen;
                }
            }
        }

        // 2. Non-resident entries in $INDEX_ALLOCATION
        let mut existing_runs = None;
        if let Ok(Some(attr_ref)) =
            view.find_named(NtfsAttributeType::IndexAllocation, Some("$I30"))
            && let Ok(AttrView::NonResident { runlist, .. }) = attr_ref.as_view()
        {
            let mut rl = RunList::new();
            let block_size = self.meta.index_record_size as usize;
            let cluster_bytes = self.meta.bytes_per_cluster as usize;
            for run in runlist.iter() {
                if let Some(lcn) = run.lcn {
                    rl.push(Run::new(lcn, run.len));
                    let offset = self.meta.lcn_to_offset(lcn);
                    let run_bytes = run.len as usize * cluster_bytes;
                    let mut buf = vec![0u8; run_bytes];
                    self.io.read_at(offset, &mut buf)?;
                    for chunk in buf.chunks_exact_mut(block_size) {
                        if chunk.len() < 40 || chunk[0..4] != NTFS_INDX_SIGNATURE {
                            continue;
                        }
                        if !decode_usa_fixup(chunk, self.meta.bytes_per_sector as usize) {
                            continue;
                        }
                        let (node_hdr, _) = IndexNodeHeader::ref_from_prefix(&chunk[24..])
                            .map_err(|_| FsVfsError::Corrupted("Truncated index node header"))?;
                        let entries_start = 24 + node_hdr.entries_offset.get() as usize;
                        let entries_end = 24 + node_hdr.index_length.get() as usize;
                        if entries_start <= entries_end && entries_end <= chunk.len() {
                            let data = &chunk[entries_start..entries_end];
                            let mut off = 0;
                            while off + 16 <= data.len() {
                                let (eh, _) = IndexEntryHeader::ref_from_prefix(&data[off..])
                                    .map_err(|_| {
                                        FsVfsError::Corrupted("Truncated index entry header")
                                    })?;
                                let elen = eh.entry_length.get() as usize;
                                if (eh.flags & 0x02) != 0 || elen < 16 || off + elen > data.len() {
                                    break;
                                }
                                if let Some(entry) =
                                    NtfsIndexEntry::from_raw(&data[off..off + elen])
                                    && !entries
                                        .iter()
                                        .any(|e: &NtfsIndexEntry| e.name == entry.name)
                                {
                                    entries.push(entry);
                                }
                                off += elen;
                            }
                        }
                    }
                }
            }
            if !rl.is_empty() {
                existing_runs = Some(rl);
            }
        }

        Ok((
            NtfsDirMeta {
                parent_mft,
                name,
                file_attrs,
                timestamp,
                existing_runs,
            },
            entries,
        ))
    }

    fn write_dir_record(
        &mut self,
        dir_mft: u64,
        dir_meta: NtfsDirMeta,
        entries: Vec<NtfsIndexEntry>,
        allocator: &mut NtfsAllocator<'_>,
    ) -> FsVfsResult<()> {
        let is_root = dir_mft == MFT_RECORD_ROOT;
        let file_name_attrs = if is_root {
            (NtfsFileAttributes::HIDDEN | NtfsFileAttributes::SYSTEM)
                | NtfsFileAttributes::I30_INDEX
        } else {
            dir_meta.file_attrs
        };
        let std_attrs = if is_root {
            NtfsFileAttributes::HIDDEN | NtfsFileAttributes::SYSTEM | NtfsFileAttributes::DIRECTORY
        } else {
            dir_meta.file_attrs - NtfsFileAttributes::I30_INDEX
        };
        let parent_ref = if is_root {
            system_file_mft_reference(MFT_RECORD_ROOT)
        } else {
            system_file_mft_reference(dir_meta.parent_mft)
        };

        let mut record = NtfsMftRecord::new(dir_mft as u32, true, true);
        if is_root {
            record.add_attribute(NtfsAttribute::standard_info_basic(
                std_attrs,
                dir_meta.timestamp,
            ));
        } else {
            record.add_attribute(NtfsAttribute::standard_info_custom(
                std_attrs,
                SECURITY_ID_EVERYONE,
                dir_meta.timestamp,
            ));
        }

        if is_root || is_valid_dos_8_3(&dir_meta.name) {
            record.add_attribute(NtfsAttribute::file_name_custom(
                parent_ref,
                &dir_meta.name,
                0,
                file_name_attrs,
                NtfsFileNameNamespace::Win32AndDos,
                dir_meta.timestamp,
            ));
        } else {
            let dos_name = generate_dos_8_3_name(&dir_meta.name);
            record.header.link_count = 2.into();
            record.add_attribute(NtfsAttribute::file_name_custom(
                parent_ref,
                &dos_name,
                0,
                file_name_attrs,
                NtfsFileNameNamespace::Dos,
                dir_meta.timestamp,
            ));
            record.add_attribute(NtfsAttribute::file_name_custom(
                parent_ref,
                &dir_meta.name,
                0,
                file_name_attrs,
                NtfsFileNameNamespace::Win32,
                dir_meta.timestamp,
            ));
        }

        if is_root {
            record.add_attribute(NtfsAttribute::security_descriptor(
                SECURITY_DESCRIPTOR_ROOT.to_bytes(),
            ));
        }

        let index_res = IndexTreeBuilder::build_directory_index(&self.meta, entries)?;
        let clusters_per_index = self.meta.clusters_per_index_record_raw();
        match index_res {
            DirectoryIndexResult::Resident { entries_buf } => {
                if let Some(old) = dir_meta.existing_runs {
                    for r in old.iter() {
                        allocator
                            .free_range(&mut self.io, r.start, r.length)
                            .map_err(FsVfsError::from)?;
                    }
                }
                record.add_attribute(NtfsAttribute::index_root_i30(
                    entries_buf,
                    clusters_per_index,
                    self.meta.index_record_size,
                    false,
                ));
            }
            DirectoryIndexResult::NonResident { layout } => {
                let runs = if dir_meta.existing_runs.as_ref().map(|r| r.total_units())
                    == Some(layout.total_clusters)
                {
                    dir_meta.existing_runs.unwrap()
                } else {
                    if let Some(old) = dir_meta.existing_runs {
                        for r in old.iter() {
                            allocator
                                .free_range(&mut self.io, r.start, r.length)
                                .map_err(FsVfsError::from)?;
                        }
                    }
                    allocator
                        .allocate_contiguous(&mut self.io, layout.total_clusters)
                        .map_err(FsVfsError::from)?
                        .runs
                };
                layout.write_allocation_blocks(&mut self.io, &self.meta, &runs)?;
                record.add_attribute(NtfsAttribute::index_root_i30(
                    layout.root_entries,
                    clusters_per_index,
                    self.meta.index_record_size,
                    true,
                ));
                record.add_attribute(NtfsAttribute::non_resident(
                    NtfsAttributeType::IndexAllocation,
                    "$I30",
                    &self.meta,
                    &runs,
                    layout.total_clusters * self.meta.bytes_per_cluster as u64,
                ));
                record.add_attribute(NtfsAttribute::bitmap_named("$I30", layout.bitmap));
            }
        }

        record.write_to_mft(&mut self.io, &self.meta, dir_mft)?;
        Ok(())
    }

    fn free_mft_record_and_runs(
        &mut self,
        target_mft: u64,
        allocator: &mut NtfsAllocator<'_>,
        mft_allocator: &mut MftAllocator<'_>,
    ) -> FsVfsResult<()> {
        let record = mft::read_record(&mut self.io, &self.meta, target_mft)?;
        if let Ok(view) = MftRecordView::new(&record) {
            for attr_res in view.attrs() {
                let Ok(attr_ref) = attr_res else {
                    continue;
                };
                if (attr_ref.ty() == NtfsAttributeType::Data as u32
                    || attr_ref.ty() == NtfsAttributeType::IndexAllocation as u32)
                    && let Ok(AttrView::NonResident { runlist, .. }) = attr_ref.as_view()
                {
                    for run in runlist.iter() {
                        if let Some(lcn) = run.lcn {
                            allocator
                                .free_range(&mut self.io, lcn, run.len)
                                .map_err(FsVfsError::from)?;
                        }
                    }
                }
            }
        }
        let zeroed = vec![0u8; self.meta.mft_record_size as usize];
        self.io
            .write_at(self.meta.mft_record_offset(target_mft), &zeroed)?;
        mft_allocator
            .free_record(&mut self.io, target_mft)
            .map_err(FsVfsError::from)?;
        Ok(())
    }

    fn flush_ntfs_allocators(
        &mut self,
        allocator: &mut NtfsAllocator<'_>,
        mft_allocator: &mut MftAllocator<'_>,
    ) -> FsVfsResult<()> {
        self.invalidate_read_cache();
        mft_allocator
            .flush(&mut self.io)
            .map_err(FsVfsError::from)?;
        allocator.flush(&mut self.io).map_err(FsVfsError::from)?;
        if !self.guard.is_batch_active() {
            self.io.flush()?;
        }
        Ok(())
    }
}

impl<IO: RimIO> FsVfsMut for NtfsVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.ensure_contiguous_mft()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_ntfs_parent_and_name(&norm_path)?;
        let parent_mft = self.resolve_dir_mft(&parent_path)?;

        let (parent_meta, mut parent_entries) = self.read_dir_record_state(parent_mft)?;
        if parent_entries
            .iter()
            .any(|e| entry_name_string(e).eq_ignore_ascii_case(&name))
        {
            return Err(FsVfsError::AlreadyExists);
        }

        let meta_copy = self.meta.clone();
        let mut mft_allocator =
            MftAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;
        let mut allocator =
            NtfsAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;

        let child_mft = mft_allocator
            .allocate_unit(&mut self.io)
            .map_err(FsVfsError::from)?
            .0;
        self.batch_dirty = true;

        let timestamp = current_ntfs_time();
        let dir_fn_attrs =
            (attr.as_ntfs_attr() - NtfsFileAttributes::DIRECTORY) | NtfsFileAttributes::I30_INDEX;

        let res = (|| -> FsVfsResult<()> {
            self.write_dir_record(
                child_mft,
                NtfsDirMeta {
                    parent_mft,
                    name: name.clone(),
                    file_attrs: dir_fn_attrs,
                    timestamp,
                    existing_runs: None,
                },
                Vec::new(),
                &mut allocator,
            )?;
            push_dir_index_entries(
                &mut parent_entries,
                parent_mft,
                child_mft,
                &name,
                dir_fn_attrs,
                timestamp,
            );
            self.write_dir_record(parent_mft, parent_meta, parent_entries, &mut allocator)?;
            self.flush_ntfs_allocators(&mut allocator, &mut mft_allocator)?;
            Ok(())
        })();
        if let Err(e) = res {
            self.guard.poison();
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
        self.ensure_contiguous_mft()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_ntfs_parent_and_name(&norm_path)?;
        let parent_mft = self.resolve_dir_mft(&parent_path)?;

        let (parent_meta, mut parent_entries) = self.read_dir_record_state(parent_mft)?;
        let existing_mft = parent_entries
            .iter()
            .find(|e| entry_name_string(e).eq_ignore_ascii_case(&name))
            .map(entry_mft_num);

        if let Some(old_mft) = existing_mft {
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
            if old_mft <= MFT_RECORD_USNJRNL {
                return Err(FsVfsError::InvalidPath("Cannot overwrite NTFS system file"));
            }
            let old_rec = mft::read_record(&mut self.io, &self.meta, old_mft)?;
            let old_view = MftRecordView::new(&old_rec)
                .map_err(|_| FsVfsError::Corrupted("Invalid existing MFT record"))?;
            if old_view.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
        }

        let meta_copy = self.meta.clone();
        let mut mft_allocator =
            MftAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;
        let mut allocator =
            NtfsAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;

        // Prepare data BEFORE modifying parent index so source errors / OutOfSpace leave old file intact
        let resident_max = (self.meta.mft_record_size as usize).saturating_sub(400);
        let (data_attr, allocated_size, allocated_runs) = if size == 0 {
            (NtfsAttribute::data_empty(), 0u64, None)
        } else if (size as usize) < resident_max {
            let mut data = vec![0u8; size as usize];
            source.read_at(0, &mut data)?;
            (NtfsAttribute::data_resident(data), size, None)
        } else {
            let clusters = size.div_ceil(self.meta.bytes_per_cluster as u64);
            let alloc_sz = clusters * self.meta.bytes_per_cluster as u64;
            let handle = allocator.allocate(&mut self.io, clusters).map_err(|e| {
                if matches!(e, FsAllocatorError::IO(_)) {
                    self.guard.poison();
                }
                FsVfsError::from(e)
            })?;
            if let Err(e) =
                write_stream_to_run_list(&mut self.io, &self.meta, source, &handle.runs, size)
            {
                let mut rollback_ok = true;
                for r in handle.runs.iter() {
                    if allocator
                        .free_range(&mut self.io, r.start, r.length)
                        .is_err()
                    {
                        rollback_ok = false;
                    }
                }
                if !rollback_ok {
                    self.guard.poison();
                }
                return Err(FsVfsError::IO(e));
            }
            let attr_data = NtfsAttribute::non_resident(
                NtfsAttributeType::Data,
                "",
                &self.meta,
                &handle.runs,
                size,
            );
            (attr_data, alloc_sz, Some(handle.runs))
        };

        let new_mft = match mft_allocator.allocate_unit(&mut self.io) {
            Ok(h) => h.0,
            Err(e) => {
                if let Some(runs) = allocated_runs {
                    for r in runs.iter() {
                        let _ = allocator.free_range(&mut self.io, r.start, r.length);
                    }
                }
                return Err(FsVfsError::from(e));
            }
        };

        self.batch_dirty = true;
        let timestamp = current_ntfs_time();
        let ntfs_attr = attr.as_ntfs_attr();
        let parent_ref = system_file_mft_reference(parent_mft);
        let ns = determine_file_name_namespace(&name);

        let res = (|| -> FsVfsResult<()> {
            let mut record = NtfsMftRecord::new(new_mft as u32, false, true);
            record.add_attribute(NtfsAttribute::standard_info_custom(
                ntfs_attr,
                SECURITY_ID_EVERYONE,
                timestamp,
            ));
            record.add_attribute(NtfsAttribute::file_name_with_sizes_custom(
                parent_ref,
                &name,
                allocated_size,
                size,
                ntfs_attr,
                ns,
                timestamp,
            ));
            record.add_attribute(data_attr);
            record.write_to_mft(&mut self.io, &self.meta, new_mft)?;

            if let Some(old_mft) = existing_mft {
                parent_entries.retain(|e| entry_mft_num(e) != old_mft);
            }
            push_file_index_entry(
                &mut parent_entries,
                parent_mft,
                new_mft,
                &name,
                ntfs_attr,
                size,
                allocated_size,
                timestamp,
            );
            self.write_dir_record(parent_mft, parent_meta, parent_entries, &mut allocator)?;

            if let Some(old_mft) = existing_mft {
                self.free_mft_record_and_runs(old_mft, &mut allocator, &mut mft_allocator)?;
            }
            self.flush_ntfs_allocators(&mut allocator, &mut mft_allocator)?;
            Ok(())
        })();
        if let Err(e) = res {
            self.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "remove() is not permitted while a batch is active",
            ));
        }
        self.ensure_contiguous_mft()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_ntfs_parent_and_name(&norm_path)?;
        let parent_mft = self.resolve_dir_mft(&parent_path)?;

        let (parent_meta, mut parent_entries) = self.read_dir_record_state(parent_mft)?;
        let Some(target_mft) = parent_entries
            .iter()
            .find(|e| entry_name_string(e).eq_ignore_ascii_case(&name))
            .map(entry_mft_num)
        else {
            return Err(FsVfsError::NotFound);
        };
        if target_mft <= MFT_RECORD_USNJRNL {
            return Err(FsVfsError::InvalidPath("Cannot remove NTFS system file"));
        }

        let target_rec = mft::read_record(&mut self.io, &self.meta, target_mft)?;
        let target_view = MftRecordView::new(&target_rec)
            .map_err(|_| FsVfsError::Corrupted("Invalid target MFT record"))?;
        if target_view.is_dir() {
            let (_, child_entries) = self.read_dir_record_state(target_mft)?;
            if !child_entries.is_empty() {
                return Err(FsVfsError::DirectoryNotEmpty);
            }
        }

        let meta_copy = self.meta.clone();
        let mut mft_allocator =
            MftAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;
        let mut allocator =
            NtfsAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;

        let res = (|| -> FsVfsResult<()> {
            parent_entries.retain(|e| entry_mft_num(e) != target_mft);
            self.write_dir_record(parent_mft, parent_meta, parent_entries, &mut allocator)?;
            self.free_mft_record_and_runs(target_mft, &mut allocator, &mut mft_allocator)?;
            self.flush_ntfs_allocators(&mut allocator, &mut mft_allocator)?;
            Ok(())
        })();
        if let Err(e) = res {
            self.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "rename() is not permitted while a batch is active",
            ));
        }
        self.ensure_contiguous_mft()?;
        let from_norm = normalize_vfs_path(from)?;
        let to_norm = normalize_vfs_path(to)?;
        let (from_parent, from_name) = split_ntfs_parent_and_name(&from_norm)?;
        let (to_parent, to_name) = split_ntfs_parent_and_name(&to_norm)?;

        let src_parent_mft = self.resolve_dir_mft(&from_parent)?;
        let (src_parent_meta, mut src_entries) = self.read_dir_record_state(src_parent_mft)?;
        let Some(moved_entry) = src_entries
            .iter()
            .find(|e| entry_name_string(e).eq_ignore_ascii_case(&from_name))
            .cloned()
        else {
            return Err(FsVfsError::NotFound);
        };
        let moved_mft = entry_mft_num(&moved_entry);
        if moved_mft <= MFT_RECORD_USNJRNL {
            return Err(FsVfsError::InvalidPath("Cannot rename NTFS system file"));
        }

        let moved_rec = mft::read_record(&mut self.io, &self.meta, moved_mft)?;
        let moved_view = MftRecordView::new(&moved_rec)
            .map_err(|_| FsVfsError::Corrupted("Invalid source MFT record"))?;
        let is_dir = moved_view.is_dir();

        if is_dir
            && is_ancestor_or_same_dir(&from_norm, &to_norm, false)
            && !from_norm.eq_ignore_ascii_case(&to_norm)
        {
            return Err(FsVfsError::InvalidPath(
                "Cannot move a directory into itself or a descendant",
            ));
        }

        let same_parent = from_parent.eq_ignore_ascii_case(&to_parent);
        if same_parent && from_name == to_name {
            return Ok(());
        }

        let dst_parent_mft = if same_parent {
            src_parent_mft
        } else {
            self.resolve_dir_mft(&to_parent)?
        };

        let dst_state = if same_parent {
            if !from_name.eq_ignore_ascii_case(&to_name)
                && src_entries
                    .iter()
                    .any(|e| entry_name_string(e).eq_ignore_ascii_case(&to_name))
            {
                return Err(FsVfsError::AlreadyExists);
            }
            None
        } else {
            let (dst_meta, dst_entries) = self.read_dir_record_state(dst_parent_mft)?;
            if dst_entries
                .iter()
                .any(|e| entry_name_string(e).eq_ignore_ascii_case(&to_name))
            {
                return Err(FsVfsError::AlreadyExists);
            }
            Some((dst_meta, dst_entries))
        };

        let meta_copy = self.meta.clone();
        let mut mft_allocator =
            MftAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;
        let mut allocator =
            NtfsAllocator::from_io(&mut self.io, &meta_copy).map_err(FsVfsError::from)?;

        let res = (|| -> FsVfsResult<()> {
            // 1. Update moved MFT record's $FILE_NAME (new name & new parent_ref)
            if is_dir {
                let (mut dir_meta, child_entries) = self.read_dir_record_state(moved_mft)?;
                dir_meta.parent_mft = dst_parent_mft;
                dir_meta.name = to_name.clone();
                let dir_fn_attrs = dir_meta.file_attrs;
                let dir_ts = dir_meta.timestamp;
                self.write_dir_record(moved_mft, dir_meta, child_entries, &mut allocator)?;

                src_entries.retain(|e| entry_mft_num(e) != moved_mft);
                if let Some((dst_meta, mut dst_entries)) = dst_state {
                    push_dir_index_entries(
                        &mut dst_entries,
                        dst_parent_mft,
                        moved_mft,
                        &to_name,
                        dir_fn_attrs,
                        dir_ts,
                    );
                    self.write_dir_record(dst_parent_mft, dst_meta, dst_entries, &mut allocator)?;
                    self.write_dir_record(
                        src_parent_mft,
                        src_parent_meta,
                        src_entries,
                        &mut allocator,
                    )?;
                } else {
                    push_dir_index_entries(
                        &mut src_entries,
                        src_parent_mft,
                        moved_mft,
                        &to_name,
                        dir_fn_attrs,
                        dir_ts,
                    );
                    self.write_dir_record(
                        src_parent_mft,
                        src_parent_meta,
                        src_entries,
                        &mut allocator,
                    )?;
                }
            } else {
                // File MFT record: preserve $STANDARD_INFORMATION and $DATA, rebuild $FILE_NAME
                let (std_attrs, timestamp) = if let Ok(Some(si)) =
                    moved_view.find(NtfsAttributeType::StandardInformation)
                    && let Ok(AttrView::Resident { value, .. }) = si.as_view()
                    && let Ok((si_hdr, _)) = StandardInformationHeader::ref_from_prefix(value)
                {
                    (
                        NtfsFileAttributes::from_bits_truncate(si_hdr.file_attributes.get()),
                        si_hdr.creation_time.get(),
                    )
                } else {
                    (NtfsFileAttributes::ARCHIVE, current_ntfs_time())
                };

                let (data_attr, file_size, alloc_size) =
                    if let Ok(Some(da)) = moved_view.find(NtfsAttributeType::Data) {
                        match da.as_view() {
                            Ok(AttrView::Resident { value, .. }) => {
                                let len = value.len() as u64;
                                (NtfsAttribute::data_resident(value.to_vec()), len, len)
                            }
                            Ok(AttrView::NonResident {
                                runlist,
                                data_size,
                                allocated_size,
                                ..
                            }) => {
                                let mut rl = RunList::new();
                                for r in runlist.iter() {
                                    if let Some(lcn) = r.lcn {
                                        rl.push(Run::new(lcn, r.len));
                                    }
                                }
                                (
                                    NtfsAttribute::non_resident(
                                        NtfsAttributeType::Data,
                                        "",
                                        &self.meta,
                                        &rl,
                                        data_size,
                                    ),
                                    data_size,
                                    allocated_size,
                                )
                            }
                            Err(_) => (NtfsAttribute::data_empty(), 0, 0),
                        }
                    } else {
                        (NtfsAttribute::data_empty(), 0, 0)
                    };

                let new_parent_ref = system_file_mft_reference(dst_parent_mft);
                let ns = determine_file_name_namespace(&to_name);
                let mut record = NtfsMftRecord::new(moved_mft as u32, false, true);
                record.add_attribute(NtfsAttribute::standard_info_custom(
                    std_attrs,
                    SECURITY_ID_EVERYONE,
                    timestamp,
                ));
                record.add_attribute(NtfsAttribute::file_name_with_sizes_custom(
                    new_parent_ref,
                    &to_name,
                    alloc_size,
                    file_size,
                    std_attrs,
                    ns,
                    timestamp,
                ));
                record.add_attribute(data_attr);
                record.write_to_mft(&mut self.io, &self.meta, moved_mft)?;

                src_entries.retain(|e| entry_mft_num(e) != moved_mft);
                if let Some((dst_meta, mut dst_entries)) = dst_state {
                    push_file_index_entry(
                        &mut dst_entries,
                        dst_parent_mft,
                        moved_mft,
                        &to_name,
                        std_attrs,
                        file_size,
                        alloc_size,
                        timestamp,
                    );
                    self.write_dir_record(dst_parent_mft, dst_meta, dst_entries, &mut allocator)?;
                    self.write_dir_record(
                        src_parent_mft,
                        src_parent_meta,
                        src_entries,
                        &mut allocator,
                    )?;
                } else {
                    push_file_index_entry(
                        &mut src_entries,
                        src_parent_mft,
                        moved_mft,
                        &to_name,
                        std_attrs,
                        file_size,
                        alloc_size,
                        timestamp,
                    );
                    self.write_dir_record(
                        src_parent_mft,
                        src_parent_meta,
                        src_entries,
                        &mut allocator,
                    )?;
                }
            }

            self.flush_ntfs_allocators(&mut allocator, &mut mft_allocator)?;
            Ok(())
        })();
        if let Err(e) = res {
            self.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "Use commit_batch() to finalize an active batch",
            ));
        }
        if let Err(e) = self.io.flush() {
            self.guard.poison();
            return Err(FsVfsError::IO(e));
        }
        Ok(())
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.guard.begin_batch()?;
        self.batch_dirty = false;
        Ok(())
    }

    fn commit_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if !self.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState("No active batch to commit"));
        }
        if let Err(e) = self.io.flush() {
            self.guard.poison();
            return Err(FsVfsError::IO(e));
        }
        self.invalidate_read_cache();
        self.batch_dirty = false;
        self.guard.commit_batch()
    }

    fn abort_batch(&mut self) -> FsVfsResult<AbortOutcome> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        if !self.guard.is_batch_active() && !self.guard.is_poisoned() {
            return Err(FsVfsError::InvalidState("No active batch to abort"));
        }
        let coherent = !self.batch_dirty && !self.guard.is_poisoned();
        self.batch_dirty = false;
        Ok(self.guard.finish_abort(coherent))
    }

    fn import_tree(
        &mut self,
        src: &mut dyn FsVfs,
        src_path: &str,
        dst_path: &str,
    ) -> FsVfsResult<FsNodeCounts> {
        self.ensure_writable()?;
        let trimmed = dst_path.trim().trim_matches('/');
        if !trimmed.is_empty() {
            return Err(FsVfsError::Unsupported(
                "NTFS batch import currently targets volume root '/'",
            ));
        }
        self.invalidate_read_cache();
        let mut injector = NtfsInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree_from_vfs(src, src_path) {
            Ok(counts) => Ok(counts),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
    }

    fn import_node(&mut self, node: &mut FsNode<'_>, dst_path: &str) -> FsVfsResult<FsNodeCounts> {
        self.ensure_writable()?;
        let trimmed = dst_path.trim().trim_matches('/');
        if !trimmed.is_empty() {
            return Err(FsVfsError::Unsupported(
                "NTFS batch import currently targets volume root '/'",
            ));
        }
        self.invalidate_read_cache();
        let mut injector = NtfsInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
    }
}
