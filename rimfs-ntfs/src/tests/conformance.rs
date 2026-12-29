// SPDX-License-Identifier: MIT

//! Generic FsFilesystem contract conformance suite for NTFS.

use crate::filesystem::Ntfs;
use crate::formatter::NtfsFormatter;
use crate::meta::NtfsMeta;
use crate::vfs::NtfsFsDriver;
use rimfs_core::testing::{
    FsCapabilities, test_fs_contract_compliance, test_vfs_mut_contract_compliance,
};
use rimio::MemRimIO;

#[test]
fn test_ntfs_core_conformance() {
    let meta = NtfsMeta::new(5 * 1024 * 1024, Some("NTFS_CONF")).expect("NtfsMeta creation failed");
    let mut disk = vec![0u8; 5 * 1024 * 1024];
    let mut io = MemRimIO::new(&mut disk);

    let caps = FsCapabilities {
        formatted_root_entries: None,
        boundary_size: Some(meta.bytes_per_cluster as usize),
        supports_symlinks: false,
        supports_nested_dirs: true,
        case_sensitive: false,
        max_file_size: u64::MAX,
    };

    test_fs_contract_compliance::<Ntfs, _, _>(&mut io, &meta, caps);
}

#[test]
fn test_ntfs_vfs_mut_conformance() {
    let meta = NtfsMeta::new(16 * 1024 * 1024, Some("NTFS_RW")).unwrap();
    let mut disk = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut disk);
        NtfsFormatter::new(&mut io, &meta).format(false).unwrap();
    }
    test_vfs_mut_contract_compliance(&NtfsFsDriver::new(), &disk);
}
