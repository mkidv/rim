// SPDX-License-Identifier: MIT

use super::*;
use crate::ExtFormatter;
use crate::core::formatter::FsFormatter;
use crate::core::resolver::attr::FileAttributes;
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
