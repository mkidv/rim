// SPDX-License-Identifier: MIT

//! Error types and result aliases for the unified VFS layer.

use core::fmt;

use rimio::errors::RimIOError;

use crate::errors::{
    FsAllocatorError, FsCheckerError, FsCursorError, FsError, FsInjectorError, FsParsingError,
    FsResolverError,
};

/// Result alias for VFS operations.
pub type FsVfsResult<T = ()> = Result<T, FsVfsError>;

/// Errors returned by [`crate::vfs::FsVfs`], [`crate::vfs::FsVfsMut`], and [`crate::vfs::FsDriver`].
///
/// Note: the error variant alone does **not** determine whether a mutable session remains valid.
/// Callers must check [`crate::vfs::FsVfsMut::mutation_state`] / [`crate::vfs::FsVfsMut::is_poisoned`]
/// after a failed mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsVfsError {
    /// Entry does not exist at the requested path.
    NotFound,
    /// Target entry already exists and overwrite was not permitted.
    AlreadyExists,
    /// A path component or target was expected to be a directory, but is not.
    NotADirectory,
    /// Target is a directory where a file or non-directory was expected.
    IsADirectory,
    /// Directory is not empty and cannot be removed non-recursively.
    DirectoryNotEmpty,
    /// Volume or backend was opened read-only or does not allow mutations.
    ReadOnly,
    /// Operation or feature is not supported by this filesystem or instance.
    Unsupported(&'static str),
    /// Path syntax or target argument is invalid.
    InvalidPath(&'static str),
    /// Underlying I/O error (preserves `RimIOError::StdIo` kind and OS code).
    IO(RimIOError),
    /// On-disk metadata or structure is corrupted or inconsistent.
    Corrupted(&'static str),
    /// Volume has insufficient free space / units for the requested mutation.
    OutOfSpace,
    /// Session was poisoned by an earlier critical error and cannot continue.
    Poisoned,
    /// Invalid batch/mutation lifecycle transition (e.g. nested batch, commit without batch).
    InvalidState(&'static str),
    /// No registered driver matched the volume during probing.
    UnrecognizedFormat,
}

impl FsVfsError {
    pub fn msg(&self) -> &'static str {
        match self {
            FsVfsError::NotFound => "Entry not found",
            FsVfsError::AlreadyExists => "Entry already exists",
            FsVfsError::NotADirectory => "Not a directory",
            FsVfsError::IsADirectory => "Is a directory",
            FsVfsError::DirectoryNotEmpty => "Directory not empty",
            FsVfsError::ReadOnly => "Volume is read-only",
            FsVfsError::Unsupported(msg) => msg,
            FsVfsError::InvalidPath(msg) => msg,
            FsVfsError::IO(_) => "IO error",
            FsVfsError::Corrupted(msg) => msg,
            FsVfsError::OutOfSpace => "Out of space",
            FsVfsError::Poisoned => "VFS session is poisoned; discard and inspect volume",
            FsVfsError::InvalidState(msg) => msg,
            FsVfsError::UnrecognizedFormat => "Unrecognized filesystem format",
        }
    }
}

impl fmt::Display for FsVfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsVfsError::IO(io) => write!(f, "IO error: {io}"),
            _ => write!(f, "{}", self.msg()),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for FsVfsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FsVfsError::IO(e) => Some(e),
            _ => None,
        }
    }
}

impl From<RimIOError> for FsVfsError {
    fn from(e: RimIOError) -> Self {
        FsVfsError::IO(e)
    }
}

#[cfg(feature = "std")]
impl From<std::io::Error> for FsVfsError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound => FsVfsError::NotFound,
            std::io::ErrorKind::AlreadyExists => FsVfsError::AlreadyExists,
            std::io::ErrorKind::NotADirectory => FsVfsError::NotADirectory,
            std::io::ErrorKind::IsADirectory => FsVfsError::IsADirectory,
            std::io::ErrorKind::DirectoryNotEmpty => FsVfsError::DirectoryNotEmpty,
            std::io::ErrorKind::ReadOnlyFilesystem => FsVfsError::ReadOnly,
            std::io::ErrorKind::StorageFull => FsVfsError::OutOfSpace,
            _ => FsVfsError::IO(RimIOError::from(e)),
        }
    }
}

impl From<FsParsingError> for FsVfsError {
    fn from(e: FsParsingError) -> Self {
        match e {
            FsParsingError::IO(io) => FsVfsError::IO(io),
            FsParsingError::Unsupported => FsVfsError::Unsupported("Unsupported entry"),
            FsParsingError::Corrupted => FsVfsError::Corrupted("Corrupted filesystem entry"),
            FsParsingError::Invalid(msg) | FsParsingError::Other(msg) => FsVfsError::Corrupted(msg),
        }
    }
}

