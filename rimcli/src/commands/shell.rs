// SPDX-License-Identifier: MIT

//! Interactive filesystem shell (REPL) and entry point for the `ratatui` Explorer TUI (`--ui`).

use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::Path;

use colored::Colorize;
use rimfs::core::resolver::attr::{FileAttributes, NodeKind};
use rimfs::core::utils::path_utils::join_paths;
use rimfs::core::vfs::FsVfs;
use rimio::prelude::ReadOnlyFileRimIO;

use crate::session::{DiskSession, SessionMode};
use crate::ui::format::pretty_bytes;

pub fn run(
    image: &Path,
    partition: Option<usize>,
    rw: bool,
    sandbox: bool,
    ui: bool,
) -> anyhow::Result<()> {
    if rw && sandbox {
        anyhow::bail!("Cannot combine '--rw' and '--sandbox'; choose one access mode");
    }
    let mode = if sandbox {
        SessionMode::Sandbox
    } else if rw {
        SessionMode::ReadWrite
    } else {
        SessionMode::ReadOnly
    };

    let session = DiskSession::open(image, mode)?;

    if ui {
        #[cfg(feature = "ui")]
        {
            return crate::commands::shell_ui::run_tui(session, partition);
        }
        #[cfg(not(feature = "ui"))]
        {
            anyhow::bail!(
                "The '--ui' Explorer TUI requires compiling rimcli with '--features ui' (e.g. `cargo run -p rimcli --features ui -- shell --ui {}`)",
                image.display()
            );
        }
    }

    run_repl(session, partition)
}

