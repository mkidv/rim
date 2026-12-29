// SPDX-License-Identifier: MIT

//! `rimimg`: Disk image and container formats for the RIM ecosystem.
//!
//! Provides support for encapsulating raw disk images into various virtual machine
//! disk container formats (VHD fixed, VMDK monolithicFlat, QCOW2 v2 linear, VDI fixed),
//! detecting formats from extensions or magic bytes, and converting between formats.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod convert;
pub mod errors;
pub mod format;
pub mod io;
pub mod options;
pub mod qcow2;
pub mod raw;
pub mod vdi;
pub mod vhd;
pub mod vmdk;

pub use convert::{unwrap_io, unwrap_io_with_progress};
#[cfg(feature = "alloc")]
pub use convert::{wrap_io, wrap_io_with_progress};
pub use errors::*;
pub use format::ImageFormat;
#[cfg(feature = "alloc")]
pub use io::create_image_io;
pub use io::{ImageIO, ImageReadIO, open_image_io, open_image_read_io};
pub use options::ImageOptions;

#[cfg(all(test, feature = "alloc"))]
mod tests;
