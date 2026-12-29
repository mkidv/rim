// SPDX-License-Identifier: MIT

#![cfg(all(
    feature = "std",
    feature = "fat",
    feature = "exfat",
    feature = "ext",
    feature = "ntfs",
    feature = "tar",
    feature = "zip",
    feature = "iso"
))]

use rimfs::vfs::*;

use rimfs::core::resolver::{FileAttributes, FsNode};
use rimfs::{FsFormatter, FsTreeInjector};
use rimio::{MemRimIO, SliceRimIO};

fn sample_tree() -> FsNode<'static> {
    FsNode::Container {
        children: vec![FsNode::new_file("hello.txt", b"rim vfs registry".to_vec())],
        attr: FileAttributes::new_dir(),
    }
}

#[test]
fn default_registry_detects_all_seven_filesystems_without_hints() {
    let reg = default_registry();

    // 1. FAT32
    {
        let meta = rimfs::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("FAT")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::fat::FatFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::fat::FatInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "FAT32");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 2. ExFAT
    {
        let meta = rimfs::exfat::ExFatMeta::new(8 * 1024 * 1024, Some("EXF")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::exfat::ExFatFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::exfat::ExFatInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "ExFAT");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 3. EXT4
    {
        let meta = rimfs::ext::ExtMeta::new(4 * 1024 * 1024, Some("EXT")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::ext::ExtFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::ext::ExtInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "EXT4");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 4. NTFS
    {
        let meta = rimfs::ntfs::NtfsMeta::new(8 * 1024 * 1024, Some("NTFS")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::ntfs::NtfsFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::ntfs::NtfsInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "NTFS");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 5. ISO 9660
    {
        let meta = rimfs::iso::IsoMeta::new(2 * 1024 * 1024, Some("ISO")).unwrap();
        let mut buf = vec![0u8; 2 * 1024 * 1024];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::iso::IsoFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::iso::IsoInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "ISO9660");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 6. ZIP
    {
        let meta = rimfs::zip::ZipMeta::new(1024 * 1024, None).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::zip::ZipFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::zip::ZipInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "ZIP");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }

    // 7. TAR
    {
        let meta = rimfs::tar::TarMeta::new(1024 * 1024, None).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::tar::TarFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
            rimfs::tar::TarInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut sample_tree())
                .unwrap();
        }
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.identifier(), "TAR");
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        assert!(
            !reg.check(&mut SliceRimIO::new(&buf), None)
                .unwrap()
                .has_error()
        );
    }
}

#[test]
fn default_registry_never_false_positives_tar_on_unknown_or_zero_volumes() {
    let reg = default_registry();

    // All-zero 64 KiB buffer -> UnrecognizedFormat (not TAR!)
    let zeros = vec![0u8; 65536];
    assert_eq!(
        reg.probe(&mut SliceRimIO::new(&zeros), None).err(),
        Some(FsVfsError::UnrecognizedFormat)
    );

    // Random-ish non-FS bytes -> UnrecognizedFormat
    let garbage = vec![0xDEu8; 65536];
    assert_eq!(
        reg.probe(&mut SliceRimIO::new(&garbage), None).err(),
        Some(FsVfsError::UnrecognizedFormat)
    );

    // Empty all-zero buffer WITH explicit "tar" hint -> matches TAR
    let driver = reg
        .probe(&mut SliceRimIO::new(&zeros), Some("tar"))
        .unwrap();
    assert_eq!(driver.identifier(), "TAR");
}

