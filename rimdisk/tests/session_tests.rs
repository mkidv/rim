// SPDX-License-Identifier: MIT

use rimdisk::{
    DiskError, DiskSession, SessionMode, copy_between_sessions, copy_from_host, copy_to_host,
};
use rimfs::core::formatter::FsFormatter;
use rimfs::core::resolver::attr::FileAttributes;
use rimfs::core::vfs::{CopyOptions, OverwritePolicy};
use rimfs::ext::{ExtFormatter, ExtMeta};
use rimfs::fat::{FatFormatter, FatMeta};
use rimio::prelude::{MemRimIO, VecRimIO};

fn make_fat32_bytes(size: usize, label: &str) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    {
        let mut io = MemRimIO::new(&mut buf);
        let meta = FatMeta::new_fat32(size as u64, Some(label)).unwrap();
        FatFormatter::new(&mut io, &meta).format(false).unwrap();
    }
    buf
}

fn make_ext4_bytes(size: usize, label: &str) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    {
        let mut io = MemRimIO::new(&mut buf);
        let meta = ExtMeta::new(size as u64, Some(label)).unwrap();
        ExtFormatter::new(&mut io, &meta).format(false).unwrap();
    }
    buf
}

#[test]
fn disk_session_in_memory_rw_crud_and_check() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "DISK_RW");
    let mut session = DiskSession::from_vec(bytes, SessionMode::ReadWrite, None).unwrap();

    assert!(session.is_writable());
    assert!(!session.is_partitioned());
    assert_eq!(session.partition_count(), 1);

    let parts = session.summarize_partitions().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].fs_identifier, "FAT32");

    session
        .create_dir(None, "/docs", &FileAttributes::new_dir())
        .unwrap();
    session
        .write_file_bytes(
            None,
            "/docs/hello.txt",
            b"hello rimdisk",
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

    assert_eq!(
        session.read_file(None, "/docs/hello.txt").unwrap(),
        b"hello rimdisk"
    );

    let entries = session.read_dir_entries(None, "/docs").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "hello.txt");
    assert_eq!(entries[0].stat.size, Some(13));

    session
        .rename(None, "/docs/hello.txt", "/docs/renamed.txt")
        .unwrap();
    assert_eq!(
        session.read_file(None, "/docs/renamed.txt").unwrap(),
        b"hello rimdisk"
    );

    session.remove(None, "/docs/renamed.txt").unwrap();
    assert!(session.read_dir(None, "/docs").unwrap().is_empty());

    let report = session.check_partition(None).unwrap();
    assert!(!report.has_error(), "unexpected check errors: {report:?}");
}

#[test]
fn disk_session_sandbox_persists_and_discards_without_modifying_base() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "SANDBOX");
    let mut session =
        DiskSession::from_read(Box::new(VecRimIO::new(bytes)), SessionMode::Sandbox, None).unwrap();

    assert!(session.is_writable());
    assert_eq!(session.sandbox_dirty_pages(), 0);

    session
        .write_file_bytes(
            None,
            "/ephemeral.txt",
            b"only in ram",
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

    assert!(session.sandbox_dirty_pages() > 0);
    assert!(session.sandbox_dirty_bytes() >= 4096);
    assert_eq!(
        session.read_file(None, "/ephemeral.txt").unwrap(),
        b"only in ram"
    );

    let report = session.check_partition(None).unwrap();
    assert!(!report.has_error(), "sandbox check failed: {report:?}");

    session.discard_sandbox().unwrap();
    assert_eq!(session.sandbox_dirty_pages(), 0);
    assert!(matches!(
        session.stat(None, "/ephemeral.txt"),
        Err(DiskError::Vfs(_))
    ));
}

#[test]
fn disk_session_readonly_rejects_mutations() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "RO_VOL");
    let mut session =
        DiskSession::from_read(Box::new(VecRimIO::new(bytes)), SessionMode::ReadOnly, None)
            .unwrap();

    assert!(!session.is_writable());
    let err = session
        .create_dir(None, "/nope", &FileAttributes::new_dir())
        .unwrap_err();
    assert!(matches!(err, DiskError::ReadOnly));
}

