// SPDX-License-Identifier: MIT

//! macOS physical drive discovery (`diskutil`) and raw `/dev/rdiskN` I/O.

use std::fs::{File, OpenOptions};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{PhysicalDriveInfo, RawOpenOptions};

pub(super) fn list_physical_drives() -> Result<Vec<PhysicalDriveInfo>> {
    let output = Command::new("diskutil")
        .args(["list", "physical"])
        .output()
        .context("Failed to execute diskutil list physical")?;
    if !output.status.success() {
        bail!("diskutil list physical failed");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut drives = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("/dev/disk") {
            continue;
        }
        let Some(disk_dev) = trimmed.split_whitespace().next() else {
            continue;
        };
        let is_external = trimmed.contains("external");
        let is_internal = trimmed.contains("internal");

        let info_out = Command::new("diskutil")
            .args(["info", disk_dev])
            .output()
            .ok();
        let info_txt = info_out
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        let mut model = disk_dev.to_string();
        let mut bus_type = if is_external { "USB" } else { "Internal" }.to_string();
        let mut size_bytes = 0u64;
        let mut sector_size = 512u32;

        for iline in info_txt.lines() {
            if let Some((k, v)) = iline.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                match k {
                    "Device / Media Name" => model = v.to_string(),
                    "Protocol" => bus_type = v.to_string(),
                    "Device Block Size" => {
                        if let Some(num) = v.split_whitespace().next().and_then(|n| n.parse().ok())
                        {
                            sector_size = num;
                        }
                    }
                    "Disk Size" => {
                        if let Some(start) = v.find('(')
                            && let Some(num_str) = v[start + 1..].split_whitespace().next()
                            && let Ok(n) = num_str.parse::<u64>()
                        {
                            size_bytes = n;
                        }
                    }
                    _ => {}
                }
            }
        }

        let rdisk = disk_dev.replace("/dev/disk", "/dev/rdisk");
        drives.push(PhysicalDriveInfo {
            device_path: rdisk,
            model,
            bus_type,
            size_bytes,
            sector_size: sector_size.max(512),
            is_removable: is_external,
            is_system_disk: is_internal && disk_dev == "/dev/disk0",
            mountpoints: Vec::new(),
        });
    }

    Ok(drives)
}

pub(super) fn open_raw_drive(info: &PhysicalDriveInfo, options: RawOpenOptions) -> Result<File> {
    if !options.read_only && options.lock_and_dismount_volumes {
        let disk_dev = info.device_path.replace("/dev/rdisk", "/dev/disk");
        let status = Command::new("diskutil")
            .args(["unmountDisk", &disk_dev])
            .status()
            .context("Failed to execute diskutil unmountDisk")?;
        if !status.success() {
            bail!("diskutil unmountDisk failed on '{disk_dev}'");
        }
    }

    OpenOptions::new()
        .read(true)
        .write(!options.read_only)
        .open(&info.device_path)
        .with_context(|| {
            format!(
                "Failed to open '{}' (root privileges required)",
                info.device_path
            )
        })
}
