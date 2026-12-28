// SPDX-License-Identifier: MIT

//! Error types for the rimio I/O abstraction layer.

use core::fmt;

/// Result type for RimIO operations.
pub type RimIOResult<T = ()> = core::result::Result<T, RimIOError>;

/// Error type for RimIO operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RimIOError {
    Other(&'static str),
    Invalid(&'static str),
    OutOfBounds,
    Unsupported,
    InvalidBuffer,
    /// An error reported by a standard-library I/O backend. Retains the
    /// portable error kind and the native OS error code, when one exists.
    #[cfg(feature = "std")]
    StdIo {
        kind: std::io::ErrorKind,
        raw_os_error: Option<i32>,
    },
}

impl RimIOError {
    pub fn msg(&self) -> &'static str {
        match self {
            RimIOError::Other(msg) => msg,
            RimIOError::Invalid(msg) => msg,
            RimIOError::OutOfBounds => "Out of bounds",
            RimIOError::Unsupported => "Unsupported operation",
            RimIOError::InvalidBuffer => "Invalid or insufficient buffer",
            #[cfg(feature = "std")]
            RimIOError::StdIo { kind, .. } => match kind {
                std::io::ErrorKind::StorageFull => "Storage full",
                std::io::ErrorKind::QuotaExceeded => "Storage quota exceeded",
                std::io::ErrorKind::ReadOnlyFilesystem => "Read-only filesystem",
                std::io::ErrorKind::FileTooLarge => "File too large",
                std::io::ErrorKind::PermissionDenied => "Permission denied",
                std::io::ErrorKind::NotFound => "Not found",
                std::io::ErrorKind::AlreadyExists => "Already exists",
                std::io::ErrorKind::Interrupted => "Operation interrupted",
                std::io::ErrorKind::TimedOut => "Operation timed out",
                std::io::ErrorKind::WouldBlock => "Operation would block",
                std::io::ErrorKind::InvalidInput => "Invalid input",
                std::io::ErrorKind::InvalidData => "Invalid data",
                _ => "System I/O error",
            },
        }
    }
}

impl From<&'static str> for RimIOError {
    #[inline]
    fn from(msg: &'static str) -> Self {
        RimIOError::Other(msg)
    }
}

impl fmt::Display for RimIOError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(feature = "std")]
        if let RimIOError::StdIo { kind, raw_os_error } = self {
            return match raw_os_error {
                Some(code) => write!(f, "{kind}: {}", std::io::Error::from_raw_os_error(*code)),
                None => write!(f, "{kind}"),
            };
        }
        write!(f, "{}", self.msg())
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RimIOError {}
