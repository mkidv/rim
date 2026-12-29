// SPDX-License-Identifier: MIT

//! Partition table auto-detection scanner (GPT and MBR).

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use rimio::prelude::*;

use crate::{
    DEFAULT_SECTOR_SIZE,
    errors::*,
    gpt::{self, GptHeader},
    guids::GptPartitionKind,
    mbr::{self, Mbr, MbrKind, PROTECTIVE_GPT},
};

/// Partition information
#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub index: usize,
    pub kind: GptPartitionKind,
    pub unique_guid: [u8; 16],
    pub start_lba: u64,
    pub end_lba: u64,
    pub start_bytes: u64,
    pub size_bytes: u64,
    pub attrs: u64,
    pub name: String,
}

/// Global scan result
#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub mbr_kind: MbrKind,
    pub sector_size: u64,
    pub gpt_header: Option<GptHeader>,
    pub partitions: Vec<PartitionInfo>,
}

impl core::fmt::Display for DiskInfo {
    #[cfg(all(not(feature = "std"), feature = "alloc"))]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        writeln!(
            f,
            "Disk Layout: sector_size={}  MBR={:?}  GPT={}",
            self.sector_size,
            self.mbr_kind,
            if self.gpt_header.is_some() {
                "present"
            } else {
                "absent"
            }
        )?;
        for p in &self.partitions {
            writeln!(
                f,
                "  + part[{}] name={} type={} lba={}..{} size={}",
                p.index, p.name, p.kind, p.start_lba, p.end_lba, p.size_bytes
            )?;
        }
        Ok(())
    }

    #[cfg(feature = "std")]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let gpt_state = if self.gpt_header.is_some() {
            "present"
        } else {
            "absent"
        };

        writeln!(
            f,
            "Disk layout • sector: {} • MBR: {:?} • GPT: {}",
            sep_u64(self.sector_size),
            self.mbr_kind,
            gpt_state
        )?;

        writeln!(
            f,
            "  ┌────┬──────────────────────────────┬──────────────────────────────┬────────────┬────────────┬───────────────┐"
        )?;
        writeln!(
            f,
            "  | Id | Name                         | Type                         | Start LBA  | End LBA    | Size          |"
        )?;
        writeln!(
            f,
            "  ├────┼──────────────────────────────┼──────────────────────────────┼────────────┼────────────┼───────────────┤"
        )?;

        for p in &self.partitions {
            writeln!(
                f,
                "  | {:<2} | {:<28} | {:<28} | {:>10} | {:>10} | {:>13} |",
                p.index,
                truncate(&p.name, 28),
                truncate(&p.kind.to_string(), 28),
                sep_u64(p.start_lba),
                sep_u64(p.end_lba),
                pretty_bytes(p.size_bytes),
            )?;
        }

        writeln!(
            f,
            "  └────┴──────────────────────────────┴──────────────────────────────┴────────────┴────────────┴───────────────┘"
        )
    }
}

/// Detects whether sector 0 is a raw filesystem Volume Boot Record (FAT/exFAT/NTFS)
/// rather than a partition table MBR (since VBRs share the trailing `0x55AA` signature).
#[cfg(feature = "alloc")]
fn looks_like_filesystem_vbr(sec0: &[u8; 512]) -> bool {
    // exFAT and NTFS OEM identifiers at offset 3..11
    if &sec0[3..11] == b"EXFAT   " || &sec0[3..11] == b"NTFS    " {
        return true;
    }
    // FAT12/16/32 jump instruction + standard FS type string at offset 54 or 82
    if matches!(sec0[0], 0xEB | 0xE9) && (&sec0[54..57] == b"FAT" || &sec0[82..87] == b"FAT32") {
        return true;
    }
    false
}

#[cfg(feature = "alloc")]
fn mbr_type_to_kind(part_type: u8) -> GptPartitionKind {
    match part_type {
        0xEF => GptPartitionKind::Esp,
        0x83 => GptPartitionKind::Linux,
        0x82 => GptPartitionKind::Swap,
        0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E => GptPartitionKind::Data,
        _ => GptPartitionKind::Unknown([0u8; 16]),
    }
}

