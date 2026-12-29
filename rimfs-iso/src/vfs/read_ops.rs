// SPDX-License-Identifier: MIT

//! ISO 9660, Joliet, and Rock Ridge directory resolver.

use crate::records::{IsoBootSectionHeader, IsoBootValidationEntry, IsoCatalogBootEntry};
use rimio::RimReadStructExt;
use zerocopy::FromBytes;

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use crate::types::*;
use rimfs_core::errors::{FsResolverError, FsResolverResult};
use rimfs_core::normalize_fs_path;
use rimfs_core::resolver::{PathIndex, attr::FileAttributes, attr::NodeKind};
use rimio::RimRead;
use rimio::prelude::*;
use time::OffsetDateTime;

/// Parsed entry from an ISO 9660 image.
#[derive(Debug, Clone)]
pub struct IsoResolvedEntry {
    pub name: String,
    pub lba: u32,
    pub size: u64,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_symlink: bool,
    pub symlink_target: Option<String>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub modified: Option<OffsetDateTime>,
}

/// Describes an El Torito boot catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElToritoBootEntry {
    /// 0x00 = x86/BIOS, 0x01 = PowerPC, 0x02 = Mac, 0xEF = EFI.
    pub platform_id: u8,
    /// Starting LBA of the boot image (in 2048-byte ISO sectors).
    pub lba: u32,
    /// Number of virtual 512-byte sectors (or 0 if dynamic/unspecified).
    pub sector_count_512: u16,
    /// Size in bytes.
    pub size_bytes: u64,
}

pub(crate) fn el_torito_efi_boot_entry<IO: RimRead + ?Sized>(
    io: &mut IO,
) -> FsResolverResult<Option<ElToritoBootEntry>> {
    let mut vd = [0u8; ISO_SECTOR_SIZE];
    let mut lba: u64 = 16;
    let mut catalog_lba = None;

    loop {
        if io.read_at(lba * ISO_SECTOR_SIZE as u64, &mut vd).is_err() {
            break;
        }
        if &vd[1..6] != ISO_STANDARD_ID {
            break;
        }
        let boot = IsoBootDescriptor::ref_from_bytes(&vd)
            .map_err(|_| FsResolverError::Invalid("Invalid ISO boot descriptor"))?;
        if boot.kind == VD_BOOT_RECORD && &boot.system_id == EL_TORITO_SYS_ID {
            let cat = boot.catalog_lba.get();
            if cat > 0 {
                catalog_lba = Some(cat);
                break;
            }
        } else if vd[0] == VD_TERMINATOR {
            break;
        }
        lba += 1;
    }

    let Some(cat_lba) = catalog_lba else {
        return Ok(None);
    };

    let mut cat_buf = [0u8; ISO_SECTOR_SIZE];
    io.read_at(checked_iso_offset(cat_lba)?, &mut cat_buf)?;

    let validation = IsoBootValidationEntry::ref_from_bytes(&cat_buf[..32])
        .map_err(|_| FsResolverError::Invalid("Invalid boot validation entry"))?;
    if validation.header_id != 1 || validation.key != [0x55, 0xAA] {
        return Ok(None);
    }

    let val_platform = validation.platform_id;

    // 1. Check if Initial Entry (offset 32..64) is an EFI boot image
    let initial = IsoCatalogBootEntry::ref_from_bytes(&cat_buf[32..64])
        .map_err(|_| FsResolverError::Invalid("Invalid initial boot entry"))?;
    let init_bootable = initial.boot_indicator == 0x88;
    let init_sectors_512 = initial.sector_count.get();
    let init_lba = initial.image_lba.get();

    if init_bootable && init_lba > 0 && val_platform == 0xEF {
        let size = if init_sectors_512 > 0 {
            init_sectors_512 as u64 * 512
        } else {
            1440 * 1024
        };
        return Ok(Some(ElToritoBootEntry {
            platform_id: 0xEF,
            lba: init_lba,
            sector_count_512: init_sectors_512,
            size_bytes: size,
        }));
    }

    // 2. Scan section headers starting at offset 64
    let mut off = 64;
    while off + 32 <= cat_buf.len() {
        let section = IsoBootSectionHeader::ref_from_bytes(&cat_buf[off..off + 32])
            .map_err(|_| FsResolverError::Invalid("Invalid boot section header"))?;
        let header_indicator = section.indicator;
        if header_indicator != 0x90 && header_indicator != 0x91 {
            break;
        }
        let platform_id = section.platform_id;
        let entries_count = section.entry_count.get() as usize;
        off += 32;

        for _ in 0..entries_count.max(1) {
            if off + 32 > cat_buf.len() {
                break;
            }
            let entry = IsoCatalogBootEntry::ref_from_bytes(&cat_buf[off..off + 32])
                .map_err(|_| FsResolverError::Invalid("Invalid catalog boot entry"))?;
            let boot_ind = entry.boot_indicator;
            let sec_cnt_512 = entry.sector_count.get();
            let boot_lba = entry.image_lba.get();

            if boot_ind == 0x88 && boot_lba > 0 && platform_id == 0xEF {
                let size = if sec_cnt_512 > 0 {
                    sec_cnt_512 as u64 * 512
                } else {
                    1440 * 1024
                };
                return Ok(Some(ElToritoBootEntry {
                    platform_id,
                    lba: boot_lba,
                    sector_count_512: sec_cnt_512,
                    size_bytes: size,
                }));
            }

            off += 32;
        }

        if header_indicator == 0x91 {
            break;
        }
    }

    // 3. Fallback: if initial entry was bootable and no explicit EFI section was found
    if init_bootable && init_lba > 0 {
        let size = if init_sectors_512 > 0 {
            init_sectors_512 as u64 * 512
        } else {
            1440 * 1024
        };
        return Ok(Some(ElToritoBootEntry {
            platform_id: val_platform,
            lba: init_lba,
            sector_count_512: init_sectors_512,
            size_bytes: size,
        }));
    }

    Ok(None)
}

