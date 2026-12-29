// SPDX-License-Identifier: MIT

//! NTFS MFT attribute, directory B-tree, and file stream reading helpers for `NtfsVfs`.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{string::String, vec, vec::Vec};

use rimio::prelude::*;
use zerocopy::FromBytes;

pub use crate::core::resolver::*;

use crate::attr::NtfsFileAttributes;
use crate::constant::*;
use crate::meta::NtfsMeta;
use crate::types::*;
use crate::upcase::UpcaseHandle;
use crate::view::attr_view::{AttrRef, AttrView};
use crate::view::mft_view::MftRecordView;

pub(crate) type CachedDirEntry = (String, u64, FileAttributes, Option<u64>);

#[derive(Debug, Clone)]
pub struct NtfsDirEntry {
    pub mft_num: u64,
    pub is_dir: bool,
}

pub(crate) enum NtfsStreamSpec {
    Empty,
    Resident(Vec<u8>),
    NonResident {
        extents: Vec<rimio::extent::IoExtent>,
        total_size: u64,
    },
}

/// Find an attribute in an MFT record buffer.
pub(crate) fn find_attribute<'b>(
    record: &'b [u8],
    attr_type: NtfsAttributeType,
) -> FsResolverResult<Option<AttrRef<'b>>> {
    find_attribute_named(record, attr_type, None)
}

/// Find an attribute in an MFT record buffer with optional stream name.
pub(crate) fn find_attribute_named<'b>(
    record: &'b [u8],
    attr_type: NtfsAttributeType,
    stream_name: Option<&str>,
) -> FsResolverResult<Option<AttrRef<'b>>> {
    let view = MftRecordView::new(record)
        .map_err(|_| FsResolverError::Invalid("Failed to read MFT header"))?;

    view.find_named(attr_type, stream_name)
        .map_err(|_| FsResolverError::Invalid("Malformed attribute"))
}

/// Get the content of a resident attribute.
pub(crate) fn get_resident_attribute_content<'b>(attr: AttrRef<'b>) -> FsResolverResult<&'b [u8]> {
    if (attr.header.flags & (AttributeFlags::COMPRESSED.bits() | AttributeFlags::ENCRYPTED.bits()))
        != 0
    {
        return Err(FsResolverError::Unsupported);
    }

    let view = attr
        .as_view()
        .map_err(|_| FsResolverError::Invalid("Malformed attribute"))?;

    match view {
        AttrView::Resident { value, .. } => Ok(value),
        AttrView::NonResident { .. } => Err(FsResolverError::Invalid("Attribute is not resident")),
    }
}

/// Get content of a non-resident attribute.
pub(crate) fn get_non_resident_attribute_content<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &NtfsMeta,
    attr: AttrRef<'_>,
) -> FsResolverResult<Vec<u8>> {
    if (attr.header.flags & (AttributeFlags::COMPRESSED.bits() | AttributeFlags::ENCRYPTED.bits()))
        != 0
    {
        return Err(FsResolverError::Unsupported);
    }

    let view = attr
        .as_view()
        .map_err(|_| FsResolverError::Invalid("Malformed attribute"))?;

    let (runlist, data_size, initialized_size) = match view {
        AttrView::NonResident {
            runlist,
            data_size,
            initialized_size,
            ..
        } => (runlist, data_size, initialized_size),
        AttrView::Resident { .. } => {
            return Err(FsResolverError::Invalid("Attribute is resident"));
        }
    };

    let data_len = usize::try_from(data_size)
        .map_err(|_| FsResolverError::Invalid("Non-resident attribute is too large"))?;
    let mut content = Vec::with_capacity(data_len);
    let cluster_size = meta.bytes_per_cluster as u64;
    let total_len = io.total_size().ok();

    for run in runlist.iter() {
        if content.len() as u64 >= data_size {
            break;
        }

        let run_bytes = run
            .len
            .checked_mul(cluster_size)
            .ok_or(FsResolverError::Invalid("Run length overflow"))?;
        let remaining = data_size - content.len() as u64;
        let read_bytes = run_bytes.min(remaining);
        let current_pos = content.len() as u64;

        match run.lcn {
            Some(lcn) => {
                if current_pos >= initialized_size {
                    let new_len = content.len() + read_bytes as usize;
                    content.resize(new_len, 0);
                } else {
                    let valid_in_run = (initialized_size - current_pos).min(read_bytes);
                    let valid_len = usize::try_from(valid_in_run)
                        .map_err(|_| FsResolverError::Invalid("Run is too large"))?;

                    let offset = meta.lcn_to_offset(lcn);
                    let end = offset
                        .checked_add(valid_in_run)
                        .ok_or(FsResolverError::Invalid("Run offset overflow"))?;
                    if total_len.is_some_and(|total| end > total) {
                        return Err(FsResolverError::Invalid("Run exceeds volume bounds"));
                    }

                    let mut buf = vec![0u8; valid_len];
                    io.read_at(offset, &mut buf).map_err(FsResolverError::IO)?;

                    content.extend_from_slice(&buf);

                    if read_bytes > valid_in_run {
                        let zero_len = (read_bytes - valid_in_run) as usize;
                        let new_len = content.len() + zero_len;
                        content.resize(new_len, 0);
                    }
                }
            }
            None => {
                let new_len = content
                    .len()
                    .checked_add(read_bytes as usize)
                    .ok_or(FsResolverError::Invalid("Sparse run length overflow"))?;
                content.resize(new_len, 0);
            }
        }
    }

    if content.len() != data_len {
        return Err(FsResolverError::Invalid(
            "Incomplete non-resident allocation",
        ));
    }
    Ok(content)
}

