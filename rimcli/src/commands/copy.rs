// SPDX-License-Identifier: MIT

//! CLI command to copy files between host and disk image filesystems via unified VFS.

use std::fs::OpenOptions;
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};

use rimfs::core::vfs::{FsVfs, StdVfs};
use rimio::RimIO;
use rimio::prelude::{BoundedRimIO, OverlayRimIO, StdRimIO};

use crate::copy::{
    CopyEndpoint, CopyEvent, CopyOptions, CopyReport, DryRunVfs, MetadataPolicy, OverwritePolicy,
    UnsupportedMetadataPolicy, copy_vfs,
};
use crate::ui::format::pretty_bytes;

#[derive(Debug, Clone, Copy)]
pub struct SparseStats {
    pub allocated_bytes: u64,
    pub allocated_pages: usize,
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    source: String,
    destination: String,
    src_path: String,
    metadata: String,
    unsupported: String,
    overwrite: Option<String>,
    dry_run: bool,
    no_detect_case_collisions: bool,
    verbose: u8,
    quiet: bool,
) -> anyhow::Result<()> {
    let src_endpoint = CopyEndpoint::parse(&source)?;
    let dst_endpoint = CopyEndpoint::parse(&destination)?;

    // Precedence between endpoint internal path and legacy `--src-path`
    let effective_src = if src_endpoint.internal_path != "/" && src_path != "/" {
        if src_endpoint.internal_path != src_path {
            anyhow::bail!(
                "Conflicting source paths specified: endpoint internal path is '{}' but '--src-path' is '{}'. Specify the subpath either in the endpoint syntax or via '--src-path', not both with different values.",
                src_endpoint.internal_path,
                src_path
            );
        }
        src_endpoint.internal_path.clone()
    } else if src_endpoint.internal_path != "/" {
        src_endpoint.internal_path.clone()
    } else {
        src_path
    };

    let default_overwrite = if !dst_endpoint.is_explicit_image
        && (!dst_endpoint.host_path.exists() || dst_endpoint.host_path.is_dir())
    {
        OverwritePolicy::Replace
    } else {
        OverwritePolicy::Error
    };

    let overwrite_policy = match overwrite.as_deref() {
        Some(s) => OverwritePolicy::from_str(s).map_err(|e| anyhow::anyhow!("{e}"))?,
        None => default_overwrite,
    };

    let options = CopyOptions {
        metadata_policy: MetadataPolicy::from_str(&metadata).map_err(|e| anyhow::anyhow!("{e}"))?,
        unsupported_policy: UnsupportedMetadataPolicy::from_str(&unsupported)
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        overwrite_policy,
        detect_case_collisions: !no_detect_case_collisions,
        destination_case_sensitive: true,
        destination_supports_replace: true,
    };

    if !quiet {
        println!(
            "{}",
            format!("📋 Logical Filesystem Copy: {source} ➔ {destination}")
                .bold()
                .cyan()
        );
        if dry_run {
            println!(
                "  {}",
                "🔎 DRY-RUN MODE: Simulation only, no data will be written to destination"
                    .yellow()
                    .bold()
            );
        }
        if verbose > 0 {
            println!("  Metadata Policy    : {:?}", options.metadata_policy);
            println!("  Unsupported Policy : {:?}", options.unsupported_policy);
            println!("  Overwrite Policy   : {:?}", options.overwrite_policy);
            println!("  Case Collisions    : {}", options.detect_case_collisions);
            println!("  Dry-run            : {}", dry_run);
        }
    }

    let pb = if !quiet {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::default_spinner()
                .template("{spinner:.green} [{elapsed_precise}] {msg}")
                .unwrap(),
        );
        bar.enable_steady_tick(std::time::Duration::from_millis(100));
        Some(bar)
    } else {
        None
    };

    let mut progress_callback = |event: CopyEvent<'_>| match event {
        CopyEvent::StartingFile { path, size } => {
            if let Some(bar) = &pb {
                bar.set_message(format!("Copying {path} ({})", pretty_bytes(size)));
            }
        }
        CopyEvent::StartingDirectory { path } => {
            if let Some(bar) = &pb {
                bar.set_message(format!("Entering directory {path}"));
            }
        }
        CopyEvent::Warning { warning } if !quiet => {
            eprintln!(
                "{} {}",
                "⚠️ [WARN]".yellow().bold(),
                warning.message.yellow()
            );
        }
        _ => {}
    };

    // Case 1: Host directory source
    if src_endpoint.host_path.is_dir() {
        if src_endpoint.partition.is_some() {
            anyhow::bail!(
                "Partition selector cannot be used on a host directory: {}",
                src_endpoint.host_path.display()
            );
        }
        let mut src_vfs = StdVfs::new();
        let src_str = src_endpoint.host_path.to_string_lossy().to_string();
        let resolved_src = if effective_src == "/" {
            format!("{src_str}/*")
        } else if effective_src.starts_with('/') {
            format!("{src_str}{effective_src}")
        } else {
            format!("{src_str}/{effective_src}")
        };
        let (report, stats) = dispatch_destination(
            &dst_endpoint,
            &mut src_vfs,
            &resolved_src,
            &options,
            dry_run,
            Some(&mut progress_callback),
        )?;
        finish_report(report, quiet, pb, dry_run, stats);
        return Ok(());
    }

    // Case 2: Source file — probe as disk image / archive via FsRegistry, else fallback to host file
    let mut file = OpenOptions::new()
        .read(true)
        .write(false)
        .open(&src_endpoint.host_path)
        .with_context(|| {
            format!(
                "Failed to open source file: {}",
                src_endpoint.host_path.display()
            )
        })?;

    let mut std_io = StdRimIO::new(&mut file);
    let mut image_io = rimimg::open_image_io(&mut std_io).with_context(|| {
        format!(
            "Failed to open source image container: {}",
            src_endpoint.host_path.display()
        )
    })?;

    let (part_offset, part_len) = resolve_partition_bounds(
        &mut image_io,
        &src_endpoint.host_path,
        src_endpoint.partition,
    )?;

    let hint = src_endpoint
        .host_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let registry = rimfs::default_registry();

    let bounded = BoundedRimIO::new(&mut image_io, part_offset, part_len);
    match registry.open_read(Box::new(bounded), hint.as_deref()) {
        Ok(mut src_vfs) => {
            let (report, stats) = dispatch_destination(
                &dst_endpoint,
                src_vfs.as_mut(),
                &effective_src,
                &options,
                dry_run,
                Some(&mut progress_callback),
            )?;
            finish_report(report, quiet, pb, dry_run, stats);
            Ok(())
        }
        Err(_) if src_endpoint.is_explicit_image => {
            anyhow::bail!(
                "Source '{}' was specified as an image or partition, but no recognized filesystem or archive was found",
                src_endpoint.host_path.display()
            );
        }
        Err(_) => {
            // Fallback: single regular host file
            let mut src_vfs = StdVfs::new();
            let src_file_str = src_endpoint.host_path.to_string_lossy().to_string();
            let (report, stats) = dispatch_destination(
                &dst_endpoint,
                &mut src_vfs,
                &src_file_str,
                &options,
                dry_run,
                Some(&mut progress_callback),
            )?;
            finish_report(report, quiet, pb, dry_run, stats);
            Ok(())
        }
    }
}

