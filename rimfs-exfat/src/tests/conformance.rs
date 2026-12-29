// SPDX-License-Identifier: MIT

//! Generic FsFilesystem contract conformance suite for exFAT.

use crate::filesystem::ExFat;
use crate::formatter::ExFatFormatter;
use crate::meta::ExFatMeta;
use crate::vfs::ExFatFsDriver;
use rimfs_core::formatter::FsFormatter;
use rimfs_core::testing::{
    FsCapabilities, test_fs_contract_compliance, test_vfs_mut_contract_compliance,
};
use rimio::MemRimIO;

#[test]
fn test_exfat_conformance() {
    let meta =
        ExFatMeta::new(32 * 1024 * 1024, Some("EXFAT_CONF")).expect("ExFatMeta creation failed");
    let mut disk = vec![0u8; 32 * 1024 * 1024];
    let mut io = MemRimIO::new(&mut disk);

    let caps = FsCapabilities {
        formatted_root_entries: None,
        boundary_size: Some(meta.bytes_per_cluster as usize),
        supports_symlinks: false,
        supports_nested_dirs: true,
        case_sensitive: false,
        max_file_size: u64::MAX,
    };

    test_fs_contract_compliance::<ExFat, _, _>(&mut io, &meta, caps);
}

#[test]
fn test_exfat_vfs_mut_conformance() {
    let meta = ExFatMeta::new(16 * 1024 * 1024, Some("EXFAT_RW")).unwrap();
    let mut disk = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut disk);
        ExFatFormatter::new(&mut io, &meta).format(false).unwrap();
    }
    test_vfs_mut_contract_compliance(&ExFatFsDriver::new(), &disk);
}
