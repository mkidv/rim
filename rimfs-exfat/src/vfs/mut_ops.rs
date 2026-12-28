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

use super::{BatchDirContext, ExFatVfs, PendingDir};
use crate::allocator::{ExFatAllocator, ExFatHandle, FsAllocator};
use crate::constant::{EXFAT_ENTRY_NAME, EXFAT_ENTRY_PRIMARY, EXFAT_ENTRY_STREAM, EXFAT_EOD};
use crate::core::bitmap::BitmapDriver;
use crate::core::cursor::ClusterCursor;
use crate::core::errors::FsAllocatorError;
use crate::core::fat::{FatDriver, FatFsMeta};
use crate::core::meta::FsMeta;
use crate::core::resolver::{FileAttributes, FsTreeResolver};
use crate::core::utils::stream_copy::write_stream_to_run_list;
use crate::core::vfs::{
    AbortOutcome, FsVfsError, FsVfsMut, FsVfsResult, MutationState, is_ancestor_or_same_dir,
    normalize_vfs_path, split_parent_and_name,
};
use crate::meta::ExFatMeta;
use crate::resolver::ExFatResolver;
use crate::types::{ExFatEntries, ExFatEodEntry};
use crate::upcase::UpcaseHandle;
use rimio::{
    RimIO, RimRead,
    run::{Run, RunList},
};