fn resolve_partition_bounds(
    io: &mut dyn RimIO,
    path: &Path,
    partition_selector: Option<usize>,
) -> anyhow::Result<(u64, u64)> {
    let total_len = io.total_size().unwrap_or(0);
    match rimpart::scan_disk_with_sector(io, 512) {
        Ok(scan) if !scan.partitions.is_empty() => {
            if let Some(idx) = partition_selector {
                if idx == 0 || idx > scan.partitions.len() {
                    let max_p = scan.partitions.len();
                    anyhow::bail!(
                        "Partition {idx} does not exist in image '{}' (available partitions: 1..={max_p})",
                        path.display()
                    );
                }
                let part = &scan.partitions[idx - 1];
                Ok((part.start_lba * scan.sector_size, part.size_bytes))
            } else if scan.partitions.len() == 1 {
                let part = &scan.partitions[0];
                Ok((part.start_lba * scan.sector_size, part.size_bytes))
            } else {
                let mut parts_desc = Vec::new();
                for (i, p) in scan.partitions.iter().enumerate() {
                    let num = i + 1;
                    let name = if p.name.is_empty() {
                        "unnamed"
                    } else {
                        &p.name
                    };
                    parts_desc.push(format!(
                        "  [{num}] {name} (type: {}, size: {} bytes)",
                        p.kind, p.size_bytes
                    ));
                }
                anyhow::bail!(
                    "Image '{}' contains {} partitions, but no partition was specified.\nSpecify a partition with '<image>:<partition_number>:<path>' (e.g. {}:1:/).\nAvailable partitions:\n{}",
                    path.display(),
                    scan.partitions.len(),
                    path.display(),
                    parts_desc.join("\n")
                );
            }
        }
        Ok(_) => {
            if let Some(idx) = partition_selector {
                anyhow::bail!(
                    "Partition {idx} was specified, but image '{}' contains no partition table (image is unpartitioned)",
                    path.display()
                );
            }
            Ok((0, total_len))
        }
        Err(_) => {
            if let Some(idx) = partition_selector {
                anyhow::bail!(
                    "Partition {idx} was specified, but image '{}' does not have a valid partition table",
                    path.display()
                );
            }
            Ok((0, total_len))
        }
    }
}

