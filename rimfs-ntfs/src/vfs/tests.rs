// SPDX-License-Identifier: MIT

use super::*;
use crate::NtfsFormatter;
use crate::core::resolver::attr::FileAttributes;
use rimio::{MemRimIO, SliceRimIO};

#[test]
fn ntfs_vfs_mut_full_crud_and_checker_verified() {
    let meta = NtfsMeta::new(16 * 1024 * 1024, Some("NTFSVFS")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        NtfsFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    {
        let mut vfs = NtfsVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
        let caps = vfs.capabilities();
        assert!(caps.can_write && caps.can_delete && caps.can_rename && caps.can_replace);

        // Create dirs & both resident and non-resident files
        vfs.create_dir("/docs", &FileAttributes::new_dir()).unwrap();
        vfs.create_dir("/extra", &FileAttributes::new_dir())
            .unwrap();

        let mut small = SliceRimIO::new(b"hello ntfs resident");
        vfs.write_file(
            "/readme.txt",
            &mut small,
            19,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let large_payload = vec![0xABu8; 8192];
        let mut large = SliceRimIO::new(&large_payload);
        vfs.write_file(
            "/docs/large.bin",
            &mut large,
            large_payload.len() as u64,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let mut note = SliceRimIO::new(b"ntfs note");
        vfs.write_file(
            "/extra/note.txt",
            &mut note,
            9,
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

        // Safe replace (resident -> non-resident)
        let updated_payload = vec![0xCDu8; 6000];
        let mut updated = SliceRimIO::new(&updated_payload);
        vfs.write_file(
            "/readme.txt",
            &mut updated,
            updated_payload.len() as u64,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();
        assert_eq!(vfs.read_file("/readme.txt").unwrap(), updated_payload);

        // Case-only rename in same directory
        vfs.rename("/readme.txt", "/README.TXT").unwrap();
        assert_eq!(vfs.read_file("/README.TXT").unwrap(), updated_payload);

        // Cross-dir file rename
        vfs.rename("/extra/note.txt", "/docs/moved.txt").unwrap();
        assert_eq!(vfs.read_file("/docs/moved.txt").unwrap(), b"ntfs note");
        assert!(matches!(
            vfs.stat("/extra/note.txt"),
            Err(FsVfsError::NotFound)
        ));

        // Cross-dir directory rename
        vfs.create_dir("/extra/sub", &FileAttributes::new_dir())
            .unwrap();
        vfs.rename("/extra/sub", "/docs/sub_moved").unwrap();
        assert!(vfs.stat("/docs/sub_moved").unwrap().is_dir());

        // Non-empty directory remove must fail
        assert!(matches!(
            vfs.remove("/docs"),
            Err(FsVfsError::DirectoryNotEmpty)
        ));

        // Remove empty dir & files
        vfs.remove("/extra").unwrap();
        assert!(matches!(vfs.stat("/extra"), Err(FsVfsError::NotFound)));
        vfs.remove("/docs/moved.txt").unwrap();
        vfs.remove("/docs/sub_moved").unwrap();
        assert!(matches!(
            vfs.stat("/docs/moved.txt"),
            Err(FsVfsError::NotFound)
        ));

        // Protect system files
        assert!(matches!(
            vfs.remove("/$MFT"),
            Err(FsVfsError::InvalidPath(_))
        ));

        // Batch mode
        vfs.begin_batch().unwrap();
        let mut batched = SliceRimIO::new(b"batched ntfs");
        vfs.write_file(
            "/docs/batch.txt",
            &mut batched,
            12,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        vfs.commit_batch().unwrap();
        assert_eq!(vfs.read_file("/docs/batch.txt").unwrap(), b"batched ntfs");
    }

    // Strictly read-only NtfsChecker verification
    let driver = NtfsFsDriver::new();
    let rep = driver.check(&mut SliceRimIO::new(&buf), None).unwrap();
    assert!(!rep.has_error(), "NTFS check failed: {rep:?}");
}
