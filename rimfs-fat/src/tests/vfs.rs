// SPDX-License-Identifier: MIT

//! Jalon 1A pilot tests for `FatVfs<IO>`, `FatFsDriver`, `FsRegistry`, and read-only `FatChecker`.

use alloc::{boxed::Box, format, string::ToString, vec, vec::Vec};
use core::cell::Cell;

use rimfs_core::resolver::{FileAttributes, FsNode, FsTreeResolver};
use rimfs_core::vfs::{FsDriver, FsRegistry, FsVfs, FsVfsError, ProbeMatch};
use rimio::{BoundedRimIO, MemRimIO, RimIOResult, RimRead, SliceRimIO};

use crate::{
    FatFormatter, FatFsDriver, FatInjector, FatMeta, FatResolver, FatVfs, FsFormatter,
    FsTreeInjector,
};

/// Wrapper around any `RimRead` that counts every `read_at` invocation.
struct CountingRimRead<R> {
    inner: R,
    reads: Cell<usize>,
}

impl<R> CountingRimRead<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            reads: Cell::new(0),
        }
    }

    fn read_count(&self) -> usize {
        self.reads.get()
    }

    fn reset(&self) {
        self.reads.set(0);
    }
}

impl<R: RimRead> RimRead for CountingRimRead<R> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        self.reads.set(self.reads.get() + 1);
        self.inner.read_at(offset, buf)
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        self.inner.total_size()
    }
}

fn build_test_fat_image(meta: &FatMeta, extra_many_files: usize) -> Vec<u8> {
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    let mut io = MemRimIO::new(&mut buf);

    let mut formatter = FatFormatter::new(&mut io, meta);
    formatter.format(false).unwrap();

    let mut children = vec![
        FsNode::new_file("EMPTY.TXT", Vec::new()),
        FsNode::new_file(
            "long_filename_with_spaces_and_unicode.txt",
            b"Hello from FAT VFS pilot!".to_vec(),
        ),
        FsNode::Dir {
            name: "EFI".to_string(),
            children: vec![FsNode::Dir {
                name: "BOOT".to_string(),
                children: vec![FsNode::new_file("BOOTX64.EFI", vec![0xABu8; 8192])],
                attr: FileAttributes::new_dir(),
            }],
            attr: FileAttributes::new_dir(),
        },
    ];

    if extra_many_files > 0 {
        let mut many = Vec::with_capacity(extra_many_files);
        for i in 0..extra_many_files {
            many.push(FsNode::new_file(
                format!("file_{i:03}.dat"),
                vec![(i & 0xFF) as u8; 128],
            ));
        }
        children.push(FsNode::Dir {
            name: "MANY".to_string(),
            children: many,
            attr: FileAttributes::new_dir(),
        });
    }

    let mut root = FsNode::Container {
        children,
        attr: FileAttributes::new_dir(),
    };

    let mut injector = FatInjector::new(&mut io, meta).unwrap();
    injector.inject_tree(&mut root).unwrap();
    buf
}

