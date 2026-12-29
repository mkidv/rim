// SPDX-License-Identifier: MIT

//! exFAT-specific VFS tests (generic CRUD/batch/fault contract is in `tests/conformance.rs`).

use super::*;
use crate::ExFatFormatter;
use crate::core::formatter::FsFormatter;
use crate::upcase::UpcaseFlavor;
use rimio::prelude::{OverlayRimIO, RimIOResult, RimWrite};

#[test]
fn exfat_file_beyond_4gib_stat_dir_and_streaming_read() {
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
