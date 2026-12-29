// SPDX-License-Identifier: MIT

//! Generic FsFilesystem & FsVfsMut contract conformance suite for FAT.

use crate::filesystem::Fat;
use crate::formatter::FatFormatter;
use crate::meta::FatMeta;
use crate::vfs::FatFsDriver;
use rimfs_core::formatter::FsFormatter;
use rimfs_core::testing::{
    FsCapabilities, test_fs_contract_compliance, test_vfs_mut_contract_compliance,
};
use rimio::MemRimIO;

#[test]
fn test_fat32_conformance() {
    let meta =
        FatMeta::new_fat32(32 * 1024 * 1024, Some("FAT32_CONF")).expect("FatMeta FAT32 failed");
    let mut disk = vec![0u8; 32 * 1024 * 1024];
    let mut io = MemRimIO::new(&mut disk);

    let caps = FsCapabilities {
        formatted_root_entries: None,
        boundary_size: Some(meta.bytes_per_cluster as usize),
        supports_symlinks: false,
        supports_nested_dirs: true,
        case_sensitive: false,
        max_file_size: 4 * 1024 * 1024 * 1024 - 1,
    };

    test_fs_contract_compliance::<Fat, _, _>(&mut io, &meta, caps);
}

#[test]
fn test_fat16_conformance() {
    let meta =
        FatMeta::new_fat16(16 * 1024 * 1024, Some("FAT16_CONF")).expect("FatMeta FAT16 failed");
    let mut disk = vec![0u8; 16 * 1024 * 1024];
    let mut io = MemRimIO::new(&mut disk);

    let caps = FsCapabilities {
        formatted_root_entries: None,
        boundary_size: Some(meta.bytes_per_cluster as usize),
        supports_symlinks: false,
        supports_nested_dirs: true,
        case_sensitive: false,
        max_file_size: 2 * 1024 * 1024 * 1024 - 1,
    };

    test_fs_contract_compliance::<Fat, _, _>(&mut io, &meta, caps);
}

#[test]
fn test_fat_all_variants_vfs_mut_conformance() {
    for meta in [
        FatMeta::new_fat32(33 * 1024 * 1024, Some("FAT32_RW")).unwrap(),
        FatMeta::new_fat16(16 * 1024 * 1024, Some("FAT16_RW")).unwrap(),
        FatMeta::new_fat12(1440 * 1024, Some("FAT12_RW")).unwrap(),
        FatMeta::new_rimfat(33 * 1024 * 1024, Some("RIM_RW")).unwrap(),
    ] {
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            FatFormatter::new(&mut io, &meta).format(false).unwrap();
        }
        test_vfs_mut_contract_compliance(&FatFsDriver::new(), &disk);
    }
}