pub(crate) fn open_el_torito_efi_image<IO: RimRead + ?Sized>(
    io: &mut IO,
) -> FsResolverResult<Option<Box<dyn RimRead + '_>>> {
    if let Some(entry) = el_torito_efi_boot_entry(io)? {
        let phys_off = checked_iso_offset(entry.lba)?;
        let mut size_bytes = entry.size_bytes;

        // Determine actual FAT image size if BPB is valid
        let mut bpb = [0u8; 512];
        if io.read_at(phys_off, &mut bpb).is_ok() && bpb[510] == 0x55 && bpb[511] == 0xAA {
            let (header, _) = rimfs_fat::types::FatCommonBpb::ref_from_prefix(&bpb)
                .map_err(|_| FsResolverError::Invalid("Invalid boot image BPB"))?;
            let bps = header.bytes_per_sector.get() as u64;
            let s16 = header.total_sectors_16.get() as u64;
            let s32 = header.total_sectors_32.get() as u64;
            let total_secs = if s16 != 0 { s16 } else { s32 };
            if bps >= 512 && total_secs > 0 {
                size_bytes = total_secs * bps;
            }
        }

        let stream = ExtentRimRead::from_contiguous(io, phys_off, size_bytes);
        Ok(Some(Box::new(stream)))
    } else {
        Ok(None)
    }
}

/// Validates the ISO 9660 Primary Volume Descriptor (sector 16) without indexing the directory tree.
pub(crate) fn validate_pvd<IO: RimRead + ?Sized>(io: &mut IO) -> FsResolverResult<()> {
    let pvd_buf: IsoVolumeDescriptor = io.read_struct(16 * ISO_SECTOR_SIZE as u64)?;
    if &pvd_buf.standard_id != ISO_STANDARD_ID || pvd_buf.kind != VD_PRIMARY {
        return Err(FsResolverError::Invalid("Not a valid ISO 9660 image"));
    }
    Ok(())
}