#[test]
fn fat_vfs_parity_with_resolver_on_readonly_and_borrowed_backends() {
    let cases = [
        (
            "FAT32",
            FatMeta::new_fat32(33 * 1024 * 1024, Some("ESP")).unwrap(),
        ),
        (
            "FAT16",
            FatMeta::new_fat16(32 * 1024 * 1024, Some("F16")).unwrap(),
        ),
        (
            "FAT12",
            FatMeta::new_fat12(1440 * 1024, Some("F12")).unwrap(),
        ),
        (
            "RimFAT",
            FatMeta::new_rimfat(33 * 1024 * 1024, Some("RIM")).unwrap(),
        ),
    ];

    for (expected_id, meta) in cases {
        let mut buf = build_test_fat_image(&meta, 0);

        // 1. Strictly read-only SliceRimIO<'a> (no RimWrite, non-'static)
        {
            let slice_io = SliceRimIO::new(&buf);
            let mut vfs = FatVfs::open(slice_io).unwrap();
            assert_eq!(vfs.identifier(), expected_id);
            assert!(vfs.capabilities().can_read);
            assert!(!vfs.capabilities().can_write);
            assert!(!vfs.capabilities().case_sensitive);

            // Compare against legacy FatResolver
            let mut ref_io = SliceRimIO::new(&buf);
            let mut resolver = FatResolver::new(&mut ref_io, &meta);

            assert_eq!(vfs.read_dir("/").unwrap(), resolver.read_dir("/").unwrap());
            assert_eq!(
                vfs.read_dir("/EFI/BOOT").unwrap(),
                resolver.read_dir("/EFI/BOOT").unwrap()
            );

            // Stat distinguishes empty file Some(0) from dir None
            let empty = vfs.stat("/EMPTY.TXT").unwrap();
            assert_eq!(empty.size, Some(0));
            assert!(empty.is_file());
            assert_eq!(empty.attr, resolver.read_attributes("/EMPTY.TXT").unwrap());

            let dir = vfs.stat("/EFI").unwrap();
            assert_eq!(dir.size, None);
            assert!(dir.is_dir());

            let lfn_path = "/long_filename_with_spaces_and_unicode.txt";
            let lfn = vfs.stat(lfn_path).unwrap();
            assert_eq!(lfn.size, Some(25));
            assert_eq!(
                vfs.read_file(lfn_path).unwrap(),
                b"Hello from FAT VFS pilot!"
            );
            assert_eq!(
                vfs.read_file("/EFI/BOOT/BOOTX64.EFI").unwrap(),
                resolver.read_file("/EFI/BOOT/BOOTX64.EFI").unwrap()
            );

            // Semantic errors
            assert_eq!(vfs.stat("/MISSING"), Err(FsVfsError::NotFound));
            assert!(!vfs.try_exists("/MISSING").unwrap());
            assert!(vfs.try_exists("/EFI").unwrap());
            assert_eq!(vfs.read_dir("/EMPTY.TXT"), Err(FsVfsError::NotADirectory));
            assert_eq!(vfs.open_file("/EFI").err(), Some(FsVfsError::IsADirectory));
        }

        // 2. Borrowed MemRimIO<'a> and BoundedRimIO<'a> (non-'static)
        {
            let mem_io = MemRimIO::new(&mut buf);
            let mut vfs = FatVfs::open(mem_io).unwrap();
            assert_eq!(vfs.read_file("/EMPTY.TXT").unwrap(), b"");
        }
        {
            let len = buf.len() as u64;
            let mut mem_io = MemRimIO::new(&mut buf);
            let bounded = BoundedRimIO::new(&mut mem_io, 0, len);
            let mut vfs = FatVfs::open(bounded).unwrap();
            assert_eq!(vfs.stat("/EFI/BOOT/BOOTX64.EFI").unwrap().size, Some(8192));
        }
    }
}

#[test]
fn fat_vfs_read_dir_entries_single_pass_avoids_n_plus_1() {
    let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("MANY")).unwrap();
    let buf = build_test_fat_image(&meta, 50);

    // Measure single-pass read_dir_entries
    let mut vfs = FatVfs::open(CountingRimRead::new(SliceRimIO::new(&buf))).unwrap();
    vfs.io().reset();
    let entries = vfs.read_dir_entries("/MANY").unwrap();
    let single_pass_reads = vfs.io().read_count();
    assert_eq!(entries.len(), 50);
    for e in &entries {
        assert_eq!(e.stat.size, Some(128));
        assert!(e.stat.is_file());
    }

    // Measure naive N+1 (read_dir + stat per entry)
    vfs.io().reset();
    let names = vfs.read_dir("/MANY").unwrap();
    for name in &names {
        let _ = vfs.stat(&format!("/MANY/{name}")).unwrap();
    }
    let naive_reads = vfs.io().read_count();

    assert!(
        single_pass_reads * 5 < naive_reads,
        "Expected single-pass read_dir_entries ({single_pass_reads} reads) to avoid N+1 ({naive_reads} reads)"
    );
}