#[test]
fn copy_between_sessions_ext4_to_fat32_sandbox() {
    let ext_bytes = make_ext4_bytes(4 * 1024 * 1024, "SRC_EXT");
    let mut src_session = DiskSession::from_vec(ext_bytes, SessionMode::ReadWrite, None).unwrap();
    src_session
        .create_dir(None, "/app", &FileAttributes::new_dir())
        .unwrap();
    src_session
        .write_file_bytes(
            None,
            "/app/config.toml",
            b"mode = \"fast\"\n",
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

    let fat_bytes = make_fat32_bytes(33 * 1024 * 1024, "DST_FAT");
    let mut dst_session = DiskSession::from_read(
        Box::new(VecRimIO::new(fat_bytes)),
        SessionMode::Sandbox,
        None,
    )
    .unwrap();

    let opts = CopyOptions {
        overwrite_policy: OverwritePolicy::Error,
        ..CopyOptions::default()
    };
    let report = copy_between_sessions(
        &mut src_session,
        None,
        "/app",
        &mut dst_session,
        None,
        "/",
        &opts,
        None,
    )
    .unwrap();

    assert_eq!(report.files_copied, 1);
    assert_eq!(report.directories_created, 1);
    assert_eq!(
        dst_session.read_file(None, "/app/config.toml").unwrap(),
        b"mode = \"fast\"\n"
    );
}

#[test]
fn host_file_session_open_and_host_transfers() {
    let tmp = tempfile::tempdir().unwrap();
    let img_path = tmp.path().join("disk.img");
    let host_src = tmp.path().join("src");
    let host_dst = tmp.path().join("dst");
    std::fs::create_dir_all(&host_src).unwrap();
    std::fs::create_dir_all(&host_dst).unwrap();
    std::fs::write(host_src.join("notes.txt"), b"from host").unwrap();

    let fat_bytes = make_fat32_bytes(33 * 1024 * 1024, "HOST_TX");
    std::fs::write(&img_path, fat_bytes).unwrap();

    let mut session = DiskSession::open(&img_path, SessionMode::ReadWrite).unwrap();
    let opts = CopyOptions::default();

    let tx_in = copy_from_host(&host_src, "/*", &mut session, None, "/in", &opts, None).unwrap();
    assert_eq!(tx_in.files_copied, 1);
    assert_eq!(
        session.read_file(None, "/in/notes.txt").unwrap(),
        b"from host"
    );

    // Dry-run export must not write to host_dst
    let tx_dry =
        copy_to_host(&mut session, None, "/in", &host_dst, "/", true, &opts, None).unwrap();
    assert_eq!(tx_dry.files_copied, 1);
    assert!(!host_dst.join("in").exists());

    // Real export writes to host_dst
    let tx_out = copy_to_host(
        &mut session,
        None,
        "/in",
        &host_dst,
        "/",
        false,
        &opts,
        None,
    )
    .unwrap();
    assert_eq!(tx_out.files_copied, 1);
    assert_eq!(
        std::fs::read(host_dst.join("in/notes.txt")).unwrap(),
        b"from host"
    );
}

#[test]
fn disk_session_from_vec_into_vec_and_sandbox_export() {
    // 1. RW mode: into_vec() returns the modified backing buffer directly
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "EXPORT");
    let mut rw_session = DiskSession::from_vec(bytes, SessionMode::ReadWrite, None).unwrap();
    rw_session
        .write_file_bytes(
            None,
            "/persisted.txt",
            b"saved in vec",
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
    let exported = rw_session.into_container_bytes().unwrap();

    let mut reopened = DiskSession::from_vec(exported, SessionMode::ReadOnly, None).unwrap();
    assert_eq!(
        reopened.read_file(None, "/persisted.txt").unwrap(),
        b"saved in vec"
    );

    // 2. Sandbox mode: into_container_bytes() rejects dirty overlay, while export_logical_bytes()
    // and streaming export_logical_to() materialize dirty overlay pages into a logical RAW image.
    let base = make_fat32_bytes(33 * 1024 * 1024, "SBX_EXP");
    let mut sbx = DiskSession::from_vec(base, SessionMode::Sandbox, None).unwrap();
    sbx.write_file_bytes(
        None,
        "/sandboxed.txt",
        b"from overlay",
        &FileAttributes::new_file(),
        false,
    )
    .unwrap();
    let materialized = sbx.export_logical_bytes().unwrap();

    let mut streamed = vec![0u8; materialized.len()];
    let written = sbx
        .export_logical_to(&mut MemRimIO::new(&mut streamed))
        .unwrap();
    assert_eq!(written as usize, materialized.len());
    assert_eq!(streamed, materialized);

    assert!(sbx.into_container_bytes().is_err());

    let mut verify = DiskSession::from_vec(materialized, SessionMode::ReadOnly, None).unwrap();
    assert_eq!(
        verify.read_file(None, "/sandboxed.txt").unwrap(),
        b"from overlay"
    );
}

#[test]
fn disk_session_sandbox_respects_memory_limit() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "LIMIT");
    let mut session = DiskSession::from_vec(bytes, SessionMode::Sandbox, None)
        .unwrap()
        .with_sandbox_limit(Some(8192)); // 2 pages max

    let big_payload = vec![0xABu8; 64 * 1024];
    let err = session
        .write_file_bytes(
            None,
            "/too_big.bin",
            &big_payload,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap_err();
    assert!(matches!(err, DiskError::Vfs(_)));
    assert!(session.sandbox_dirty_bytes() <= 8192);
    // File was not created and volume remains clean
    assert!(matches!(
        session.stat(None, "/too_big.bin"),
        Err(DiskError::Vfs(_))
    ));
    assert!(!session.check_partition(None).unwrap().has_error());

    // Discarding sandbox clears pages cleanly
    session.discard_sandbox().unwrap();
    assert!(!session.is_poisoned());
    assert_eq!(session.sandbox_dirty_pages(), 0);
}