/// Inspects an existing ISO 9660 image to construct an [`crate::meta::IsoMeta`] suitable for
/// faithful remastering, failing closed on hybrid MBR/GPT boot sectors, multisession images,
/// or unsupported El Torito boot catalog structures.
pub(crate) fn inspect_editable_iso<IO: RimRead + ?Sized>(
    io: &mut IO,
) -> FsResolverResult<crate::meta::IsoMeta> {
    let total_size = io.total_size().unwrap_or(0);

    // 1. Fail closed on hybrid MBR/GPT structures in System Area (sectors 0..16)
    let mut sys0 = [0u8; 512];
    if io.read_at(0, &mut sys0).is_ok()
        && sys0[510] == 0x55
        && sys0[511] == 0xAA
        && sys0[446..510].iter().any(|&b| b != 0)
    {
        return Err(FsResolverError::Unsupported);
    }
    let mut gpt_sig = [0u8; 8];
    if (io.read_at(512, &mut gpt_sig).is_ok() && &gpt_sig == b"EFI PART")
        || (io.read_at(4096, &mut gpt_sig).is_ok() && &gpt_sig == b"EFI PART")
    {
        return Err(FsResolverError::Unsupported);
    }

    // 2. Parse Primary Volume Descriptor (sector 16)
    let pvd: IsoVolumeDescriptor = io.read_struct(16 * ISO_SECTOR_SIZE as u64)?;
    if &pvd.standard_id != ISO_STANDARD_ID || pvd.kind != VD_PRIMARY {
        return Err(FsResolverError::Invalid("Not a valid ISO 9660 image"));
    }

    let volume_id = core::str::from_utf8(&pvd.volume_id)
        .unwrap_or("RIM_ISO")
        .trim_end_matches([' ', '\0'])
        .to_string();
    let publisher = core::str::from_utf8(&pvd.publisher_id)
        .unwrap_or("RIM")
        .trim_end_matches([' ', '\0'])
        .to_string();
    let application_id = core::str::from_utf8(&pvd.application_id)
        .unwrap_or("RIM STORAGE SYNTHESIZER")
        .trim_end_matches([' ', '\0'])
        .to_string();

    // 3. Walk volume descriptor set (starting at sector 17)
    let mut enable_joliet = false;
    let mut catalog_lba: Option<u32> = None;
    let mut lba: u64 = 17;
    let mut vd = [0u8; ISO_SECTOR_SIZE];
    loop {
        if lba >= 64 || io.read_at(lba * ISO_SECTOR_SIZE as u64, &mut vd).is_err() {
            return Err(FsResolverError::Invalid(
                "Missing ISO volume descriptor terminator",
            ));
        }
        if &vd[1..6] != ISO_STANDARD_ID {
            return Err(FsResolverError::Invalid(
                "Invalid ISO volume descriptor signature",
            ));
        }
        match vd[0] {
            VD_TERMINATOR => break,
            VD_SUPPLEMENTARY => {
                if &vd[88..91] == JOLIET_ESCAPE_UCS2_LVL3 {
                    enable_joliet = true;
                } else {
                    // Non-Joliet supplementary descriptor (e.g. Enhanced / ISO 9660:1999)
                    return Err(FsResolverError::Unsupported);
                }
            }
            VD_BOOT_RECORD => {
                let boot = IsoBootDescriptor::ref_from_bytes(&vd)
                    .map_err(|_| FsResolverError::Invalid("Invalid ISO boot descriptor"))?;
                if &boot.system_id != EL_TORITO_SYS_ID || catalog_lba.is_some() {
                    return Err(FsResolverError::Unsupported);
                }
                let cat = boot.catalog_lba.get();
                if cat == 0 {
                    return Err(FsResolverError::Invalid("Invalid El Torito catalog LBA"));
                }
                catalog_lba = Some(cat);
            }
            _ => return Err(FsResolverError::Unsupported),
        }
        lba += 1;
    }

    // 4. Inspect El Torito Boot Catalog if present (only preserve no-emulation BIOS + EFI images)
    const MAX_BOOT_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
    let mut boot_bios: Option<Vec<u8>> = None;
    let mut boot_efi: Option<Vec<u8>> = None;

    if let Some(cat_lba) = catalog_lba {
        let mut cat_buf = [0u8; ISO_SECTOR_SIZE];
        io.read_at(checked_iso_offset(cat_lba)?, &mut cat_buf)?;

        let validation = IsoBootValidationEntry::ref_from_bytes(&cat_buf[..32])
            .map_err(|_| FsResolverError::Invalid("Invalid boot validation entry"))?;
        if validation.header_id != 1 || validation.key != [0x55, 0xAA] {
            return Err(FsResolverError::Unsupported);
        }

        let mut read_boot_image = |platform_id: u8,
                                   entry: &IsoCatalogBootEntry|
         -> FsResolverResult<()> {
            if entry.boot_indicator != 0x88 || entry.media_type != 0 {
                return Err(FsResolverError::Unsupported);
            }
            let img_lba = entry.image_lba.get();
            let sec_512 = entry.sector_count.get() as u64;
            if img_lba == 0 || sec_512 == 0 {
                return Err(FsResolverError::Unsupported);
            }
            let mut img_size = sec_512 * 512;
            let phys_off = checked_iso_offset(img_lba)?;
            // For EFI FAT images, determine true FAT size from BPB when present
            if platform_id == 0xEF {
                let mut bpb = [0u8; 512];
                if io.read_at(phys_off, &mut bpb).is_ok()
                    && bpb[510] == 0x55
                    && bpb[511] == 0xAA
                    && let Ok((header, _)) = rimfs_fat::types::FatCommonBpb::ref_from_prefix(&bpb)
                {
                    let bps = header.bytes_per_sector.get() as u64;
                    let s16 = header.total_sectors_16.get() as u64;
                    let s32 = header.total_sectors_32.get() as u64;
                    let total_secs = if s16 != 0 { s16 } else { s32 };
                    if bps >= 512 && total_secs > 0 {
                        img_size = total_secs * bps;
                    }
                }
            }
            if img_size > MAX_BOOT_IMAGE_BYTES || phys_off.saturating_add(img_size) > total_size {
                return Err(FsResolverError::Unsupported);
            }
            let mut data = vec![0u8; img_size as usize];
            io.read_at(phys_off, &mut data)?;
            match platform_id {
                0x00 if boot_bios.is_none() => boot_bios = Some(data),
                0xEF if boot_efi.is_none() => boot_efi = Some(data),
                _ => return Err(FsResolverError::Unsupported),
            }
            Ok(())
        };

        let initial = IsoCatalogBootEntry::ref_from_bytes(&cat_buf[32..64])
            .map_err(|_| FsResolverError::Invalid("Invalid initial boot entry"))?;
        read_boot_image(validation.platform_id, initial)?;

        let mut off = 64;
        while off + 32 <= cat_buf.len() {
            let ind = cat_buf[off];
            if ind == 0 {
                break;
            }
            if ind != 0x90 && ind != 0x91 {
                return Err(FsResolverError::Unsupported);
            }
            let section = IsoBootSectionHeader::ref_from_bytes(&cat_buf[off..off + 32])
                .map_err(|_| FsResolverError::Invalid("Invalid boot section header"))?;
            let platform_id = section.platform_id;
            let count = section.entry_count.get() as usize;
            off += 32;
            for _ in 0..count {
                if off + 32 > cat_buf.len() {
                    return Err(FsResolverError::Invalid("Truncated boot catalog section"));
                }
                let entry = IsoCatalogBootEntry::ref_from_bytes(&cat_buf[off..off + 32])
                    .map_err(|_| FsResolverError::Invalid("Invalid catalog boot entry"))?;
                read_boot_image(platform_id, entry)?;
                off += 32;
            }
            if ind == 0x91 {
                break;
            }
        }
    }

    Ok(crate::meta::IsoMeta {
        volume_id,
        publisher,
        application_id,
        enable_joliet,
        enable_rock_ridge: true,
        boot_efi,
        boot_bios,
        total_size,
    })
}

