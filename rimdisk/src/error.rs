// SPDX-License-Identifier: MIT

//! Typed error definitions for [`crate::DiskSession`] and transfer operations.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::string::String;
use core::fmt;

use rimfs::core::vfs::{CopyError, FsVfsError};
use rimimg::RimImgError;
use rimio::RimIOError;
use rimpart::PartError;

/// Result alias for `rimdisk` operations.
pub type DiskResult<T = ()> = Result<T, DiskError>;

/// Errors returned by [`crate::DiskSession`] and transfer helpers.
#[derive(Debug)]
pub enum DiskError {
    IO(RimIOError),
    Image(RimImgError),
    Partition(PartError),
    Vfs(FsVfsError),
    Copy(CopyError),
    InvalidPartition { requested: usize, available: usize },
    AmbiguousPartition { count: usize, details: String },
    Unpartitioned { requested: usize },
    ReadOnly,
    Poisoned,
    Unsupported(&'static str),
    Other(String),
}

impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IO(e) => write!(f, "I/O error: {e}"),
            Self::Image(e) => write!(f, "Image container error: {e}"),
            Self::Partition(e) => write!(f, "Partition table error: {e}"),
            Self::Vfs(e) => write!(f, "Filesystem error: {e}"),
            Self::Copy(e) => write!(f, "Copy error: {e}"),
            Self::InvalidPartition {
                requested,
                available,
            } => write!(
                f,
                "Partition {requested} does not exist (available: 1..={available})"
            ),
            Self::AmbiguousPartition { count, details } => write!(
                f,
                "Image contains {count} partitions, but no partition was specified.\nAvailable partitions:\n{details}"
            ),
            Self::Unpartitioned { requested } => write!(
                f,
                "Partition selector ':{requested}' was specified, but image has no partition table"
            ),
            Self::ReadOnly => write!(
                f,
                "Session was opened read-only; reopen in ReadWrite or Sandbox mode"
            ),
            Self::Poisoned => write!(
                f,
                "DiskSession is poisoned after a failed write mutation; reopen or discard sandbox to recover"
            ),
            Self::Unsupported(msg) => write!(f, "Unsupported operation: {msg}"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for DiskError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::IO(e) => Some(e),
            Self::Image(e) => Some(e),
            Self::Vfs(e) => Some(e),
            Self::Copy(e) => Some(e),
            _ => None,
        }
    }
}

impl From<RimIOError> for DiskError {
    fn from(e: RimIOError) -> Self {
        Self::IO(e)
    }
}

impl From<RimImgError> for DiskError {
    fn from(e: RimImgError) -> Self {
        Self::Image(e)
    }
}

impl From<PartError> for DiskError {
    fn from(e: PartError) -> Self {
        Self::Partition(e)
    }
}

impl From<FsVfsError> for DiskError {
    fn from(e: FsVfsError) -> Self {
        Self::Vfs(e)
    }
}

impl From<CopyError> for DiskError {
    fn from(e: CopyError) -> Self {
        Self::Copy(e)
    }
}

#[cfg(feature = "std")]
impl From<std::io::Error> for DiskError {
    fn from(e: std::io::Error) -> Self {
        Self::IO(RimIOError::from(e))
    }
}