#[test]
fn disk_session_auto_detects_4096_byte_gpt_sector_size() {
    use rimpart::{gpt, guids, mbr};

    const SECTOR_SIZE: u64 = 4096;
    const TOTAL_SECTORS: u64 = 1024; // 4 MiB disk with 4Kn sectors
    let mut buf = vec![0u8; (SECTOR_SIZE * TOTAL_SECTORS) as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        mbr::write_mbr_protective(&mut io, TOTAL_SECTORS).unwrap();
        let part = gpt::GptEntry::new(
            guids::GPT_PARTITION_TYPE_LINUX,
            [0x11; 16],
            256,
            768,
            0,
            "DATA_4K",
        );
        gpt::write_gpt_from_entries_with_sector(
            &mut io,
            &[part],
            SECTOR_SIZE,
            TOTAL_SECTORS,
            [0x42; 16],
        )
        .unwrap();
    }

    let session = DiskSession::from_vec(buf, SessionMode::ReadOnly, None).unwrap();
    assert!(session.is_partitioned());
    assert_eq!(session.sector_size(), 4096);
    assert_eq!(session.partition_count(), 1);
    assert_eq!(session.raw_partitions()[0].name, "DATA_4K");
    assert_eq!(
        session.resolve_partition_bounds(Some(1)).unwrap().0,
        256 * 4096
    );
}