/// Main scan: detects MBR (empty/protective/legacy), GPT, and partitions.
#[cfg(feature = "alloc")]
pub fn scan_disk_with_sector<IO: RimRead + ?Sized>(
    io: &mut IO,
    sector_size: u64,
) -> PartResult<DiskInfo> {
    crate::validate_sector_size(sector_size)?;
    let mut sec0 = [0u8; 512];
    io.read_at(0, &mut sec0)?;
    let mbr: Mbr = io.read_struct(0)?;
    let mbr_kind = {
        if mbr.signature != mbr::MBR_SIGNATURE || looks_like_filesystem_vbr(&sec0) {
            MbrKind::Empty
        } else if mbr.entries.iter().any(|e| e.part_type == PROTECTIVE_GPT) {
            MbrKind::Protective
        } else if mbr.entries.iter().any(|e| e.part_type != 0) {
            MbrKind::Legacy
        } else {
            MbrKind::Empty
        }
    };

    // If GPT or Legacy MBR present, validate and collect partitions
    let mut gpt_header: Option<GptHeader> = None;
    let mut parts: Vec<PartitionInfo> = Vec::new();

    if matches!(mbr_kind, MbrKind::Protective) {
        let (header, entries) = gpt::read_gpt_with_sector(io, sector_size)?;

        gpt_header = Some(header);

        for (idx, e) in entries.iter().enumerate() {
            let start_lba = e.start_lba.get();
            let end_lba = e.end_lba.get();
            let start_bytes = start_lba
                .checked_mul(sector_size)
                .ok_or(PartError::Other("start_bytes overflow"))?;
            let size_lba = end_lba
                .checked_sub(start_lba)
                .and_then(|n| n.checked_add(1))
                .ok_or(PartError::Other("size_lba underflow"))?;
            let size_bytes = size_lba
                .checked_mul(sector_size)
                .ok_or(PartError::Other("size_bytes overflow"))?;

            let name = e.name;

            parts.push(PartitionInfo {
                index: idx,
                kind: GptPartitionKind::from_guid(&e.type_guid),
                unique_guid: e.unique_guid,
                start_lba,
                end_lba,
                start_bytes,
                size_bytes,
                attrs: e.attributes.get(),
                name: gpt::decode_gpt_name(&name),
            });
        }
    } else if matches!(mbr_kind, MbrKind::Legacy) {
        let total_sectors = io.total_size().ok().map(|b| b / sector_size);
        let mut ranges: Vec<(u64, u64)> = Vec::new();

        for (idx, e) in mbr.entries.iter().enumerate() {
            if e.part_type == 0 {
                continue;
            }
            if e.boot_flag != 0x00 && e.boot_flag != 0x80 {
                return Err(MbrError::InvalidBootFlag { got: e.boot_flag }.into());
            }
            let start_lba = e.start_lba.get() as u64;
            let sectors = e.sectors.get() as u64;
            if start_lba == 0 || sectors == 0 {
                return Err(MbrError::ZeroSectors.into());
            }
            let end_lba = start_lba
                .checked_add(sectors - 1)
                .ok_or(PartError::Other("MBR end_lba overflow"))?;
            if let Some(total) = total_sectors
                && end_lba >= total
            {
                return Err(PartError::Other("MBR partition exceeds disk bounds"));
            }
            let start_bytes = start_lba
                .checked_mul(sector_size)
                .ok_or(PartError::Other("start_bytes overflow"))?;
            let size_bytes = sectors
                .checked_mul(sector_size)
                .ok_or(PartError::Other("size_bytes overflow"))?;

            ranges.push((start_lba, end_lba));
            parts.push(PartitionInfo {
                index: idx,
                kind: mbr_type_to_kind(e.part_type),
                unique_guid: [0u8; 16],
                start_lba,
                end_lba,
                start_bytes,
                size_bytes,
                attrs: e.boot_flag as u64,
                name: format!("MBR #{} (0x{:02X})", idx + 1, e.part_type),
            });
        }

        ranges.sort_unstable_by_key(|r| r.0);
        for w in ranges.windows(2) {
            if w[1].0 <= w[0].1 {
                return Err(MbrError::Overlap {
                    a_start: w[0].0,
                    a_end: w[0].1,
                    b_start: w[1].0,
                    b_end: w[1].1,
                }
                .into());
            }
        }
    }

    Ok(DiskInfo {
        mbr_kind,
        sector_size,
        gpt_header,
        partitions: parts,
    })
}

#[cfg(feature = "alloc")]
pub fn scan_disk<IO: RimRead + ?Sized>(io: &mut IO) -> PartResult<DiskInfo> {
    scan_disk_with_sector(io, DEFAULT_SECTOR_SIZE)
}

#[allow(dead_code)]
fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    &s[..max]
}

#[cfg(feature = "alloc")]
#[allow(dead_code)]
fn pretty_bytes(n: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut val = n as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} {}", sep_u64(n), UNITS[idx])
    } else {
        format!("{:.1} {}", val, UNITS[idx])
    }
}

