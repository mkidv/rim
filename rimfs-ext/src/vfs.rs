// SPDX-License-Identifier: MIT

//! ext2/3/4 Virtual Filesystem (`ExtVfs<IO>`) and modular registry driver (`ExtFsDriver`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

#[cfg(feature = "std")]
use std::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use rimio::{RimIO, RimIOError, RimRead, RimWriteExt, run::RunList};
use zerocopy::{FromBytes, IntoBytes};

use crate::allocator::ExtAllocator;
use crate::constant::*;
use crate::core::allocator::FsAllocator;
use crate::core::checker::VerifyReport;
use crate::core::errors::{FsAllocatorError, FsError};
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::FsTreeResolver;
use crate::core::resolver::attr::FileAttributes;
use crate::core::resolver::node::{FsNode, FsNodeCounts};
use crate::core::utils::stream_copy::write_stream_to_run_list;
use crate::core::vfs::{
    AbortOutcome, DirEntry, FsDriver, FsVfs, FsVfsError, FsVfsMut, FsVfsResult, MutationState,
    ProbeMatch, VfsAsResolver, VfsCapabilities, VfsMutationGuard, VfsStat,
};
use crate::injector::ExtInjector;
use crate::meta::ExtMeta;
use crate::resolver::ExtResolver;
use crate::types::{
    ExtDirEntry, ExtDirEntryHeader, ExtExtent, ExtExtentHeader, ExtExtentIndex, ExtInode,
    ExtInodeHeader, build_block_map,
};
use crate::utils;

/// Unified generic ext2/3/4 VFS structure.
///
/// - `impl<IO: RimRead> FsVfs for ExtVfs<IO>`: read-only navigation, streaming, symlinks.
/// - `impl<IO: RimIO> FsVfsMut for ExtVfs<IO>`: full interactive CRUD (`create_dir`, `write_file` with replace, `remove`, `rename`), batch mode, and tree/node imports.
pub struct ExtVfs<IO> {
    io: IO,
    meta: ExtMeta,
    writable: bool,
    guard: VfsMutationGuard,
    batch_dirty: bool,
}

impl<IO> ExtVfs<IO> {
    pub fn new(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: false,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
        }
    }

    pub fn new_mut(io: IO, meta: ExtMeta) -> Self {
        Self {
            io,
            meta,
            writable: true,
            guard: VfsMutationGuard::new(),
            batch_dirty: false,
        }
    }

    #[inline]
    pub fn meta(&self) -> &ExtMeta {
        &self.meta
    }

    #[inline]
    pub fn into_inner(self) -> IO {
        self.io
    }
}

impl<IO: RimRead> ExtVfs<IO> {
    pub fn open(mut io: IO) -> FsVfsResult<Self> {
        let meta = ExtMeta::from_io(&mut io)?;
        Ok(Self::new(io, meta))
    }

    pub fn open_mut(mut io: IO) -> FsVfsResult<Self>
    where
        IO: RimIO,
    {
        let meta = ExtMeta::from_io(&mut io)?;
        Ok(Self::new_mut(io, meta))
    }
}

impl<IO: RimRead> FsVfs for ExtVfs<IO> {
    fn identifier(&self) -> &'static str {
        if self.meta.features.has_extents {
            "EXT4"
        } else if self.meta.features.has_journal {
            "EXT3"
        } else {
            "EXT2"
        }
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
                case_sensitive: true,
                supports_symlinks: true,
            }
        } else {
            VfsCapabilities::read_only(true, true)
        }
    }

    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        let attr = resolver.read_attributes(path)?;
        if attr.is_dir() {
            Ok(VfsStat::new_dir(attr))
        } else if attr.is_symlink() {
            let target_len = resolver.read_link(path).ok().map(|s| s.len() as u64);
            Ok(VfsStat::new_symlink(target_len, attr))
        } else {
            let mut f = resolver.open_file(path)?;
            let size = f.total_size().map_err(FsVfsError::IO)?;
            Ok(VfsStat::new_file(size, attr))
        }
    }

    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_dir(path)?)
    }

    fn read_dir_entries(&mut self, path: &str) -> FsVfsResult<Vec<DirEntry>> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        let raw = resolver.stat_dir_entries(path)?;
        Ok(raw
            .into_iter()
            .map(|(name, attr, size)| DirEntry {
                name,
                stat: VfsStat { size, attr },
            })
            .collect())
    }

    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn RimRead + 'b>> {
        self.guard.ensure_not_poisoned()?;
        let bytes = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            let attr = resolver.read_attributes(path)?;
            if attr.is_dir() {
                return Err(FsVfsError::IsADirectory);
            }
            resolver.read_file(path)?
        };
        Ok(Box::new(rimio::prelude::VecRimIO::new(bytes)))
    }

    fn read_link(&mut self, path: &str) -> FsVfsResult<String> {
        self.guard.ensure_not_poisoned()?;
        let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
        Ok(resolver.read_link(path)?)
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
    if name.len() > 255 {
        return Err(FsVfsError::InvalidPath("EXT entry name exceeds 255 bytes"));
    }
    Ok((parent, name))
}

