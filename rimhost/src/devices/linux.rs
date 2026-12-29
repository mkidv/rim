// SPDX-License-Identifier: MIT

//! Linux physical drive discovery (`/sys/block` + `/proc/mounts`) and raw `/dev/*` I/O.

use std::ffi::c_ulong;
use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::{PhysicalDriveInfo, RawOpenOptions};

const BLKRRPART: c_ulong = 0x125f;

unsafe extern "C" {
    fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
}

fn read_sys_str(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn list_physical_drives() -> Result<Vec<PhysicalDriveInfo>> {
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut drives = Vec::new();

    for entry in fs::read_dir("/sys/block").context("Failed to read /sys/block")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("dm-")
            || name.starts_with("zram")
            || name.starts_with("sr")
        {
            continue;
        }

        let sys_dir = entry.path();
        let sectors_512 = read_sys_str(&sys_dir.join("size"))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if sectors_512 == 0 {
            continue;
        }
        let size_bytes = sectors_512.saturating_mul(512);
        let sector_size = read_sys_str(&sys_dir.join("queue/logical_block_size"))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(512)
            .max(512);
        let is_removable = read_sys_str(&sys_dir.join("removable")).as_deref() == Some("1");
        let model = read_sys_str(&sys_dir.join("device/model")).unwrap_or_else(|| name.clone());

        let canonical = fs::canonicalize(&sys_dir).unwrap_or(sys_dir);
        let canonical_str = canonical.to_string_lossy();
        let bus_type = if canonical_str.contains("/usb") {
            "USB"
        } else if name.starts_with("nvme") {
            "NVMe"
        } else if name.starts_with("mmcblk") {
            "SD"
        } else if name.starts_with("vd") {
            "VirtIO"
        } else {
            "SATA"
        }
        .to_string();

        let dev_prefix = format!("/dev/{name}");
        let mut mountpoints = Vec::new();
        let mut is_system_disk = false;

        for mline in mounts.lines() {
            let mut cols = mline.split_whitespace();
            let (Some(src), Some(dst)) = (cols.next(), cols.next()) else {
                continue;
            };
            if src == dev_prefix || src.starts_with(&dev_prefix) {
                mountpoints.push(dst.to_string());
                if matches!(dst, "/" | "/boot" | "/boot/efi" | "/home" | "/usr" | "/var") {
                    is_system_disk = true;
                }
            }
        }

        drives.push(PhysicalDriveInfo {
            device_path: dev_prefix,
            model,
            bus_type,
            size_bytes,
            sector_size,
            is_removable,
            is_system_disk,
            mountpoints,
        });
    }

    drives.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    Ok(drives)
}

pub(super) fn open_raw_drive(info: &PhysicalDriveInfo, options: RawOpenOptions) -> Result<File> {
    if !options.read_only && !info.mountpoints.is_empty() {
        bail!(
            "Target '{}' still has mounted partitions ({:?}); unmount them before raw write",
            info.device_path,
            info.mountpoints
        );
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(!options.read_only);
    opts.open(&info.device_path).with_context(|| {
        format!(
            "Failed to open '{}' (root/disk privileges required)",
            info.device_path
        )
    })
}

pub(super) fn reread_partition_table(file: &File) -> Result<()> {
    // SAFETY: `file.as_raw_fd()` is an open block device descriptor.
    let rc = unsafe { ioctl(file.as_raw_fd(), BLKRRPART) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("ioctl(BLKRRPART) failed");
    }
    Ok(())
}
