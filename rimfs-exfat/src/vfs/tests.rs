// SPDX-License-Identifier: MIT

use super::*;
use crate::ExFatFormatter;
use crate::core::formatter::FsFormatter;
use crate::core::resolver::FsNode;
use crate::core::vfs::MutationState;
use rimio::{MemRimIO, SliceRimIO};

#[test]
fn exfat_vfs_mut_batch_interactive_and_single_pass_listing() {
    let meta = ExFatMeta::new(16 * 1024 * 1024, Some("EXVFS")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        ExFatFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    // Batch import_node
    let mut tree = FsNode::Container {
        children: vec![
            FsNode::new_file("readme.txt", b"hello exfat".to_vec()),
            FsNode::Dir {
                name: "docs".to_string(),
                children: vec![FsNode::new_file("spec.md", vec![0x42u8; 4096])],
                attr: FileAttributes::new_dir(),
            },
        ],
        attr: FileAttributes::new_dir(),
    };
    {
        let mut vfs = ExFatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
        let counts = vfs.import_node(&mut tree, "/").unwrap();
        assert_eq!(counts.files, 2);
        assert_eq!(vfs.mutation_state(), MutationState::Ready);

        // Interactive create_dir & write_file
        vfs.create_dir("/extra", &FileAttributes::new_dir())
            .unwrap();
        let mut data = SliceRimIO::new(b"interactive");
        vfs.write_file(
            "/extra/note.txt",
            &mut data,
            11,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

        // Native single-pass read_dir_entries
        let entries = vfs.read_dir_entries("/").unwrap();
        assert_eq!(entries.len(), 3);
        let readme = entries.iter().find(|e| e.name == "readme.txt").unwrap();
        assert_eq!(readme.stat.size, Some(11));
        assert_eq!(vfs.read_file("/extra/note.txt").unwrap(), b"interactive");

        // Safe overwrite/replace
        let mut replacement = SliceRimIO::new(b"updated exfat content");
        vfs.write_file(
            "/readme.txt",
            &mut replacement,
            21,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();
        assert_eq!(
            vfs.read_file("/readme.txt").unwrap(),
            b"updated exfat content"
        );

        // Case-only rename in same directory
        vfs.rename("/readme.txt", "/README.TXT").unwrap();
        let root_names = vfs.read_dir("/").unwrap();
        assert!(root_names.iter().any(|n| n == "README.TXT"));

        // Cross-directory rename (file & directory)
        vfs.rename("/extra/note.txt", "/docs/moved.txt").unwrap();
        assert_eq!(vfs.read_file("/docs/moved.txt").unwrap(), b"interactive");
        assert!(matches!(
            vfs.stat("/extra/note.txt"),
            Err(FsVfsError::NotFound)
        ));

        // Non-empty directory remove must fail with NotEmpty
        assert!(matches!(
            vfs.remove("/docs"),
            Err(FsVfsError::DirectoryNotEmpty)
        ));

        // Remove empty directory and file
        vfs.remove("/extra").unwrap();
        assert!(matches!(vfs.stat("/extra"), Err(FsVfsError::NotFound)));
        vfs.remove("/docs/moved.txt").unwrap();
        assert!(matches!(
            vfs.stat("/docs/moved.txt"),
            Err(FsVfsError::NotFound)
        ));
    }

    // Strictly read-only integrity check after all mutations (bitmap + FAT + dir checksums)
    let driver = ExFatFsDriver::new();
    let rep = driver.check(&mut SliceRimIO::new(&buf), None).unwrap();
    assert!(!rep.has_error(), "exFAT check failed: {rep:?}");
}

#[test]
fn exfat_file_beyond_4gib_stat_dir_and_streaming_read() {
    use crate::upcase::UpcaseFlavor;
    use rimio::prelude::{OverlayRimIO, RimIOResult, RimWrite};

    const FIVE_GIB: u64 = 5 * (1u64 << 30);
    const FOUR_GIB: u64 = 1u64 << 32;
    const FILE_SIZE: u64 = FOUR_GIB + 64 * 1024;
    const SENTINEL_OFFSET: u64 = FOUR_GIB + 4096;
    const SENTINEL: &[u8] = b"EXFAT>4G";

    struct ZeroDisk(u64);

    impl RimRead for ZeroDisk {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
            let end = offset
                .checked_add(buf.len() as u64)
                .ok_or(RimIOError::OutOfBounds)?;
            if end > self.0 {
                return Err(RimIOError::OutOfBounds);
            }
            buf.fill(0);
            Ok(())
        }

        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(self.0)
        }
    }

    // Format a 5 GiB exFAT volume backed by a sparse 4 KiB page overlay (uses < 1 MiB RAM).
    let meta = ExFatMeta::new(FIVE_GIB, Some("BIGEXFAT")).unwrap();
    let mut io = OverlayRimIO::new(ZeroDisk(FIVE_GIB), FIVE_GIB);
    ExFatFormatter::new(&mut io, &meta).format(false).unwrap();

    // Append a contiguous >4 GiB file entry ("big.bin") into the root directory cluster.
    let root_offset = meta.cluster_heap_offset_bytes
        + (meta.root_cluster as u64 - 2) * meta.bytes_per_cluster as u64;
    let mut root_buf = vec![0u8; meta.bytes_per_cluster as usize];
    io.read_at(root_offset, &mut root_buf).unwrap();
    let free_slot = root_buf
        .chunks_exact(32)
        .position(|slot| slot[0] == 0x00)
        .expect("root directory must have free slots")
        * 32;

    let file_cluster = meta.root_cluster + 1;
    let upcase = UpcaseHandle::from_flavor(&UpcaseFlavor::Full);
    let entry = ExFatEntries::file_contiguous(
        "big.bin",
        file_cluster,
        FILE_SIZE,
        &FileAttributes::new_file(),
        &upcase,
    )
    .unwrap();
    let mut raw_entry = Vec::new();
    entry.to_raw_buffer(&mut raw_entry);
    io.write_at(root_offset + free_slot as u64, &raw_entry)
        .unwrap();

    // Stamp a sentinel past the 4 GiB offset inside the file's contiguous cluster run.
    let file_data_offset =
        meta.cluster_heap_offset_bytes + (file_cluster as u64 - 2) * meta.bytes_per_cluster as u64;
    io.write_at(file_data_offset + SENTINEL_OFFSET, SENTINEL)
        .unwrap();

    // Verify stat(), read_dir_entries(), and streaming open_file() all preserve full u64 >4 GiB sizes.
    let mut vfs = ExFatVfs::open(&mut io).unwrap();

    let st = vfs.stat("/big.bin").unwrap();
    assert_eq!(st.size, Some(FILE_SIZE));

    let entries = vfs.read_dir_entries("/").unwrap();
    let big = entries
        .iter()
        .find(|e| e.name == "big.bin")
        .expect("big.bin must appear in root listing");
    assert_eq!(big.stat.size, Some(FILE_SIZE));

    let mut stream = vfs.open_file("/big.bin").unwrap();
    assert_eq!(stream.total_size().unwrap(), FILE_SIZE);

    let mut got = [0u8; 8];
    stream.read_at(SENTINEL_OFFSET, &mut got).unwrap();
    assert_eq!(&got, SENTINEL);

    // Reading at EOF boundary and rejecting past-EOF must also work cleanly in u64.
    stream.read_at(FILE_SIZE - 8, &mut got).unwrap();
    assert_eq!(got, [0u8; 8]);
    assert!(matches!(
        stream.read_at(FILE_SIZE, &mut [0u8; 1]),
        Err(RimIOError::OutOfBounds)
    ));
}