/// Loads the ISO 9660 / Joliet / Rock Ridge directory tree into a `PathIndex`.
pub(crate) fn load_index<IO: RimRead + ?Sized>(
    io: &mut IO,
) -> FsResolverResult<PathIndex<IsoResolvedEntry>> {
    let pvd_buf: IsoVolumeDescriptor = io.read_struct(16 * ISO_SECTOR_SIZE as u64)?;

    if &pvd_buf.standard_id != ISO_STANDARD_ID || pvd_buf.kind != VD_PRIMARY {
        return Err(FsResolverError::Invalid("Not a valid ISO 9660 image"));
    }

    let mut svd_buf = IsoVolumeDescriptor::default();
    let mut root_lba = pvd_buf.root.header.extent_lba.get()?;
    let mut root_size = pvd_buf.root.header.data_length.get()? as u64;
    let mut use_joliet = false;

    if io
        .read_struct::<IsoVolumeDescriptor>(17 * ISO_SECTOR_SIZE as u64)
        .map(|value| svd_buf = value)
        .is_ok()
        && &svd_buf.standard_id == ISO_STANDARD_ID
        && svd_buf.kind == VD_SUPPLEMENTARY
        && &svd_buf.escape_sequences[..3] == JOLIET_ESCAPE_UCS2_LVL3
    {
        root_lba = svd_buf.root.header.extent_lba.get()?;
        root_size = svd_buf.root.header.data_length.get()? as u64;
        use_joliet = true;
    }

    let mut index = PathIndex::new();
    read_directory_recursive(io, &mut index, root_lba, root_size, "", use_joliet)?;
    Ok(index)
}

