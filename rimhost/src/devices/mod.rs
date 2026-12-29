// SPDX-License-Identifier: MIT

//! Cross-platform physical drive enumeration and sector-aligned raw block device I/O.
//!
//! Enables pure-Rust tools (such as USB/bootloader installers) to discover removable drives safely,
//! guard against touching the running OS system disk, and run `rimgen::build_on_io` or
//! `rimdisk::DiskSession` directly against physical block devices.

use anyhow::{Result, bail};
use rimio::prelude::{AlignedBlockRimIO, FileRimIO, RimIO, RimIOResult, RimRead, RimWrite};

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos;

/// Metadata describing a host physical disk or removable drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalDriveInfo {
    /// OS-native raw device path (e.g. `\\.\PhysicalDrive2`, `/dev/sdb`, `/dev/rdisk4`).
    pub device_path: String,
    /// Human-readable model / friendly name.
    pub model: String,
    /// Storage bus type (e.g. `"USB"`, `"NVMe"`, `"SATA"`, `"SD"`, `"Unknown"`).
    pub bus_type: String,
    /// Total disk capacity in bytes.
    pub size_bytes: u64,
    /// Logical sector size in bytes (`512` or `4096`).
    pub sector_size: u32,
    /// `true` if the OS reports this device as removable media (USB, SD, etc.).
    pub is_removable: bool,
    /// `true` if this disk hosts the active OS / boot / system volume.
    pub is_system_disk: bool,
    /// Mounted drive letters (Windows: `["E:"]`) or mountpoints (Unix: `["/media/usb"]`).
    pub mountpoints: Vec<String>,
}

/// Options controlling how a raw physical drive is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawOpenOptions {
    /// Open strictly read-only (for inspection via `rimdisk::DiskSession`).
    pub read_only: bool,
    /// Lock and dismount mounted volumes on the target drive before raw writes (Windows/macOS).
    pub lock_and_dismount_volumes: bool,
    /// Safety override: must remain `false` unless explicitly confirmed by the caller.
    pub allow_system_disk: bool,
}

impl Default for RawOpenOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            lock_and_dismount_volumes: true,
            allow_system_disk: false,
        }
    }
}

impl RawOpenOptions {
    pub fn read_only() -> Self {
        Self {
            read_only: true,
            lock_and_dismount_volumes: false,
            allow_system_disk: true,
        }
    }

    pub fn read_write_removable() -> Self {
        Self::default()
    }
}

/// Lists physical drives visible to the host OS, including system-disk safety flags.
pub fn list_physical_drives() -> Result<Vec<PhysicalDriveInfo>> {
    #[cfg(target_os = "windows")]
    {
        windows::list_physical_drives()
    }
    #[cfg(target_os = "linux")]
    {
        linux::list_physical_drives()
    }
    #[cfg(target_os = "macos")]
    {
        macos::list_physical_drives()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        bail!("list_physical_drives is not implemented on this target OS")
    }
}

/// Sector-aligned `RimIO` backend for a raw physical disk (`\\.\PhysicalDriveN`, `/dev/sdX`, `/dev/rdiskN`).
///
/// Automatically enforces system-disk write protection, aligns all I/O to the drive's logical
/// sector size via [`AlignedBlockRimIO`], holds any OS volume locks until drop, and notifies
/// the OS to refresh its partition table on `flush()` / `Drop`.
pub struct RawDeviceRimIO {
    io: AlignedBlockRimIO<FileRimIO>,
    info: PhysicalDriveInfo,
    read_only: bool,
    #[cfg(target_os = "windows")]
    _volume_locks: Vec<windows::OwnedWinHandle>,
}