#[test]
fn disk_session_open_vfs_handles_reuse_session_and_propagate_mutations() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "MOUNT");
    let mut session = DiskSession::from_vec(bytes, SessionMode::Sandbox, None).unwrap();

    // Persistent mutable handle performs multiple operations without re-opening container/VFS
    {
        let mut vfs = session.open_vfs_mut(None).unwrap();
        vfs.create_dir("/multi", &FileAttributes::new_dir())
            .unwrap();
        let mut r1 = rimio::SliceRimIO::new(b"first");
        vfs.write_file(
            "/multi/a.txt",
            &mut r1,
            5,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let mut r2 = rimio::SliceRimIO::new(b"second");
        vfs.write_file(
            "/multi/b.txt",
            &mut r2,
            6,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        vfs.sync().unwrap();
    }

    // Persistent read handle queries all entries in one mounted session
    {
        let mut vfs = session.open_vfs_read(None).unwrap();
        let entries = vfs.read_dir_entries("/multi").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(vfs.read_file("/multi/a.txt").unwrap(), b"first");
        assert_eq!(vfs.read_file("/multi/b.txt").unwrap(), b"second");
    }
}

#[test]
fn nested_disk_session_opens_image_directly_from_vfs_open_file() {
    // 1. Build a small inner FAT12 image containing a file.
    let inner_meta = FatMeta::new_fat12(1440 * 1024, Some("INNER")).unwrap();
    let mut inner_bytes = vec![0u8; 1440 * 1024];
    {
        let mut io = MemRimIO::new(&mut inner_bytes);
        FatFormatter::new(&mut io, &inner_meta)
            .format(false)
            .unwrap();
    }
    let mut inner_builder =
        DiskSession::from_vec(inner_bytes, SessionMode::ReadWrite, None).unwrap();
    inner_builder
        .write_file_bytes(
            None,
            "/secret.txt",
            b"inside nested disk image!",
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
    let inner_img = inner_builder.into_container_bytes().unwrap();

    // 2. Embed the inner .img inside an outer FAT32 disk session.
    let outer_bytes = make_fat32_bytes(33 * 1024 * 1024, "OUTER");
    let mut outer = DiskSession::from_vec(outer_bytes, SessionMode::ReadWrite, None).unwrap();
    outer
        .create_dir(None, "/images", &FileAttributes::new_dir())
        .unwrap();
    outer
        .write_file_bytes(
            None,
            "/images/inner.img",
            &inner_img,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

    // 3. Open the inner image recursively directly from the borrowed `vfs.open_file()` stream.
    let mut outer_vfs = outer.open_vfs_read(None).unwrap();
    let nested_stream = outer_vfs.open_file("/images/inner.img").unwrap();
    let mut nested_session =
        DiskSession::from_read(nested_stream, SessionMode::ReadOnly, None).unwrap();

    assert_eq!(
        nested_session.read_file(None, "/secret.txt").unwrap(),
        b"inside nested disk image!"
    );
}

#[test]
fn dropping_mounted_vfs_mut_with_dirty_active_batch_poisons_session() {
    let bytes = make_fat32_bytes(33 * 1024 * 1024, "BATCHDRP");
    let mut session = DiskSession::from_vec(bytes, SessionMode::ReadWrite, None).unwrap();

    {
        let mut vfs = session.open_vfs_mut(None).unwrap();
        vfs.begin_batch().unwrap();
        let mut r = rimio::SliceRimIO::new(b"partial batch payload");
        vfs.write_file(
            "/uncommitted.txt",
            &mut r,
            21,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        // Dropped without commit_batch() or abort_batch()!
    }

    assert!(
        session.is_poisoned(),
        "dropping MountedVfsMut with a dirty active batch must fail closed and poison the session"
    );
    assert!(matches!(
        session.open_vfs_read(None),
        Err(DiskError::Poisoned)
    ));
    assert!(matches!(
        session.into_container_bytes(),
        Err(DiskError::Poisoned)
    ));

    // Same fail-closed guarantee through with_vfs_mut(): returning Ok with an active dirty batch
    // must propagate DiskError::Poisoned instead of returning Ok.
    let bytes2 = make_fat32_bytes(33 * 1024 * 1024, "BATCHCL");
    let mut session2 = DiskSession::from_vec(bytes2, SessionMode::ReadWrite, None).unwrap();
    let res = session2.with_vfs_mut(None, |vfs| {
        vfs.begin_batch()?;
        let mut r = rimio::SliceRimIO::new(b"uncommitted");
        vfs.write_file(
            "/abandoned.txt",
            &mut r,
            11,
            &FileAttributes::new_file(),
            false,
        )?;
        Ok(())
    });
    assert!(matches!(res, Err(DiskError::Poisoned)));
    assert!(session2.is_poisoned());
}

fn make_mbr_fat12_disk(
    sector_size: u64,
    part_start_lba: u32,
    part_sectors: u32,
    label: &str,
) -> Vec<u8> {
    let total_sectors = (part_start_lba + part_sectors + 64) as usize;
    let mut disk = vec![0u8; total_sectors * sector_size as usize];
    {
        let mut io = MemRimIO::new(&mut disk);
        let mut table = rimpart::mbr::Mbr::new_empty();
        table.entries[0] =
            rimpart::mbr::MbrEntry::new(0x80, [0; 3], 0x01, [0; 3], part_start_lba, part_sectors);
        rimpart::mbr::write_mbr(&mut io, &table).unwrap();

        let part_offset = part_start_lba as u64 * sector_size;
        let part_len = part_sectors as u64 * sector_size;
        let meta = FatMeta::new_fat12(part_len, Some(label)).unwrap();
        let mut bounded = rimio::BoundedRimIO::new(&mut io, part_offset, part_len);
        FatFormatter::new(&mut bounded, &meta)
            .format(false)
            .unwrap();
    }
    disk
}

#[test]
fn disk_session_with_explicit_4kn_sector_size_disambiguates_legacy_mbr() {
    // 1 MiB at 4Kn (would be 128 KiB if misread as 512 B)
    let disk = make_mbr_fat12_disk(4096, 256, 360, "MBR4K");

    let opts = rimdisk::SessionOptions::new(SessionMode::ReadOnly).with_sector_size(4096);
    let mut session = DiskSession::from_vec_with_options(disk, opts).unwrap();
    assert_eq!(session.sector_size(), 4096);
    assert_eq!(
        session.resolve_partition_bounds(Some(1)).unwrap().0,
        256 * 4096
    );
    let summary = session.summarize_partitions().unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].fs_identifier, "FAT12");
}

#[test]
fn disk_session_detects_corrupted_gpt_and_valid_legacy_mbr() {
    // 1. Protective MBR + corrupted GPT header must fail instead of silently falling back to raw.
    let mut bad_gpt = vec![0u8; 512 * 2048];
    {
        let mut io = MemRimIO::new(&mut bad_gpt);
        rimpart::mbr::write_mbr_protective(&mut io, 2048).unwrap();
    }
    let err = DiskSession::from_vec(bad_gpt, SessionMode::ReadOnly, None)
        .err()
        .expect("corrupted GPT must not be silently treated as a raw volume");
    assert!(matches!(err, DiskError::Partition(_)));

    // 2. Valid Legacy MBR with a FAT12 partition is detected and readable.
    let mbr_disk = make_mbr_fat12_disk(512, 2048, 2880, "MBRFAT");
    let mut session = DiskSession::from_vec(mbr_disk, SessionMode::ReadOnly, None).unwrap();
    assert!(session.is_partitioned());
    let summary = session.summarize_partitions().unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].fs_identifier, "FAT12");
}

