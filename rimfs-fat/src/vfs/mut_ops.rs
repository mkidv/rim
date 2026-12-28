// SPDX-License-Identifier: MIT

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};
#[cfg(feature = "std")]
use std::{
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use super::{BatchDirContext, FatVfs};
use crate::allocator::{FatAllocator, FatHandle};
use crate::attr::FatFileAttributes;
use crate::constant::*;
use crate::core::allocator::FsAllocator;
use crate::core::cursor::ClusterCursor;
use crate::core::errors::FsAllocatorError;
use crate::core::fat::FatDriver;
use crate::core::meta::FsMeta;
use crate::core::resolver::FileAttributes;
use crate::core::utils::checksum_utils::crc32_reader;
use crate::core::utils::stream_copy::write_stream_to_run_list;
use crate::core::vfs::{
    AbortOutcome, FsVfsError, FsVfsMut, FsVfsResult, MutationState, is_ancestor_or_same_dir,
    normalize_vfs_path, split_parent_and_name,
};
use crate::meta::FatMeta;
use crate::resolver::read_dir_entries as raw_read_dir_entries;
use crate::types::{FatEntries, FatEodEntry, FatFsInfo};
use rimio::{RimIO, RimRead, RimReadStructExt, RimWriteStructExt, run::RunList};

fn split_fat_parent_and_name(path: &str) -> FsVfsResult<(String, String)> {
    let (parent, name) = split_parent_and_name(path)?;
    if name.encode_utf16().count() > 255 {
        return Err(FsVfsError::InvalidPath(
            "FAT entry name exceeds 255 UTF-16 code units",
        ));
    }
    Ok((parent, name))
}

fn collect_entry_names_lower(meta: &FatMeta, buf: &[u8]) -> FsVfsResult<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut lfn_stack: Vec<[u8; 32]> = Vec::new();
    for chunk in buf.chunks_exact(32) {
        let first = chunk[0];
        if first == FAT_EOD {
            break;
        }
        if first == FAT_ENTRY_DELETED {
            lfn_stack.clear();
            continue;
        }
        let attr = chunk[11];
        if attr == FatFileAttributes::LFN.bits() {
            if let Ok(arr) = chunk.try_into() {
                lfn_stack.push(arr);
            }
            continue;
        }
        if attr & FatFileAttributes::VOLUME_ID.bits() != 0 {
            lfn_stack.clear();
            continue;
        }
        let name11 = &chunk[0..11];
        if attr & FatFileAttributes::DIRECTORY.bits() != 0
            && (name11 == FAT_DOT_NAME || name11 == FAT_DOTDOT_NAME)
        {
            lfn_stack.clear();
            continue;
        }
        let entry = FatEntries::from_raw(meta, &lfn_stack, chunk)?;
        lfn_stack.clear();
        names.insert(entry.name()?.to_ascii_lowercase());
    }
    Ok(names)
}

/// Locates a matching entry inside a raw directory buffer and returns
/// `(lfn_start_byte, sfn_end_byte, decoded_entry)`.
fn find_entry_span_in_raw(
    meta: &FatMeta,
    buf: &[u8],
    target: &str,
) -> FsVfsResult<Option<(usize, usize, FatEntries)>> {
    let mut lfn_stack: Vec<[u8; 32]> = Vec::new();
    let mut lfn_start: Option<usize> = None;

    for (slot_idx, chunk) in buf.chunks_exact(32).enumerate() {
        let byte_off = slot_idx * 32;
        let first = chunk[0];
        if first == FAT_EOD {
            break;
        }
        if first == FAT_ENTRY_DELETED {
            lfn_stack.clear();
            lfn_start = None;
            continue;
        }
        let attr = chunk[11];
        if attr == FatFileAttributes::LFN.bits() {
            if lfn_start.is_none() {
                lfn_start = Some(byte_off);
            }
            if let Ok(arr) = chunk.try_into() {
                lfn_stack.push(arr);
            }
            continue;
        }
        if attr & FatFileAttributes::VOLUME_ID.bits() != 0 {
            lfn_stack.clear();
            lfn_start = None;
            continue;
        }
        let name11 = &chunk[0..11];
        if attr & FatFileAttributes::DIRECTORY.bits() != 0
            && (name11 == FAT_DOT_NAME || name11 == FAT_DOTDOT_NAME)
        {
            lfn_stack.clear();
            lfn_start = None;
            continue;
        }

        let entry_start = lfn_start.unwrap_or(byte_off);
        let entry = FatEntries::from_raw(meta, &lfn_stack, chunk)?;
        lfn_stack.clear();
        lfn_start = None;

        if entry.name_bytes_eq(target) {
            return Ok(Some((entry_start, byte_off + 32, entry)));
        }
    }

    Ok(None)
}

