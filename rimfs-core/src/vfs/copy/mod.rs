// SPDX-License-Identifier: MIT

//! VFS-native directory tree copying engine (`FsVfs` -> `FsVfsMut`, `no_std + alloc`).

pub mod engine;
pub mod error;
pub mod options;
pub mod progress;
pub mod report;

pub use engine::copy_vfs;
pub use error::{CopyError, CopyResult};
pub use options::{CopyOptions, MetadataPolicy, OverwritePolicy, UnsupportedMetadataPolicy};
pub use progress::{CopyEvent, ProgressCallback};
pub use report::{CopyReport, CopyWarning, CopyWarningKind};
