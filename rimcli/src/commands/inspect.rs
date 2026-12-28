// SPDX-License-Identifier: MIT

//! CLI command to inspect partition tables and filesystem metadata.

use std::path::Path;

use colored::Colorize;

use crate::ui::badge::fs_name_badge;
use crate::ui::format::pretty_bytes;
use rimdisk::{DiskSession, SessionMode};

pub fn run(image: &Path) -> anyhow::Result<()> {
    let mut session = DiskSession::open(image, SessionMode::ReadOnly)?;
    let partitions = session.summarize_partitions()?;

    println!(
        "{}",
        format!("🔍 Image Inspection: {}", image.display()).bold()
    );
    println!(
        "  File Size        : {} ({} bytes)",
        pretty_bytes(session.file_size()).cyan(),
        session.file_size()
    );
    println!(
        "  Container Format : {}",
        session.container_format().to_string().green().bold()
    );
    println!("  Partition Scheme : {}", session.scheme_name().green());
    println!("  Partition Count  : {}", partitions.len());

    for p in &partitions {
        let label = if p.name.is_empty() {
            "unnamed"
        } else {
            &p.name
        };
        println!(
            "    • #{}: \"{}\" ({}, {}) → {}",
            p.index,
            label.bold(),
            pretty_bytes(p.size_bytes),
            p.kind,
            fs_name_badge(&p.fs_identifier)
        );
    }

    Ok(())
}