#[test]
fn disk_session_preserves_raw_volume_sector_size_and_validates_geometry() {
    // Raw (unpartitioned) FAT32 volume opened with explicit 4096-byte sector geometry must retain it.
    let raw_fat = make_fat32_bytes(33 * 1024 * 1024, "RAW4K");
    let opts = rimdisk::SessionOptions::new(SessionMode::ReadOnly).with_sector_size(4096);
    let mut session = DiskSession::from_vec_with_options(raw_fat, opts).unwrap();
    assert!(!session.is_partitioned());
    assert_eq!(session.sector_size(), 4096);

    // Invalid sector sizes (0, < 512, non-power-of-two) must be rejected instead of panicking.
    for bad in [0u64, 256, 513, 1000] {
        assert!(matches!(
            session.rescan_with_sector_size(bad),
            Err(DiskError::Partition(_))
        ));
        let err = DiskSession::from_vec_with_options(
            vec![0u8; 4096],
            rimdisk::SessionOptions::new(SessionMode::ReadOnly).with_sector_size(bad),
        )
        .err()
        .expect("invalid sector size must fail");
        assert!(matches!(err, DiskError::Partition(_)));
    }
    // Existing geometry remains intact after rejected rescan.
    assert_eq!(session.sector_size(), 4096);

    // Empty image export via rimio::copy_range path must succeed with 0 bytes.
    let mut empty = DiskSession::from_vec(Vec::new(), SessionMode::ReadOnly, None).unwrap();
    assert_eq!(empty.export_logical_bytes().unwrap().len(), 0);
}

