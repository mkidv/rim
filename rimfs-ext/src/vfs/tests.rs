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

#[test]
fn ext4_file_beyond_4gib_stat_dir_and_streaming_read() {
    const FOUR_GIB: u64 = 1u64 << 32;
    const FILE_SIZE: u64 = FOUR_GIB + 64 * 1024;
    const HEADER: &[u8] = b"EXT4HEAD";

    let meta = ExtMeta::new(4 * 1024 * 1024, Some("BIGEXT4")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        ExtFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    let inode_num = {
        let mut vfs = ExtVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
        let mut data = SliceRimIO::new(HEADER);
        vfs.write_file(
            "/big.bin",
            &mut data,
            HEADER.len() as u64,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let (_, ino, _) = vfs.resolve_entry_info("/big.bin").unwrap();
        ino
    };

    // Patch i_size_lo (offset 4) and i_size_high (offset 108) to declare a sparse >4 GiB file.
    let inode_index = inode_num - 1;
    let group = inode_index / meta.inodes_per_group;
    let index_in_group = inode_index % meta.inodes_per_group;
    let gd = crate::utils::read_group_descriptor(&mut SliceRimIO::new(&buf), &meta, group).unwrap();
    let inode_table_block = gd.bg_inode_table_lo.get() as u64;
    let inode_off = ((inode_table_block * meta.block_size as u64)
        + (index_in_group as u64 * meta.inode_size as u64)) as usize;
    let lo = (FILE_SIZE & 0xFFFF_FFFF) as u32;
    let hi = (FILE_SIZE >> 32) as u32;
    buf[inode_off + 4..inode_off + 8].copy_from_slice(&lo.to_le_bytes());
    buf[inode_off + 108..inode_off + 112].copy_from_slice(&hi.to_le_bytes());

    let mut vfs = ExtVfs::open(SliceRimIO::new(&buf)).unwrap();
    assert_eq!(vfs.stat("/big.bin").unwrap().size, Some(FILE_SIZE));

    let entries = vfs.read_dir_entries("/").unwrap();
    let big = entries
        .iter()
        .find(|e| e.name == "big.bin")
        .expect("big.bin must appear in root listing");
    assert_eq!(big.stat.size, Some(FILE_SIZE));

    let mut stream = vfs.open_file("/big.bin").unwrap();
    assert_eq!(stream.total_size().unwrap(), FILE_SIZE);

    let mut head = [0u8; 8];
    stream.read_at(0, &mut head).unwrap();
    assert_eq!(&head, HEADER);

    let mut hole = [0xFFu8; 8];
    stream.read_at(FOUR_GIB + 4096, &mut hole).unwrap();
    assert_eq!(hole, [0u8; 8]);

    assert!(matches!(
        stream.read_at(FILE_SIZE, &mut [0u8; 1]),
        Err(RimIOError::OutOfBounds)
    ));
}