impl RawDeviceRimIO {
    /// Opens a physical drive with the given [`RawOpenOptions`].
    pub fn open(info: &PhysicalDriveInfo, options: RawOpenOptions) -> Result<Self> {
        if !options.read_only && info.is_system_disk && !options.allow_system_disk {
            bail!(
                "Refusing to open system/boot disk '{}' for raw write (set allow_system_disk=true only if intentional)",
                info.device_path
            );
        }
        if info.size_bytes == 0 || info.sector_size < 512 || !info.sector_size.is_power_of_two() {
            bail!(
                "Invalid geometry for '{}': size={}B, sector_size={}B",
                info.device_path,
                info.size_bytes,
                info.sector_size
            );
        }

        #[cfg(target_os = "windows")]
        {
            let (file, locks) = windows::open_raw_drive(info, options)?;
            let aligned = AlignedBlockRimIO::new(
                FileRimIO::new(file),
                info.sector_size as usize,
                info.size_bytes,
            )
            .map_err(|e| anyhow::anyhow!("Failed to initialize AlignedBlockRimIO: {e:?}"))?;
            Ok(Self {
                io: aligned,
                info: info.clone(),
                read_only: options.read_only,
                _volume_locks: locks,
            })
        }

        #[cfg(target_os = "linux")]
        {
            let file = linux::open_raw_drive(info, options)?;
            let aligned = AlignedBlockRimIO::new(
                FileRimIO::new(file),
                info.sector_size as usize,
                info.size_bytes,
            )
            .map_err(|e| anyhow::anyhow!("Failed to initialize AlignedBlockRimIO: {e:?}"))?;
            Ok(Self {
                io: aligned,
                info: info.clone(),
                read_only: options.read_only,
            })
        }

        #[cfg(target_os = "macos")]
        {
            let file = macos::open_raw_drive(info, options)?;
            let aligned = AlignedBlockRimIO::new(
                FileRimIO::new(file),
                info.sector_size as usize,
                info.size_bytes,
            )
            .map_err(|e| anyhow::anyhow!("Failed to initialize AlignedBlockRimIO: {e:?}"))?;
            Ok(Self {
                io: aligned,
                info: info.clone(),
                read_only: options.read_only,
            })
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            let _ = options;
            bail!("RawDeviceRimIO is not implemented on this target OS")
        }
    }

    /// Returns the metadata of the opened physical drive.
    #[inline]
    pub fn drive_info(&self) -> &PhysicalDriveInfo {
        &self.info
    }

    /// Asks the host OS kernel to re-read the partition table of this disk.
    pub fn notify_partition_table_changed(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            windows::update_disk_properties(self.io.inner().file())
        }
        #[cfg(target_os = "linux")]
        {
            linux::reread_partition_table(self.io.inner().file())
        }
        #[cfg(target_os = "macos")]
        {
            Ok(())
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            Ok(())
        }
    }
}

impl RimRead for RawDeviceRimIO {
    #[inline]
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        self.io.read_at(offset, buf)
    }

    #[inline]
    fn total_size(&mut self) -> RimIOResult<u64> {
        self.io.total_size()
    }
}

impl RimWrite for RawDeviceRimIO {
    #[inline]
    fn write_at(&mut self, offset: u64, data: &[u8]) -> RimIOResult {
        if self.read_only {
            return Err(rimio::RimIOError::Unsupported);
        }
        self.io.write_at(offset, data)
    }

    #[inline]
    fn flush(&mut self) -> RimIOResult {
        self.io.flush()?;
        let _ = self.notify_partition_table_changed();
        Ok(())
    }
}

impl RimIO for RawDeviceRimIO {
    #[inline]
    fn set_offset(&mut self, partition_offset: u64) -> u64 {
        self.io.set_offset(partition_offset)
    }

    #[inline]
    fn partition_offset(&self) -> u64 {
        self.io.partition_offset()
    }
}

impl Drop for RawDeviceRimIO {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = self.io.flush();
            let _ = self.notify_partition_table_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_system_disk_write_by_default() {
        let sys_drive = PhysicalDriveInfo {
            device_path: "\\\\.\\PhysicalDrive0".to_string(),
            model: "System NVMe".to_string(),
            bus_type: "NVMe".to_string(),
            size_bytes: 512 * 1024 * 1024 * 1024,
            sector_size: 512,
            is_removable: false,
            is_system_disk: true,
            mountpoints: vec!["C:".to_string()],
        };
        let err = RawDeviceRimIO::open(&sys_drive, RawOpenOptions::read_write_removable())
            .err()
            .expect("must refuse writing to system disk");
        assert!(err.to_string().contains("system/boot disk"));
    }

    #[test]
    fn list_physical_drives_returns_host_disks() {
        let drives = list_physical_drives().expect("list_physical_drives should succeed on host");
        #[cfg(target_os = "windows")]
        {
            assert!(
                !drives.is_empty(),
                "expected at least one host physical disk"
            );
            assert!(
                drives.iter().any(|d| d.is_system_disk),
                "expected at least one disk flagged as is_system_disk"
            );
        }
        for d in &drives {
            assert!(!d.device_path.is_empty());
            assert!(d.sector_size >= 512 && d.sector_size.is_power_of_two());
        }
    }
}