#[test]
fn all_seven_engines_roundtrip_via_unified_vfs_mut_import_node() {
    let reg = default_registry();

    // FAT32 via open_mut
    {
        let meta = rimfs::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("F")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        rimfs::fat::FatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
            .format(false)
            .unwrap();
        let mut vfs = reg
            .open_mut(Box::new(MemRimIO::new(&mut buf)), None)
            .unwrap();
        vfs.import_node(&mut sample_tree(), "/").unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }

    // ExFAT via open_mut
    {
        let meta = rimfs::exfat::ExFatMeta::new(8 * 1024 * 1024, Some("E")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        rimfs::exfat::ExFatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
            .format(false)
            .unwrap();
        let mut vfs = reg
            .open_mut(Box::new(MemRimIO::new(&mut buf)), None)
            .unwrap();
        vfs.import_node(&mut sample_tree(), "/").unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }

    // EXT4 via open_mut
    {
        let meta = rimfs::ext::ExtMeta::new(4 * 1024 * 1024, Some("X")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        rimfs::ext::ExtFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
            .format(false)
            .unwrap();
        let mut vfs = reg
            .open_mut(Box::new(MemRimIO::new(&mut buf)), None)
            .unwrap();
        vfs.import_node(&mut sample_tree(), "/").unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }

    // NTFS via open_mut
    {
        let meta = rimfs::ntfs::NtfsMeta::new(8 * 1024 * 1024, Some("N")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        rimfs::ntfs::NtfsFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
            .format(false)
            .unwrap();
        let mut vfs = reg
            .open_mut(Box::new(MemRimIO::new(&mut buf)), None)
            .unwrap();
        vfs.import_node(&mut sample_tree(), "/").unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }

    // TAR / ZIP / ISO via new_mut (create-only batch mode)
    {
        let tar_meta = rimfs::tar::TarMeta::new(1024 * 1024, None).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        rimfs::tar::TarVfs::new_mut(MemRimIO::new(&mut buf), tar_meta)
            .import_node(&mut sample_tree(), "/")
            .unwrap();
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }
    {
        let zip_meta = rimfs::zip::ZipMeta::new(1024 * 1024, None).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        rimfs::zip::ZipVfs::new_mut(MemRimIO::new(&mut buf), zip_meta)
            .import_node(&mut sample_tree(), "/")
            .unwrap();
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }
    {
        let iso_meta = rimfs::iso::IsoMeta::new(2 * 1024 * 1024, Some("I")).unwrap();
        let mut buf = vec![0u8; 2 * 1024 * 1024];
        rimfs::iso::IsoVfs::new_mut(MemRimIO::new(&mut buf), iso_meta)
            .import_node(&mut sample_tree(), "/")
            .unwrap();
        let mut vfs = reg
            .open_read(Box::new(SliceRimIO::new(&buf)), None)
            .unwrap();
        assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
    }
}

#[test]
fn open_file_streams_without_buffering_whole_payload_across_engines() {
    use core::cell::Cell;
    use rimio::{RimIOError, RimIOResult, RimRead};

    struct CountingSliceRead<'a> {
        inner: SliceRimIO<'a>,
        bytes_read: &'a Cell<u64>,
    }
    impl RimRead for CountingSliceRead<'_> {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
            self.inner.read_at(offset, buf)?;
            self.bytes_read
                .set(self.bytes_read.get().saturating_add(buf.len() as u64));
            Ok(())
        }
        fn total_size(&mut self) -> RimIOResult<u64> {
            self.inner
                .total_size()
                .map_err(|_| RimIOError::Other("size"))
        }
    }

    const PAYLOAD_LEN: usize = 2 * 1024 * 1024;
    let payload = vec![0x5Au8; PAYLOAD_LEN];
    let big_tree = || FsNode::Container {
        children: vec![FsNode::new_file("big.bin", payload.clone())],
        attr: FileAttributes::new_dir(),
    };
    let reg = default_registry();

    let assert_streams = |label: &str, disk: &[u8]| {
        let counter = Cell::new(0u64);
        let reader_io = CountingSliceRead {
            inner: SliceRimIO::new(disk),
            bytes_read: &counter,
        };
        let mut vfs = reg.open_read(Box::new(reader_io), None).unwrap();
        counter.set(0);
        let mut file = vfs.open_file("/big.bin").unwrap();
        assert_eq!(file.total_size().unwrap(), PAYLOAD_LEN as u64);
        let mut head = [0u8; 16];
        file.read_at(0, &mut head).unwrap();
        assert_eq!(head, [0x5Au8; 16]);
        assert!(
            counter.get() < 512 * 1024,
            "{label} open_file buffered payload in RAM (read {} bytes for 16-byte slice of {} byte file)",
            counter.get(),
            PAYLOAD_LEN
        );
    };

    // EXT4
    {
        let meta = rimfs::ext::ExtMeta::new(16 * 1024 * 1024, Some("STREAM")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::ext::ExtFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
        }
        rimfs::ext::ExtVfs::open_mut(MemRimIO::new(&mut buf))
            .unwrap()
            .import_node(&mut big_tree(), "/")
            .unwrap();
        assert_streams("EXT4", &buf);
    }

    // NTFS
    {
        let meta = rimfs::ntfs::NtfsMeta::new(16 * 1024 * 1024, Some("STREAM")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            rimfs::ntfs::NtfsFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
        }
        rimfs::ntfs::NtfsVfs::open_mut(MemRimIO::new(&mut buf))
            .unwrap()
            .import_node(&mut big_tree(), "/")
            .unwrap();
        assert_streams("NTFS", &buf);
    }

    // TAR
    {
        let meta = rimfs::tar::TarMeta::new(3 * 1024 * 1024, None).unwrap();
        let mut buf = vec![0u8; 3 * 1024 * 1024];
        rimfs::tar::TarVfs::new_mut(MemRimIO::new(&mut buf), meta)
            .import_node(&mut big_tree(), "/")
            .unwrap();
        assert_streams("TAR", &buf);
    }

    // ISO9660
    {
        let meta = rimfs::iso::IsoMeta::new(4 * 1024 * 1024, Some("STREAM")).unwrap();
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        rimfs::iso::IsoVfs::new_mut(MemRimIO::new(&mut buf), meta)
            .import_node(&mut big_tree(), "/")
            .unwrap();
        assert_streams("ISO9660", &buf);
    }

    // ZIP (Store) â€” tight buffer like a real .zip file so EOCD sits at the end
    {
        let zip_cap = (PAYLOAD_LEN + 4096) as u64;
        let meta = rimfs::zip::ZipMeta::new(zip_cap, None).unwrap();
        let mut buf = vec![0u8; zip_cap as usize];
        rimfs::zip::ZipVfs::new_mut(MemRimIO::new(&mut buf), meta)
            .import_node(&mut big_tree(), "/")
            .unwrap();
        assert_streams("ZIP-Store", &buf);
    }
}

#[test]
fn fat_batch_mode_rejects_unsafe_in_place_overwrite() {
    let meta = rimfs::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("FBATCH")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        rimfs::fat::FatFormatter::new(&mut io, &meta)
            .format(false)
            .unwrap();
    }
    let mut vfs = rimfs::fat::FatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
    let mut initial = SliceRimIO::new(b"v1");
    vfs.write_file(
        "/a.txt",
        &mut initial,
        2,
        &FileAttributes::new_file(),
        false,
    )
    .unwrap();

    vfs.begin_batch().unwrap();
    let mut v2 = SliceRimIO::new(b"v2");
    let err = vfs
        .write_file("/a.txt", &mut v2, 2, &FileAttributes::new_file(), true)
        .unwrap_err();
    assert!(matches!(err, rimfs::core::vfs::FsVfsError::Unsupported(_)));
    vfs.commit_batch().unwrap();
    assert_eq!(vfs.read_file("/a.txt").unwrap(), b"v1");
}