/// Recursively reads Directory Records starting from the given LBA and size.
fn read_directory_recursive<IO: RimRead + ?Sized>(
    io: &mut IO,
    index: &mut PathIndex<IsoResolvedEntry>,
    lba: u32,
    size: u64,
    cur_path: &str,
    is_joliet: bool,
) -> FsResolverResult<()> {
    let phys_offset = checked_iso_offset(lba)?;
    let total_len = io.total_size().unwrap_or(0);
    let dir_len = checked_region_len(
        phys_offset,
        size,
        total_len,
        "Directory extent exceeds ISO bounds",
    )?;
    let mut dir_buf = vec![0; dir_len];
    io.read_at(phys_offset, &mut dir_buf)?;

    let mut offset = 0;
    while offset < dir_buf.len() {
        let sector_rem = ISO_SECTOR_SIZE - (offset % ISO_SECTOR_SIZE);
        if offset + 1 > dir_buf.len() {
            break;
        }
        let rec_len = dir_buf[offset] as usize;
        if rec_len == 0 {
            offset += sector_rem;
            continue;
        }
        if offset + rec_len > dir_buf.len() {
            break;
        }

        let entry_buf = &dir_buf[offset..offset + rec_len];
        offset += rec_len;

        if entry_buf.len() < 33 {
            continue;
        }

        let (header, tail) = IsoDirectoryHeader::ref_from_prefix(entry_buf)
            .map_err(|_| FsResolverError::Invalid("Invalid directory header"))?;
        let entry_lba = header.extent_lba.get()?;
        let entry_size = header.data_length.get()? as u64;
        let dt = parse_iso_binary_datetime(&header.recorded);
        let is_dir = (header.flags & DIR_FLAG_DIRECTORY) != 0;
        let is_hidden = (header.flags & 0x01) != 0;
        let name_len = header.name_len as usize;

        if 33 + name_len > entry_buf.len() {
            continue;
        }

        let raw_name_bytes = &tail[..name_len];
        if raw_name_bytes == [0] || raw_name_bytes == [1] {
            continue;
        }

        // Extract Name and Rock Ridge extensions
        let mut name = if is_joliet {
            decode_ucs2_be(raw_name_bytes)
        } else {
            let s = core::str::from_utf8(raw_name_bytes).unwrap_or("");
            // Strip ISO version suffix (e.g. ";1")
            s.split(';').next().unwrap_or(s).to_string()
        };

        let mut mode = None;
        let mut uid = None;
        let mut gid = None;
        let mut is_symlink = false;
        let mut symlink_target = None;

        let mut susp_offset = 33 + name_len;
        if !susp_offset.is_multiple_of(2) {
            susp_offset += 1;
        }

        while susp_offset + 4 <= entry_buf.len() {
            let sig = [entry_buf[susp_offset], entry_buf[susp_offset + 1]];
            let field_len = entry_buf[susp_offset + 2] as usize;
            if field_len < 4 || susp_offset + field_len > entry_buf.len() {
                break;
            }
            let field_data = &entry_buf[susp_offset..susp_offset + field_len];
            susp_offset += field_len;

            match &sig {
                b"PX" => {
                    if field_data.len() >= 36 {
                        mode = Some(get_both_u32(&field_data[4..12])?);
                        uid = Some(get_both_u32(&field_data[20..28])?);
                        gid = Some(get_both_u32(&field_data[28..36])?);
                    }
                }
                b"NM" => {
                    if field_data.len() >= 5
                        && let Ok(rr_name) = core::str::from_utf8(&field_data[5..])
                    {
                        name = rr_name.to_string();
                    }
                }
                b"SL" if field_data.len() >= 7 => {
                    let comp_len = field_data[6] as usize;
                    if 7 + comp_len <= field_data.len()
                        && let Ok(target) = core::str::from_utf8(&field_data[7..7 + comp_len])
                    {
                        is_symlink = true;
                        symlink_target = Some(target.to_string());
                    }
                }
                _ => {}
            }
        }

        let full_entry_path = if cur_path.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", cur_path, name)
        };

        index.insert_with_kind(
            &full_entry_path,
            IsoResolvedEntry {
                name,
                lba: entry_lba,
                size: entry_size,
                is_dir,
                is_hidden,
                is_symlink,
                symlink_target,
                mode,
                uid,
                gid,
                modified: dt,
            },
            is_dir,
        );

        if is_dir && entry_lba != lba {
            read_directory_recursive(
                io,
                index,
                entry_lba,
                entry_size,
                &full_entry_path,
                is_joliet,
            )?;
        }
    }

    Ok(())
}