fn is_ancestor_or_same_dir(ancestor: &str, descendant: &str) -> bool {
    if ancestor == "/" {
        return true;
    }
    if ancestor == descendant {
        return true;
    }
    descendant.len() > ancestor.len()
        && descendant.as_bytes()[ancestor.len()] == b'/'
        && &descendant[..ancestor.len()] == ancestor
}

fn map_alloc_err(e: FsAllocatorError) -> FsVfsError {
    match e {
        FsAllocatorError::IO(io) => FsVfsError::IO(io),
        FsAllocatorError::OutOfBlocks => FsVfsError::OutOfSpace,
        FsAllocatorError::InvalidSize => FsVfsError::InvalidPath("Invalid allocation size"),
        FsAllocatorError::Other(msg) => FsVfsError::Corrupted(msg),
    }
}

fn split_run_list_to_extents(blocks: &RunList) -> Vec<ExtExtent> {
    let mut extents = Vec::new();
    let mut logical: u32 = 0;
    for run in blocks.iter() {
        let mut rem = run.length;
        let mut phys = run.start;
        while rem > 0 {
            let chunk = rem.min(32768) as u16;
            extents.push(ExtExtent::new(logical, phys as u32, chunk));
            logical += chunk as u32;
            phys += chunk as u64;
            rem -= chunk as u64;
        }
    }
    extents
}

type ExtDirState = (Vec<u8>, Vec<u64>, Vec<(u32, u8, String)>);

impl<IO: RimIO> ExtVfs<IO> {
    fn ensure_writable(&self) -> FsVfsResult<()> {
        if !self.writable {
            return Err(FsVfsError::ReadOnly);
        }
        self.guard.ensure_not_poisoned()
    }

    fn write_block(&mut self, block: u64, data: &[u8]) -> FsVfsResult<()> {
        let offset = block * self.meta.block_size as u64;
        self.io
            .write_block_best_effort(offset, data, self.meta.block_size as usize)?;
        Ok(())
    }

    fn collect_extent_node_blocks(
        &mut self,
        node_bytes: &[u8],
        out: &mut Vec<u64>,
    ) -> FsVfsResult<()> {
        let (hdr, _) = ExtExtentHeader::ref_from_prefix(node_bytes)
            .map_err(|_| FsVfsError::Corrupted("Truncated extent header"))?;
        if hdr.eh_magic.get() != EXT_EXTENT_HEADER_MAGIC {
            return Ok(());
        }
        let entries = hdr.eh_entries.get() as usize;
        let depth = hdr.eh_depth.get();
        if depth == 0 {
            for i in 0..entries {
                let off = 12 + i * 12;
                if off + 12 > node_bytes.len() {
                    break;
                }
                if let Ok((ext, _)) = ExtExtent::ref_from_prefix(&node_bytes[off..]) {
                    let start = ext.physical_start();
                    let len = ext.len() as u64;
                    for b in start..(start + len) {
                        out.push(b);
                    }
                }
            }
        } else {
            let mut child_blocks = Vec::with_capacity(entries);
            for i in 0..entries {
                let off = 12 + i * 12;
                if off + 12 > node_bytes.len() {
                    break;
                }
                if let Ok((idx, _)) = ExtExtentIndex::ref_from_prefix(&node_bytes[off..]) {
                    let child = idx.ei_leaf_lo.get() as u64 | ((idx.ei_leaf_hi.get() as u64) << 32);
                    if child != 0 {
                        child_blocks.push(child);
                    }
                }
            }
            let bs = self.meta.block_size as usize;
            let mut buf = vec![0u8; bs];
            for child in child_blocks {
                out.push(child);
                self.io.read_at(child * bs as u64, &mut buf)?;
                self.collect_extent_node_blocks(&buf, out)?;
            }
        }
        Ok(())
    }

    fn collect_indirect_blocks(
        &mut self,
        block: u32,
        level: u8,
        out: &mut Vec<u64>,
    ) -> FsVfsResult<()> {
        if block == 0 {
            return Ok(());
        }
        out.push(block as u64);
        if level == 0 {
            return Ok(());
        }
        let bs = self.meta.block_size as usize;
        let mut buf = vec![0u8; bs];
        self.io.read_at(block as u64 * bs as u64, &mut buf)?;
        let ptrs: Vec<u32> = buf
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .filter(|&p| p != 0)
            .collect();
        for p in ptrs {
            self.collect_indirect_blocks(p, level - 1, out)?;
        }
        Ok(())
    }