#[test]
fn streaming_export_and_bounded_read_beyond_4gib_without_huge_allocation() {
    use rimio::prelude::{
        BorrowedOverlayRimIO, BoundedRimRead, DEFAULT_SPARSE_PAGE_SIZE, RimIOError, RimIOResult,
        RimRead, RimWrite,
    };
    use std::collections::BTreeMap;

    const FOUR_GIB: u64 = 1u64 << 32;
    // Total = 4 GiB + 128 KiB so that after two 64 KiB chunks, `total - offset == 4 GiB` exactly
    // (the exact boundary that would truncate to 0 on 32-bit targets if cast to usize first).
    const TOTAL_LEN: u64 = FOUR_GIB + 128 * 1024;
    const SENTINEL_OFFSET: u64 = FOUR_GIB + 4096;
    const SENTINEL_BYTES: &[u8] = b"BEYOND4G";

    /// Zero-allocation synthetic `RimRead` backing a >4 GiB virtual disk.
    struct SyntheticHugeRead {
        len: u64,
    }

    impl RimRead for SyntheticHugeRead {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
            let end = offset
                .checked_add(buf.len() as u64)
                .ok_or(RimIOError::OutOfBounds)?;
            if end > self.len {
                return Err(RimIOError::OutOfBounds);
            }
            buf.fill(0);
            // Stamp a deterministic sentinel just past the 4 GiB boundary.
            let s_start = SENTINEL_OFFSET;
            let s_end = s_start + SENTINEL_BYTES.len() as u64;
            let ov_start = offset.max(s_start);
            let ov_end = end.min(s_end);
            if ov_start < ov_end {
                let dst_i = (ov_start - offset) as usize;
                let src_i = (ov_start - s_start) as usize;
                let n = (ov_end - ov_start) as usize;
                buf[dst_i..dst_i + n].copy_from_slice(&SENTINEL_BYTES[src_i..src_i + n]);
            }
            Ok(())
        }

        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(self.len)
        }
    }

    /// Zero-allocation streaming sink that verifies strict contiguity and captures bytes at `SENTINEL_OFFSET`.
    struct VerifyingSink {
        expected_offset: u64,
        captured: [u8; 8],
        captured_mask: u8,
        flushed: bool,
    }

    impl VerifyingSink {
        fn new() -> Self {
            Self {
                expected_offset: 0,
                captured: [0u8; 8],
                captured_mask: 0,
                flushed: false,
            }
        }
    }

    impl RimWrite for VerifyingSink {
        fn write_at(&mut self, offset: u64, buf: &[u8]) -> RimIOResult {
            assert!(
                !buf.is_empty(),
                "zero-length write stalls streaming progress"
            );
            assert_eq!(offset, self.expected_offset, "non-contiguous stream write");
            let end = offset + buf.len() as u64;
            let s_start = SENTINEL_OFFSET;
            let s_end = s_start + SENTINEL_BYTES.len() as u64;
            let ov_start = offset.max(s_start);
            let ov_end = end.min(s_end);
            if ov_start < ov_end {
                let src_i = (ov_start - offset) as usize;
                let dst_i = (ov_start - s_start) as usize;
                let n = (ov_end - ov_start) as usize;
                self.captured[dst_i..dst_i + n].copy_from_slice(&buf[src_i..src_i + n]);
                for bit in dst_i..dst_i + n {
                    self.captured_mask |= 1u8 << bit;
                }
            }
            self.expected_offset = end;
            Ok(())
        }

        fn flush(&mut self) -> RimIOResult {
            self.flushed = true;
            Ok(())
        }
    }

    // 1. Stream the full >4 GiB virtual disk through DiskSession::export_logical_to().
    let mut session = DiskSession::from_read(
        Box::new(SyntheticHugeRead { len: TOTAL_LEN }),
        SessionMode::ReadOnly,
        None,
    )
    .unwrap();
    assert_eq!(session.logical_len(), TOTAL_LEN);

    let mut sink = VerifyingSink::new();
    let written = session.export_logical_to(&mut sink).unwrap();
    assert_eq!(written, TOTAL_LEN);
    assert_eq!(sink.expected_offset, TOTAL_LEN);
    assert!(sink.flushed);
    assert_eq!(sink.captured_mask, 0xFF);
    assert_eq!(&sink.captured, SENTINEL_BYTES);

    // 2. Verify BoundedRimRead + BorrowedOverlayRimIO + rimio::copy_range across the 4 GiB boundary.
    let mut base = SyntheticHugeRead { len: TOTAL_LEN };
    let mut pages: BTreeMap<u64, Box<[u8]>> = BTreeMap::new();
    let mut overlay = BorrowedOverlayRimIO::<_, DEFAULT_SPARSE_PAGE_SIZE>::new_borrowed(
        &mut base, TOTAL_LEN, &mut pages,
    );
    overlay.write_at(SENTINEL_OFFSET, b"PATCH4G!").unwrap();

    let window_start = FOUR_GIB - 4096;
    let window_len = 16 * 1024u64;
    let mut bounded = BoundedRimRead::new(&mut overlay, window_start, window_len);
    let mut window_out = vec![0u8; window_len as usize];
    let mut dst = MemRimIO::new(&mut window_out);
    let mut scratch = [0u8; 4096];
    rimio::copy_range(&mut bounded, &mut dst, 0, 0, window_len, &mut scratch).unwrap();
    assert_eq!(&window_out[8192..8200], b"PATCH4G!");
}

