// SPDX-License-Identifier: MIT

//! Pure Win32 kernel-syscall physical drive discovery and raw `\\.\PhysicalDriveN` I/O.
//!
//! Zero external processes (no PowerShell, no WMI, no diskpart): talks directly to `kernel32.dll`
//! via `CreateFileW` + `DeviceIoControl` (`IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`,
//! `IOCTL_STORAGE_QUERY_PROPERTY`, `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`, `FSCTL_LOCK_VOLUME`,
//! `FSCTL_DISMOUNT_VOLUME`, `IOCTL_DISK_UPDATE_PROPERTIES`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};

use anyhow::{Context, Result, bail};

use super::{PhysicalDriveInfo, RawOpenOptions};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

const INVALID_HANDLE_VALUE: isize = -1;
const MAX_PROBE_DRIVES: u32 = 32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;

    fn DeviceIoControl(
        h_device: *mut c_void,
        dw_io_control_code: u32,
        lp_in_buffer: *const c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;

    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLogicalDrives() -> u32;
    fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
}

/// RAII wrapper around a Win32 `HANDLE`.
pub(super) struct OwnedWinHandle(*mut c_void);

// SAFETY: Win32 kernel handles are safe to send across threads.
unsafe impl Send for OwnedWinHandle {}

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 as isize != INVALID_HANDLE_VALUE {
            // SAFETY: Handle was returned by `CreateFileW`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn open_win_handle(path: &str, access: u32, flags: u32) -> std::io::Result<OwnedWinHandle> {
    let wide = to_wide_nul(path);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            OPEN_EXISTING,
            flags,
            core::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(OwnedWinHandle(handle))
    }
}