    fn collect_inode_physical_blocks(&mut self, inode_buf: &[u8]) -> FsVfsResult<Vec<u64>> {
        let (hdr, _) = ExtInodeHeader::ref_from_prefix(inode_buf)
            .map_err(|_| FsVfsError::Corrupted("Truncated inode"))?;
        let i_blocks = hdr.i_blocks_lo.get();
        let i_mode = hdr.i_mode.get();
        let size = hdr.i_size_lo.get() as u64 | ((hdr.i_size_high.get() as u64) << 32);
        // Fast symlink stores target inline in i_block
        if (i_mode & 0xF000) == 0xA000 && size < 60 && i_blocks == 0 {
            return Ok(Vec::new());
        }
        let mut blocks = Vec::new();
        if hdr.i_flags.get() & EXT_INODE_FLAG_EXTENTS != 0 {
            self.collect_extent_node_blocks(&hdr.i_block, &mut blocks)?;
        } else {
            for i in 0..12 {
                let b = u32::from_le_bytes([
                    hdr.i_block[i * 4],
                    hdr.i_block[i * 4 + 1],
                    hdr.i_block[i * 4 + 2],
                    hdr.i_block[i * 4 + 3],
                ]);
                if b != 0 {
                    blocks.push(b as u64);
                }
            }
            let single = u32::from_le_bytes(hdr.i_block[48..52].try_into().unwrap());
            let double = u32::from_le_bytes(hdr.i_block[52..56].try_into().unwrap());
            let triple = u32::from_le_bytes(hdr.i_block[56..60].try_into().unwrap());
            self.collect_indirect_blocks(single, 1, &mut blocks)?;
            self.collect_indirect_blocks(double, 2, &mut blocks)?;
            self.collect_indirect_blocks(triple, 3, &mut blocks)?;
        }
        Ok(blocks)
    }

    fn build_inode_for_blocks(
        &mut self,
        allocator: &mut ExtAllocator<'_>,
        blocks: &RunList,
        size: u64,
        links: u16,
        attr: &FileAttributes,
    ) -> FsVfsResult<ExtInode> {
        let block_size = self.meta.block_size;
        if self.meta.features.has_extents {
            let extents = split_run_list_to_extents(blocks);
            if extents.len() > 4 {
                let max_leaf_extents =
                    (block_size as usize - 12) / core::mem::size_of::<ExtExtent>();
                if extents.len() > max_leaf_extents {
                    return Err(FsVfsError::Unsupported(
                        "File requires more extents than fit in a single extent index block",
                    ));
                }
                let extent_blocks = allocator
                    .blocks
                    .allocate_blocks_list(&mut self.io, 1)
                    .map_err(map_alloc_err)?;
                let extent_block = extent_blocks.0[0].start as u32;
                let mut leaf_data = vec![0u8; block_size as usize];
                let leaf_header = ExtExtentHeader {
                    eh_magic: EXT_EXTENT_HEADER_MAGIC.into(),
                    eh_entries: (extents.len() as u16).into(),
                    eh_max: (max_leaf_extents as u16).into(),
                    eh_depth: 0.into(),
                    eh_generation: 0.into(),
                };
                leaf_data[0..12].copy_from_slice(leaf_header.as_bytes());
                for (i, extent) in extents.iter().enumerate() {
                    let off = 12 + i * 12;
                    leaf_data[off..off + 12].copy_from_slice(extent.as_bytes());
                }
                self.write_block(extent_block as u64, &leaf_data)?;
                let mut inode_obj = ExtInode::from_attr(
                    attr,
                    size,
                    links,
                    ((blocks.total_units() + 1) as u32) * block_size.div_ceil(512),
                    &[],
                );
                let root_header = ExtExtentHeader {
                    eh_magic: EXT_EXTENT_HEADER_MAGIC.into(),
                    eh_entries: 1.into(),
                    eh_max: 4.into(),
                    eh_depth: 1.into(),
                    eh_generation: 0.into(),
                };
                inode_obj.i_block[0..12].copy_from_slice(root_header.as_bytes());
                let index_entry = ExtExtentIndex::new(extents[0].ee_block.get(), extent_block);
                inode_obj.i_block[12..24].copy_from_slice(index_entry.as_bytes());
                Ok(inode_obj)
            } else {
                Ok(ExtInode::from_attr(
                    attr,
                    size,
                    links,
                    (blocks.total_units() as u32) * block_size.div_ceil(512),
                    &extents,
                ))
            }
        } else {
            let blocks_vec = blocks.to_units();
            let map = build_block_map(&mut self.io, allocator, &self.meta, &blocks_vec)?;
            Ok(ExtInode::from_attr_block_map(
                attr,
                size,
                links,
                (blocks.total_units() as u32) * block_size.div_ceil(512),
                &map,
            ))
        }
    }

