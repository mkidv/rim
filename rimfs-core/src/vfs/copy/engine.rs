// SPDX-License-Identifier: MIT

//! VFS-native directory tree copying engine (`FsVfs` -> `FsVfsMut`).
//!
//! Uses single-pass `FsVfs::read_dir_entries` and path-native `FsVfsMut` mutations
//! with dynamic capability checks (`can_replace`, `case_sensitive`, `can_batch`, `can_read`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
};
#[cfg(feature = "std")]
use std::{collections::BTreeMap, time::Instant};

use rimio::prelude::{RimIOResult, RimRead};

use crate::resolver::attr::{FileAttributes, NodeKind};
use crate::utils::path_utils::{extract_name_from_path, is_wildcard, join_paths, strip_wildcard};
use crate::vfs::{FsVfs, FsVfsError, FsVfsMut, normalize_vfs_path};

use super::error::{CopyError, CopyResult};
use super::options::{CopyOptions, MetadataPolicy, OverwritePolicy, UnsupportedMetadataPolicy};
use super::progress::CopyEvent;
use super::report::{CopyReport, CopyWarning, CopyWarningKind};

struct ProgressReader<'a, R: RimRead + ?Sized, F: FnMut(u64, u64)> {
    inner: &'a mut R,
    total_size: u64,
    bytes_read: u64,
    on_chunk: F,
}

impl<'a, R: RimRead + ?Sized, F: FnMut(u64, u64)> RimRead for ProgressReader<'a, R, F> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        self.inner.read_at(offset, buf)?;
        self.bytes_read += buf.len() as u64;
        let current_pos = offset.saturating_add(buf.len() as u64).min(self.total_size);
        (self.on_chunk)(current_pos, self.total_size);
        Ok(())
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.total_size)
    }
}

struct CountingReader<'a, R: RimRead + ?Sized> {
    inner: &'a mut R,
    bytes_read: u64,
}

impl<'a, R: RimRead + ?Sized> RimRead for CountingReader<'a, R> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        self.inner.read_at(offset, buf)?;
        self.bytes_read += buf.len() as u64;
        Ok(())
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        self.inner.total_size()
    }
}

fn apply_metadata_policy(attr: &FileAttributes, policy: MetadataPolicy) -> FileAttributes {
    match policy {
        MetadataPolicy::PreserveAll => attr.clone(),
        MetadataPolicy::PreserveBasic => {
            let mut a = attr.clone();
            a.mode = None;
            a.uid = None;
            a.gid = None;
            a
        }
        MetadataPolicy::Strip => match attr.kind {
            NodeKind::Directory => FileAttributes::new_dir(),
            NodeKind::Symlink => FileAttributes::new_symlink(),
            _ => FileAttributes::new_file(),
        },
    }
}

fn ensure_dst_dir_hierarchy(dst: &mut dyn FsVfsMut, dst_dir: &str) -> CopyResult<()> {
    let norm = normalize_vfs_path(dst_dir).map_err(|e| CopyError::Vfs {
        path: dst_dir.to_string(),
        source: e,
    })?;
    if norm == "/" {
        return Ok(());
    }
    let mut cur = String::new();
    for seg in norm.trim_start_matches('/').split('/') {
        if seg.is_empty() {
            continue;
        }
        cur.push('/');
        cur.push_str(seg);
        match dst.create_dir(&cur, &FileAttributes::new_dir()) {
            Ok(()) | Err(FsVfsError::AlreadyExists) => {}
            Err(e) => {
                return Err(CopyError::Vfs {
                    path: cur,
                    source: e,
                });
            }
        }
    }
    Ok(())
}

