// SPDX-License-Identifier: MIT

//! Modular VFS facade and default filesystem driver registry.

pub use rimfs_core::vfs::*;

/// Builds a [`FsRegistry`] containing all filesystem drivers enabled at compile time
/// via Cargo features, in deterministic probe order:
///
/// `NTFS -> ExFAT -> EXT -> FAT -> ISO9660 -> ZIP -> TAR`
///
/// External or custom drivers can be registered afterwards via [`FsRegistry::register`].
pub fn default_registry() -> FsRegistry {
    #[allow(unused_mut)]
    let mut registry = FsRegistry::new();

    #[cfg(feature = "ntfs")]
    registry.register(crate::ntfs::NtfsFsDriver::new());

    #[cfg(feature = "exfat")]
    registry.register(crate::exfat::ExFatFsDriver::new());

    #[cfg(feature = "ext")]
    registry.register(crate::ext::ExtFsDriver::new());

    #[cfg(feature = "fat")]
    registry.register(crate::fat::FatFsDriver::new());

    #[cfg(feature = "iso")]
    registry.register(crate::iso::IsoFsDriver::new());

    #[cfg(feature = "zip")]
    registry.register(crate::zip::ZipFsDriver::new());

    #[cfg(feature = "tar")]
    registry.register(crate::tar::TarFsDriver::new());

    registry
}