#[test]
fn disk_session_edit_archive_to_rebuilds_zip_tar_and_iso_and_passes_external_tools() {
    use rimfs::core::injector::FsTreeInjector;
    use rimfs::core::resolver::FsNode;
    use rimio::prelude::SliceRimIO;

    let sample_tree = || {
        FsNode::new_container(vec![
            FsNode::new_file("keep.txt", b"unchanged content ".repeat(64)),
            FsNode::new_file("old.txt", b"old version".to_vec()),
            FsNode::new_file("drop.txt", b"remove me".to_vec()),
        ])
    };

    // Build initial ZIP, TAR, and ISO archives
    let zip_src = {
        let mut buf = vec![0u8; 256 * 1024];
        let meta = rimfs::zip::ZipMeta::new(buf.len() as u64, None).unwrap();
        let mut io = MemRimIO::new(&mut buf);
        rimfs::zip::ZipFormatter::new(&mut io, &meta)
            .format(false)
            .unwrap();
        let mut inj = rimfs::zip::ZipInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut sample_tree()).unwrap();
        inj.flush().unwrap();
        buf
    };
    let tar_src = {
        let mut buf = vec![0u8; 128 * 1024];
        let meta = rimfs::tar::TarMeta::new(buf.len() as u64, None).unwrap();
        let mut io = MemRimIO::new(&mut buf);
        let mut inj = rimfs::tar::TarInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut sample_tree()).unwrap();
        inj.flush().unwrap();
        buf
    };
    let iso_src = {
        let mut buf = vec![0u8; 512 * 1024];
        let meta = rimfs::iso::IsoMeta {
            volume_id: "RIM_DISK_ISO".to_string(),
            total_size: buf.len() as u64,
            ..rimfs::iso::IsoMeta::default()
        };
        let mut io = MemRimIO::new(&mut buf);
        let mut inj = rimfs::iso::IsoInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut sample_tree()).unwrap();
        inj.flush().unwrap();
        buf
    };

    let tmp = tempfile::tempdir().unwrap();
    for (ext, src_bytes, dst_cap) in [
        ("zip", zip_src, 256 * 1024usize),
        ("tar", tar_src, 128 * 1024usize),
        ("iso", iso_src, 512 * 1024usize),
    ] {
        let mut session =
            DiskSession::from_vec(src_bytes.clone(), SessionMode::ReadOnly, Some(ext.into()))
                .unwrap();

        let mut out = vec![0u8; dst_cap];
        let written = {
            let mut dst_io = MemRimIO::new(&mut out);
            session
                .edit_archive_to(None, &mut dst_io, |vfs| {
                    vfs.create_dir("/added", &FileAttributes::new_dir())?;
                    let mut new_data = SliceRimIO::new(b"added via rimdisk");
                    vfs.write_file(
                        "/added/note.txt",
                        &mut new_data,
                        17,
                        &FileAttributes::new_file(),
                        false,
                    )?;
                    let mut repl = SliceRimIO::new(b"updated content");
                    vfs.write_file("/old.txt", &mut repl, 15, &FileAttributes::new_file(), true)?;
                    vfs.remove("/drop.txt")?;
                    vfs.rename("/keep.txt", "/kept.txt")?;
                    Ok(())
                })
                .unwrap()
        };
        out.truncate(written as usize);

        // Source session remains completely unmodified
        assert_eq!(session.read_file(None, "/old.txt").unwrap(), b"old version");

        // Reopen rebuilt archive and verify integrity + contents
        let mut rebuilt =
            DiskSession::from_vec(out.clone(), SessionMode::ReadOnly, Some(ext.into())).unwrap();
        let rep = rebuilt.check_partition(None).unwrap();
        assert!(!rep.has_error(), "{ext}: checker failed: {rep:?}");
        assert_eq!(
            rebuilt.read_file(None, "/added/note.txt").unwrap(),
            b"added via rimdisk"
        );
        assert_eq!(
            rebuilt.read_file(None, "/old.txt").unwrap(),
            b"updated content"
        );
        assert_eq!(
            rebuilt.read_file(None, "/kept.txt").unwrap(),
            b"unchanged content ".repeat(64)
        );
        assert!(rebuilt.stat(None, "/drop.txt").is_err());

        // External tool validation when available on host (7z tests ZIP/TAR/ISO; tar tests TAR)
        let out_path = tmp.path().join(format!("rebuilt.{ext}"));
        std::fs::write(&out_path, &out).unwrap();
        if let Ok(status) = std::process::Command::new("7z")
            .arg("t")
            .arg(&out_path)
            .output()
        {
            assert!(
                status.status.success(),
                "7z t failed for rebuilt.{ext}: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
        if ext == "tar"
            && let Ok(output) = std::process::Command::new("tar")
                .arg("-tf")
                .arg(&out_path)
                .output()
        {
            assert!(
                output.status.success(),
                "tar -tf failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let listing = String::from_utf8_lossy(&output.stdout);
            assert!(listing.contains("added/note.txt"), "tar listing: {listing}");
            assert!(listing.contains("kept.txt"), "tar listing: {listing}");
            assert!(!listing.contains("drop.txt"), "tar listing: {listing}");
        }
    }
}

#[test]
fn edit_archive_file_uses_exclusive_temp_and_preserves_existing_rim_tmp() {
    use rimfs::core::injector::FsTreeInjector;
    use rimfs::core::resolver::FsNode;
    use rimio::SliceRimIO;

    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("sample.zip");
    let legacy_tmp = tmp.path().join("sample.zip.rim.tmp");
    std::fs::write(&legacy_tmp, b"sentinel-unrelated-file").unwrap();

    // Create a minimal valid ZIP archive on disk
    let mut zip_buf = vec![0u8; 64 * 1024];
    {
        let meta = rimfs::zip::ZipMeta::new(zip_buf.len() as u64, None).unwrap();
        let mut io = MemRimIO::new(&mut zip_buf);
        let mut inj = rimfs::zip::ZipInjector::new(&mut io, &meta).unwrap();
        let mut tree = FsNode::Container {
            children: vec![FsNode::new_file("hello.txt", b"v1".to_vec())],
            attr: FileAttributes::new_dir(),
        };
        inj.inject_tree(&mut tree).unwrap();
        inj.flush().unwrap();
    }
    std::fs::write(&zip_path, &zip_buf).unwrap();

    let mut session = DiskSession::open(&zip_path, SessionMode::ReadWrite).unwrap();
    session
        .edit_archive_file(|vfs| {
            let mut data = SliceRimIO::new(b"v2-updated");
            vfs.write_file(
                "/hello.txt",
                &mut data,
                10,
                &FileAttributes::new_file(),
                true,
            )?;
            Ok(())
        })
        .unwrap();

    // Existing `.rim.tmp` sibling must remain completely untouched
    assert_eq!(
        std::fs::read(&legacy_tmp).unwrap(),
        b"sentinel-unrelated-file"
    );
    // Archive itself must contain the updated payload
    let got = session.read_file(None, "/hello.txt").unwrap();
    assert_eq!(got, b"v2-updated");
}