/// Parses directory entries from a directory MFT record (`$INDEX_ROOT` + `$INDEX_ALLOCATION`).
pub(crate) fn load_directory_entries_from_record<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &NtfsMeta,
    record: &[u8],
) -> FsResolverResult<Vec<CachedDirEntry>> {
    let header = MftRecordHeader::ref_from_prefix(record)
        .map_err(|_| FsResolverError::Invalid("Failed to read MFT header"))?
        .0;

    if !header.is_dir() {
        return Err(FsResolverError::Invalid("Not a directory"));
    }

    let mut entries = Vec::new();

    // 1. Read Resident $INDEX_ROOT ($I30 or unnamed)
    let index_root_attr =
        match find_attribute_named(record, NtfsAttributeType::IndexRoot, Some("$I30"))? {
            Some(a) => Some(a),
            None => find_attribute(record, NtfsAttributeType::IndexRoot)?,
        };

    if let Some(attr) = index_root_attr {
        let content = get_resident_attribute_content(attr)?;

        let _root_header = IndexRootHeader::ref_from_prefix(content)
            .map_err(|_| FsResolverError::Invalid("Failed to read Index Root Header"))?
            .0;

        let node_header_offset = core::mem::size_of::<IndexRootHeader>();
        if node_header_offset < content.len() {
            parse_entries_from_node_header(&content[node_header_offset..], &mut entries)?;
        }
    }

    // 2. Read Non-Resident $INDEX_ALLOCATION ($I30 or unnamed)
    let index_alloc_attr =
        match find_attribute_named(record, NtfsAttributeType::IndexAllocation, Some("$I30"))? {
            Some(a) => Some(a),
            None => find_attribute(record, NtfsAttributeType::IndexAllocation)?,
        };

    if let Some(attr) = index_alloc_attr {
        let content = if let Ok(res) = get_resident_attribute_content(attr) {
            res.to_vec()
        } else {
            get_non_resident_attribute_content(io, meta, attr)?
        };

        // Look for $BITMAP for $I30 to filter active index blocks
        let bitmap_bytes =
            match find_attribute_named(record, NtfsAttributeType::Bitmap, Some("$I30"))? {
                Some(b_attr) => {
                    if let Ok(res) = get_resident_attribute_content(b_attr) {
                        Some(res.to_vec())
                    } else {
                        Some(get_non_resident_attribute_content(io, meta, b_attr)?)
                    }
                }
                None => match find_attribute(record, NtfsAttributeType::Bitmap)? {
                    Some(b_attr) => {
                        if let Ok(res) = get_resident_attribute_content(b_attr) {
                            Some(res.to_vec())
                        } else {
                            Some(get_non_resident_attribute_content(io, meta, b_attr)?)
                        }
                    }
                    None => {
                        return Err(FsResolverError::Invalid("Missing index allocation bitmap"));
                    }
                },
            };

        let block_size = meta.index_record_size as usize;
        for (block_idx, chunk) in content.chunks(block_size).enumerate() {
            if chunk.len() < block_size {
                return Err(FsResolverError::Invalid("Truncated index block"));
            }

            if let Some(ref bm) = bitmap_bytes {
                let byte_idx = block_idx / 8;
                let bit_idx = block_idx % 8;
                if byte_idx >= bm.len() {
                    return Err(FsResolverError::Invalid("Truncated index bitmap"));
                }
                if (bm[byte_idx] & (1 << bit_idx)) == 0 {
                    continue;
                }
            }

            if chunk[0..4] != NTFS_INDX_SIGNATURE {
                return Err(FsResolverError::Invalid("Invalid active index block"));
            }

            let mut block = chunk.to_vec();
            if !crate::utils::decode_usa_fixup(&mut block, meta.bytes_per_sector as usize) {
                return Err(FsResolverError::Invalid("Invalid index USA fixup"));
            }

            let node_header_offset = core::mem::size_of::<IndexRecordHeader>();
            if node_header_offset < block.len() {
                parse_entries_from_node_header(&block[node_header_offset..], &mut entries)?;
            }
        }
    }

    Ok(entries)
}

