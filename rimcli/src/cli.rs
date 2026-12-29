// SPDX-License-Identifier: MIT

//! Clap command-line argument parser definitions.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "rim",
    version,
    about = "Rust Image Maker — Unified disk image engine & CLI",
    long_about = "Declarative disk image generation, format conversion, inspection, and verification tool."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Generate a disk image from a declarative layout (alias: gen)
    #[command(alias = "gen")]
    Generate {
        /// Path to declarative layout TOML file
        layout: PathBuf,

        /// Output file path (format auto-detected by extension: .img, .vhd, .vmdk, .qcow2, .vdi)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Truncate image size to minimal usable GPT blocks
        #[arg(short, long)]
        truncate: bool,

        /// Simulate build without writing bytes (or plan)
        #[arg(long)]
        dry_run: bool,

        /// Use OS-native tools (via rimhost) instead of pure-Rust engine
        #[arg(long)]
        host: bool,

        /// Generate volumes without writing GPT or protective MBR
        #[arg(long = "no-gpt", alias = "nogpt")]
        no_gpt: bool,

        /// Verbose output
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,

        /// Quiet output
        #[arg(short, long)]
        quiet: bool,
    },

    /// Convert an existing disk image between container formats (.img, .vhd, .vmdk, .qcow2, .vdi)
    Convert {
        /// Input image file
        input: PathBuf,

        /// Output image file
        output: PathBuf,

        /// Verbose output
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,

        /// Quiet output
        #[arg(short, long)]
        quiet: bool,
    },

    /// Check and verify partition tables and filesystem structures in a disk image
    Check {
        /// Target disk image file
        image: PathBuf,

        /// Verbose output
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,
    },

    /// Display partition table (GPT / MBR) of a disk image
    Partition {
        /// Target disk image file
        image: PathBuf,
    },

    /// Inspect a disk image container format, partition scheme, and filesystems
    Inspect {
        /// Target disk image file
        image: PathBuf,
    },

    /// Copy files or directory trees logically between host and/or filesystem images
    Copy {
        /// Source endpoint: host path or image `<image>:[partition]:<subpath>`
        source: String,

        /// Destination endpoint: host path or image `<image>:[partition]:<subpath>`
        destination: String,

        /// Source subpath inside source (deprecated: specify directly in endpoint syntax `<image>:[part]:<path>`)
        #[arg(long, default_value = "/")]
        src_path: String,

        /// Metadata preservation policy: preserve-all, preserve-basic, strip
        #[arg(long, default_value = "preserve-all")]
        metadata: String,

        /// Unsupported destination feature policy: warn, error, ignore
        #[arg(long, default_value = "warn")]
        unsupported: String,

        /// Destination conflict overwrite policy: replace (host only), error, skip
        #[arg(long)]
        overwrite: Option<String>,

        /// Perform a simulation run without writing any data to the destination
        #[arg(long)]
        dry_run: bool,

        /// Disable case collision detection
        #[arg(long)]
        no_detect_case_collisions: bool,

        /// Verbose output
        #[arg(short, long, action = clap::ArgAction::Count)]
        verbose: u8,

        /// Quiet output
        #[arg(short, long)]
        quiet: bool,
    },

    /// List entries inside a disk image partition or host directory
    Ls {
        /// Target endpoint: `<image>:[partition]:<path>` or host path
        target: String,

        /// Long listing format (type, size, modified date)
        #[arg(short, long)]
        long: bool,
    },

    /// Display a recursive directory tree inside a disk image partition or host directory
    Tree {
        /// Target endpoint: `<image>:[partition]:<path>` or host path
        target: String,

        /// Maximum display depth of the directory tree
        #[arg(short = 'L', long)]
        max_depth: Option<usize>,
    },

    /// Stream a file from a disk image partition to stdout
    Cat {
        /// Target file endpoint: `<image>:[partition]:<file>`
        target: String,
    },

    /// Display detailed metadata for an entry inside a disk image partition
    Stat {
        /// Target endpoint: `<image>:[partition]:<path>`
        target: String,
    },

    /// Interactive filesystem shell (and optional TUI explorer with `--ui`)
    Shell {
        /// Target disk image file
        image: PathBuf,

        /// Initial 1-based partition index to select
        #[arg(short, long)]
        partition: Option<usize>,

        /// Open image in read-write mode (default is read-only)
        #[arg(long)]
        rw: bool,

        /// Open image in in-memory sandbox mode (OverlayRimIO; base file untouched)
        #[arg(long)]
        sandbox: bool,

        /// Launch interactive ratatui Explorer TUI (requires `--features ui`)
        #[arg(long)]
        ui: bool,
    },
}
