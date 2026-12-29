// SPDX-License-Identifier: MIT

//! High-level transfer helpers built on [`DiskSession`] and [`rimfs::core::vfs::copy_vfs`].

#[cfg(feature = "std")]
use std::path::Path;

use rimfs::core::vfs::{CopyEvent, CopyOptions, CopyReport, copy_vfs};
#[cfg(feature = "std")]
use rimfs::core::vfs::{DryRunVfs, StdVfs};

use crate::error::DiskResult;
use crate::session::DiskSession;

/// Copies a file or directory tree between two [`DiskSession`] instances.
#[allow(clippy::too_many_arguments)]
pub fn copy_between_sessions(
    src_session: &mut DiskSession<'_>,
    src_partition: Option<usize>,
    src_path: &str,
    dst_session: &mut DiskSession<'_>,
    dst_partition: Option<usize>,
    dst_path: &str,
    options: &CopyOptions,
    progress: Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> DiskResult<CopyReport> {
    src_session.with_vfs_read(src_partition, |src_vfs| {
        dst_session.with_vfs_mut(dst_partition, |dst_vfs| {
            Ok(copy_vfs(
                src_vfs, dst_vfs, src_path, dst_path, options, progress,
            )?)
        })
    })
}

/// Copies a host file or directory tree into a writable/sandbox [`DiskSession`].
#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
pub fn copy_from_host(
    host_root: impl AsRef<Path>,
    src_path: &str,
    dst_session: &mut DiskSession<'_>,
    dst_partition: Option<usize>,
    dst_path: &str,
    options: &CopyOptions,
    progress: Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> DiskResult<CopyReport> {
    let mut src_vfs = StdVfs::rooted(host_root.as_ref());
    dst_session.with_vfs_mut(dst_partition, |dst_vfs| {
        Ok(copy_vfs(
            &mut src_vfs,
            dst_vfs,
            src_path,
            dst_path,
            options,
            progress,
        )?)
    })
}

/// Copies a file or directory tree from a [`DiskSession`] to a host directory
/// (using [`DryRunVfs`] when `dry_run` is `true`).
#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
pub fn copy_to_host(
    src_session: &mut DiskSession<'_>,
    src_partition: Option<usize>,
    src_path: &str,
    host_root: impl AsRef<Path>,
    dst_path: &str,
    dry_run: bool,
    options: &CopyOptions,
    progress: Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> DiskResult<CopyReport> {
    src_session.with_vfs_read(src_partition, |src_vfs| {
        if dry_run {
            let mut dst_vfs = DryRunVfs::new(host_root.as_ref());
            Ok(copy_vfs(
                src_vfs,
                &mut dst_vfs,
                src_path,
                dst_path,
                options,
                progress,
            )?)
        } else {
            let mut dst_vfs = StdVfs::rooted_mut(host_root.as_ref());
            Ok(copy_vfs(
                src_vfs,
                &mut dst_vfs,
                src_path,
                dst_path,
                options,
                progress,
            )?)
        }
    })
}
