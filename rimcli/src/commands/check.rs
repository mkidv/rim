// SPDX-License-Identifier: MIT

//! CLI command to verify filesystem and partition table integrity (strictly read-only).

use std::path::PathBuf;

use colored::Colorize;
use rimfs::core::checker::ReportDisplayOpts;

use crate::session::{DiskSession, SessionMode};

pub fn run(image: PathBuf, _verbose: u8) -> anyhow::Result<()> {
    println!(
        "{}",
        format!("🔍 Checking disk image: {}", image.display()).bold()
    );

    let session = DiskSession::open(&image, SessionMode::ReadOnly)?;
    println!(
        "Container: {}  Scheme: {}",
        format!("{:?}", session.container_format()).cyan(),
        session.scheme_name().green()
    );

    let partitions = session.summarize_partitions()?;
    let mut has_errors = false;

    for p in &partitions {
        let label = if p.name.is_empty() {
            p.kind.as_str()
        } else {
            p.name.as_str()
        };
        println!(
            "#{} {:?} (start LBA {}, {} bytes)",
            p.index, label, p.start_lba, p.size_bytes
        );

        if p.fs_identifier == "Raw / Unknown" {
            println!("Partition #{} is not a recognized filesystem.", p.index);
            continue;
        }

        println!(
            "Detected {} on partition #{}",
            p.fs_identifier.cyan(),
            p.index
        );

        match session.check_partition(Some(p.index)) {
            Ok(report) => {
                println!(
                    "{}",
                    report.display_with(ReportDisplayOpts {
                        prefix: "    ",
                        ..Default::default()
                    })
                );
                if report.has_error() {
                    println!("❌ Partition #{} has errors!", p.index);
                    has_errors = true;
                } else {
                    println!("✅ Partition #{} is clean.", p.index);
                }
            }
            Err(e) => {
                println!("❌ Error running checker: {e}");
                has_errors = true;
            }
        }
    }

    if has_errors {
        anyhow::bail!(
            "Filesystem check failed: one or more partitions contain errors or failed to verify"
        );
    }

    Ok(())
}