    fn read_dir_state(&mut self, dir_ino: u32) -> FsVfsResult<ExtDirState> {
        let block_size = self.meta.block_size as usize;
        let (inode_buf, extents, size) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            let inode_buf = resolver.read_inode(dir_ino)?;
            let (hdr, _) = ExtInodeHeader::ref_from_prefix(&inode_buf)
                .map_err(|_| FsVfsError::Corrupted("Truncated directory inode"))?;
            let size = hdr.i_size_lo.get() as u64 | ((hdr.i_size_high.get() as u64) << 32);
            let extents = resolver.inode_extents(&inode_buf, size)?;
            (inode_buf, extents, size)
        };
        if size == 0 || !size.is_multiple_of(block_size as u64) {
            return Err(FsVfsError::Corrupted("Invalid directory size"));
        }
        let mut dir_blocks = Vec::new();
        let mut records = Vec::new();
        let mut block_buf = vec![0u8; block_size];
        for ext in extents {
            let phys = ext
                .source_offset
                .ok_or(FsVfsError::Corrupted("Sparse directory"))?;
            let nblocks = ext.len / block_size as u64;
            for i in 0..nblocks {
                let blk_off = phys + i * block_size as u64;
                dir_blocks.push(blk_off / block_size as u64);
                self.io.read_at(blk_off, &mut block_buf)?;
                let mut pos = 0usize;
                while pos + 8 <= block_size {
                    let Some((hdr, _)) = ExtDirEntryHeader::from_record(&block_buf[pos..]) else {
                        break;
                    };
                    let ino = hdr.inode.get();
                    let rec_len = hdr.rec_len.get() as usize;
                    let name_len = hdr.name_len as usize;
                    if rec_len < 8 || !rec_len.is_multiple_of(4) || pos + rec_len > block_size {
                        break;
                    }
                    if ino != 0 && 8 + name_len <= rec_len {
                        let name = String::from_utf8_lossy(&block_buf[pos + 8..pos + 8 + name_len])
                            .into_owned();
                        records.push((ino, hdr.file_type, name));
                    }
                    pos += rec_len;
                }
            }
        }
        Ok((inode_buf, dir_blocks, records))
    }

    fn write_dir_state(
        &mut self,
        dir_ino: u32,
        mut inode_buf: Vec<u8>,
        mut dir_blocks: Vec<u64>,
        records: &[(u32, u8, String)],
        link_count_delta: i32,
        allocator: &mut ExtAllocator<'_>,
    ) -> FsVfsResult<()> {
        let block_size = self.meta.block_size as usize;
        let mut packed_blocks: Vec<Vec<u8>> = Vec::new();
        let mut current = Vec::new();
        for (ino, ft, name) in records {
            let entry = ExtDirEntry::new(*ino, name, *ft);
            let min_len = entry.min_rec_len() as usize;
            if !current.is_empty() && current.len() + min_len > block_size {
                utils::pad_directory_block(&mut current, block_size);
                packed_blocks.push(core::mem::take(&mut current));
            }
            entry.to_raw_buffer(&mut current);
        }
        utils::pad_directory_block(&mut current, block_size);
        packed_blocks.push(current);

        let grew = packed_blocks.len() > dir_blocks.len();
        if grew {
            let extra = (packed_blocks.len() - dir_blocks.len()) as u64;
            let new_runs = allocator
                .blocks
                .allocate_blocks_list(&mut self.io, extra)
                .map_err(map_alloc_err)?;
            for run in new_runs.iter() {
                for b in run.start..(run.start + run.length) {
                    dir_blocks.push(b);
                }
            }
        }

        // Write packed blocks
        for (i, blk_data) in packed_blocks.iter().enumerate() {
            self.write_block(dir_blocks[i], blk_data)?;
        }
        // Keep any unused trailing blocks as empty padded blocks so dir size remains consistent
        for &blk in dir_blocks.iter().skip(packed_blocks.len()) {
            let mut empty = vec![0u8; block_size];
            empty[4..6].copy_from_slice(&(block_size as u16).to_le_bytes());
            self.write_block(blk, &empty)?;
        }

        let new_size = (dir_blocks.len() as u64) * (block_size as u64);
        let new_blocks_512 = (dir_blocks.len() as u32) * (block_size as u32).div_ceil(512);

        if grew {
            let run_list =
                RunList::from_units(&dir_blocks.iter().map(|&b| b as u32).collect::<Vec<u32>>());
            let old_links = ExtInodeHeader::ref_from_prefix(&inode_buf)
                .map(|(h, _)| h.i_links_count.get())
                .unwrap_or(2);
            let new_links = ((old_links as i32) + link_count_delta).max(1) as u16;
            let mut attr = FileAttributes::new_dir();
            if let Ok((h, _)) = ExtInodeHeader::ref_from_prefix(&inode_buf) {
                attr.mode = Some(h.i_mode.get().into());
                attr.uid = Some(h.i_uid.get() as u32);
                attr.gid = Some(h.i_gid.get() as u32);
            }
            let rebuilt =
                self.build_inode_for_blocks(allocator, &run_list, new_size, new_links, &attr)?;
            let raw = rebuilt.to_bytes();
            let copy_len = raw.len().min(inode_buf.len());
            inode_buf[..copy_len].copy_from_slice(&raw[..copy_len]);
        } else {
            let (hdr, _) = ExtInodeHeader::mut_from_prefix(&mut inode_buf)
                .map_err(|_| FsVfsError::Corrupted("Truncated directory inode"))?;
            hdr.i_size_lo = (new_size as u32).into();
            hdr.i_size_high = ((new_size >> 32) as u32).into();
            hdr.i_blocks_lo = new_blocks_512.into();
            let old_links = hdr.i_links_count.get() as i32;
            hdr.i_links_count = ((old_links + link_count_delta).max(1) as u16).into();
        }
        utils::write_inode(&mut self.io, &self.meta, dir_ino, &inode_buf)?;
        Ok(())
    }

    fn free_inode_and_blocks(
        &mut self,
        allocator: &mut ExtAllocator<'_>,
        ino: u32,
    ) -> FsVfsResult<()> {
        let inode_buf = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.read_inode(ino)?
        };
        let blocks = self.collect_inode_physical_blocks(&inode_buf)?;
        allocator
            .blocks
            .free_blocks(&mut self.io, &blocks)
            .map_err(map_alloc_err)?;
        allocator
            .meta
            .free_metadata_id(&mut self.io, &self.meta, ino)
            .map_err(map_alloc_err)?;
        let zeroed = vec![0u8; self.meta.inode_size as usize];
        utils::write_inode(&mut self.io, &self.meta, ino, &zeroed)?;
        Ok(())
    }

    fn flush_ext_metadata(
        &mut self,
        allocator: &ExtAllocator<'_>,
        used_dirs_per_group: &[u16],
    ) -> FsVfsResult<()> {
        allocator.flush_superblock(&mut self.io, &self.meta)?;
        allocator.flush_bgdt(&mut self.io, &self.meta, used_dirs_per_group)?;
        if !self.guard.is_batch_active() {
            self.io.flush()?;
        }
        Ok(())
    }
}

