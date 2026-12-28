// SPDX-License-Identifier: MIT

//! Atomic VFS navigation and inspection CLI commands (`ls`, `tree`, `cat`, `stat`).

use std::io::{self, Write};

use colored::Colorize;
use rimfs::StdVfs;
use rimfs::core::resolver::attr::NodeKind;
use rimfs::core::utils::path_utils::join_paths;
use rimfs::core::vfs::{FsVfs, VfsDirEntry};

use crate::copy::endpoint::CopyEndpoint;
use crate::ui::format::pretty_bytes;
use rimdisk::{DiskSession, SessionMode};

/// Dispatches a read-only VFS closure on either a host path or a disk image endpoint.
fn with_endpoint_vfs<T, F>(target: &str, mut f: F) -> anyhow::Result<T>
where
    F: FnMut(&mut dyn FsVfs, &str) -> anyhow::Result<T>,
{
    let ep = CopyEndpoint::parse(target)?;
    if !ep.is_explicit_image && ep.host_path.is_dir() {
        let mut host = StdVfs::rooted(&ep.host_path);
        return f(&mut host, &ep.internal_path);
    }
    if !ep.is_explicit_image
        && ep.host_path.is_file()
        && let Ok(mut session) = DiskSession::open(&ep.host_path, SessionMode::ReadOnly)
    {
        // Try opening as an image/archive; if unrecognized, fall back to plain host file.
        let mut inner_err: Option<anyhow::Error> = None;
        match session.with_vfs_read(ep.partition, |vfs| match f(vfs, &ep.internal_path) {
            Ok(res) => Ok(Some(res)),
            Err(e) => {
                inner_err = Some(e);
                Ok(None)
            }
        }) {
            Ok(Some(res)) => return Ok(res),
            Ok(None) => return Err(inner_err.unwrap()),
            Err(_) => {}
        }
        let mut host = StdVfs::new();
        let path_str = ep.host_path.to_string_lossy().to_string();
        return f(&mut host, &path_str);
    }

    let mut session = DiskSession::open(&ep.host_path, SessionMode::ReadOnly)?;
    let mut inner_err: Option<anyhow::Error> = None;
    match session.with_vfs_read(ep.partition, |vfs| match f(vfs, &ep.internal_path) {
        Ok(res) => Ok(Some(res)),
        Err(e) => {
            inner_err = Some(e);
            Ok(None)
        }
    })? {
        Some(res) => Ok(res),
        None => Err(inner_err.unwrap()),
    }
}

fn format_entry_name(entry: &VfsDirEntry) -> String {
    match entry.stat.kind() {
        NodeKind::Directory => format!("{}/", entry.name.blue().bold()),
        NodeKind::Symlink => entry.name.cyan().to_string(),
        _ => entry.name.clone(),
    }
}

fn format_long_line(entry: &VfsDirEntry) -> String {
    let kind_ch = match entry.stat.kind() {
        NodeKind::Directory => 'd',
        NodeKind::Symlink => 'l',
        NodeKind::Regular => '-',
        _ => '?',
    };
    let ro = if entry.stat.attr.read_only {
        "r-"
    } else {
        "rw"
    };
    let size_str = match entry.stat.size {
        Some(n) => format!("{:>10}", pretty_bytes(n)),
        None => format!("{:>10}", "-"),
    };
    let mtime = entry
        .stat
        .attr
        .modified
        .map(|dt| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                dt.year(),
                dt.month() as u8,
                dt.day(),
                dt.hour(),
                dt.minute()
            )
        })
        .unwrap_or_else(|| "---- -- -- --:--".to_string());

    format!(
        "{kind_ch}{ro}  {size_str}  {mtime}  {}",
        format_entry_name(entry)
    )
}

/// `rim ls [-l] <target>`
pub fn run_ls(target: &str, long: bool) -> anyhow::Result<()> {
    with_endpoint_vfs(target, |vfs, path| {
        let stat = vfs
            .stat(path)
            .map_err(|e| anyhow::anyhow!("Cannot stat '{path}': {e}"))?;
        if !stat.is_dir() {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            let entry = VfsDirEntry { name, stat };
            if long {
                println!("{}", format_long_line(&entry));
            } else {
                println!("{}", format_entry_name(&entry));
            }
            return Ok(());
        }

        let entries = vfs
            .read_dir_entries(path)
            .map_err(|e| anyhow::anyhow!("Cannot list '{path}': {e}"))?;
        for entry in &entries {
            if long {
                println!("{}", format_long_line(entry));
            } else {
                println!("{}", format_entry_name(entry));
            }
        }
        Ok(())
    })
}