fn dispatch_destination(
    dst_endpoint: &CopyEndpoint,
    src_vfs: &mut dyn FsVfs,
    src_path: &str,
    options: &CopyOptions,
    is_dry_run: bool,
    progress: Option<&mut dyn FnMut(CopyEvent<'_>)>,
) -> anyhow::Result<(CopyReport, Option<SparseStats>)> {
    // Host directory destination
    if !dst_endpoint.is_explicit_image
        && (!dst_endpoint.host_path.exists() || dst_endpoint.host_path.is_dir())
    {
        if dst_endpoint.partition.is_some() {
            anyhow::bail!(
                "Partition selector cannot be used with host filesystem destination '{}'",
                dst_endpoint.host_path.display()
            );
        }

        let target_dir = if dst_endpoint.internal_path == "/" {
            dst_endpoint.host_path.clone()
        } else {
            dst_endpoint
                .host_path
                .join(dst_endpoint.internal_path.trim_start_matches('/'))
        };

        if is_dry_run {
            let mut dst_vfs = DryRunVfs::new(&target_dir);
            let report = copy_vfs(src_vfs, &mut dst_vfs, src_path, "/", options, progress)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok((report, None));
        }

        std::fs::create_dir_all(&target_dir).with_context(|| {
            format!(
                "Failed to create destination directory '{}'",
                target_dir.display()
            )
        })?;
        let mut dst_vfs = StdVfs::rooted_mut(&target_dir);
        let report = copy_vfs(src_vfs, &mut dst_vfs, src_path, "/", options, progress)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok((report, None));
    }

    // Image / archive destination
    if !dst_endpoint.host_path.exists() {
        anyhow::bail!(
            "Destination image file '{}' does not exist",
            dst_endpoint.host_path.display()
        );
    }

    // Support non-destructive archive editing (ZIP, TAR, ISO 9660) via DiskSession::edit_archive_file
    if dst_endpoint.partition.is_none()
        && let Ok(mut session) = rimdisk::DiskSession::open(
            &dst_endpoint.host_path,
            if is_dry_run {
                rimdisk::SessionMode::ReadOnly
            } else {
                rimdisk::SessionMode::ReadWrite
            },
        )
        && !session.is_partitioned()
        && session.is_archive(None)
    {
        let mut copy_report = None;
        let mut copy_err: Option<anyhow::Error> = None;
        let run_copy = |dst_vfs: &mut dyn rimfs::core::vfs::FsVfsMut| -> rimdisk::DiskResult<()> {
            match copy_vfs(
                src_vfs,
                dst_vfs,
                src_path,
                &dst_endpoint.internal_path,
                options,
                progress,
            ) {
                Ok(rep) => {
                    copy_report = Some(rep);
                    Ok(())
                }
                Err(e) => {
                    copy_err = Some(anyhow::anyhow!("{e}"));
                    Err(rimdisk::DiskError::Unsupported("archive copy failed"))
                }
            }
        };
        let res = if is_dry_run {
            struct DiscardRimIO {
                len: u64,
            }
            impl rimio::RimRead for DiscardRimIO {
                fn read_at(&mut self, _: u64, buf: &mut [u8]) -> rimio::RimIOResult {
                    buf.fill(0);
                    Ok(())
                }
                fn total_size(&mut self) -> rimio::RimIOResult<u64> {
                    Ok(self.len)
                }
            }
            impl rimio::RimWrite for DiscardRimIO {
                fn write_at(&mut self, offset: u64, data: &[u8]) -> rimio::RimIOResult {
                    self.len = self.len.max(offset.saturating_add(data.len() as u64));
                    Ok(())
                }
                fn flush(&mut self) -> rimio::RimIOResult {
                    Ok(())
                }
            }
            impl RimIO for DiscardRimIO {
                fn set_offset(&mut self, _: u64) -> u64 {
                    0
                }
                fn partition_offset(&self) -> u64 {
                    0
                }
            }
            let mut discard = DiscardRimIO { len: 0 };
            session.edit_archive_to(None, &mut discard, |dst_vfs| run_copy(dst_vfs))
        } else {
            session.edit_archive_file(|dst_vfs| run_copy(dst_vfs))
        };
        if let Some(err) = copy_err {
            return Err(err);
        }
        res.map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok((copy_report.unwrap_or_default(), None));
    }

    let mut file = OpenOptions::new()
        .read(true)
        .write(!is_dry_run)
        .open(&dst_endpoint.host_path)
        .with_context(|| {
            format!(
                "Failed to open destination image '{}'",
                dst_endpoint.host_path.display()
            )
        })?;

    let mut std_io = StdRimIO::new(&mut file);
    let mut image_io = rimimg::open_image_io(&mut std_io)?;
    let raw_len = image_io.raw_len();
    let hint = dst_endpoint
        .host_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let registry = rimfs::default_registry();

    if is_dry_run {
        let mut cow_io = OverlayRimIO::new(&mut image_io, raw_len);
        let (off, len) =
            resolve_partition_bounds(&mut cow_io, &dst_endpoint.host_path, dst_endpoint.partition)?;
        let report = {
            let bounded = BoundedRimIO::new(&mut cow_io, off, len);
            let mut dst_vfs = registry
                .open_mut(Box::new(bounded), hint.as_deref())
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Destination file '{}' is not a recognized or supported filesystem image: {e}",
                        dst_endpoint.host_path.display()
                    )
                })?;
            copy_vfs(
                src_vfs,
                dst_vfs.as_mut(),
                src_path,
                &dst_endpoint.internal_path,
                options,
                progress,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?
        };
        let stats = Some(SparseStats {
            allocated_bytes: cow_io.allocated_bytes(),
            allocated_pages: cow_io.allocated_pages(),
        });
        Ok((report, stats))
    } else {
        let (off, len) = resolve_partition_bounds(
            &mut image_io,
            &dst_endpoint.host_path,
            dst_endpoint.partition,
        )?;
        let bounded = BoundedRimIO::new(&mut image_io, off, len);
        let mut dst_vfs = registry
            .open_mut(Box::new(bounded), hint.as_deref())
            .map_err(|e| {
                anyhow::anyhow!(
                    "Destination file '{}' is not a recognized or supported filesystem image: {e}",
                    dst_endpoint.host_path.display()
                )
            })?;
        let report = copy_vfs(
            src_vfs,
            dst_vfs.as_mut(),
            src_path,
            &dst_endpoint.internal_path,
            options,
            progress,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok((report, None))
    }
}