#[test]
fn fat_fs_driver_registry_open_read_and_readonly_check() {
    let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("REG")).unwrap();
    let buf = build_test_fat_image(&meta, 0);

    let mut registry = FsRegistry::new();
    registry.register(FatFsDriver::new());

    // 1. Open read-only via registry with borrowed SliceRimIO<'a> (non-'static)
    {
        let mut vfs = registry
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "FAT32");
        assert_eq!(vfs.stat("/EFI/BOOT/BOOTX64.EFI").unwrap().size, Some(8192));
    }

    // 2. Strictly read-only integrity check (no RimWrite!)
    {
        let mut slice_io = SliceRimIO::new(&buf);
        let report = registry.check(&mut slice_io, None).unwrap();
        assert!(
            !report.has_error(),
            "Expected clean read-only FAT check, got: {report:?}"
        );
    }

    // 3. open_mut opens a writable FAT VFS via registry
    {
        let mut buf_mut = buf.clone();
        let mut vfs_mut = registry
            .open_mut(Box::new(MemRimIO::new(&mut buf_mut)), None)
            .unwrap();
        assert!(vfs_mut.capabilities().can_write);
        assert!(vfs_mut.capabilities().can_replace);
        assert!(vfs_mut.capabilities().can_delete);
        assert!(vfs_mut.capabilities().can_rename);
        assert!(vfs_mut.capabilities().can_batch);
        let mut data = SliceRimIO::new(b"registry write");
        vfs_mut
            .write_file(
                "/EFI/BOOT/NEW.TXT",
                &mut data,
                14,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
        assert_eq!(
            vfs_mut.read_file("/EFI/BOOT/NEW.TXT").unwrap(),
            b"registry write"
        );
    }
}

/// Fault-injecting `RimRead` source that fails on `read_at`.
struct FailingSource {
    size: u64,
}

impl RimRead for FailingSource {
    fn read_at(&mut self, _offset: u64, _buf: &mut [u8]) -> RimIOResult {
        Err(rimio::RimIOError::Other("injected source read failure"))
    }
    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.size)
    }
}

/// Fault-injecting `RimIO` wrapper that fails writes after `fail_after_writes` calls.
struct FailingWriteIO<IO> {
    inner: IO,
    writes: usize,
    fail_after_writes: usize,
}

impl<IO> FailingWriteIO<IO> {
    fn new(inner: IO, fail_after_writes: usize) -> Self {
        Self {
            inner,
            writes: 0,
            fail_after_writes,
        }
    }
}

impl<IO: RimRead> RimRead for FailingWriteIO<IO> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        self.inner.read_at(offset, buf)
    }
    fn total_size(&mut self) -> RimIOResult<u64> {
        self.inner.total_size()
    }
}

impl<IO: rimio::RimWrite> rimio::RimWrite for FailingWriteIO<IO> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        if self.writes >= self.fail_after_writes {
            return Err(rimio::RimIOError::Other("injected disk write failure"));
        }
        self.writes += 1;
        self.inner.write_at(offset, data)
    }
    fn flush(&mut self) -> RimIOResult {
        self.inner.flush()
    }
}

impl<IO: rimio::RimIO> rimio::RimIO for FailingWriteIO<IO> {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.inner.set_offset(offset)
    }
    fn partition_offset(&self) -> u64 {
        self.inner.partition_offset()
    }
}

fn assert_fat_check_clean(buf: &[u8]) {
    let mut reg = FsRegistry::new();
    reg.register(FatFsDriver::new());
    let mut io = SliceRimIO::new(buf);
    let rep = reg.check(&mut io, None).unwrap();
    assert!(
        !rep.has_error(),
        "FAT checker reported errors after mutation: {rep:?}"
    );
}

