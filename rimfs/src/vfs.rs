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
}