fn print_tree_recursive(
    vfs: &mut dyn FsVfs,
    path: &str,
    prefix: &str,
    depth: usize,
    max_depth: Option<usize>,
    counts: &mut (usize, usize),
) -> anyhow::Result<()> {
    if max_depth.is_some_and(|m| depth >= m) {
        return Ok(());
    }
    let entries = vfs
        .read_dir_entries(path)
        .map_err(|e| anyhow::anyhow!("Cannot list '{path}': {e}"))?;
    let total = entries.len();
    for (i, entry) in entries.into_iter().enumerate() {
        let is_last = i + 1 == total;
        let connector = if is_last { "└── " } else { "├── " };
        let size_hint = entry
            .stat
            .size
            .map(|s| format!(" ({})", pretty_bytes(s)).dimmed().to_string())
            .unwrap_or_default();
        println!(
            "{prefix}{connector}{}{size_hint}",
            format_entry_name(&entry)
        );

        if entry.stat.is_dir() {
            counts.0 += 1;
            let child_path = join_paths(path, &entry.name);
            let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
            print_tree_recursive(vfs, &child_path, &next_prefix, depth + 1, max_depth, counts)?;
        } else {
            counts.1 += 1;
        }
    }
    Ok(())
}

/// `rim tree [-L <depth>] <target>`
pub fn run_tree(target: &str, max_depth: Option<usize>) -> anyhow::Result<()> {
    with_endpoint_vfs(target, |vfs, path| {
        println!("{} [{}]", path.bold().cyan(), vfs.identifier().green());
        let mut counts = (0usize, 0usize);
        print_tree_recursive(vfs, path, "", 0, max_depth, &mut counts)?;
        println!(
            "\n{} directories, {} files",
            counts.0.to_string().bold(),
            counts.1.to_string().bold()
        );
        Ok(())
    })
}

/// `rim cat <target>` — streams file content to stdout in bounded 64 KiB chunks.
pub fn run_cat(target: &str) -> anyhow::Result<()> {
    with_endpoint_vfs(target, |vfs, path| {
        let mut reader = vfs
            .open_file(path)
            .map_err(|e| anyhow::anyhow!("Cannot open '{path}': {e}"))?;
        let total = reader
            .total_size()
            .map_err(|e| anyhow::anyhow!("Cannot determine size of '{path}': {e}"))?;
        let mut stdout = io::stdout().lock();
        let mut buf = [0u8; 65536];
        let mut offset = 0u64;
        while offset < total {
            let chunk = ((total - offset) as usize).min(buf.len());
            reader
                .read_at(offset, &mut buf[..chunk])
                .map_err(|e| anyhow::anyhow!("Read error at offset {offset}: {e}"))?;
            stdout.write_all(&buf[..chunk])?;
            offset += chunk as u64;
        }
        stdout.flush()?;
        Ok(())
    })
}

/// `rim stat <target>`
pub fn run_stat(target: &str) -> anyhow::Result<()> {
    with_endpoint_vfs(target, |vfs, path| {
        let stat = vfs
            .stat(path)
            .map_err(|e| anyhow::anyhow!("Cannot stat '{path}': {e}"))?;
        println!("  Path       : {}", path.bold());
        println!("  Filesystem : {}", vfs.identifier().green().bold());
        println!("  Kind       : {:?}", stat.kind());
        match stat.size {
            Some(sz) => println!("  Size       : {} ({} bytes)", pretty_bytes(sz).cyan(), sz),
            None => println!("  Size       : -"),
        }
        println!(
            "  Flags      : ro={} hidden={} system={} archive={}",
            stat.attr.read_only, stat.attr.hidden, stat.attr.system, stat.attr.archive
        );
        if let Some(m) = stat.attr.mode {
            println!("  Mode       : {m:#o}");
        }
        if let (Some(u), Some(g)) = (stat.attr.uid, stat.attr.gid) {
            println!("  Owner      : {u}:{g}");
        }
        if let Some(dt) = stat.attr.created {
            println!("  Created    : {dt}");
        }
        if let Some(dt) = stat.attr.modified {
            println!("  Modified   : {dt}");
        }
        if stat.is_symlink()
            && let Ok(link_target) = vfs.read_link(path)
        {
            println!("  Target     : {}", link_target.cyan());
        }
        Ok(())
    })
}