#[cfg(all(
    test,
    feature = "std",
    feature = "fat",
    feature = "exfat",
    feature = "ext",
    feature = "ntfs",
    feature = "tar",
    feature = "zip",
    feature = "iso"
))]
mod tests {
    use super::*;
    use crate::core::resolver::{FileAttributes, FsNode};
    use crate::{FsFormatter, FsTreeInjector};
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
            let meta = crate::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("FAT")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::fat::FatFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::fat::FatInjector::new(&mut io, &meta)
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
            let meta = crate::exfat::ExFatMeta::new(8 * 1024 * 1024, Some("EXF")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::exfat::ExFatFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::exfat::ExFatInjector::new(&mut io, &meta)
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
            let meta = crate::ext::ExtMeta::new(4 * 1024 * 1024, Some("EXT")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::ext::ExtFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::ext::ExtInjector::new(&mut io, &meta)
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
            let meta = crate::ntfs::NtfsMeta::new(8 * 1024 * 1024, Some("NTFS")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::ntfs::NtfsFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::ntfs::NtfsInjector::new(&mut io, &meta)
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
            let meta = crate::iso::IsoMeta::new(2 * 1024 * 1024, Some("ISO")).unwrap();
            let mut buf = vec![0u8; 2 * 1024 * 1024];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::iso::IsoFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::iso::IsoInjector::new(&mut io, &meta)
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
            let meta = crate::zip::ZipMeta::new(1024 * 1024, None).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::zip::ZipFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::zip::ZipInjector::new(&mut io, &meta)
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
            let meta = crate::tar::TarMeta::new(1024 * 1024, None).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::tar::TarFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
                crate::tar::TarInjector::new(&mut io, &meta)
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
            let meta = crate::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("F")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            crate::fat::FatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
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
            let meta = crate::exfat::ExFatMeta::new(8 * 1024 * 1024, Some("E")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            crate::exfat::ExFatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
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
            let meta = crate::ext::ExtMeta::new(4 * 1024 * 1024, Some("X")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            crate::ext::ExtFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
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
            let meta = crate::ntfs::NtfsMeta::new(8 * 1024 * 1024, Some("N")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            crate::ntfs::NtfsFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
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
            let tar_meta = crate::tar::TarMeta::new(1024 * 1024, None).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            crate::tar::TarVfs::new_mut(MemRimIO::new(&mut buf), tar_meta)
                .import_node(&mut sample_tree(), "/")
                .unwrap();
            let mut vfs = reg
                .open_read(Box::new(SliceRimIO::new(&buf)), None)
                .unwrap();
            assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        }
        {
            let zip_meta = crate::zip::ZipMeta::new(1024 * 1024, None).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            crate::zip::ZipVfs::new_mut(MemRimIO::new(&mut buf), zip_meta)
                .import_node(&mut sample_tree(), "/")
                .unwrap();
            let mut vfs = reg
                .open_read(Box::new(SliceRimIO::new(&buf)), None)
                .unwrap();
            assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"rim vfs registry");
        }
        {
            let iso_meta = crate::iso::IsoMeta::new(2 * 1024 * 1024, Some("I")).unwrap();
            let mut buf = vec![0u8; 2 * 1024 * 1024];
            crate::iso::IsoVfs::new_mut(MemRimIO::new(&mut buf), iso_meta)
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
            let meta = crate::ext::ExtMeta::new(16 * 1024 * 1024, Some("STREAM")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::ext::ExtFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
            }
            crate::ext::ExtVfs::open_mut(MemRimIO::new(&mut buf))
                .unwrap()
                .import_node(&mut big_tree(), "/")
                .unwrap();
            assert_streams("EXT4", &buf);
        }

        // NTFS
        {
            let meta = crate::ntfs::NtfsMeta::new(16 * 1024 * 1024, Some("STREAM")).unwrap();
            let mut buf = vec![0u8; meta.volume_size_bytes as usize];
            {
                let mut io = MemRimIO::new(&mut buf);
                crate::ntfs::NtfsFormatter::new(&mut io, &meta)
                    .format(false)
                    .unwrap();
            }
            crate::ntfs::NtfsVfs::open_mut(MemRimIO::new(&mut buf))
                .unwrap()
                .import_node(&mut big_tree(), "/")
                .unwrap();
            assert_streams("NTFS", &buf);
        }

        // TAR
        {
            let meta = crate::tar::TarMeta::new(3 * 1024 * 1024, None).unwrap();
            let mut buf = vec![0u8; 3 * 1024 * 1024];
            crate::tar::TarVfs::new_mut(MemRimIO::new(&mut buf), meta)
                .import_node(&mut big_tree(), "/")
                .unwrap();
            assert_streams("TAR", &buf);
        }

        // ISO9660
        {
            let meta = crate::iso::IsoMeta::new(4 * 1024 * 1024, Some("STREAM")).unwrap();
            let mut buf = vec![0u8; 4 * 1024 * 1024];
            crate::iso::IsoVfs::new_mut(MemRimIO::new(&mut buf), meta)
                .import_node(&mut big_tree(), "/")
                .unwrap();
            assert_streams("ISO9660", &buf);
        }

        // ZIP (Store) — tight buffer like a real .zip file so EOCD sits at the end
        {
            let zip_cap = (PAYLOAD_LEN + 4096) as u64;
            let meta = crate::zip::ZipMeta::new(zip_cap, None).unwrap();
            let mut buf = vec![0u8; zip_cap as usize];
            crate::zip::ZipVfs::new_mut(MemRimIO::new(&mut buf), meta)
                .import_node(&mut big_tree(), "/")
                .unwrap();
            assert_streams("ZIP-Store", &buf);
        }
    }

    #[test]
    fn fat_batch_mode_rejects_unsafe_in_place_overwrite() {
        let meta = crate::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("FBATCH")).unwrap();
        let mut buf = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut buf);
            crate::fat::FatFormatter::new(&mut io, &meta)
                .format(false)
                .unwrap();
        }
        let mut vfs = crate::fat::FatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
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
        assert!(matches!(err, crate::core::vfs::FsVfsError::Unsupported(_)));
        vfs.commit_batch().unwrap();
        assert_eq!(vfs.read_file("/a.txt").unwrap(), b"v1");
    }

    struct WriteFaultIO<IO> {
        inner: IO,
        fail_on_write: usize,
        write_count: usize,
        triggered: bool,
    }

