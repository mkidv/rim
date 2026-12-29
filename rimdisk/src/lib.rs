// SPDX-License-Identifier: MIT

//! `rimdisk`: Portable disk image session, sandbox overlay, and high-level transfer API.
//!
//! Combines container I/O (`rimimg`), partition scanning (`rimpart`),
//! persistent in-memory copy-on-write overlays, and modular filesystem
//! probing/opening (`rimfs::default_registry()`).
//!
//! Works in `no_std + alloc` over any `RimRead` / `RimIO` backend, with host
//! file convenience constructors behind the `std` feature.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
pub mod error;
#[cfg(feature = "alloc")]
pub mod io;
#[cfg(feature = "alloc")]
pub mod session;
#[cfg(feature = "alloc")]
pub mod transfer;

#[cfg(feature = "alloc")]
pub use error::{DiskError, DiskResult};
#[cfg(feature = "alloc")]
pub use session::{
    DEFAULT_SANDBOX_MAX_BYTES, DiskSession, MountedVfsMut, PartitionSummary, SessionMode,
    SessionOptions,
};
#[cfg(feature = "alloc")]
pub use transfer::copy_between_sessions;
#[cfg(feature = "std")]
pub use transfer::{copy_from_host, copy_to_host};