/// Transfers a logical filesystem tree or entry from any [`FsVfs`] to any [`FsVfsMut`].
pub fn copy_vfs(
    src: &mut dyn FsVfs,
    dst: &mut dyn FsVfsMut,
    source_path: &str,
    dst_root: &str,
    options: &CopyOptions,
    mut progress: Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> CopyResult<CopyReport> {
    #[cfg(feature = "std")]
    let start_time = Instant::now();
    let mut report = CopyReport::default();

    let caps = dst.capabilities();
    if options.overwrite_policy == OverwritePolicy::Replace && !caps.can_replace {
        return Err(CopyError::UnsupportedFeature {
            path: source_path.to_string(),
            details: format!(
                "In-place entry replacement ('--overwrite replace') is unsupported on {}",
                dst.identifier()
            ),
        });
    }

    // Create-only sequential engines (TAR / ZIP / ISO9660): delegate directly to import_tree.
    if !caps.can_read {
        let counts = dst
            .import_tree(src, source_path, dst_root)
            .map_err(|e| CopyError::Vfs {
                path: dst_root.to_string(),
                source: e,
            })?;
        report.directories_created = counts.dirs as u64;
        report.files_copied = counts.files as u64;
        report.symlinks_created = counts.symlinks as u64;
        report.bytes_transferred = counts.bytes;
        #[cfg(feature = "std")]
        {
            report.duration = start_time.elapsed();
        }
        return Ok(report);
    }

    let mut effective_opts = options.clone();
    effective_opts.destination_case_sensitive = caps.case_sensitive;
    effective_opts.destination_supports_replace = caps.can_replace;

    let norm_dst = normalize_vfs_path(dst_root).map_err(|e| CopyError::Vfs {
        path: dst_root.to_string(),
        source: e,
    })?;

    let is_wild = is_wildcard(source_path);
    let base_path = if is_wild {
        strip_wildcard(source_path)
    } else {
        source_path
    };

    let root_stat = if is_wild || base_path.is_empty() || base_path == "/" {
        None
    } else {
        Some(src.stat(base_path).map_err(|e| CopyError::Vfs {
            path: base_path.to_string(),
            source: e,
        })?)
    };

    // Use batch mode when supported and not doing in-place replacement (FAT/exFAT batch disallow overwrite=true)
    let use_batch = caps.can_batch && effective_opts.overwrite_policy != OverwritePolicy::Replace;
    if use_batch {
        dst.begin_batch().map_err(|e| CopyError::Vfs {
            path: norm_dst.clone(),
            source: e,
        })?;
    }

    let copy_res = (|| -> CopyResult<()> {
        ensure_dst_dir_hierarchy(dst, &norm_dst)?;

        if is_wild || base_path.is_empty() || base_path == "/" {
            let lookup_path = if base_path.is_empty() { "/" } else { base_path };
            copy_dir_children(
                src,
                dst,
                lookup_path,
                &norm_dst,
                &effective_opts,
                &mut report,
                &mut progress,
            )?;
        } else if let Some(stat) = root_stat {
            let entry_name = extract_name_from_path(base_path);
            let child_dst = join_paths(&norm_dst, entry_name);
            copy_single_entry(
                src,
                dst,
                base_path,
                &child_dst,
                &stat.attr,
                stat.size,
                &effective_opts,
                &mut report,
                &mut progress,
            )?;
        }
        Ok(())
    })();

    if let Err(err) = copy_res {
        if use_batch {
            let _ = dst.abort_batch();
        }
        return Err(err);
    }

    if use_batch {
        dst.commit_batch().map_err(|e| CopyError::Vfs {
            path: norm_dst,
            source: e,
        })?;
    } else {
        dst.sync().map_err(|e| CopyError::Vfs {
            path: norm_dst,
            source: e,
        })?;
    }

    #[cfg(feature = "std")]
    {
        report.duration = start_time.elapsed();
    }
    Ok(report)
}

fn copy_dir_children(
    src: &mut dyn FsVfs,
    dst: &mut dyn FsVfsMut,
    src_dir: &str,
    dst_dir: &str,
    options: &CopyOptions,
    report: &mut CopyReport,
    progress: &mut Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> CopyResult<()> {
    let entries = src.read_dir_entries(src_dir).map_err(|e| CopyError::Vfs {
        path: src_dir.to_string(),
        source: e,
    })?;

    let mut seen: BTreeMap<String, String> = BTreeMap::new();

    for entry in entries {
        if !options.destination_case_sensitive && options.detect_case_collisions {
            let lower = entry.name.to_lowercase();
            if let Some(existing) = seen.get(&lower) {
                match options.overwrite_policy {
                    OverwritePolicy::Error => {
                        return Err(CopyError::CaseCollision {
                            directory: src_dir.to_string(),
                            entry: entry.name.clone(),
                            existing: existing.clone(),
                        });
                    }
                    OverwritePolicy::Skip => {
                        let warning = CopyWarning::new(
                            CopyWarningKind::CaseCollision {
                                directory: src_dir.to_string(),
                                entry: entry.name.clone(),
                                existing: existing.clone(),
                            },
                            format!(
                                "Case collision in '{src_dir}': '{}' conflicts with '{existing}'; skipping to prevent data loss",
                                entry.name
                            ),
                        );
                        if let Some(p) = progress.as_deref_mut() {
                            p(CopyEvent::Warning { warning: &warning });
                        }
                        report.warnings.push(warning);
                        report.files_skipped += 1;
                        continue;
                    }
                    OverwritePolicy::Replace => {
                        let warning = CopyWarning::new(
                            CopyWarningKind::CaseCollision {
                                directory: src_dir.to_string(),
                                entry: entry.name.clone(),
                                existing: existing.clone(),
                            },
                            format!(
                                "Case collision in '{src_dir}': '{}' conflicts with '{existing}'; replacing",
                                entry.name
                            ),
                        );
                        if let Some(p) = progress.as_deref_mut() {
                            p(CopyEvent::Warning { warning: &warning });
                        }
                        report.warnings.push(warning);
                    }
                }
            } else {
                seen.insert(lower, entry.name.clone());
            }
        }

        let child_src = join_paths(src_dir, &entry.name);
        let child_dst = join_paths(dst_dir, &entry.name);
        copy_single_entry(
            src,
            dst,
            &child_src,
            &child_dst,
            &entry.stat.attr,
            entry.stat.size,
            options,
            report,
            progress,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn copy_single_entry(
    src: &mut dyn FsVfs,
    dst: &mut dyn FsVfsMut,
    src_path: &str,
    dst_path: &str,
    attr: &FileAttributes,
    size_hint: Option<u64>,
    options: &CopyOptions,
    report: &mut CopyReport,
    progress: &mut Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> CopyResult<()> {
    let eff_attr = apply_metadata_policy(attr, options.metadata_policy);

    if attr.is_dir() {
        if let Some(p) = progress.as_deref_mut() {
            p(CopyEvent::StartingDirectory { path: src_path });
        }
        match dst.create_dir(dst_path, &eff_attr) {
            Ok(()) => {
                report.directories_created += 1;
            }
            Err(FsVfsError::AlreadyExists) => {}
            Err(e) => {
                return Err(CopyError::Vfs {
                    path: dst_path.to_string(),
                    source: e,
                });
            }
        }
        copy_dir_children(src, dst, src_path, dst_path, options, report, progress)?;
        return Ok(());
    }

    if attr.is_symlink() {
        let target = src.read_link(src_path).map_err(|e| CopyError::Vfs {
            path: src_path.to_string(),
            source: e,
        })?;
        if dst.capabilities().supports_symlinks {
            match dst.write_symlink(dst_path, &target, &eff_attr) {
                Ok(()) => {
                    report.symlinks_created += 1;
                    if let Some(p) = progress.as_deref_mut() {
                        p(CopyEvent::CreatedSymlink {
                            path: src_path,
                            target: &target,
                        });
                    }
                    return Ok(());
                }
                Err(FsVfsError::AlreadyExists) => match options.overwrite_policy {
                    OverwritePolicy::Skip => {
                        report.files_skipped += 1;
                        return Ok(());
                    }
                    OverwritePolicy::Error | OverwritePolicy::Replace => {
                        return Err(CopyError::DestinationExists {
                            path: dst_path.to_string(),
                        });
                    }
                },
                Err(FsVfsError::Unsupported(_)) => {}
                Err(e) => {
                    return Err(CopyError::Vfs {
                        path: dst_path.to_string(),
                        source: e,
                    });
                }
            }
        }

        let msg = format!(
            "Symlink copy at '{src_path}' is not supported by destination VFS '{}'",
            dst.identifier()
        );
        match options.unsupported_policy {
            UnsupportedMetadataPolicy::Error => {
                return Err(CopyError::UnsupportedFeature {
                    path: src_path.to_string(),
                    details: msg,
                });
            }
            UnsupportedMetadataPolicy::Warn => {
                let warning = CopyWarning::new(
                    CopyWarningKind::UnsupportedSymlink {
                        path: src_path.to_string(),
                        target,
                        reason: msg.clone(),
                    },
                    msg,
                );
                if let Some(p) = progress.as_deref_mut() {
                    p(CopyEvent::Warning { warning: &warning });
                }
                report.warnings.push(warning);
                report.files_skipped += 1;
                return Ok(());
            }
            UnsupportedMetadataPolicy::Ignore => {
                report.files_skipped += 1;
                return Ok(());
            }
        }
    }

    // Regular file
    let mut reader = src.open_file(src_path).map_err(|e| CopyError::Vfs {
        path: src_path.to_string(),
        source: e,
    })?;
    let size = match size_hint {
        Some(s) => s,
        None => reader.total_size().map_err(|e| CopyError::Vfs {
            path: src_path.to_string(),
            source: FsVfsError::IO(e),
        })?,
    };

    if let Some(p) = progress.as_deref_mut() {
        p(CopyEvent::StartingFile {
            path: src_path,
            size,
        });
    }

    let overwrite = options.overwrite_policy == OverwritePolicy::Replace;
    let write_res = if let Some(p) = progress.as_deref_mut() {
        let mut pr = ProgressReader {
            inner: reader.as_mut(),
            total_size: size,
            bytes_read: 0,
            on_chunk: |bytes_written, total_bytes| {
                p(CopyEvent::FileProgress {
                    path: src_path,
                    bytes_written,
                    total_bytes,
                });
            },
        };
        let res = dst.write_file(dst_path, &mut pr, size, &eff_attr, overwrite);
        let bytes = pr.bytes_read;
        res.map(|()| bytes)
    } else {
        let mut cr = CountingReader {
            inner: reader.as_mut(),
            bytes_read: 0,
        };
        let res = dst.write_file(dst_path, &mut cr, size, &eff_attr, overwrite);
        let bytes = cr.bytes_read;
        res.map(|()| bytes)
    };

    match write_res {
        Ok(bytes_written) => {
            report.files_copied += 1;
            report.bytes_transferred += bytes_written;
            if let Some(p) = progress.as_deref_mut() {
                p(CopyEvent::FinishedFile {
                    path: src_path,
                    size: bytes_written,
                });
            }
            Ok(())
        }
        Err(FsVfsError::AlreadyExists) => match options.overwrite_policy {
            OverwritePolicy::Skip => {
                report.files_skipped += 1;
                Ok(())
            }
            OverwritePolicy::Error | OverwritePolicy::Replace => {
                Err(CopyError::DestinationExists {
                    path: dst_path.to_string(),
                })
            }
        },
        Err(e) => Err(CopyError::Vfs {
            path: dst_path.to_string(),
            source: e,
        }),
    }
}