impl<IO: RimIO> FsVfsMut for ExtVfs<IO> {
    fn mutation_state(&self) -> MutationState {
        self.guard.state()
    }

    fn create_dir(&mut self, path: &str, attr: &FileAttributes) -> FsVfsResult<()> {
        self.ensure_writable()?;
        let norm_path = normalize_path(path)?;
        let (parent_path, name) = split_parent_and_name(&norm_path)?;

        let (parent_is_dir, parent_ino, _) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (parent_inode_buf, parent_blocks, mut parent_records) =
            self.read_dir_state(parent_ino)?;
        if parent_records.iter().any(|(_, _, n)| n == &name) {
            return Err(FsVfsError::AlreadyExists);
        }

        let meta_copy = self.meta.clone();
        let mut allocator = ExtAllocator::new(&meta_copy);
        let mut used_dirs = allocator.load_existing(&mut self.io, &meta_copy)?;

        let handle = allocator.allocate(&mut self.io, 1).map_err(map_alloc_err)?;
        self.batch_dirty = true;
        let child_ino = handle.inode;
        let child_blk = handle.blocks.0[0].start;

        let res = (|| -> FsVfsResult<()> {
            let mut child_buf = Vec::new();
            ExtDirEntry::dot(child_ino).to_raw_buffer(&mut child_buf);
            ExtDirEntry::dotdot(parent_ino).to_raw_buffer(&mut child_buf);
            utils::pad_directory_block(&mut child_buf, self.meta.block_size as usize);
            self.write_block(child_blk, &child_buf)?;

            let mut dir_attr = attr.clone();
            dir_attr.kind = crate::core::traits::NodeKind::Directory;
            let child_inode = self.build_inode_for_blocks(
                &mut allocator,
                &handle.blocks,
                self.meta.block_size as u64,
                2,
                &dir_attr,
            )?;
            utils::write_inode(&mut self.io, &self.meta, child_ino, &child_inode.to_bytes())?;

            parent_records.push((child_ino, EXT_FT_DIR, name));
            self.write_dir_state(
                parent_ino,
                parent_inode_buf,
                parent_blocks,
                &parent_records,
                1,
                &mut allocator,
            )?;

            let group = ((child_ino - 1) / self.meta.inodes_per_group) as usize;
            if let Some(cnt) = used_dirs.get_mut(group) {
                *cnt = cnt.saturating_add(1);
            }
            self.flush_ext_metadata(&allocator, &used_dirs)?;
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
        let norm_path = normalize_path(path)?;
        let (parent_path, name) = split_parent_and_name(&norm_path)?;

        let (parent_is_dir, parent_ino, _) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (parent_inode_buf, parent_blocks, mut parent_records) =
            self.read_dir_state(parent_ino)?;
        let existing_idx = parent_records.iter().position(|(_, _, n)| n == &name);
        let old_ino = if let Some(idx) = existing_idx {
            if !overwrite {
                return Err(FsVfsError::AlreadyExists);
            }
            if parent_records[idx].1 == EXT_FT_DIR {
                return Err(FsVfsError::IsADirectory);
            }
            Some(parent_records[idx].0)
        } else {
            None
        };

        let meta_copy = self.meta.clone();
        let mut allocator = ExtAllocator::new(&meta_copy);
        let used_dirs = allocator.load_existing(&mut self.io, &meta_copy)?;

        let blocks_needed = size.div_ceil(self.meta.block_size as u64);
        let handle = allocator
            .allocate(&mut self.io, blocks_needed)
            .map_err(map_alloc_err)?;
        let new_ino = handle.inode;

        // Stream content BEFORE modifying directory so source errors leave old file intact
        if !handle.blocks.0.is_empty()
            && let Err(e) =
                write_stream_to_run_list(&mut self.io, &self.meta, source, &handle.blocks, size)
        {
            let allocated = handle
                .blocks
                .to_units()
                .into_iter()
                .map(|b| b as u64)
                .collect::<Vec<_>>();
            let _ = allocator.blocks.free_blocks(&mut self.io, &allocated);
            let _ = allocator
                .meta
                .free_metadata_id(&mut self.io, &self.meta, new_ino);
            return Err(FsVfsError::IO(e));
        }

        self.batch_dirty = true;
        let res = (|| -> FsVfsResult<()> {
            let mut file_attr = attr.clone();
            file_attr.kind = crate::core::traits::NodeKind::Regular;
            let inode_obj =
                self.build_inode_for_blocks(&mut allocator, &handle.blocks, size, 1, &file_attr)?;
            utils::write_inode(&mut self.io, &self.meta, new_ino, &inode_obj.to_bytes())?;

            if let Some(idx) = existing_idx {
                parent_records[idx].0 = new_ino;
                parent_records[idx].1 = EXT_FT_REG_FILE;
            } else {
                parent_records.push((new_ino, EXT_FT_REG_FILE, name));
            }
            self.write_dir_state(
                parent_ino,
                parent_inode_buf,
                parent_blocks,
                &parent_records,
                0,
                &mut allocator,
            )?;

            if let Some(old) = old_ino {
                self.free_inode_and_blocks(&mut allocator, old)?;
            }
            self.flush_ext_metadata(&allocator, &used_dirs)?;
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
        let norm_path = normalize_path(path)?;
        let (parent_path, name) = split_parent_and_name(&norm_path)?;

        let (parent_is_dir, parent_ino, _) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&parent_path)?
        };
        if !parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (parent_inode_buf, parent_blocks, mut parent_records) =
            self.read_dir_state(parent_ino)?;
        let Some(pos) = parent_records.iter().position(|(_, _, n)| n == &name) else {
            return Err(FsVfsError::NotFound);
        };
        let (target_ino, target_ft, _) = parent_records[pos].clone();
        let is_dir = target_ft == EXT_FT_DIR;

        if is_dir {
            let (_, _, child_records) = self.read_dir_state(target_ino)?;
            if child_records.iter().any(|(_, _, n)| n != "." && n != "..") {
                return Err(FsVfsError::DirectoryNotEmpty);
            }
        }

        let meta_copy = self.meta.clone();
        let mut allocator = ExtAllocator::new(&meta_copy);
        let mut used_dirs = allocator.load_existing(&mut self.io, &meta_copy)?;

        let res = (|| -> FsVfsResult<()> {
            parent_records.remove(pos);
            self.write_dir_state(
                parent_ino,
                parent_inode_buf,
                parent_blocks,
                &parent_records,
                if is_dir { -1 } else { 0 },
                &mut allocator,
            )?;
            self.free_inode_and_blocks(&mut allocator, target_ino)?;
            if is_dir {
                let group = ((target_ino - 1) / self.meta.inodes_per_group) as usize;
                if let Some(cnt) = used_dirs.get_mut(group) {
                    *cnt = cnt.saturating_sub(1);
                }
            }
            self.flush_ext_metadata(&allocator, &used_dirs)?;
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
        let from_norm = normalize_path(from)?;
        let to_norm = normalize_path(to)?;
        if from_norm == to_norm {
            return Ok(());
        }
        let (from_parent, from_name) = split_parent_and_name(&from_norm)?;
        let (to_parent, to_name) = split_parent_and_name(&to_norm)?;

        let (src_parent_is_dir, src_parent_ino, _) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&from_parent)?
        };
        if !src_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }

        let (src_inode_buf, src_blocks, mut src_records) = self.read_dir_state(src_parent_ino)?;
        let Some(src_pos) = src_records.iter().position(|(_, _, n)| n == &from_name) else {
            return Err(FsVfsError::NotFound);
        };
        let (moved_ino, moved_ft, _) = src_records[src_pos].clone();
        let is_dir = moved_ft == EXT_FT_DIR;

        if is_dir && is_ancestor_or_same_dir(&from_norm, &to_norm) {
            return Err(FsVfsError::InvalidPath(
                "Cannot move a directory into itself or a descendant",
            ));
        }

        let meta_copy = self.meta.clone();
        let mut allocator = ExtAllocator::new(&meta_copy);
        let used_dirs = allocator.load_existing(&mut self.io, &meta_copy)?;

        if from_parent == to_parent {
            if src_records.iter().any(|(_, _, n)| n == &to_name) {
                return Err(FsVfsError::AlreadyExists);
            }
            let res = (|| -> FsVfsResult<()> {
                src_records[src_pos].2 = to_name;
                self.write_dir_state(
                    src_parent_ino,
                    src_inode_buf,
                    src_blocks,
                    &src_records,
                    0,
                    &mut allocator,
                )?;
                self.flush_ext_metadata(&allocator, &used_dirs)?;
                Ok(())
            })();
            if let Err(e) = res {
                self.guard.poison();
                return Err(e);
            }
            return Ok(());
        }

        // Cross-directory rename
        let (dst_parent_is_dir, dst_parent_ino, _) = {
            let mut resolver = ExtResolver::new(&mut self.io, &self.meta);
            resolver.resolve_entry_info(&to_parent)?
        };
        if !dst_parent_is_dir {
            return Err(FsVfsError::NotADirectory);
        }
        let (dst_inode_buf, dst_blocks, mut dst_records) = self.read_dir_state(dst_parent_ino)?;
        if dst_records.iter().any(|(_, _, n)| n == &to_name) {
            return Err(FsVfsError::AlreadyExists);
        }

        let res = (|| -> FsVfsResult<()> {
            dst_records.push((moved_ino, moved_ft, to_name));
            self.write_dir_state(
                dst_parent_ino,
                dst_inode_buf,
                dst_blocks,
                &dst_records,
                if is_dir { 1 } else { 0 },
                &mut allocator,
            )?;

            src_records.remove(src_pos);
            self.write_dir_state(
                src_parent_ino,
                src_inode_buf,
                src_blocks,
                &src_records,
                if is_dir { -1 } else { 0 },
                &mut allocator,
            )?;

            // Update '..' entry in moved directory to point to its new parent
            if is_dir {
                let (moved_inode_buf, moved_blocks, mut moved_records) =
                    self.read_dir_state(moved_ino)?;
                if let Some(dotdot) = moved_records.iter_mut().find(|(_, _, n)| n == "..") {
                    dotdot.0 = dst_parent_ino;
                }
                self.write_dir_state(
                    moved_ino,
                    moved_inode_buf,
                    moved_blocks,
                    &moved_records,
                    0,
                    &mut allocator,
                )?;
            }

            self.flush_ext_metadata(&allocator, &used_dirs)?;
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
                "EXT batch import currently targets volume root '/'",
            ));
        }
        let mut bridge = VfsAsResolver(src);
        let mut injector = ExtInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree_from_resolver(&mut bridge, src_path) {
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
                "EXT batch import currently targets volume root '/'",
            ));
        }
        let mut injector = ExtInjector::new(&mut self.io, &self.meta)?;
        match injector.inject_tree(node) {
            Ok(()) => Ok(FsNodeCounts::default()),
            Err(e) => {
                self.guard.poison();
                Err(FsVfsError::from(e))
            }
        }
    }
}