fn finish_report(
    report: CopyReport,
    quiet: bool,
    pb: Option<ProgressBar>,
    is_dry_run: bool,
    stats: Option<SparseStats>,
) {
    if let Some(bar) = pb {
        bar.finish_and_clear();
    }

    if !quiet {
        if is_dry_run {
            println!(
                "{}",
                "✔ Dry-run completed successfully! (Simulation only, no data written)"
                    .yellow()
                    .bold()
            );
            if let Some(s) = stats {
                println!(
                    "  {}",
                    format!(
                        "🌀 Sparse simulation: {} allocated in memory • {} pages modified",
                        pretty_bytes(s.allocated_bytes),
                        s.allocated_pages
                    )
                    .cyan()
                );
            }
        } else {
            println!("{}", "✔ Copy completed successfully!".green().bold());
        }
        println!("  Directories Created : {}", report.directories_created);
        println!("  Files Copied        : {}", report.files_copied);
        if report.files_skipped > 0 {
            println!("  Files Skipped       : {}", report.files_skipped);
        }
        println!("  Symlinks Created    : {}", report.symlinks_created);
        println!(
            "  Data Transferred    : {} ({} bytes)",
            pretty_bytes(report.bytes_transferred).cyan(),
            report.bytes_transferred
        );
        println!("  Duration            : {:.2?}", report.duration);

        if !report.warnings.is_empty() {
            println!(
                "  Warnings            : {}",
                report.warnings.len().to_string().yellow().bold()
            );
        }
    }
}