fn parse_entries_from_node_header(
    buf: &[u8],
    entries: &mut Vec<CachedDirEntry>,
) -> FsResolverResult<()> {
    let node_header = IndexNodeHeader::ref_from_prefix(buf)
        .map_err(|_| FsResolverError::Invalid("Failed to read Index Node Header"))?
        .0;

    let start_offset = node_header.entries_offset.get() as usize;
    let end_offset = node_header.index_length.get() as usize;

    if start_offset >= buf.len() || end_offset > buf.len() {
        return Ok(());
    }

    let mut offset = start_offset;

    while offset < end_offset {
        if offset + 16 > buf.len() {
            break;
        }

        let entry_header = IndexEntryHeader::ref_from_prefix(&buf[offset..])
            .map_err(|_| FsResolverError::Invalid("Failed to read Index Entry Header"))?
            .0;

        if entry_header.entry_length.get() < 16 {
            break;
        }

        if (entry_header.flags & IndexEntryFlags::LAST_ENTRY.bits()) != 0 {
            break;
        }

        let content_offset = offset + 16;
        if content_offset + entry_header.content_length.get() as usize > buf.len() {
            break;
        }

        let fn_attr = FileNameAttribute::ref_from_prefix(&buf[content_offset..])
            .map_err(|_| FsResolverError::Invalid("Failed to read FileName attribute in index"))?
            .0;

        let name_len = fn_attr.filename_length as usize;
        let name_offset = content_offset + core::mem::size_of::<FileNameAttribute>();
        let name_end = name_offset + name_len * 2;

        if name_end <= buf.len() {
            let name_bytes = &buf[name_offset..name_end];
            let name_u16: Vec<u16> = name_bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();

            if let Ok(name) = String::from_utf16(&name_u16)
                && name != "."
            {
                let raw_flags = fn_attr.file_attributes.get();
                let is_dir = (raw_flags
                    & (NtfsFileAttributes::DIRECTORY.bits()
                        | NtfsFileAttributes::I30_INDEX.bits()))
                    != 0;
                let flags = NtfsFileAttributes::from_bits_truncate(raw_flags);
                let mut attr = if is_dir {
                    FileAttributes::new_dir()
                } else {
                    FileAttributes::new_file()
                };
                attr.read_only = flags.contains(NtfsFileAttributes::READ_ONLY);
                attr.hidden = flags.contains(NtfsFileAttributes::HIDDEN);
                attr.system = flags.contains(NtfsFileAttributes::SYSTEM);
                attr.archive = flags.contains(NtfsFileAttributes::ARCHIVE);
                attr.created =
                    crate::utils::ntfs_time_to_offset_date_time(fn_attr.creation_time.get());
                attr.modified =
                    crate::utils::ntfs_time_to_offset_date_time(fn_attr.modification_time.get());
                attr.accessed =
                    crate::utils::ntfs_time_to_offset_date_time(fn_attr.access_time.get());

                let size = if is_dir {
                    None
                } else {
                    Some(fn_attr.data_size.get())
                };

                let (mft_num, _) =
                    crate::mft::parse_mft_reference(entry_header.mft_reference.get());
                entries.push((name, mft_num, attr, size));
            }
        }

        offset += entry_header.entry_length.get() as usize;
    }
    Ok(())
}