/// Modular [`FsDriver`] implementation for ext2/3/4.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExtFsDriver;

impl ExtFsDriver {
    pub const fn new() -> Self {
        Self
    }
}

impl FsDriver for ExtFsDriver {
    fn identifier(&self) -> &'static str {
        "EXT"
    }

    fn probe(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        // Superblock sits at byte offset 1024; magic 0xEF53 is at offset +56 (1080).
        let mut magic = [0u8; 2];
        match io.read_at(1024 + 56, &mut magic) {
            Ok(()) => {}
            Err(RimIOError::OutOfBounds) => return Ok(ProbeMatch::NoMatch),
            Err(e) => return Err(FsVfsError::IO(e)),
        }
        if u16::from_le_bytes(magic) != 0xEF53 {
            return Ok(ProbeMatch::NoMatch);
        }
        match ExtMeta::from_io(io) {
            Ok(_) => Ok(ProbeMatch::Matched),
            Err(FsError::IO(RimIOError::OutOfBounds)) => {
                Ok(ProbeMatch::Corrupted("Truncated ext superblock"))
            }
            Err(FsError::IO(e)) => Err(FsVfsError::IO(e)),
            Err(FsError::Invalid(msg)) => Ok(ProbeMatch::Corrupted(msg)),
            Err(_) => Ok(ProbeMatch::Corrupted("Invalid ext superblock")),
        }
    }

    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Ok(Box::new(ExtVfs::open(io)?))
    }

    fn open_mut<'a>(
        &self,
        io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Ok(Box::new(ExtVfs::open_mut(io)?))
    }

    fn check(&self, io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        use crate::core::checker::FsChecker;
        let meta = ExtMeta::from_io(io)?;
        let mut checker = crate::checker::ExtChecker::new(io, &meta);
        Ok(checker.check_all()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtFormatter;
    use crate::core::formatter::FsFormatter;
    use rimio::{MemRimIO, SliceRimIO};

    fn run_ext_crud_suite(meta: ExtMeta) {
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            ExtFormatter::new(&mut io, &meta).format(false).unwrap();
        }

        {
            let mut vfs = ExtVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
            let caps = vfs.capabilities();
            assert!(caps.can_write && caps.can_delete && caps.can_rename && caps.can_replace);

            // Create dirs & files interactively
            vfs.create_dir("/docs", &FileAttributes::new_dir()).unwrap();
            vfs.create_dir("/extra", &FileAttributes::new_dir())
                .unwrap();

            let mut hello = SliceRimIO::new(b"hello ext");
            vfs.write_file(
                "/readme.txt",
                &mut hello,
                9,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
            let mut note = SliceRimIO::new(b"interactive note");
            vfs.write_file(
                "/extra/note.txt",
                &mut note,
                16,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
            let mut spec = SliceRimIO::new(&[0x55u8; 8192]);
            vfs.write_file(
                "/docs/spec.bin",
                &mut spec,
                8192,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();

            // Duplicate without overwrite must fail
            let mut dup = SliceRimIO::new(b"dup");
            assert!(matches!(
                vfs.write_file(
                    "/readme.txt",
                    &mut dup,
                    3,
                    &FileAttributes::new_file(),
                    false
                ),
                Err(FsVfsError::AlreadyExists)
            ));

            // Safe overwrite/replace
            let mut updated = SliceRimIO::new(b"updated ext payload!!");
            vfs.write_file(
                "/readme.txt",
                &mut updated,
                21,
                &FileAttributes::new_file(),
                true,
            )
            .unwrap();
            assert_eq!(
                vfs.read_file("/readme.txt").unwrap(),
                b"updated ext payload!!"
            );

            // Same-dir rename
            vfs.rename("/readme.txt", "/README.md").unwrap();
            assert_eq!(
                vfs.read_file("/README.md").unwrap(),
                b"updated ext payload!!"
            );
            assert!(matches!(vfs.stat("/readme.txt"), Err(FsVfsError::NotFound)));

            // Cross-dir file rename
            vfs.rename("/extra/note.txt", "/docs/moved.txt").unwrap();
            assert_eq!(
                vfs.read_file("/docs/moved.txt").unwrap(),
                b"interactive note"
            );

            // Cross-dir directory rename (updates '..' and parent link counts)
            vfs.create_dir("/extra/sub", &FileAttributes::new_dir())
                .unwrap();
            vfs.rename("/extra/sub", "/docs/sub_moved").unwrap();
            assert!(vfs.stat("/docs/sub_moved").unwrap().is_dir());

            // Non-empty dir remove must fail
            assert!(matches!(
                vfs.remove("/docs"),
                Err(FsVfsError::DirectoryNotEmpty)
            ));

            // Remove empty dir and file
            vfs.remove("/extra").unwrap();
            assert!(matches!(vfs.stat("/extra"), Err(FsVfsError::NotFound)));
            vfs.remove("/docs/moved.txt").unwrap();
            assert!(matches!(
                vfs.stat("/docs/moved.txt"),
                Err(FsVfsError::NotFound)
            ));
            vfs.remove("/docs/sub_moved").unwrap();
            assert!(matches!(
                vfs.stat("/docs/sub_moved"),
                Err(FsVfsError::NotFound)
            ));

            // Manual batch mode
            vfs.begin_batch().unwrap();
            let mut batch_data = SliceRimIO::new(b"batched");
            vfs.write_file(
                "/docs/batch.txt",
                &mut batch_data,
                7,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
            vfs.commit_batch().unwrap();
            assert_eq!(vfs.read_file("/docs/batch.txt").unwrap(), b"batched");
        }

        // Strictly read-only ExtChecker verification (inodes, bitmaps, link counts, BGDT, superblock)
        let driver = ExtFsDriver::new();
        let rep = driver.check(&mut SliceRimIO::new(&buf), None).unwrap();
        assert!(!rep.has_error(), "EXT check failed: {rep:?}");
    }

    #[test]
    fn ext4_vfs_mut_full_crud_and_checker_verified() {
        let meta = ExtMeta::new(16 * 1024 * 1024, Some("EXT4VFS")).unwrap();
        run_ext_crud_suite(meta);
    }

    #[test]
    fn ext2_vfs_mut_full_crud_and_checker_verified() {
        let meta = ExtMeta::new_ext2(16 * 1024 * 1024, Some("EXT2VFS")).unwrap();
        run_ext_crud_suite(meta);
    }
}
