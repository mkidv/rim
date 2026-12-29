// SPDX-License-Identifier: MIT

//! rimpart: MBR, Protective MBR, and GPT partition table parser and generator.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[macro_use]
mod macros;
mod io_ext;

pub mod errors;
pub use errors::*;
/// GUID Partition Table (GPT) implementation.
pub mod gpt;
/// Streaming GPT reader for memory-constrained environments.
pub mod gpt_stream;
/// Common Partition Type GUIDs.
pub mod guids;
/// Master Boot Record (MBR) and Protective MBR implementation.
pub mod mbr;

#[cfg(feature = "alloc")]
pub mod scanner;
#[cfg(feature = "alloc")]
pub use scanner::{scan_disk, scan_disk_with_sector};

pub mod utils;

#[cfg(feature = "alloc")]
pub use utils::{
    detect_partition_offset_by_type_guid, truncate_image, truncate_image_custom_sector,
    validate_full_disk,
};
#[cfg(not(feature = "alloc"))]
pub use utils::{truncate_image, truncate_image_custom_sector};

pub const DEFAULT_SECTOR_SIZE: u64 = 512;

/// Validates a logical sector size (must be a power of two and at least 512 bytes).
#[inline]
pub fn validate_sector_size(sector_size: u64) -> PartResult<()> {
    if sector_size < DEFAULT_SECTOR_SIZE || !sector_size.is_power_of_two() {
        return Err(PartError::Other(
            "invalid sector size: must be a power of two >= 512",
        ));
    }
    Ok(())
}
