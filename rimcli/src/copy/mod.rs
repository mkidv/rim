// SPDX-License-Identifier: MIT

//! File copy subsystem module (unified VFS engine).

pub mod dry_run;
pub mod endpoint;
pub mod engine;
pub mod error;
pub mod options;
pub mod progress;
pub mod report;

pub use dry_run::DryRunVfs;
pub use endpoint::CopyEndpoint;
pub use engine::copy_vfs;
pub use error::{CopyError, CopyResult};
pub use options::{CopyOptions, MetadataPolicy, OverwritePolicy, UnsupportedMetadataPolicy};
pub use progress::{CopyEvent, ProgressCallback};
pub use report::{CopyReport, CopyWarning, CopyWarningKind};