#[cfg(feature = "alloc")]
#[allow(dead_code)]
fn sep_u64(mut n: u64) -> String {
    // thousands separator "fine": 12 345 678
    if n < 1_000 {
        return n.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    while n >= 1_000 {
        parts.push(format!("{:03}", (n % 1_000)));
        n /= 1_000;
    }
    parts.push(n.to_string());
    parts.reverse();
    parts.join(" ") // non-breaking narrow space
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gpt::{self, GptEntry},
        guids, mbr,
    };

    #[test]
    fn scan_protective_gpt() {
        let mut buf = alloc::vec![0u8; 512 * 20_000];
        let mut io = rimio::prelude::MemRimIO::new(&mut buf);

        // Protective MBR
        mbr::write_mbr_protective(&mut io, 20_000).unwrap();

        // GPT with 2 partitions
        let p1 = GptEntry::new(
            guids::GPT_PARTITION_TYPE_ESP,
            [1; 16],
            2048,
            4095,
            0,
            "EFI-SYSTEM",
        );
        let p2 = GptEntry::new(
            guids::GPT_PARTITION_TYPE_LINUX,
            [2; 16],
            4096,
            10_000,
            0,
            "rootfs",
        );
        gpt::write_gpt_from_entries(&mut io, &[p1, p2], 20_000, [0xAB; 16]).unwrap();

        // Scan
        let info = scan_disk(&mut io).unwrap();

        assert!(matches!(info.mbr_kind, MbrKind::Protective));
        assert_eq!(info.partitions.len(), 2);
        assert_eq!(info.partitions[0].name, "EFI-SYSTEM");
        assert_eq!(
            format!("{}", info.partitions[0].kind),
            "EFI System Partition"
        );
        assert_eq!(info.partitions[0].start_lba, 2048);
        assert_eq!(info.partitions[1].name, "rootfs");

        // Display (smoke)
        #[cfg(feature = "std")]
        println!("{info}");
    }

    #[test]
    fn scan_legacy_mbr_builds_partitions_and_rejects_overlap() {
        let mut buf = alloc::vec![0u8; 512 * 10_000];
        let mut io = rimio::prelude::MemRimIO::new(&mut buf);

        let mut table = Mbr::new_empty();
        table.entries[0] = mbr::MbrEntry::new(0x80, [0; 3], 0x0C, [0; 3], 2048, 2048);
        table.entries[1] = mbr::MbrEntry::new(0x00, [0; 3], 0x83, [0; 3], 4096, 4096);
        mbr::write_mbr(&mut io, &table).unwrap();

        let info = scan_disk(&mut io).unwrap();
        assert!(matches!(info.mbr_kind, MbrKind::Legacy));
        assert!(info.gpt_header.is_none());
        assert_eq!(info.partitions.len(), 2);
        assert_eq!(info.partitions[0].start_lba, 2048);
        assert_eq!(info.partitions[0].size_bytes, 2048 * 512);
        assert_eq!(info.partitions[1].start_lba, 4096);
        assert_eq!(info.partitions[1].size_bytes, 4096 * 512);

        // Overlapping MBR entries must fail scan instead of being ignored
        table.entries[1] = mbr::MbrEntry::new(0x00, [0; 3], 0x83, [0; 3], 3000, 4096);
        mbr::write_mbr(&mut io, &table).unwrap();
        assert!(scan_disk(&mut io).is_err());
    }

    #[test]
    fn scan_raw_fat32_vbr_is_not_misclassified_as_legacy_mbr() {
        let mut buf = alloc::vec![0u8; 512 * 256];
        buf[0] = 0xEB;
        buf[1] = 0x58;
        buf[2] = 0x90;
        buf[82..87].copy_from_slice(b"FAT32");
        buf[510] = 0x55;
        buf[511] = 0xAA;
        // Put non-zero bytes in the MBR partition table region to ensure VBR check wins
        buf[450] = 0x0C;
        let mut io = rimio::prelude::MemRimIO::new(&mut buf);
        let info = scan_disk(&mut io).unwrap();
        assert!(matches!(info.mbr_kind, MbrKind::Empty));
        assert!(info.partitions.is_empty());
    }

    #[test]
    fn scan_rejects_invalid_sector_sizes() {
        let mut buf = alloc::vec![0u8; 4096];
        let mut io = rimio::prelude::MemRimIO::new(&mut buf);
        for bad in [0u64, 1, 256, 513, 1000] {
            assert!(
                scan_disk_with_sector(&mut io, bad).is_err(),
                "sector_size={bad} must be rejected"
            );
        }
    }
}