#[test]
fn fat_vfs_mut_crud_replace_remove_rename_and_checker_integrity() {
    use rimfs_core::vfs::{FsVfsMut, MutationState};

    let cases = [
        FatMeta::new_fat32(33 * 1024 * 1024, Some("MUT32")).unwrap(),
        FatMeta::new_fat16(32 * 1024 * 1024, Some("MUT16")).unwrap(),
        FatMeta::new_fat12(1440 * 1024, Some("MUT12")).unwrap(),
        FatMeta::new_rimfat(33 * 1024 * 1024, Some("MUTRIM")).unwrap(),
    ];

    for meta in cases {
        let mut buf = build_test_fat_image(&meta, 0);

        {
            let mut vfs = FatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
            assert_eq!(vfs.mutation_state(), MutationState::Ready);

            // 1. Create dir & write file
            vfs.create_dir("/CONFIG", &FileAttributes::new_dir())
                .unwrap();
            let mut cfg = SliceRimIO::new(b"timeout=5\n");
            vfs.write_file(
                "/CONFIG/limine.conf",
                &mut cfg,
                10,
                &FileAttributes::new_file(),
                false,
            )
            .unwrap();
            assert_eq!(
                vfs.read_file("/CONFIG/limine.conf").unwrap(),
                b"timeout=5\n"
            );

            // Duplicate without overwrite -> AlreadyExists (session stays Ready)
            let mut dup = SliceRimIO::new(b"dup");
            assert_eq!(
                vfs.write_file(
                    "/CONFIG/limine.conf",
                    &mut dup,
                    3,
                    &FileAttributes::new_file(),
                    false
                ),
                Err(FsVfsError::AlreadyExists)
            );
            assert_eq!(vfs.mutation_state(), MutationState::Ready);

            // 2. Replace small -> larger (multi-cluster) -> smaller
            let big_data = vec![0x5Au8; 12_345];
            let mut big_src = SliceRimIO::new(&big_data);
            vfs.write_file(
                "/CONFIG/limine.conf",
                &mut big_src,
                big_data.len() as u64,
                &FileAttributes::new_file(),
                true,
            )
            .unwrap();
            assert_eq!(vfs.read_file("/CONFIG/limine.conf").unwrap(), big_data);

            let mut small_src = SliceRimIO::new(b"tiny");
            vfs.write_file(
                "/CONFIG/limine.conf",
                &mut small_src,
                4,
                &FileAttributes::new_file(),
                true,
            )
            .unwrap();
            assert_eq!(vfs.read_file("/CONFIG/limine.conf").unwrap(), b"tiny");

            // 3. Rename: case-only + same-dir + cross-dir file + cross-dir folder
            vfs.rename("/CONFIG/limine.conf", "/CONFIG/LIMINE.CONF")
                .unwrap();
            assert_eq!(vfs.read_file("/CONFIG/LIMINE.CONF").unwrap(), b"tiny");

            vfs.rename("/CONFIG/LIMINE.CONF", "/CONFIG/boot_config_long_name.cfg")
                .unwrap();
            assert!(!vfs.try_exists("/CONFIG/LIMINE.CONF").unwrap());
            assert_eq!(
                vfs.read_file("/CONFIG/boot_config_long_name.cfg").unwrap(),
                b"tiny"
            );

            // Cross-dir file move
            vfs.rename("/CONFIG/boot_config_long_name.cfg", "/EFI/boot.cfg")
                .unwrap();
            assert_eq!(vfs.read_file("/EFI/boot.cfg").unwrap(), b"tiny");

            // Cross-dir folder move (updates `..`)
            vfs.create_dir("/ARCHIVE", &FileAttributes::new_dir())
                .unwrap();
            vfs.rename("/CONFIG", "/ARCHIVE/OLD_CONFIG").unwrap();
            assert!(!vfs.try_exists("/CONFIG").unwrap());
            assert!(vfs.is_dir("/ARCHIVE/OLD_CONFIG"));

            // Descendant move rejected cleanly
            assert!(matches!(
                vfs.rename("/ARCHIVE", "/ARCHIVE/SUB"),
                Err(FsVfsError::InvalidPath(_))
            ));
            assert_eq!(vfs.mutation_state(), MutationState::Ready);

            // 4. Remove: non-empty dir fails, empty dir & file succeed, root rejected
            assert_eq!(vfs.remove("/ARCHIVE"), Err(FsVfsError::DirectoryNotEmpty));
            assert!(matches!(vfs.remove("/"), Err(FsVfsError::InvalidPath(_))));
            vfs.remove("/ARCHIVE/OLD_CONFIG").unwrap();
            vfs.remove("/ARCHIVE").unwrap();
            vfs.remove("/EFI/boot.cfg").unwrap();
            assert!(!vfs.try_exists("/ARCHIVE").unwrap());
            assert!(!vfs.try_exists("/EFI/boot.cfg").unwrap());
            assert_eq!(vfs.mutation_state(), MutationState::Ready);
        }

        // Full read-only integrity check after all mutations
        assert_fat_check_clean(&buf);
    }
}