pub(crate) fn file_extent(
    index: &PathIndex<IsoResolvedEntry>,
    path: &str,
) -> FsResolverResult<(u64, u64)> {
    let clean = normalize_fs_path(path);
    let entry = index.get(clean).ok_or(FsResolverError::NotFound)?;

    if entry.is_dir {
        return Err(FsResolverError::Invalid("Not a file"));
    }

    let phys_offset = checked_iso_offset(entry.lba)?;
    Ok((phys_offset, entry.size))
}

pub(crate) fn read_dir(
    index: &PathIndex<IsoResolvedEntry>,
    path: &str,
) -> FsResolverResult<Vec<String>> {
    let clean = normalize_fs_path(path);
    let trimmed = clean.trim_end_matches('/');
    if index.get(trimmed).is_some_and(|entry| !entry.is_dir) {
        return Err(FsResolverError::Invalid("Path is not a directory"));
    }
    if !index.is_dir(trimmed) {
        return Err(FsResolverError::NotFound);
    }
    Ok(index.children(trimmed).unwrap_or_default())
}

pub(crate) fn read_link(
    index: &PathIndex<IsoResolvedEntry>,
    path: &str,
) -> FsResolverResult<String> {
    let clean = normalize_fs_path(path);
    let entry = index.get(clean).ok_or(FsResolverError::NotFound)?;

    if !entry.is_symlink {
        return Err(FsResolverError::Invalid("Entry is not a symbolic link"));
    }

    entry
        .symlink_target
        .clone()
        .ok_or(FsResolverError::Invalid("No symlink target found"))
}

pub(crate) fn read_attributes(
    index: &PathIndex<IsoResolvedEntry>,
    path: &str,
) -> FsResolverResult<FileAttributes> {
    let clean = normalize_fs_path(path);
    let trimmed = clean.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(FileAttributes::new_dir());
    }

    if let Some(entry) = index.get(trimmed) {
        let kind = if entry.is_symlink {
            NodeKind::Symlink
        } else if entry.is_dir {
            NodeKind::Directory
        } else {
            NodeKind::Regular
        };

        let mut attr = match kind {
            NodeKind::Directory => FileAttributes::new_dir(),
            NodeKind::Symlink => FileAttributes::new_symlink(),
            _ => FileAttributes::new_file(),
        };

        attr.read_only = true;
        attr.hidden = entry.is_hidden;
        attr.mode = entry.mode;
        attr.uid = entry.uid;
        attr.gid = entry.gid;
        attr.modified = entry.modified;
        return Ok(attr);
    }

    if index.is_dir(trimmed) {
        return Ok(FileAttributes::new_dir());
    }

    Err(FsResolverError::NotFound)
}

fn checked_iso_offset(lba: u32) -> FsResolverResult<u64> {
    (lba as u64)
        .checked_mul(ISO_SECTOR_SIZE as u64)
        .ok_or(FsResolverError::Invalid("ISO LBA offset overflow"))
}

fn checked_region_len(
    offset: u64,
    len: u64,
    limit: u64,
    msg: &'static str,
) -> FsResolverResult<usize> {
    let end = offset
        .checked_add(len)
        .ok_or(FsResolverError::Invalid(msg))?;
    if end > limit {
        return Err(FsResolverError::Invalid(msg));
    }
    usize::try_from(len).map_err(|_| FsResolverError::Invalid(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checked_region_len_rejects_overflow() {
        assert!(checked_region_len(10, u64::MAX, 100, "overflow").is_err());
    }
}
