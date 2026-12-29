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
