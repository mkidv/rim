// SPDX-License-Identifier: MIT

//! Generic FsFilesystem contract conformance suite for EXT.

use crate::filesystem::Ext;
use crate::formatter::ExtFormatter;
use crate::meta::ExtMeta;
use crate::vfs::ExtFsDriver;
use rimfs_core::formatter::FsFormatter;
use rimfs_core::testing::{
    FsCapabilities, test_fs_contract_compliance, test_vfs_mut_contract_compliance,
};
use rimio::MemRimIO;

#[test]
fn test_ext4_conformance() {
    let meta = ExtMeta::new(32 * 1024 * 1024, Some("EXT4_CONF")).expect("ExtMeta creation failed");
    let mut disk = vec![0u8; 32 * 1024 * 1024];
    let mut io = MemRimIO::new(&mut disk);

    let caps = FsCapabilities {
        formatted_root_entries: None,
        boundary_size: Some(meta.block_size as usize),
        supports_symlinks: true,
        supports_nested_dirs: true,
        case_sensitive: true,
        max_file_size: u64::MAX,
    };

    test_fs_contract_compliance::<Ext, _, _>(&mut io, &meta, caps);
}

#[test]
fn test_ext4_and_ext2_vfs_mut_conformance() {
    for meta in [
        ExtMeta::new(16 * 1024 * 1024, Some("EXT4_RW")).unwrap(),
        ExtMeta::new_ext2(16 * 1024 * 1024, Some("EXT2_RW")).unwrap(),
    ] {
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            ExtFormatter::new(&mut io, &meta).format(false).unwrap();
        }
        test_vfs_mut_contract_compliance(&ExtFsDriver::new(), &disk);
    }
}