#[test]
fn fat_vfs_mut_batch_import_and_overlay_sandbox() {
    use rimfs_core::vfs::{FsVfsMut, MutationState};
    use rimio::prelude::OverlayRimIO;

    let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("BATCH")).unwrap();
    let mut base_buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut base_buf);
        FatFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    // Build a source FAT image to import from
    let src_buf = build_test_fat_image(&meta, 30);

    // 1. Batch import_tree on real buffer
    {
        let mut src_vfs = FatVfs::open(SliceRimIO::new(&src_buf)).unwrap();
        let mut dst_vfs = FatVfs::open_mut(MemRimIO::new(&mut base_buf)).unwrap();

        let counts = dst_vfs.import_tree(&mut src_vfs, "/*", "/").unwrap();
        assert_eq!(counts.files, 33);
        assert_eq!(dst_vfs.mutation_state(), MutationState::Ready);
        assert_eq!(
            dst_vfs.read_file("/EFI/BOOT/BOOTX64.EFI").unwrap(),
            vec![0xABu8; 8192]
        );
        assert_eq!(dst_vfs.read_dir_entries("/MANY").unwrap().len(), 30);
    }
    assert_fat_check_clean(&base_buf);

    // 2. OverlayRimIO sandbox leaves base_buf untouched
    let snapshot = base_buf.clone();
    {
        let len = base_buf.len() as u64;
        let mut base_io = MemRimIO::new(&mut base_buf);
        let overlay = OverlayRimIO::new(&mut base_io, len);
        let mut vfs = FatVfs::open_mut(overlay).unwrap();
        vfs.create_dir("/SANDBOX", &FileAttributes::new_dir())
            .unwrap();
        let mut data = SliceRimIO::new(b"ephemeral");
        vfs.write_file(
            "/SANDBOX/test.txt",
            &mut data,
            9,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        assert_eq!(vfs.read_file("/SANDBOX/test.txt").unwrap(), b"ephemeral");
    }
    assert_eq!(base_buf, snapshot);
}