impl From<FsCursorError> for FsVfsError {
    fn from(e: FsCursorError) -> Self {
        match e {
            FsCursorError::IO(io) => FsVfsError::IO(io),
            FsCursorError::Parsing(p) => FsVfsError::from(p),
            FsCursorError::InvalidCluster(_) => FsVfsError::Corrupted("Invalid cluster in chain"),
            FsCursorError::LoopDetected => FsVfsError::Corrupted("Loop detected in cluster chain"),
            FsCursorError::UnsupportedEntrySize => {
                FsVfsError::Unsupported("Unsupported FAT entry size")
            }
            FsCursorError::Other(msg) => FsVfsError::Corrupted(msg),
        }
    }
}

impl From<FsResolverError> for FsVfsError {
    fn from(e: FsResolverError) -> Self {
        match e {
            FsResolverError::IO(io) => FsVfsError::IO(io),
            FsResolverError::Parsing(p) => FsVfsError::from(p),
            FsResolverError::Cursor(c) => FsVfsError::from(c),
            FsResolverError::NotFound => FsVfsError::NotFound,
            FsResolverError::Unsupported => FsVfsError::Unsupported("Unsupported VFS operation"),
            FsResolverError::Invalid(msg) => match msg {
                "Not a directory" => FsVfsError::NotADirectory,
                "Not a file" => FsVfsError::IsADirectory,
                _ => FsVfsError::InvalidPath(msg),
            },
            FsResolverError::Other(msg) => FsVfsError::Corrupted(msg),
        }
    }
}

impl From<FsCheckerError> for FsVfsError {
    fn from(e: FsCheckerError) -> Self {
        match e {
            FsCheckerError::IO(io) => FsVfsError::IO(io),
            FsCheckerError::Parsing(p) => FsVfsError::from(p),
            FsCheckerError::Cursor(c) => FsVfsError::from(c),
            FsCheckerError::Feature(f) => FsVfsError::Unsupported(f.msg()),
            FsCheckerError::Invalid(msg) | FsCheckerError::Other(msg) => FsVfsError::Corrupted(msg),
        }
    }
}

impl From<FsAllocatorError> for FsVfsError {
    fn from(e: FsAllocatorError) -> Self {
        match e {
            FsAllocatorError::IO(io) => FsVfsError::IO(io),
            FsAllocatorError::OutOfBlocks => FsVfsError::OutOfSpace,
            FsAllocatorError::InvalidSize => FsVfsError::InvalidPath("Invalid allocation size"),
            FsAllocatorError::Other(msg) => FsVfsError::Corrupted(msg),
        }
    }
}

impl From<FsInjectorError> for FsVfsError {
    fn from(e: FsInjectorError) -> Self {
        match e {
            FsInjectorError::IO(io) => FsVfsError::IO(io),
            FsInjectorError::Allocator(FsAllocatorError::OutOfBlocks) => FsVfsError::OutOfSpace,
            FsInjectorError::Allocator(FsAllocatorError::IO(io)) => FsVfsError::IO(io),
            FsInjectorError::Allocator(a) => FsVfsError::Corrupted(a.msg()),
            FsInjectorError::Resolver(r) => FsVfsError::from(r),
            FsInjectorError::Unsupported(msg) => FsVfsError::Unsupported(msg),
            FsInjectorError::Invalid(msg) => FsVfsError::InvalidPath(msg),
            FsInjectorError::Other(msg) => FsVfsError::Corrupted(msg),
            _ => FsVfsError::Corrupted(e.msg()),
        }
    }
}

impl From<FsVfsError> for FsInjectorError {
    fn from(e: FsVfsError) -> Self {
        match e {
            FsVfsError::IO(io) => FsInjectorError::IO(io),
            FsVfsError::Unsupported(msg) => FsInjectorError::Unsupported(msg),
            FsVfsError::NotFound => FsInjectorError::Resolver(FsResolverError::NotFound),
            other => FsInjectorError::Invalid(other.msg()),
        }
    }
}

impl From<FsError> for FsVfsError {
    fn from(e: FsError) -> Self {
        match e {
            FsError::IO(io) => FsVfsError::IO(io),
            FsError::Parsing(p) => FsVfsError::from(p),
            FsError::Resolver(r) => FsVfsError::from(r),
            FsError::Checker(c) => FsVfsError::from(c),
            FsError::Cursor(c) => FsVfsError::from(c),
            FsError::Invalid(msg) | FsError::Other(msg) => FsVfsError::Corrupted(msg),
            _ => FsVfsError::Corrupted(e.msg()),
        }
    }
}