    impl<IO> WriteFaultIO<IO> {
        fn new(inner: IO, fail_on_write: usize) -> Self {
            Self {
                inner,
                fail_on_write,
                write_count: 0,
                triggered: false,
            }
        }
    }

    impl<IO: rimio::RimRead> rimio::RimRead for WriteFaultIO<IO> {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
            self.inner.read_at(offset, buf)
        }

        fn total_size(&mut self) -> rimio::RimIOResult<u64> {
            self.inner.total_size()
        }
    }

    impl<IO: rimio::RimWrite> rimio::RimWrite for WriteFaultIO<IO> {
        fn write_at(&mut self, offset: u64, data: &[u8]) -> rimio::RimIOResult {
            if self.triggered || self.write_count == self.fail_on_write {
                self.triggered = true;
                return Err(rimio::RimIOError::Other("Injected write failure"));
            }
            self.write_count += 1;
            self.inner.write_at(offset, data)
        }

        fn flush(&mut self) -> rimio::RimIOResult {
            if self.triggered {
                return Err(rimio::RimIOError::Other("Injected flush failure"));
            }
            self.inner.flush()
        }
    }

    impl<IO: rimio::RimIO> rimio::RimIO for WriteFaultIO<IO> {
        fn set_offset(&mut self, offset: u64) -> u64 {
            self.inner.set_offset(offset)
        }

        fn partition_offset(&self) -> u64 {
            self.inner.partition_offset()
        }
    }

    #[test]
    fn vfs_mut_write_fault_injection_poisons_all_mutable_engines() {
        use crate::core::vfs::{FsVfsError, MutationState};

        let payload = vec![0x5Au8; 16 * 1024];

        let assert_rw_poisoned = |name: &str, vfs: &mut dyn FsVfsMut| {
            let mut reader = SliceRimIO::new(&payload);
            let res = vfs.write_file(
                "/faulted.bin",
                &mut reader,
                payload.len() as u64,
                &FileAttributes::new_file(),
                false,
            );
            assert!(res.is_err(), "{name}: expected injected write error");
            assert!(
                vfs.is_poisoned(),
                "{name}: VFS must be poisoned after mid-write I/O failure"
            );
            assert_eq!(
                vfs.mutation_state(),
                MutationState::Poisoned,
                "{name}: mutation_state must be Poisoned"
            );
            assert_eq!(
                vfs.create_dir("/after_poison", &FileAttributes::new_dir()),
                Err(FsVfsError::Poisoned),
                "{name}: subsequent create_dir must return Poisoned"
            );
            assert_eq!(
                vfs.sync(),
                Err(FsVfsError::Poisoned),
                "{name}: subsequent sync must return Poisoned"
            );
        };

        let assert_archive_poisoned = |name: &str, vfs: &mut dyn FsVfsMut| {
            let mut tree = FsNode::Container {
                children: vec![FsNode::File {
                    name: "faulted.bin".into(),
                    source: Box::new(SliceRimIO::new(&payload)),
                    attr: FileAttributes::new_file(),
                }],
                attr: FileAttributes::new_dir(),
            };
            let res = vfs.import_node(&mut tree, "/");
            assert!(res.is_err(), "{name}: expected injected write error");
            assert!(
                vfs.is_poisoned(),
                "{name}: archive VFS must be poisoned after write failure"
            );
            assert_eq!(
                vfs.mutation_state(),
                MutationState::Poisoned,
                "{name}: mutation_state must be Poisoned"
            );
            let mut tree2 = FsNode::Container {
                children: vec![],
                attr: FileAttributes::new_dir(),
            };
            assert_eq!(
                vfs.import_node(&mut tree2, "/"),
                Err(FsVfsError::Poisoned),
                "{name}: subsequent import_node must return Poisoned"
            );
        };

        // Test both first-write failure (0) and mid-mutation failure (1) across all 7 engines
        for fail_on_write in [0usize, 1usize] {
            #[cfg(feature = "fat")]
            {
                let meta = crate::fat::FatMeta::new_fat32(33 * 1024 * 1024, Some("FF")).unwrap();
                let mut buf = vec![0u8; meta.volume_size_bytes as usize];
                crate::fat::FatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
                    .format(false)
                    .unwrap();
                let mut vfs = crate::fat::FatVfs::open_mut(WriteFaultIO::new(
                    MemRimIO::new(&mut buf),
                    fail_on_write,
                ))
                .unwrap();
                assert_rw_poisoned("FAT32", &mut vfs);
            }

            #[cfg(feature = "exfat")]
            {
                let meta = crate::exfat::ExFatMeta::new(8 * 1024 * 1024, Some("EF")).unwrap();
                let mut buf = vec![0u8; meta.volume_size_bytes as usize];
                crate::exfat::ExFatFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
                    .format(false)
                    .unwrap();
                let mut vfs = crate::exfat::ExFatVfs::open_mut(WriteFaultIO::new(
                    MemRimIO::new(&mut buf),
                    fail_on_write,
                ))
                .unwrap();
                assert_rw_poisoned("exFAT", &mut vfs);
            }

            #[cfg(feature = "ext")]
            {
                let meta = crate::ext::ExtMeta::new(4 * 1024 * 1024, Some("XF")).unwrap();
                let mut buf = vec![0u8; meta.volume_size_bytes as usize];
                crate::ext::ExtFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
                    .format(false)
                    .unwrap();
                let mut vfs = crate::ext::ExtVfs::open_mut(WriteFaultIO::new(
                    MemRimIO::new(&mut buf),
                    fail_on_write,
                ))
                .unwrap();
                assert_rw_poisoned("EXT4", &mut vfs);
            }

            #[cfg(feature = "ntfs")]
            {
                let meta = crate::ntfs::NtfsMeta::new(8 * 1024 * 1024, Some("NF")).unwrap();
                let mut buf = vec![0u8; meta.volume_size_bytes as usize];
                crate::ntfs::NtfsFormatter::new(&mut MemRimIO::new(&mut buf), &meta)
                    .format(false)
                    .unwrap();
                let mut vfs = crate::ntfs::NtfsVfs::open_mut(WriteFaultIO::new(
                    MemRimIO::new(&mut buf),
                    fail_on_write,
                ))
                .unwrap();
                assert_rw_poisoned("NTFS", &mut vfs);
            }

            #[cfg(feature = "tar")]
            {
                let meta = crate::tar::TarMeta::new(1024 * 1024, None).unwrap();
                let mut buf = vec![0u8; 1024 * 1024];
                let mut vfs = crate::tar::TarVfs::new_mut(
                    WriteFaultIO::new(MemRimIO::new(&mut buf), fail_on_write),
                    meta,
                );
                assert_archive_poisoned("TAR", &mut vfs);
            }

            #[cfg(feature = "zip")]
            {
                let meta = crate::zip::ZipMeta::new(1024 * 1024, None).unwrap();
                let mut buf = vec![0u8; 1024 * 1024];
                let mut vfs = crate::zip::ZipVfs::new_mut(
                    WriteFaultIO::new(MemRimIO::new(&mut buf), fail_on_write),
                    meta,
                );
                assert_archive_poisoned("ZIP", &mut vfs);
            }

            #[cfg(feature = "iso")]
            {
                let meta = crate::iso::IsoMeta::new(2 * 1024 * 1024, Some("IF")).unwrap();
                let mut buf = vec![0u8; 2 * 1024 * 1024];
                let mut vfs = crate::iso::IsoVfs::new_mut(
                    WriteFaultIO::new(MemRimIO::new(&mut buf), fail_on_write),
                    meta,
                );
                assert_archive_poisoned("ISO", &mut vfs);
            }
        }
    }
}