fn split_exfat_parent_and_name(path: &str) -> FsVfsResult<(String, String)> {
    let (parent, name) = split_parent_and_name(path)?;
    if name.encode_utf16().count() > 255 {
        return Err(FsVfsError::InvalidPath(
            "exFAT entry name exceeds 255 UTF-16 code units",
        ));
    }
    Ok((parent, name))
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
            let alloc =
                ExFatAllocator::from_io(&mut self.io, &self.meta).map_err(FsVfsError::from)?;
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
            FsVfsError::from(e)
        })
    }

    fn free_cluster_chain(
        &mut self,
        first_cluster: u32,
        data_len: u64,
        is_contiguous: bool,
    ) -> FsVfsResult<()> {
        if first_cluster < ExFatMeta::FIRST_CLUSTER {
            return Ok(());
        }
        self.ensure_write_resources()?;

        let cluster_chain = if is_contiguous {
            let count = data_len.div_ceil(self.meta.unit_size()).max(1);
            let mut rl = RunList::new();
            rl.push(Run::new(first_cluster as u64, count));
            rl
        } else {
            let mut clusters = Vec::new();
            let mut cur = ClusterCursor::new_safe(&self.meta, first_cluster);
            cur.for_each_cluster(&mut self.io, |_io, c| {
                clusters.push(c);
                Ok(())
            })?;
            RunList::from_units(&clusters)
        };

        // Clear FAT entries for all freed clusters (allocator writes FAT even for contiguous chains)
        let mut fd = FatDriver::new(&self.meta);
        for run in cluster_chain.iter() {
            for c in run.start..(run.start + run.length) {
                fd.write_entry(&mut self.io, c as u32, 0)?;
            }
        }
        fd.flush(&mut self.io)?;

        let mut bit_runs = RunList::new();
        for run in cluster_chain.iter() {
            if run.start >= ExFatMeta::FIRST_CLUSTER as u64 {
                bit_runs.push(Run::new(
                    run.start - ExFatMeta::FIRST_CLUSTER as u64,
                    run.length,
                ));
            }
        }
        let mut bitmap = BitmapDriver::new(&self.meta);
        bitmap.set_run_list(&mut self.io, &bit_runs, false)?;
        bitmap.flush(&mut self.io)?;

        let freed = cluster_chain.total_units();
        if let Some(used) = self.write.used_clusters.as_mut() {
            *used = used.saturating_sub(freed);
        }
        if let Some(hint) = self.write.next_free_hint.as_mut() {
            *hint = (*hint).min(first_cluster);
        }
        Ok(())
    }

    fn find_entry_span_in_raw(
        raw: &[u8],
        target_name: &str,
    ) -> FsVfsResult<Option<(usize, usize, ExFatEntries)>> {
        let total_slots = raw.len() / 32;
        let mut idx = 0usize;
        while idx < total_slots {
            let slot = &raw[idx * 32..(idx + 1) * 32];
            if slot[0] == EXFAT_EOD {
                break;
            }
            if slot[0] == EXFAT_ENTRY_PRIMARY {
                let sec_count = slot[1] as usize;
                let end = idx + 1 + sec_count;
                if end <= total_slots && sec_count >= 2 && raw[(idx + 1) * 32] == EXFAT_ENTRY_STREAM
                {
                    let raw_primary = &raw[idx * 32..(idx + 1) * 32];
                    let raw_stream = &raw[(idx + 1) * 32..(idx + 2) * 32];
                    let mut raw_names = Vec::with_capacity(sec_count - 1);
                    let mut valid = true;
                    for s in (idx + 2)..end {
                        let s_slice = &raw[s * 32..(s + 1) * 32];
                        if s_slice[0] != EXFAT_ENTRY_NAME {
                            valid = false;
                            break;
                        }
                        let mut arr = [0u8; 32];
                        arr.copy_from_slice(s_slice);
                        raw_names.push(arr);
                    }
                    if valid
                        && let Ok(entry) =
                            ExFatEntries::from_raw(&raw_names, raw_primary, raw_stream)
                        && entry.name_bytes_eq(target_name)
                    {
                        return Ok(Some((idx, end, entry)));
                    }
                }
                idx = end.max(idx + 1);
            } else {
                idx += 1;
            }
        }
        Ok(None)
    }

    fn mark_span_deleted(raw: &mut [u8], start_slot: usize, end_slot: usize) {
        for s in start_slot..end_slot {
            raw[s * 32] &= 0x7F;
        }
    }

    fn rebuild_entry_with_name(
        entry: &ExFatEntries,
        new_name: &str,
        upcase: &UpcaseHandle,
    ) -> FsVfsResult<ExFatEntries> {
        let attr = entry.attr();
        let first_cluster = entry.first_cluster();
        let data_len = entry.stream.data_length.get();
        let mut rebuilt = if entry.is_dir() {
            ExFatEntries::dir_with_len(new_name, first_cluster, &attr, data_len, upcase)?
        } else if entry.stream.is_contiguous() {
            ExFatEntries::file_contiguous(new_name, first_cluster, data_len, &attr, upcase)?
        } else {
            ExFatEntries::file(new_name, first_cluster, data_len, &attr, upcase)?
        };
        rebuilt.stream.general_secondary_flags = entry.stream.general_secondary_flags;
        rebuilt.stream.valid_data_length = entry.stream.valid_data_length;
        rebuilt.primary.file_attributes = entry.primary.file_attributes;
        rebuilt.primary.create_timestamp = entry.primary.create_timestamp;
        rebuilt.primary.create_10ms_increment = entry.primary.create_10ms_increment;
        rebuilt.primary.create_utc_offset = entry.primary.create_utc_offset;
        rebuilt.primary.modify_timestamp = entry.primary.modify_timestamp;
        rebuilt.primary.modify_10ms_increment = entry.primary.modify_10ms_increment;
        rebuilt.primary.modify_utc_offset = entry.primary.modify_utc_offset;
        rebuilt.primary.access_timestamp = entry.primary.access_timestamp;
        rebuilt.primary.access_utc_offset = entry.primary.access_utc_offset;
        rebuilt
            .primary
            .compute_set_checksum(&rebuilt.stream, &rebuilt.names);
        Ok(rebuilt)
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
            if is_ancestor_or_same_dir(&top.path, parent_path, false) {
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
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_exfat_parent_and_name(&norm_path)?;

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
        self.ensure_write_resources()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_exfat_parent_and_name(&norm_path)?;

        if self.write.guard.is_batch_active() {
            if overwrite {
                return Err(FsVfsError::Unsupported(
                    "In-place overwrite is not supported during batch mode on exFAT",
                ));
            }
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

        // Interactive write_file (supports safe overwrite/replace)
        let (parent_is_dir, parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let existing = Self::find_entry_span_in_raw(&parent_buf, &name)?;
        if let Some((_, _, ref old_entry)) = existing {
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
            if old_entry.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
        }

        // Allocate and stream new data BEFORE touching the old entry so source errors / OutOfSpace
        // leave the existing file intact.
        let handle = if size == 0 {
            None
        } else {
            let need = size.div_ceil(self.meta.unit_size());
            Some(self.allocate_clusters(need)?)
        };
        if let Some(ref h) = handle
            && let Err(e) =
                write_stream_to_run_list(&mut self.io, &self.meta, source, &h.cluster_chain, size)
        {
            let _ = self.free_cluster_chain(h.cluster_id, size, h.cluster_chain.is_contiguous());
            return Err(FsVfsError::IO(e));
        }

        let res = (|| -> FsVfsResult<()> {
            if let Some((start_slot, end_slot, _)) = &existing {
                Self::mark_span_deleted(&mut parent_buf, *start_slot, *end_slot);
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
            if let Some((_, _, old_entry)) = existing {
                self.free_cluster_chain(
                    old_entry.first_cluster(),
                    old_entry.stream.data_length.get(),
                    old_entry.stream.is_contiguous(),
                )?;
            }
            self.io.flush()?;
            Ok(())
        })();
        if let Err(e) = res {
            self.write.guard.poison();
            return Err(e);
        }
        Ok(())
    }

    fn remove(&mut self, path: &str) -> FsVfsResult<()> {
        self.ensure_writable()?;
        if self.write.guard.is_batch_active() {
            return Err(FsVfsError::InvalidState(
                "remove() is not permitted while a batch is active",
            ));
        }
        self.ensure_write_resources()?;
        let norm_path = normalize_vfs_path(path)?;
        let (parent_path, name) = split_exfat_parent_and_name(&norm_path)?;

        let (parent_is_dir, parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (mut parent_handle, mut parent_buf) = self.read_dir_raw(parent_cluster)?;
        let Some((start_slot, end_slot, entry)) = Self::find_entry_span_in_raw(&parent_buf, &name)?
        else {
            return Err(FsVfsError::NotFound);
        };

        if entry.is_dir() {
            let children = {
                let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
                resolver.read_dir(&norm_path)?
            };
            if !children.is_empty() {
                return Err(FsVfsError::DirectoryNotEmpty);
            }
        }

        let res = (|| -> FsVfsResult<()> {
            Self::mark_span_deleted(&mut parent_buf, start_slot, end_slot);
            self.write_dir_raw(&mut parent_handle, &mut parent_buf)?;
            self.free_cluster_chain(
                entry.first_cluster(),
                entry.stream.data_length.get(),
                entry.stream.is_contiguous(),
            )?;
            self.io.flush()?;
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
                "rename() is not permitted while a batch is active",
            ));
        }
        self.ensure_write_resources()?;
        let from_norm = normalize_vfs_path(from)?;
        let to_norm = normalize_vfs_path(to)?;
        let (from_parent, from_name) = split_exfat_parent_and_name(&from_norm)?;
        let (to_parent, to_name) = split_exfat_parent_and_name(&to_norm)?;

        let (src_parent_is_dir, src_parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&from_parent)?
        };
        if !src_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (mut src_handle, mut src_buf) = self.read_dir_raw(src_parent_cluster)?;
        let Some((src_start, src_end, entry)) = Self::find_entry_span_in_raw(&src_buf, &from_name)?
        else {
            return Err(FsVfsError::NotFound);
        };

        if entry.is_dir()
            && is_ancestor_or_same_dir(&from_norm, &to_norm, false)
            && from_norm != to_norm
        {
            return Err(FsVfsError::InvalidPath(
                "Cannot move a directory into itself or a descendant",
            ));
        }

        let same_parent = from_parent.eq_ignore_ascii_case(&to_parent);
        if same_parent {
            if from_name == to_name {
                return Ok(());
            }
            if !from_name.eq_ignore_ascii_case(&to_name)
                && Self::find_entry_span_in_raw(&src_buf, &to_name)?.is_some()
            {
                return Err(FsVfsError::AlreadyExists);
            }
            let upcase = self.write.upcase.as_ref().unwrap();
            let rebuilt = Self::rebuild_entry_with_name(&entry, &to_name, upcase)?;
            let res = (|| -> FsVfsResult<()> {
                Self::mark_span_deleted(&mut src_buf, src_start, src_end);
                rebuilt.to_raw_buffer(&mut src_buf);
                self.write_dir_raw(&mut src_handle, &mut src_buf)?;
                self.io.flush()?;
                Ok(())
            })();
            if let Err(e) = res {
                self.write.guard.poison();
                return Err(e);
            }
            return Ok(());
        }

        // Cross-directory rename (exFAT directories have no '.' / '..' entries)
        let (dst_parent_is_dir, dst_parent_cluster, _) = {
            let mut resolver = ExFatResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&to_parent)?
        };
        if !dst_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (mut dst_handle, mut dst_buf) = self.read_dir_raw(dst_parent_cluster)?;
        if Self::find_entry_span_in_raw(&dst_buf, &to_name)?.is_some() {
            return Err(FsVfsError::AlreadyExists);
        }

        let upcase = self.write.upcase.as_ref().unwrap();
        let rebuilt = Self::rebuild_entry_with_name(&entry, &to_name, upcase)?;
        let res = (|| -> FsVfsResult<()> {
            rebuilt.to_raw_buffer(&mut dst_buf);
            self.write_dir_raw(&mut dst_handle, &mut dst_buf)?;
            Self::mark_span_deleted(&mut src_buf, src_start, src_end);
            self.write_dir_raw(&mut src_handle, &mut src_buf)?;
            self.io.flush()?;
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
