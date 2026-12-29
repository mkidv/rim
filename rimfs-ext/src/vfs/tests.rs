// SPDX-License-Identifier: MIT

//! EXT-specific VFS tests (generic CRUD/batch/fault contract is in `tests/conformance.rs`).

use super::*;
use crate::ExtFormatter;
use crate::core::formatter::FsFormatter;
use crate::core::resolver::attr::FileAttributes;
use rimio::{MemRimIO, SliceRimIO};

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