fn ioctl_no_data(handle: *mut c_void, code: u32) -> std::io::Result<()> {
    let mut returned: u32 = 0;
    // SAFETY: `handle` is a valid Win32 handle and input/output buffers are null/0.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            core::ptr::null(),
            0,
            core::ptr::null_mut(),
            0,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Returns the uppercase system drive letter (e.g. `b'C'`).
fn system_drive_letter() -> Option<u8> {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` is valid for 260 UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len >= 2 && buf[1] == b':' as u16 {
        let ch = (buf[0] as u8).to_ascii_uppercase();
        if ch.is_ascii_uppercase() {
            return Some(ch);
        }
    }
    None
}

/// Maps physical disk numbers to their mounted drive letters (`"C:"`, `"E:"`, ...) and
/// identifies which disk number(s) host the active Windows system volume.
fn map_volumes_to_disks() -> (BTreeMap<u32, Vec<String>>, BTreeSet<u32>) {
    let mut disk_to_letters: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut system_disks: BTreeSet<u32> = BTreeSet::new();
    let sys_letter = system_drive_letter();

    // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask of A..Z.
    let mask = unsafe { GetLogicalDrives() };

    for bit in 0..26u8 {
        if (mask & (1u32 << bit)) == 0 {
            continue;
        }
        let letter = b'A' + bit;
        let vol_path = format!(r"\\.\{}:", letter as char);
        // `access = 0` queries volume metadata without requiring Administrator rights.
        let Ok(handle) = open_win_handle(&vol_path, 0, 0) else {
            continue;
        };

        // VOLUME_DISK_EXTENTS: u32 NumberOfDiskExtents, u32 pad, then DISK_EXTENT[N]
        // where each DISK_EXTENT is { u32 DiskNumber, u32 pad, i64 StartingOffset, i64 ExtentLength } (24 bytes).
        let mut out_buf = [0u8; 512];
        let mut returned: u32 = 0;
        // SAFETY: `handle.0` is valid and `out_buf` is 512 bytes.
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                core::ptr::null(),
                0,
                out_buf.as_mut_ptr().cast(),
                out_buf.len() as u32,
                &mut returned,
                core::ptr::null_mut(),
            )
        };
        if ok == 0 || (returned as usize) < 12 {
            continue;
        }

        let count = u32::from_le_bytes([out_buf[0], out_buf[1], out_buf[2], out_buf[3]]) as usize;
        for i in 0..count {
            let off = 8 + i * 24;
            if off + 4 > returned as usize {
                break;
            }
            let disk_num = u32::from_le_bytes([
                out_buf[off],
                out_buf[off + 1],
                out_buf[off + 2],
                out_buf[off + 3],
            ]);
            let label = format!("{}:", letter as char);
            disk_to_letters.entry(disk_num).or_default().push(label);
            if sys_letter == Some(letter) {
                system_disks.insert(disk_num);
            }
        }
    }

    (disk_to_letters, system_disks)
}

/// Queries `(size_bytes, sector_size)` via `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`.
fn query_disk_geometry(handle: *mut c_void) -> Option<(u64, u32)> {
    // DISK_GEOMETRY_EX layout (x86/x64):
    //   0..8   Cylinders (i64)
    //   8..12  MediaType (u32)
    //  12..16  TracksPerCylinder (u32)
    //  16..20  SectorsPerTrack (u32)
    //  20..24  BytesPerSector (u32)
    //  24..32  DiskSize (i64)
    let mut out_buf = [0u8; 64];
    let mut returned: u32 = 0;
    // SAFETY: `handle` is valid and `out_buf` is 64 bytes.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            core::ptr::null(),
            0,
            out_buf.as_mut_ptr().cast(),
            out_buf.len() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 || (returned as usize) < 32 {
        return None;
    }
    let sector_size = u32::from_le_bytes([out_buf[20], out_buf[21], out_buf[22], out_buf[23]]);
    let disk_size = i64::from_le_bytes([
        out_buf[24],
        out_buf[25],
        out_buf[26],
        out_buf[27],
        out_buf[28],
        out_buf[29],
        out_buf[30],
        out_buf[31],
    ]);
    if disk_size <= 0 {
        return None;
    }
    Some((disk_size as u64, sector_size.max(512)))
}

fn read_cstr_at(buf: &[u8], offset: u32) -> String {
    let off = offset as usize;
    if off == 0 || off >= buf.len() {
        return String::new();
    }
    let end = buf[off..]
        .iter()
        .position(|&b| b == 0)
        .map(|p| off + p)
        .unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[off..end]).trim().to_string()
}

fn bus_type_name(code: u32) -> &'static str {
    match code {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "1394",
        5 => "SSA",
        6 => "Fibre",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 => "Virtual",
        15 => "FileBackedVirtual",
        16 => "Spaces",
        17 => "NVMe",
        18 => "SCM",
        19 => "UFS",
        _ => "Unknown",
    }
}

/// Queries `(model, bus_type, is_removable)` via `IOCTL_STORAGE_QUERY_PROPERTY`.
fn query_storage_descriptor(handle: *mut c_void) -> (String, String, bool) {
    // STORAGE_PROPERTY_QUERY: PropertyId = 0 (StorageDeviceProperty), QueryType = 0 (PropertyStandardQuery)
    let query = [0u8; 12];
    let mut out_buf = [0u8; 1024];
    let mut returned: u32 = 0;

    // SAFETY: `handle` is valid and `query`/`out_buf` are properly sized.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr().cast(),
            query.len() as u32,
            out_buf.as_mut_ptr().cast(),
            out_buf.len() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 || (returned as usize) < 36 {
        return (String::new(), "Unknown".to_string(), false);
    }

    let valid = &out_buf[..returned as usize];
    // STORAGE_DEVICE_DESCRIPTOR offsets:
    //  11: RemovableMedia (u8)
    //  12..16: VendorIdOffset (u32)
    //  16..20: ProductIdOffset (u32)
    //  28..32: BusType (u32)
    let removable_flag = valid[11] != 0;
    let vendor_off = u32::from_le_bytes([valid[12], valid[13], valid[14], valid[15]]);
    let product_off = u32::from_le_bytes([valid[16], valid[17], valid[18], valid[19]]);
    let bus_code = u32::from_le_bytes([valid[28], valid[29], valid[30], valid[31]]);

    let vendor = read_cstr_at(valid, vendor_off);
    let product = read_cstr_at(valid, product_off);
    let model = match (vendor.is_empty(), product.is_empty()) {
        (true, true) => String::new(),
        (false, true) => vendor,
        (true, false) => product,
        (false, false) => format!("{vendor} {product}"),
    };

    let bus_str = bus_type_name(bus_code).to_string();
    let is_removable = removable_flag || matches!(bus_code, 4 | 7 | 12 | 13);
    (model, bus_str, is_removable)
}

/// Enumerates physical disks via pure Win32 kernel syscalls (zero external processes, no Admin needed).
pub(super) fn list_physical_drives() -> Result<Vec<PhysicalDriveInfo>> {
    let (disk_to_letters, system_disks) = map_volumes_to_disks();
    let mut drives = Vec::new();

    for disk_num in 0..MAX_PROBE_DRIVES {
        let device_path = format!(r"\\.\PhysicalDrive{disk_num}");
        // `access = 0` queries device geometry & storage properties without requiring elevation.
        let Ok(handle) = open_win_handle(&device_path, 0, 0) else {
            continue;
        };
        let Some((size_bytes, sector_size)) = query_disk_geometry(handle.0) else {
            continue;
        };
        let (mut model, bus_type, is_removable) = query_storage_descriptor(handle.0);
        if model.is_empty() {
            model = format!("PhysicalDrive{disk_num}");
        }
        let mountpoints = disk_to_letters.get(&disk_num).cloned().unwrap_or_default();
        let is_system_disk = system_disks.contains(&disk_num);

        drives.push(PhysicalDriveInfo {
            device_path,
            model,
            bus_type,
            size_bytes,
            sector_size,
            is_removable,
            is_system_disk,
            mountpoints,
        });
    }

    Ok(drives)
}

/// Locks and dismounts mounted volumes, then opens `\\.\PhysicalDriveN` with unbuffered sector I/O.
pub(super) fn open_raw_drive(
    info: &PhysicalDriveInfo,
    options: RawOpenOptions,
) -> Result<(File, Vec<OwnedWinHandle>)> {
    let mut locks = Vec::new();

    if !options.read_only && options.lock_and_dismount_volumes {
        for letter in &info.mountpoints {
            let trimmed = letter.trim_end_matches('\\');
            let vol_path = format!(r"\\.\{trimmed}");
            let owned =
                open_win_handle(&vol_path, GENERIC_READ | GENERIC_WRITE, 0).with_context(|| {
                    format!("Failed to open volume '{vol_path}' for locking (run as Administrator)")
                })?;

            // Try to lock politely first (Explorer/Indexer often release handles within ~300ms).
            let mut locked = false;
            for attempt in 0..3 {
                if ioctl_no_data(owned.0, FSCTL_LOCK_VOLUME).is_ok() {
                    locked = true;
                    break;
                }
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }

            // Force dismount even if lock was denied (invalidates stale Explorer/Defender handles,
            // matching Rufus/Ventoy2Disk behavior on Windows).
            ioctl_no_data(owned.0, FSCTL_DISMOUNT_VOLUME)
                .with_context(|| format!("FSCTL_DISMOUNT_VOLUME failed on '{vol_path}'"))?;

            if !locked {
                let _ = ioctl_no_data(owned.0, FSCTL_LOCK_VOLUME);
            }
            locks.push(owned);
        }
    }

    let access = if options.read_only {
        GENERIC_READ
    } else {
        GENERIC_READ | GENERIC_WRITE
    };
    let flags = if options.read_only {
        FILE_FLAG_NO_BUFFERING
    } else {
        FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH
    };

    let wide_disk = to_wide_nul(&info.device_path);
    // SAFETY: Valid NUL-terminated UTF-16 device path.
    let disk_handle = unsafe {
        CreateFileW(
            wide_disk.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            OPEN_EXISTING,
            flags,
            core::ptr::null_mut(),
        )
    };
    if disk_handle.is_null() || disk_handle as isize == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        bail!(
            "Failed to open '{}' (Administrator privileges required): {err}",
            info.device_path
        );
    }

    // SAFETY: `disk_handle` is a valid owned Win32 handle returned by `CreateFileW`.
    let file = unsafe { File::from_raw_handle(disk_handle as RawHandle) };
    Ok((file, locks))
}

/// Sends `IOCTL_DISK_UPDATE_PROPERTIES` so Windows rescans the updated partition table.
pub(super) fn update_disk_properties(file: &File) -> Result<()> {
    let raw = file.as_raw_handle();
    ioctl_no_data(raw, IOCTL_DISK_UPDATE_PROPERTIES).context("IOCTL_DISK_UPDATE_PROPERTIES failed")
}