/// Helper for zero-allocation UpCase comparison between UTF-8 and UTF-16.
#[inline]
pub(crate) fn eq_utf8_to_utf16_upcase(
    name: &str,
    target_u16: &[u16],
    upcase: &UpcaseHandle,
) -> bool {
    let mut name_utf16 = name.encode_utf16();
    for &target_char in target_u16 {
        match name_utf16.next() {
            Some(nc) => {
                if upcase.upper(nc) != upcase.upper(target_char) {
                    return false;
                }
            }
            None => return false,
        }
    }
    name_utf16.next().is_none()
}

/// Builds a streaming descriptor (`Empty`, `Resident`, or `NonResident` extents) for a file MFT record.
pub(crate) fn build_file_stream_spec<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &NtfsMeta,
    record: &[u8],
) -> FsResolverResult<NtfsStreamSpec> {
    let header = MftRecordHeader::ref_from_prefix(record)
        .map_err(|_| FsResolverError::Invalid("Failed to read MFT header"))?
        .0;
    crate::ensure!(!header.is_dir(), FsResolverError::Invalid("Not a file"));

    let Some(attr) = find_attribute(record, NtfsAttributeType::Data)? else {
        return Ok(NtfsStreamSpec::Empty);
    };

    if attr.header.flags & (AttributeFlags::COMPRESSED.bits() | AttributeFlags::ENCRYPTED.bits())
        != 0
    {
        return Err(FsResolverError::Unsupported);
    }
    let view = attr
        .as_view()
        .map_err(|_| FsResolverError::Invalid("Malformed attribute"))?;

    match view {
        AttrView::Resident { value, .. } => Ok(NtfsStreamSpec::Resident(value.to_vec())),
        AttrView::NonResident {
            runlist,
            data_size,
            initialized_size,
            ..
        } => {
            if initialized_size > data_size {
                return Err(FsResolverError::Invalid("Invalid initialized size"));
            }
            let cluster_size = meta.bytes_per_cluster as u64;
            let mut extents = Vec::new();
            let mut logical_offset = 0u64;

            for run in runlist.iter() {
                if logical_offset >= data_size {
                    break;
                }
                let run_bytes = run
                    .len
                    .checked_mul(cluster_size)
                    .ok_or(FsResolverError::Invalid("Run length overflow"))?;
                let extent_len = core::cmp::min(run_bytes, data_size - logical_offset);
                let source_offset = run.lcn.map(|lcn| meta.lcn_to_offset(lcn));
                let valid = initialized_size
                    .saturating_sub(logical_offset)
                    .min(extent_len);
                if valid > 0 {
                    if let Some(physical) = source_offset {
                        let end = physical
                            .checked_add(valid)
                            .ok_or(FsResolverError::Invalid("Run overflow"))?;
                        if end > io.total_size()? {
                            return Err(FsResolverError::Invalid("Run exceeds volume"));
                        }
                    }
                    extents.push(rimio::extent::IoExtent {
                        logical_offset,
                        source_offset,
                        len: valid,
                    });
                }
                if valid < extent_len {
                    extents.push(rimio::extent::IoExtent::hole(
                        logical_offset + valid,
                        extent_len - valid,
                    ));
                }
                logical_offset = logical_offset
                    .checked_add(extent_len)
                    .ok_or(FsResolverError::Invalid("Extent offset overflow"))?;
            }

            if logical_offset != data_size {
                return Err(FsResolverError::Invalid("Incomplete file allocation"));
            }
            Ok(NtfsStreamSpec::NonResident {
                extents,
                total_size: data_size,
            })
        }
    }
}