/// Marks every 32-byte slot in `[start..end)` as deleted (`0xE5`).
fn mark_span_deleted(buf: &mut [u8], start: usize, end: usize) {
    let mut pos = start;
    while pos + 32 <= end && pos < buf.len() {
        buf[pos] = FAT_ENTRY_DELETED;
        pos += 32;
    }
}

// ---------------------------------------------------------------------------
// Mutable FAT VFS implementation (FsVfsMut)
// ---------------------------------------------------------------------------

impl<IO: RimIO> FatVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.write.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.write.guard.ensure_not_poisoned()
    }

    fn ensure_allocator_initialized(&mut self) -> FsVfsResult<()> {
        if self.write.next_free_hint.is_none() || self.write.free_count.is_none() {
            let (free_count, next_hint) =
                FatDriver::new(&self.meta).find_next_free(&mut self.io)?;
            self.write.free_count = Some(free_count as u64);
            self.write.next_free_hint = Some(next_hint);
        }
        Ok(())
    }

    fn allocate_clusters(&mut self, count: u64) -> FsVfsResult<FatHandle> {
        self.ensure_allocator_initialized()?;
        let mut allocator = FatAllocator {
            meta: &self.meta,
            next_free_hint: self.write.next_free_hint.unwrap(),
            free_count: self.write.free_count.unwrap(),
        };
        let handle = allocator.allocate(&mut self.io, count).map_err(|e| {
            if matches!(e, FsAllocatorError::IO(_)) {
                self.write.guard.poison();
            }
            FsVfsError::from(e)
        })?;
        self.write.next_free_hint = Some(allocator.next_free_hint);
        self.write.free_count = Some(allocator.free_count);
        Ok(handle)
    }

    fn free_cluster_chain(&mut self, first_cluster: u32) -> FsVfsResult<()> {
        if first_cluster < self.meta.first_data_unit() {
            return Ok(());
        }
        self.ensure_allocator_initialized()?;

        let mut clusters = Vec::new();
        let mut cur = ClusterCursor::new_safe(&self.meta, first_cluster);
        cur.for_each_cluster(&mut self.io, |_io, c| {
            clusters.push(c);
            Ok(())
        })?;

        let mut driver = FatDriver::new(&self.meta);
        let mut min_freed = u32::MAX;
        for &c in &clusters {
            driver.write_entry(&mut self.io, c, 0)?;
            if c < min_freed {
                min_freed = c;
            }
        }
        driver.flush(&mut self.io)?;

        if let Some(fc) = self.write.free_count.as_mut() {
            *fc = fc.saturating_add(clusters.len() as u64);
        }
        if min_freed < u32::MAX
            && let Some(hint) = self.write.next_free_hint.as_mut()
            && min_freed < *hint
        {
            *hint = min_freed;
        }
        Ok(())
    }

    fn is_fixed_root(&self, cluster: u32) -> bool {
        self.meta.root_entry_count > 0 && cluster == self.meta.root_unit()
    }

    fn read_dir_raw(&mut self, dir_cluster: u32) -> FsVfsResult<(FatHandle, Vec<u8>)> {
        let (chain_clusters, mut buf) = if self.is_fixed_root(dir_cluster) {
            let offset = self.meta.unit_offset(dir_cluster);
            let mut buf = vec![0u8; self.meta.root_dir_size_bytes()];
            self.io.read_at(offset, &mut buf)?;
            (vec![dir_cluster], buf)
        } else {
            let mut cluster_list = Vec::new();
            let mut cursor = ClusterCursor::new(&self.meta, dir_cluster);
            cursor.for_each_cluster(&mut self.io, |_io, c| {
                cluster_list.push(c);
                Ok(())
            })?;
            let cs = self.meta.unit_size() as usize;
            let mut full_buf = vec![0u8; cluster_list.len() * cs];
            for (i, &c) in cluster_list.iter().enumerate() {
                let off = self.meta.unit_offset(c);
                self.io.read_at(off, &mut full_buf[i * cs..(i + 1) * cs])?;
            }
            (cluster_list, full_buf)
        };

        let eod_pos = buf
            .chunks_exact(32)
            .position(|entry| entry[0] == FAT_EOD)
            .unwrap_or(buf.len() / 32);
        buf.truncate(eod_pos * 32);

        let handle = FatHandle::from_chain(RunList::from_units(&chain_clusters));
        Ok((handle, buf))
    }

    fn write_dir_raw(&mut self, handle: &mut FatHandle, buf: &mut Vec<u8>) -> FsVfsResult<()> {
        if buf.len() < 32 || buf[buf.len() - 32] != FAT_EOD {
            FatEodEntry::new().to_raw_buffer(buf);
        }

        if self.is_fixed_root(handle.cluster_id) {
            let max_bytes = self.meta.root_dir_size_bytes();
            // Fixed root directory can omit trailing EOD if completely full
            if buf.len() > max_bytes {
                if buf.len() == max_bytes + 32 && buf[buf.len() - 32] == FAT_EOD {
                    buf.truncate(max_bytes);
                } else {
                    return Err(FsVfsError::OutOfSpace);
                }
            }
            let offset = self.meta.unit_offset(handle.cluster_id);
            self.io.write_at(offset, buf)?;
            if buf.len() < max_bytes {
                self.io
                    .zero_at(offset + buf.len() as u64, (max_bytes - buf.len()) as u64)?;
            }
            return Ok(());
        }

        let cs = self.meta.unit_size() as usize;
        let need_clusters = buf.len().div_ceil(cs).max(1);
        let current_clusters = handle.cluster_chain.total_units() as usize;
        if current_clusters < need_clusters {
            let extra = self.allocate_clusters((need_clusters - current_clusters) as u64)?;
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

        let mut driver = FatDriver::new(&self.meta);
        driver.write_run_list(&mut self.io, &handle.cluster_chain)?;
        Ok(())
    }

    fn start_rimfat_transaction(&mut self) -> FsVfsResult<()> {
        if !self.meta.use_integrity {
            return Ok(());
        }
        let mut buf = [0u8; 512];
        buf[0..5].copy_from_slice(b"DIRTY");
        self.io.write_at(
            FAT_TRANSACTION_SECTOR * self.meta.bytes_per_sector as u64,
            &buf,
        )?;
        self.io.flush()?;
        Ok(())
    }

    fn finalize_metadata(&mut self) -> FsVfsResult<()> {
        if self.meta.bits == 32
            && let (Some(free_count), Some(next_hint)) =
                (self.write.free_count, self.write.next_free_hint)
        {
            let free_clusters = free_count as u32;
            let next_free = next_hint.max(self.meta.first_data_unit());
            for sector in [FAT_FSINFO_SECTOR, FAT_FSINFO_BACKUP_SECTOR] {
                let fsinfo_off = sector * self.meta.bytes_per_sector as u64;
                let mut fsinfo: FatFsInfo = self.io.read_struct(fsinfo_off)?;
                fsinfo.free_cluster_count = free_clusters.into();
                fsinfo.next_free_cluster = next_free.into();
                self.io.write_struct(fsinfo_off, &fsinfo)?;
            }
        }

        if self.meta.use_fat_integrity {
            let fat_size_bytes =
                self.meta.fat_size_sectors as u64 * self.meta.bytes_per_sector as u64;
            let checksum = crc32_reader(&mut self.io, self.meta.fat_offset_bytes, fat_size_bytes)?;
            for sector in [FAT_FSINFO_SECTOR, FAT_FSINFO_BACKUP_SECTOR] {
                let fsinfo_off = sector * self.meta.bytes_per_sector as u64;
                let mut fsinfo: FatFsInfo = self.io.read_struct(fsinfo_off)?;
                fsinfo.fat_checksum = checksum.into();
                self.io.write_struct(fsinfo_off, &fsinfo)?;
            }
        }

        if self.meta.use_integrity {
            let clean = [0u8; 512];
            self.io.write_at(
                FAT_TRANSACTION_SECTOR * self.meta.bytes_per_sector as u64,
                &clean,
            )?;
        }

        self.io.flush()?;
        Ok(())
    }

    fn flush_top_batch_dir(&mut self) -> FsVfsResult<()> {
        if let Some(mut ctx) = self.write.batch_stack.pop() {
            self.write.batch_dirty = true;
            if let Err(e) = self.write_dir_raw(&mut ctx.handle, &mut ctx.buf) {
                self.write.guard.poison();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Ensures `parent_path` is at the top of `self.write.batch_stack` (O(1) hit for sequential trees).
    fn ensure_batch_parent(&mut self, parent_path: &str) -> FsVfsResult<()> {
        while let Some(top) = self.write.batch_stack.last() {
            if top.path.eq_ignore_ascii_case(parent_path) {
                return Ok(());
            }
            if is_ancestor_or_same_dir(&top.path, parent_path, false) {
                break;
            }
            self.flush_top_batch_dir()?;
        }

        // If still not on top, flush remaining stack to disk so walk_path sees up-to-date dirs,
        // then load `parent_path` onto the stack.
        if self
            .write
            .batch_stack
            .last()
            .is_none_or(|top| !top.path.eq_ignore_ascii_case(parent_path))
        {
            while !self.write.batch_stack.is_empty() {
                self.flush_top_batch_dir()?;
            }
            let (is_dir, cluster, _) = self.resolve_entry_info(parent_path)?;
            if !is_dir {
                return Err(FsVfsError::NotADirectory);
            }
            let (handle, buf) = self.read_dir_raw(cluster)?;
            let names = collect_entry_names_lower(&self.meta, &buf)?;
            self.write.batch_stack.push(BatchDirContext {
                path: parent_path.to_string(),
                handle,
                buf,
                names,
            });
        }

        Ok(())
    }

    fn update_dotdot_cluster(
        &mut self,
        dir_cluster: u32,
        new_parent_cluster: u32,
    ) -> FsVfsResult<()> {
        let cs = self.meta.unit_size() as usize;
        let off = self.meta.unit_offset(dir_cluster);
        let mut cluster_buf = vec![0u8; cs];
        self.io.read_at(off, &mut cluster_buf)?;

        for chunk in cluster_buf.chunks_exact_mut(32) {
            if chunk[0] == FAT_EOD {
                break;
            }
            if chunk[0] == FAT_ENTRY_DELETED {
                continue;
            }
            let attr = chunk[11];
            if attr != FatFileAttributes::LFN.bits()
                && (attr & FatFileAttributes::DIRECTORY.bits() != 0)
                && &chunk[0..11] == FAT_DOTDOT_NAME
            {
                let hi = ((new_parent_cluster >> 16) as u16).to_le_bytes();
                let lo = ((new_parent_cluster & 0xFFFF) as u16).to_le_bytes();
                chunk[20] = hi[0];
                chunk[21] = hi[1];
                chunk[26] = lo[0];
                chunk[27] = lo[1];
                self.io.write_at(off, &cluster_buf)?;
                return Ok(());
            }
        }
        Ok(())
    }
}

impl<IO: RimIO> FsVfsMut for FatVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.write.guard.state()
    }

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_fat_parent_and_name(&norm_path)?;

        if self.write.guard.is_batch_active() {
            self.ensure_batch_parent(&parent_path)?;
            let name_lower = name.to_ascii_lowercase();
            {
                let parent_ctx = self.write.batch_stack.last().unwrap();
                if parent_ctx.names.contains(&name_lower) {
                    return Err(FsVfsError::AlreadyExists);
                }
            }

            let child_handle = self.allocate_clusters(1)?;
            self.write.batch_dirty = true;

            let parent_cluster = {
                let top_cluster = self.write.batch_stack.last().unwrap().handle.cluster_id;
                if top_cluster == self.meta.root_unit() {
                    0
                } else {
                    top_cluster
                }
            };

            let mut child_buf = Vec::with_capacity(self.meta.unit_size() as usize);
            FatEntries::dot(child_handle.cluster_id, attr).to_raw_buffer(&mut child_buf);
            FatEntries::dotdot(parent_cluster, attr).to_raw_buffer(&mut child_buf);

            let parent_ctx = self.write.batch_stack.last_mut().unwrap();
            FatEntries::dir_with_existing(&name, child_handle.cluster_id, attr, &parent_ctx.buf)?
                .with_integrity_calculated(&self.meta)
                .to_raw_buffer(&mut parent_ctx.buf);
            parent_ctx.names.insert(name_lower);

            self.write.batch_stack.push(BatchDirContext {
                path: norm_path,
                handle: child_handle,
                buf: child_buf,
                names: BTreeSet::new(),
            });
            return Ok(());
        }

        // Interactive mode: validate preconditions before any disk write
        let (parent_is_dir, parent_cluster, _) = self.resolve_entry_info(&parent_path)?;
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        if find_entry_span_in_raw(&self.meta, &parent_buf, &name)?.is_some() {
            return Err(FsVfsError::AlreadyExists);
        }
        FatEntries::dir_with_existing(&name, 0, attr, &parent_buf)?;

        let mut child_handle = self.allocate_clusters(1)?;

        let dotdot_cluster = if parent_cluster == self.meta.root_unit() {
            0
        } else {
            parent_cluster
        };
        let mut child_buf = Vec::with_capacity(self.meta.unit_size() as usize);
        FatEntries::dot(child_handle.cluster_id, attr).to_raw_buffer(&mut child_buf);
        FatEntries::dotdot(dotdot_cluster, attr).to_raw_buffer(&mut child_buf);

        let write_res = (|| -> FsVfsResult<()> {
            self.start_rimfat_transaction()?;
            self.write_dir_raw(&mut child_handle, &mut child_buf)?;
            FatEntries::dir_with_existing(&name, child_handle.cluster_id, attr, &parent_buf)?
                .with_integrity_calculated(&self.meta)
                .to_raw_buffer(&mut parent_buf);
            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;
            self.finalize_metadata()?;
            Ok(())
        })();

        if let Err(e) = write_res {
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
        let size_u32 = u32::try_from(size)
            .map_err(|_| FsVfsError::InvalidPath("File exceeds FAT 4 GiB size limit"))?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_fat_parent_and_name(&norm_path)?;

        let cs = self.meta.unit_size() as usize;
        let need_clusters = if size == 0 {
            0u64
        } else {
            (size as usize).div_ceil(cs) as u64
        };

        if self.write.guard.is_batch_active() {
            if overwrite {
                return Err(FsVfsError::Unsupported(
                    "In-place overwrite is not supported during batch mode on FAT; commit batch first or use interactive write_file",
                ));
            }
            self.ensure_batch_parent(&parent_path)?;
            let name_lower = name.to_ascii_lowercase();
            let already_present = self
                .write
                .batch_stack
                .last()
                .unwrap()
                .names
                .contains(&name_lower);

            if already_present {
                let parent_buf = &self.write.batch_stack.last().unwrap().buf;
                if let Some((_, _, entry)) = find_entry_span_in_raw(&self.meta, parent_buf, &name)?
                {
                    if entry.is_dir() {
                        return Err(FsVfsError::IsADirectory);
                    }
                    return Err(FsVfsError::AlreadyExists);
                }
            }
            let old_cluster_to_free: Option<(usize, usize, u32)> = None;

            // Allocate new clusters BEFORE modifying parent or freeing old chain
            let handle = if need_clusters > 0 {
                Some(self.allocate_clusters(need_clusters)?)
            } else {
                None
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
                    // Best-effort cleanup of newly allocated clusters; poison if cleanup fails
                    if self.free_cluster_chain(h.cluster_id).is_err() {
                        self.write.guard.poison();
                    }
                    return Err(FsVfsError::IO(e));
                }
            }

            let first_cluster = handle.as_ref().map(|h| h.cluster_id).unwrap_or(0);
            let single_run = handle.as_ref().is_none_or(|h| h.cluster_chain.0.len() <= 1);

            let parent_ctx = self.write.batch_stack.last_mut().unwrap();
            if let Some((start, end, _)) = old_cluster_to_free {
                mark_span_deleted(&mut parent_ctx.buf, start, end);
            }
            let mut entries = FatEntries::file_with_existing(
                &name,
                first_cluster,
                size_u32,
                attr,
                &parent_ctx.buf,
            )?;
            if self.meta.use_integrity && single_run {
                entries.contiguous_hint = true;
            }
            entries
                .with_integrity_calculated(&self.meta)
                .to_raw_buffer(&mut parent_ctx.buf);
            parent_ctx.names.insert(name_lower);

            if let Some((_, _, old_cluster)) = old_cluster_to_free {
                self.write.batch_dirty = true;
                if let Err(e) = self.free_cluster_chain(old_cluster) {
                    self.write.guard.poison();
                    return Err(e);
                }
            }
            return Ok(());
        }

        // Interactive mode: validate all preconditions before touching disk
        let (parent_is_dir, parent_cluster, _) = self.resolve_entry_info(&parent_path)?;
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let existing = find_entry_span_in_raw(&self.meta, &parent_buf, &name)?;
        let old_info = if let Some((start, end, entry)) = existing {
            if entry.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
            Some((start, end, entry.first_cluster()))
        } else {
            FatEntries::file_with_existing(&name, 0, size_u32, attr, &parent_buf)?;
            None
        };

        // Step 1: Allocate new clusters (if OutOfSpace here, old file & session remain completely intact)
        let handle = if need_clusters > 0 {
            Some(self.allocate_clusters(need_clusters)?)
        } else {
            None
        };

        // Step 2: Stream new payload BEFORE publishing directory entry or freeing old chain
        if let Some(ref h) = handle
            && let Err(e) =
                write_stream_to_run_list(&mut self.io, &self.meta, source, &h.cluster_chain, size)
        {
            if self.free_cluster_chain(h.cluster_id).is_err() {
                self.write.guard.poison();
            }
            return Err(FsVfsError::IO(e));
        }

        // Step 3: Publish directory entry, then free old chain, then finalize metadata
        let first_cluster = handle.as_ref().map(|h| h.cluster_id).unwrap_or(0);
        let single_run = handle.as_ref().is_none_or(|h| h.cluster_chain.0.len() <= 1);

        let commit_res = (|| -> FsVfsResult<()> {
            self.start_rimfat_transaction()?;
            if let Some((start, end, _)) = old_info {
                mark_span_deleted(&mut parent_buf, start, end);
            }
            let mut entries =
                FatEntries::file_with_existing(&name, first_cluster, size_u32, attr, &parent_buf)?;
            if self.meta.use_integrity && single_run {
                entries.contiguous_hint = true;
            }
            entries
                .with_integrity_calculated(&self.meta)
                .to_raw_buffer(&mut parent_buf);

            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;

            if let Some((_, _, old_cluster)) = old_info {
                self.free_cluster_chain(old_cluster)?;
            }
            self.finalize_metadata()?;
            Ok(())
        })();

        if let Err(e) = commit_res {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "remove() is not permitted while a batch is active; commit or abort first",
            ));
        }
        let (parent_path, name) = split_fat_parent_and_name(path)?;
        let (parent_is_dir, parent_cluster, _) = self.resolve_entry_info(&parent_path)?;
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let (start, end, entry) =
            find_entry_span_in_raw(&self.meta, &parent_buf, &name)?.ok_or(FsVfsError::NotFound)?;

        if entry.is_dir() {
            let children = raw_read_dir_entries(&mut self.io, &self.meta, entry.first_cluster())?;
            if !children.is_empty() {
                return Err(FsVfsError::DirectoryNotEmpty);
            }
        }

        let old_cluster = entry.first_cluster();
        let res = (|| -> FsVfsResult<()> {
            self.start_rimfat_transaction()?;
            // Unlink directory entry FIRST so no directory entry ever references freed clusters
            mark_span_deleted(&mut parent_buf, start, end);
            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;
            self.free_cluster_chain(old_cluster)?;
            self.finalize_metadata()?;
            Ok(())
        })();

        if let Err(e) = res {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "rename() is not permitted while a batch is active; commit or abort first",
            ));
        }

        let norm_from = normalize_vfs_path(from)?;
        let norm_to = normalize_vfs_path(to)?;
        let (src_parent_path, src_name) = split_fat_parent_and_name(&norm_from)?;
        let (dst_parent_path, dst_name) = split_fat_parent_and_name(&norm_to)?;

        if norm_from == norm_to {
            return Ok(());
        }

        let (src_parent_is_dir, src_parent_cluster, _) =
            self.resolve_entry_info(&src_parent_path)?;
        if !src_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (mut src_parent_handle, mut src_parent_buf) = self.read_dir_raw(src_parent_cluster)?;
        let (src_start, src_end, src_entry) =
            find_entry_span_in_raw(&self.meta, &src_parent_buf, &src_name)?
                .ok_or(FsVfsError::NotFound)?;

        if src_entry.is_dir() && is_ancestor_or_same_dir(&norm_from, &norm_to, false) {
            return Err(FsVfsError::InvalidPath(
                "Cannot move directory into its own descendant",
            ));
        }

        let (dst_parent_is_dir, dst_parent_cluster, _) =
            self.resolve_entry_info(&dst_parent_path)?;
        if !dst_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let same_parent = src_parent_cluster == dst_parent_cluster;
        let case_only_rename = same_parent && src_name.eq_ignore_ascii_case(&dst_name);

        if same_parent {
            if !case_only_rename
                && find_entry_span_in_raw(&self.meta, &src_parent_buf, &dst_name)?.is_some()
            {
                return Err(FsVfsError::AlreadyExists);
            }

            let res = (|| -> FsVfsResult<()> {
                self.start_rimfat_transaction()?;
                mark_span_deleted(&mut src_parent_buf, src_start, src_end);
                let attr = src_entry.attr();
                let new_entry = if src_entry.is_dir() {
                    FatEntries::dir_with_existing(
                        &dst_name,
                        src_entry.first_cluster(),
                        &attr,
                        &src_parent_buf,
                    )?
                } else {
                    FatEntries::file_with_existing(
                        &dst_name,
                        src_entry.first_cluster(),
                        src_entry.size() as u32,
                        &attr,
                        &src_parent_buf,
                    )?
                    .with_contiguous_hint(src_entry.contiguous_hint())
                };
                new_entry
                    .with_integrity_calculated(&self.meta)
                    .to_raw_buffer(&mut src_parent_buf);
                self.write_dir_raw(&mut src_parent_handle, &mut src_parent_buf)?;
                self.finalize_metadata()?;
                Ok(())
            })();

            if let Err(e) = res {
                self.write.guard.poison();
                return Err(e);
            }
            return Ok(());
        }

        // Cross-directory move
        let (mut dst_parent_handle, mut dst_parent_buf) = self.read_dir_raw(dst_parent_cluster)?;
        if find_entry_span_in_raw(&self.meta, &dst_parent_buf, &dst_name)?.is_some() {
            return Err(FsVfsError::AlreadyExists);
        }

        let res = (|| -> FsVfsResult<()> {
            self.start_rimfat_transaction()?;
            let attr = src_entry.attr();
            let new_entry = if src_entry.is_dir() {
                FatEntries::dir_with_existing(
                    &dst_name,
                    src_entry.first_cluster(),
                    &attr,
                    &dst_parent_buf,
                )?
            } else {
                FatEntries::file_with_existing(
                    &dst_name,
                    src_entry.first_cluster(),
                    src_entry.size() as u32,
                    &attr,
                    &dst_parent_buf,
                )?
                .with_contiguous_hint(src_entry.contiguous_hint())
            };
            new_entry
                .with_integrity_calculated(&self.meta)
                .to_raw_buffer(&mut dst_parent_buf);
            self.write_dir_raw(&mut dst_parent_handle, &mut dst_parent_buf)?;

            if src_entry.is_dir() {
                let new_dotdot = if dst_parent_cluster == self.meta.root_unit() {
                    0
                } else {
                    dst_parent_cluster
                };
                self.update_dotdot_cluster(src_entry.first_cluster(), new_dotdot)?;
            }

            mark_span_deleted(&mut src_parent_buf, src_start, src_end);
            self.write_dir_raw(&mut src_parent_handle, &mut src_parent_buf)?;
            self.finalize_metadata()?;
            Ok(())
        })();

        if let Err(e) = res {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn sync(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "Use commit_batch() to finalize an active batch",
            ));
        }
        if let Err(e) = self.finalize_metadata() {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn begin_batch(&mut self) -> FsVfsResult<()> {
        self.ensure_writable()?;
        self.write.guard.begin_batch()?;
        self.write.batch_stack.clear();
        self.write.batch_dirty = false;
        if let Err(e) = self.start_rimfat_transaction() {
            self.write.guard.poison();
            return Err(e);
        }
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
            self.finalize_metadata()?;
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