#[test]
fn fat_vfs_mut_fault_injection_and_poison_lifecycle() {
    use rimfs_core::vfs::{AbortOutcome, FsVfsMut, MutationState};

    let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("FAULT")).unwrap();
    let base_buf = build_test_fat_image(&meta, 0);

    // 1. Source read failure during replace preserves old file & cleans up new clusters
    {
        let mut buf = base_buf.clone();
        {
            let mut vfs = FatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
            let mut bad_src = FailingSource { size: 4096 };
            let err = vfs.write_file(
                "/EFI/BOOT/BOOTX64.EFI",
                &mut bad_src,
                4096,
                &FileAttributes::new_file(),
                true,
            );
            assert!(matches!(err, Err(FsVfsError::IO(_))));
            // Old file is completely intact and session remained clean
            assert_eq!(vfs.mutation_state(), MutationState::Ready);
            assert_eq!(
                vfs.read_file("/EFI/BOOT/BOOTX64.EFI").unwrap(),
                vec![0xABu8; 8192]
            );
        }
        assert_fat_check_clean(&buf);
    }

    // 2. OutOfSpace precondition on tiny FAT12 preserves old file and session
    {
        let tiny_meta = FatMeta::new_fat12(64 * 1024, Some("TINY")).unwrap();
        let mut tiny_buf = build_test_fat_image(&tiny_meta, 0);
        let mut vfs = FatVfs::open_mut(MemRimIO::new(&mut tiny_buf)).unwrap();
        let huge = vec![0u8; 256 * 1024];
        let mut huge_src = SliceRimIO::new(&huge);
        assert_eq!(
            vfs.write_file(
                "/EMPTY.TXT",
                &mut huge_src,
                huge.len() as u64,
                &FileAttributes::new_file(),
                true
            ),
            Err(FsVfsError::OutOfSpace)
        );
        assert_eq!(vfs.mutation_state(), MutationState::Ready);
        assert_eq!(vfs.read_file("/EMPTY.TXT").unwrap(), b"");
    }

    // 3. Disk write failure mid-mutation poisons the session permanently
    {
        let mut buf = base_buf.clone();
        // Allow 1 write (allocation FAT update), fail on the next write (dir cluster write)
        let failing_io = FailingWriteIO::new(MemRimIO::new(&mut buf), 1);
        let mut vfs = FatVfs::open_mut(failing_io).unwrap();
        let res = vfs.create_dir("/BROKEN", &FileAttributes::new_dir());
        assert!(matches!(res, Err(FsVfsError::IO(_))));
        assert!(vfs.is_poisoned());
        assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
        // Subsequent operations must refuse with Poisoned
        assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
        assert_eq!(vfs.sync(), Err(FsVfsError::Poisoned));
    }

    // 4. Batch abort: clean when no writes happened, poisoned after partial writes
    {
        let mut buf = base_buf.clone();
        let mut vfs = FatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();

        vfs.begin_batch().unwrap();
        assert_eq!(vfs.mutation_state(), MutationState::BatchActive);
        // Reads during batch are rejected cleanly
        assert!(matches!(vfs.stat("/"), Err(FsVfsError::InvalidState(_))));
        assert_eq!(vfs.abort_batch().unwrap(), AbortOutcome::Clean);
        assert_eq!(vfs.mutation_state(), MutationState::Ready);

        // Now dirty the batch and abort -> Poisoned
        vfs.begin_batch().unwrap();
        vfs.create_dir("/PARTIAL", &FileAttributes::new_dir())
            .unwrap();
        assert_eq!(vfs.abort_batch().unwrap(), AbortOutcome::Poisoned);
        assert!(vfs.is_poisoned());
    }
}

#[test]
fn fat_fs_driver_probe_distinguishes_valid_unknown_and_corrupted() {
    let driver = FatFsDriver::new();

    // Tiny buffer -> NoMatch
    assert_eq!(
        driver
            .probe(&mut SliceRimIO::new(&[0u8; 64]), None)
            .unwrap(),
        ProbeMatch::NoMatch
    );

    // Zeroed 4 KiB -> NoMatch
    assert_eq!(
        driver
            .probe(&mut SliceRimIO::new(&[0u8; 4096]), None)
            .unwrap(),
        ProbeMatch::NoMatch
    );

    // NTFS VBR with 0xAA55 -> NoMatch
    let mut ntfs_vbr = [0u8; 512];
    ntfs_vbr[0] = 0xEB;
    ntfs_vbr[1] = 0x52;
    ntfs_vbr[2] = 0x90;
    ntfs_vbr[3..11].copy_from_slice(b"NTFS    ");
    ntfs_vbr[510] = 0x55;
    ntfs_vbr[511] = 0xAA;
    assert_eq!(
        driver.probe(&mut SliceRimIO::new(&ntfs_vbr), None).unwrap(),
        ProbeMatch::NoMatch
    );

    // Explicit FAT32 signature with invalid BPB (bytes_per_sector = 0) -> Corrupted
    let mut corrupt_fat = [0u8; 512];
    corrupt_fat[0] = 0xEB;
    corrupt_fat[1] = 0x58;
    corrupt_fat[2] = 0x90;
    corrupt_fat[82..90].copy_from_slice(b"FAT32   ");
    corrupt_fat[510] = 0x55;
    corrupt_fat[511] = 0xAA;
    assert!(matches!(
        driver
            .probe(&mut SliceRimIO::new(&corrupt_fat), None)
            .unwrap(),
        ProbeMatch::Corrupted(_)
    ));
}
