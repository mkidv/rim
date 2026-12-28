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
