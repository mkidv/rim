// SPDX-License-Identifier: MIT

//! CLI file copy endpoint parsing and re-exports of the VFS copy engine.

pub mod endpoint;

pub use endpoint::CopyEndpoint;
pub use rimfs_core::vfs::{
    CopyError, CopyEvent, CopyOptions, CopyReport, CopyResult, CopyWarning, CopyWarningKind,
    DryRunVfs, MetadataPolicy, OverwritePolicy, ProgressCallback, UnsupportedMetadataPolicy,
    copy_vfs,
};
