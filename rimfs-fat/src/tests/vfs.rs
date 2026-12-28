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

    // 3. open_mut returns Unsupported in Jalon 1A
    {
        let mut buf_mut = buf.clone();
        let res = registry.open_mut(Box::new(MemRimIO::new(&mut buf_mut)), None);
        assert!(matches!(res, Err(FsVfsError::Unsupported(_))));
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