pub(crate) fn resolve_shell_path(cwd: &str, input: &str) -> String {
    let raw = if input.starts_with('/') {
        input.to_string()
    } else if cwd == "/" {
        format!("/{input}")
    } else {
        format!("{cwd}/{input}")
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

pub(crate) fn format_hexdump(data: &[u8], max_bytes: usize) -> String {
    let slice = &data[..data.len().min(max_bytes)];
    let mut out = String::new();
    for (row, chunk) in slice.chunks(16).enumerate() {
        let offset = row * 16;
        out.push_str(&format!("{offset:08x}: "));
        for i in 0..16 {
            if i < chunk.len() {
                out.push_str(&format!("{:02x} ", chunk[i]));
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            if b.is_ascii_graphic() || b == b' ' {
                out.push(b as char);
            } else {
                out.push('.');
            }
        }
        out.push_str("|\n");
    }
    if data.len() > max_bytes {
        out.push_str(&format!(
            "... ({} more bytes omitted)\n",
            data.len() - max_bytes
        ));
    }
    out
}

fn print_help() {
    println!("{}", "Available commands:".bold().cyan());
    println!("  parts                 List partitions and detected filesystems");
    println!("  use <n>               Switch to partition #n");
    println!("  info                  Show image container, mode, and active FS info");
    println!("  pwd                   Print current directory");
    println!("  cd <path>             Change directory (supports '..', relative, absolute)");
    println!("  ls [-l] [path]        List directory entries");
    println!("  tree [path]           Display recursive directory tree");
    println!("  stat <path>           Show entry metadata and size");
    println!("  cat <file>            Print file contents to stdout");
    println!("  hexdump <file> [n]    Hex + ASCII dump (default 256 bytes)");
    println!("  get <src> <host_dst>  Extract file from image to host");
    println!("  put <host_src> [dst]  Write host file into image (requires --rw or --sandbox)");
    println!("  mkdir <dir>           Create directory (requires --rw or --sandbox)");
    println!("  rm <path>             Remove file or empty directory (requires --rw or --sandbox)");
    println!("  mv <from> <to>        Rename or move entry (requires --rw or --sandbox)");
    println!("  check                 Run read-only integrity check on active partition");
    println!("  help                  Show this help");
    println!("  exit | quit           Exit shell");
}

fn run_repl(session: DiskSession, initial_partition: Option<usize>) -> anyhow::Result<()> {
    let partitions = session.summarize_partitions()?;
    let mut active_part: Option<usize> = if let Some(p) = initial_partition {
        Some(p)
    } else if !partitions.is_empty() {
        Some(1)
    } else {
        None
    };
    let mut cwd = "/".to_string();

    let mode_tag = match session.mode() {
        SessionMode::ReadOnly => "RO".yellow().bold(),
        SessionMode::ReadWrite => "RW".red().bold(),
        SessionMode::Sandbox => "SANDBOX".magenta().bold(),
    };

    println!(
        "{} {} [{}] ({}, {} partition(s)) — type 'help' for commands.",
        "RIM Shell".bold().cyan(),
        session.path().display().to_string().bold(),
        mode_tag,
        session.container_format().to_string().green(),
        partitions.len()
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    loop {
        let part_label = active_part
            .and_then(|idx| partitions.iter().find(|p| p.index == idx))
            .map(|p| format!("#{} {}", p.index, p.fs_identifier))
            .unwrap_or_else(|| "none".to_string());

        print!(
            "{}[{}]:{}> ",
            "rim".cyan().bold(),
            part_label.green(),
            cwd.blue().bold()
        );
        stdout.flush()?;

        let mut line = String::new();
        let n = stdin.lock().read_line(&mut line)?;
        if n == 0 {
            println!();
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = tokens[0];
        let args = &tokens[1..];

        let res: anyhow::Result<bool> = (|| match cmd {
            "exit" | "quit" | "q" => Ok(true),
            "help" | "?" => {
                print_help();
                Ok(false)
            }
            "parts" => {
                for p in &partitions {
                    let marker = if Some(p.index) == active_part {
                        "*"
                    } else {
                        " "
                    };
                    let name = if p.name.is_empty() {
                        "unnamed"
                    } else {
                        &p.name
                    };
                    println!(
                        " {marker} #{}: {:<16} {:>10}  {} ({})",
                        p.index,
                        name.bold(),
                        pretty_bytes(p.size_bytes),
                        p.fs_identifier.green(),
                        p.kind
                    );
                }
                Ok(false)
            }
            "use" => {
                let idx: usize = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: use <partition_number>"))?
                    .parse()?;
                let _ = session.resolve_partition_bounds(Some(idx))?;
                active_part = Some(idx);
                cwd = "/".to_string();
                println!("Switched to partition #{idx}");
                Ok(false)
            }
            "info" => {
                println!("  Image     : {}", session.path().display());
                println!("  Container : {}", session.container_format());
                println!("  Scheme    : {}", session.scheme_name());
                println!("  Mode      : {:?}", session.mode());
                if let Ok(caps) = session.with_vfs_read(active_part, |v| {
                    Ok((v.identifier().to_string(), v.capabilities()))
                }) {
                    println!("  Active FS : {}", caps.0.green().bold());
                    println!("  Caps      : {:?}", caps.1);
                }
                Ok(false)
            }
            "pwd" => {
                println!("{cwd}");
                Ok(false)
            }
            "cd" => {
                let target = args.first().copied().unwrap_or("/");
                let next = resolve_shell_path(&cwd, target);
                session.with_vfs_read(active_part, |vfs| {
                    let st = vfs
                        .stat(&next)
                        .map_err(|e| anyhow::anyhow!("cd '{next}': {e}"))?;
                    if !st.is_dir() {
                        anyhow::bail!("Not a directory: {next}");
                    }
                    Ok(())
                })?;
                cwd = next;
                Ok(false)
            }
            "ls" => {
                let mut long = false;
                let mut target_arg: Option<&str> = None;
                for &a in args {
                    if a == "-l" || a == "--long" {
                        long = true;
                    } else {
                        target_arg = Some(a);
                    }
                }
                let path = target_arg
                    .map(|t| resolve_shell_path(&cwd, t))
                    .unwrap_or_else(|| cwd.clone());
                session.with_vfs_read(active_part, |vfs| {
                    let entries = vfs
                        .read_dir_entries(&path)
                        .map_err(|e| anyhow::anyhow!("ls '{path}': {e}"))?;
                    for e in entries {
                        let name = match e.stat.kind() {
                            NodeKind::Directory => format!("{}/", e.name.blue().bold()),
                            NodeKind::Symlink => e.name.cyan().to_string(),
                            _ => e.name.clone(),
                        };
                        if long {
                            let sz = e
                                .stat
                                .size
                                .map(|s| format!("{:>10}", pretty_bytes(s)))
                                .unwrap_or_else(|| format!("{:>10}", "-"));
                            let k = if e.stat.is_dir() { 'd' } else { '-' };
                            println!("{k}  {sz}  {name}");
                        } else {
                            println!("{name}");
                        }
                    }
                    Ok(())
                })?;
                Ok(false)
            }
            "tree" => {
                let path = args
                    .first()
                    .map(|t| resolve_shell_path(&cwd, t))
                    .unwrap_or_else(|| cwd.clone());
                fn walk(vfs: &mut dyn FsVfs, path: &str, prefix: &str) -> anyhow::Result<()> {
                    let entries = vfs
                        .read_dir_entries(path)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    let total = entries.len();
                    for (i, e) in entries.into_iter().enumerate() {
                        let last = i + 1 == total;
                        let conn = if last { "└── " } else { "├── " };
                        println!("{prefix}{conn}{}", e.name);
                        if e.stat.is_dir() {
                            let child = join_paths(path, &e.name);
                            let next_p = format!("{prefix}{}", if last { "    " } else { "│   " });
                            walk(vfs, &child, &next_p)?;
                        }
                    }
                    Ok(())
                }
                session.with_vfs_read(active_part, |vfs| {
                    println!("{}", path.bold().cyan());
                    walk(vfs, &path, "")
                })?;
                Ok(false)
            }
            "stat" => {
                let target = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: stat <path>"))?;
                let path = resolve_shell_path(&cwd, target);
                session.with_vfs_read(active_part, |vfs| {
                    let st = vfs
                        .stat(&path)
                        .map_err(|e| anyhow::anyhow!("stat '{path}': {e}"))?;
                    println!("  Path : {path}");
                    println!("  Kind : {:?}", st.kind());
                    println!("  Size : {:?}", st.size);
                    println!("  Attr : {:?}", st.attr);
                    Ok(())
                })?;
                Ok(false)
            }
            "cat" => {
                let target = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: cat <file>"))?;
                let path = resolve_shell_path(&cwd, target);
                session.with_vfs_read(active_part, |vfs| {
                    let bytes = vfs
                        .read_file(&path)
                        .map_err(|e| anyhow::anyhow!("cat '{path}': {e}"))?;
                    io::stdout().write_all(&bytes)?;
                    if !bytes.ends_with(b"\n") {
                        println!();
                    }
                    Ok(())
                })?;
                Ok(false)
            }
            "hexdump" => {
                let target = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: hexdump <file> [max_bytes]"))?;
                let max_bytes: usize = args.get(1).map(|s| s.parse()).transpose()?.unwrap_or(256);
                let path = resolve_shell_path(&cwd, target);
                session.with_vfs_read(active_part, |vfs| {
                    let bytes = vfs
                        .read_file(&path)
                        .map_err(|e| anyhow::anyhow!("hexdump '{path}': {e}"))?;
                    print!("{}", format_hexdump(&bytes, max_bytes));
                    Ok(())
                })?;
                Ok(false)
            }
            "get" => {
                let src = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: get <vfs_file> <host_dst>"))?;
                let dst = args
                    .get(1)
                    .ok_or_else(|| anyhow::anyhow!("Usage: get <vfs_file> <host_dst>"))?;
                let path = resolve_shell_path(&cwd, src);
                session.with_vfs_read(active_part, |vfs| {
                    let mut reader = vfs
                        .open_file(&path)
                        .map_err(|e| anyhow::anyhow!("open '{path}': {e}"))?;
                    let total = reader.total_size().map_err(|e| anyhow::anyhow!("{e}"))?;
                    let mut out = File::create(dst)?;
                    let mut buf = [0u8; 65536];
                    let mut off = 0u64;
                    while off < total {
                        let chunk = ((total - off) as usize).min(buf.len());
                        reader
                            .read_at(off, &mut buf[..chunk])
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                        out.write_all(&buf[..chunk])?;
                        off += chunk as u64;
                    }
                    println!("Extracted {} ({}) -> {dst}", path, pretty_bytes(total));
                    Ok(())
                })?;
                Ok(false)
            }
            "put" => {
                let host_src = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: put <host_file> [vfs_dst]"))?;
                let dst_arg = args.get(1).copied().unwrap_or_else(|| {
                    Path::new(host_src)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                });
                let dst_path = resolve_shell_path(&cwd, dst_arg);
                let file = File::open(host_src)?;
                let size = file.metadata()?.len();
                let mut reader = ReadOnlyFileRimIO::from_file(file)?;
                session.with_vfs_mut(active_part, |vfs| {
                    vfs.write_file(
                        &dst_path,
                        &mut reader,
                        size,
                        &FileAttributes::new_file(),
                        true,
                    )
                    .map_err(|e| anyhow::anyhow!("put '{dst_path}': {e}"))?;
                    println!("Wrote {} ({}) -> {dst_path}", host_src, pretty_bytes(size));
                    Ok(())
                })?;
                Ok(false)
            }
            "mkdir" => {
                let target = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: mkdir <dir>"))?;
                let path = resolve_shell_path(&cwd, target);
                session.with_vfs_mut(active_part, |vfs| {
                    vfs.create_dir(&path, &FileAttributes::new_dir())
                        .map_err(|e| anyhow::anyhow!("mkdir '{path}': {e}"))?;
                    println!("Created directory {path}");
                    Ok(())
                })?;
                Ok(false)
            }
            "rm" => {
                let target = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: rm <path>"))?;
                let path = resolve_shell_path(&cwd, target);
                session.with_vfs_mut(active_part, |vfs| {
                    vfs.remove(&path)
                        .map_err(|e| anyhow::anyhow!("rm '{path}': {e}"))?;
                    println!("Removed {path}");
                    Ok(())
                })?;
                Ok(false)
            }
            "mv" => {
                let from = args
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("Usage: mv <from> <to>"))?;
                let to = args
                    .get(1)
                    .ok_or_else(|| anyhow::anyhow!("Usage: mv <from> <to>"))?;
                let from_p = resolve_shell_path(&cwd, from);
                let to_p = resolve_shell_path(&cwd, to);
                session.with_vfs_mut(active_part, |vfs| {
                    vfs.rename(&from_p, &to_p)
                        .map_err(|e| anyhow::anyhow!("mv '{from_p}' -> '{to_p}': {e}"))?;
                    println!("Moved {from_p} -> {to_p}");
                    Ok(())
                })?;
                Ok(false)
            }
            "check" => {
                let rep = session.check_partition(active_part)?;
                if rep.has_error() {
                    println!("{}", "Integrity check found errors:".red().bold());
                } else {
                    println!("{}", "Integrity check PASSED.".green().bold());
                }
                for f in &rep.findings {
                    println!("  [{:?}] {}: {}", f.sev, f.code, f.msg);
                }
                Ok(false)
            }
            other => {
                anyhow::bail!("Unknown command '{other}'. Type 'help' for available commands.");
            }
        })();

        match res {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => eprintln!("{} {e}", "error:".red().bold()),
        }
    }

    Ok(())
}