/// Parses `FileAttributes` from an MFT record's `$STANDARD_INFORMATION`.
pub(crate) fn parse_mft_attributes(record: &[u8]) -> FsResolverResult<FileAttributes> {
    let view = MftRecordView::new(record)
        .map_err(|_| FsResolverError::Invalid("Failed to parse MFT record"))?;

    let is_dir = view.is_dir();
    let mut attr = if is_dir {
        FileAttributes::new_dir()
    } else {
        FileAttributes::new_file()
    };

    if let Ok(Some(std_info_attr)) = view.find(NtfsAttributeType::StandardInformation)
        && let Ok(AttrView::Resident { value, .. }) = std_info_attr.as_view()
        && let Ok((std_info, _)) = StandardInformationHeader::ref_from_prefix(value)
    {
        let ntfs_attr = NtfsFileAttributes::from_bits_truncate(std_info.file_attributes.get());
        attr.read_only = ntfs_attr.contains(NtfsFileAttributes::READ_ONLY);
        attr.hidden = ntfs_attr.contains(NtfsFileAttributes::HIDDEN);
        attr.system = ntfs_attr.contains(NtfsFileAttributes::SYSTEM);
        attr.archive = ntfs_attr.contains(NtfsFileAttributes::ARCHIVE);

        attr.created = crate::utils::ntfs_time_to_offset_date_time(std_info.creation_time.get());
        attr.modified =
            crate::utils::ntfs_time_to_offset_date_time(std_info.modification_time.get());
        attr.accessed = crate::utils::ntfs_time_to_offset_date_time(std_info.access_time.get());
    }

    Ok(attr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AttributeFlags;
    use crate::types::AttributeHeader;
    use crate::types::MftRecordHeader;
    use crate::types::{MftRecordBuilder, NtfsAttribute};
    use crate::vfs::NtfsVfs;
    use rimfs_core::injector::FsTreeInjector;
    use rimfs_core::testing::file_with_attr;
    use rimfs_core::vfs::FsVfs;
    use rimio::prelude::MemRimIO;
    use zerocopy::IntoBytes;

    #[test]
    fn test_ntfs_named_data_stream_resolution() {
        let meta = NtfsMeta::new(5 * 1024 * 1024, None).unwrap();
        let mut disk = vec![0u8; 5 * 1024 * 1024];
        let mut io = MemRimIO::new(&mut disk);

        crate::formatter::NtfsFormatter::new(&mut io, &meta)
            .format(true)
            .unwrap();

        let offset = meta.lcn_to_offset(meta.mft_lcn) + (16 * meta.mft_record_size as u64);
        {
            let mut builder = MftRecordBuilder::new(&mut io, &meta, offset);
            let header = MftRecordHeader::new(16, crate::flags::MftRecordFlags::IN_USE, 1);
            builder.write_header(header).unwrap();
            builder
                .write_attribute(&NtfsAttribute::data_resident(
                    b"DEFAULT_STREAM_DATA".to_vec(),
                ))
                .unwrap();
            builder
                .write_attribute(&NtfsAttribute::data_resident_named(
                    "custom_stream",
                    b"ALTERNATE_STREAM_DATA".to_vec(),
                ))
                .unwrap();
            builder.finalize().unwrap();
        }

        let mut vfs = NtfsVfs::new(&mut io, meta);

        let default_data = vfs.read_file_stream(16, None).unwrap();
        assert_eq!(default_data, b"DEFAULT_STREAM_DATA");

        let named_data = vfs.read_file_stream(16, Some("custom_stream")).unwrap();
        assert_eq!(named_data, b"ALTERNATE_STREAM_DATA");

        let res = vfs.read_file_stream(16, Some("non_existent"));
        assert!(res.is_err());
    }

    #[test]
    fn test_ntfs_read_attributes_full() {
        let meta = NtfsMeta::new(10 * 1024 * 1024, None).unwrap();
        let mut disk = vec![0u8; 10 * 1024 * 1024];
        let mut io = MemRimIO::new(&mut disk);

        crate::formatter::NtfsFormatter::new(&mut io, &meta)
            .format(true)
            .unwrap();

        let mut injector = crate::injector::NtfsInjector::new(&mut io, &meta).unwrap();
        let mut custom_attr = FileAttributes::new_file();
        custom_attr.read_only = true;
        custom_attr.hidden = true;
        custom_attr.archive = true;

        let mut tree = crate::core::resolver::FsNode::Container {
            attr: FileAttributes::new_dir(),
            children: vec![file_with_attr("secret.txt", b"TopSecret", custom_attr)],
        };

        injector.inject_tree(&mut tree).unwrap();
        injector.flush().unwrap();

        let mut vfs = NtfsVfs::new(&mut io, meta);
        let read_attr = vfs.stat("/secret.txt").unwrap().attr;

        assert!(read_attr.read_only);
        assert!(read_attr.hidden);
        assert!(read_attr.archive);
        assert!(!read_attr.is_dir());
        assert!(read_attr.created.is_some());
        assert!(read_attr.modified.is_some());
    }

    #[test]
    fn test_ntfs_compressed_attribute_rejection() {
        let fake_header = AttributeHeader {
            attr_type: (NtfsAttributeType::Data.code()).into(),
            length: (24).into(),
            non_resident: 0,
            name_length: 0,
            name_offset: (0).into(),
            flags: (AttributeFlags::COMPRESSED.bits()).into(),
            attr_id: (1).into(),
        };
        let mut raw = vec![0u8; 64];
        raw[..core::mem::size_of::<AttributeHeader>()].copy_from_slice(fake_header.as_bytes());

        let attr_ref = crate::view::attr_view::AttrRef {
            raw: &raw,
            header: &fake_header,
        };
        assert!(matches!(
            get_resident_attribute_content(attr_ref),
            Err(FsResolverError::Unsupported)
        ));
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::core::traits::FsTreeInjector;
    use crate::vfs::NtfsVfs;
    use rimfs_core::vfs::{FsVfs, FsVfsError};

    #[test]
    fn public_open_honors_flags_and_initialized_length() {
        let meta = NtfsMeta::new(32 * 1024 * 1024, None).unwrap();
        let mut disk = vec![0; 32 * 1024 * 1024];
        let mut io = rimio::MemRimIO::new(&mut disk);
        crate::NtfsFormatter::new(&mut io, &meta)
            .format(false)
            .unwrap();
        {
            let mut injector = crate::NtfsInjector::new(&mut io, &meta).unwrap();
            injector
                .set_root_context(&FileAttributes::new_dir())
                .unwrap();
            let payload = vec![0x5a; 8192];
            let mut source = rimio::SliceRimIO::new(&payload);
            injector
                .write_file("probe", &mut source, 8192, &FileAttributes::new_file())
                .unwrap();
            injector.flush().unwrap();
        }
        let (_, id, _) = NtfsVfs::new(&mut io, meta.clone())
            .resolve_path_internal("probe")
            .unwrap();
        let record = crate::mft::read_record(&mut io, &meta, id).unwrap();
        let mut offset = u16::from_le_bytes(record[20..22].try_into().unwrap()) as usize;
        while u32::from_le_bytes(record[offset..offset + 4].try_into().unwrap())
            != NtfsAttributeType::Data.code()
        {
            offset +=
                u32::from_le_bytes(record[offset + 4..offset + 8].try_into().unwrap()) as usize;
        }
        assert_eq!(record[offset + 8], 1);
        for flags in [0u16, 1, 0x4000] {
            let mut changed = record.clone();
            changed[offset + 12..offset + 14].copy_from_slice(&flags.to_le_bytes());
            changed[offset + 56..offset + 64].copy_from_slice(&4u64.to_le_bytes());
            crate::utils::apply_usa_fixup(&mut changed, meta.bytes_per_sector as usize);
            crate::mft::write_record(&mut io, &meta, id, &changed).unwrap();
            let mut vfs = NtfsVfs::new(&mut io, meta.clone());
            if flags != 0 {
                assert!(matches!(
                    vfs.open_file("probe"),
                    Err(FsVfsError::Unsupported(_))
                ));
            } else {
                let content = vfs.read_file("probe").unwrap();
                assert_eq!(&content[..4], &[0x5a; 4]);
                assert!(content[4..].iter().all(|b| *b == 0));
            }
        }
    }
}
