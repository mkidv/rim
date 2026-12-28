// SPDX-License-Identifier: MIT

//! Reusable disk image session layer (`DiskSession`).
//!
//! Combines container I/O (`rimimg`), partition scanning (`rimpart`),
//! optional sandbox overlays (`OverlayRimIO`), and modular filesystem
//! probing/opening (`rimfs::default_registry()`).
//!
//! Designed to be shared across CLI commands, `rim shell` (REPL),
//! TUI (`ratatui`), and future GUI frontends.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::Context;
use rimfs::core::checker::VerifyReport;
use rimfs::core::vfs::{FsRegistry, FsVfs, FsVfsMut};
use rimimg::{ImageFormat, open_image_io, open_image_read_io};
use rimio::prelude::{
    BoundedRimIO, FileRimIO, OverlayRimIO, ReadOnlyFileRimIO, RimIOResult, RimRead,
};
use rimpart::scan_disk_with_sector;
use rimpart::scanner::{DiskInfo, PartitionInfo};

/// Access mode for opening a [`DiskSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Strictly read-only file handle (`RimRead`); no writes possible.
    ReadOnly,
    /// Direct read-write file handle (`RimIO`).
    ReadWrite,
    /// Read-only base file wrapped in an in-memory copy-on-write [`OverlayRimIO`].
    Sandbox,
}

/// Summary of a detected partition (or raw unpartitioned volume).
#[derive(Debug, Clone)]
pub struct PartitionSummary {
    /// 1-based partition index.
    pub index: usize,
    pub name: String,
    pub kind: String,
    pub start_lba: u64,
    pub size_bytes: u64,
    pub offset_bytes: u64,
    pub fs_identifier: String,
}

/// Strictly read-only bounded slice over a `&'a mut dyn RimRead`.
struct BoundedRimRead<'a> {
    inner: &'a mut dyn RimRead,
    offset: u64,
    len: u64,
}

impl<'a> BoundedRimRead<'a> {
    fn new(inner: &'a mut dyn RimRead, offset: u64, len: u64) -> Self {
        Self { inner, offset, len }
    }
}

impl RimRead for BoundedRimRead<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> RimIOResult {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(rimio::RimIOError::OutOfBounds)?;
        if end > self.len {
            return Err(rimio::RimIOError::OutOfBounds);
        }
        let abs = self
            .offset
            .checked_add(offset)
            .ok_or(rimio::RimIOError::OutOfBounds)?;
        self.inner.read_at(abs, buf)
    }

    fn total_size(&mut self) -> RimIOResult<u64> {
        Ok(self.len)
    }
}

/// Reusable disk image session encapsulating container format, partition table,
/// access mode, and modular [`FsRegistry`].
pub struct DiskSession {
    path: PathBuf,
    mode: SessionMode,
    file_size: u64,
    format: ImageFormat,
    logical_len: u64,
    scan: Option<DiskInfo>,
    registry: FsRegistry,
    hint: Option<String>,
}

impl DiskSession {
    /// Opens an image file in the requested [`SessionMode`], detects its container format,
    /// and scans its partition table.
    pub fn open(path: impl AsRef<Path>, mode: SessionMode) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)
            .with_context(|| format!("Failed to open image file: {}", path.display()))?;
        let file_size = file.metadata()?.len();
        let hint = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());

        let mut ro_io = ReadOnlyFileRimIO::from_file(file)?;
        let mut img_io = open_image_read_io(&mut ro_io)
            .map_err(|e| anyhow::anyhow!("Failed to open image container: {e}"))?;
        let format = img_io.format();
        let logical_len = img_io.total_size().unwrap_or(file_size);

        let scan = scan_disk_with_sector(&mut img_io, 512)
            .ok()
            .filter(|s| !s.partitions.is_empty());

        Ok(Self {
            path,
            mode,
            file_size,
            format,
            logical_len,
            scan,
            registry: rimfs::default_registry(),
            hint,
        })
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub fn mode(&self) -> SessionMode {
        self.mode
    }

    #[inline]
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    #[inline]
    pub fn logical_len(&self) -> u64 {
        self.logical_len
    }

    #[inline]
    pub fn container_format(&self) -> ImageFormat {
        self.format
    }

    #[inline]
    pub fn registry(&self) -> &FsRegistry {
        &self.registry
    }

    #[inline]
    pub fn registry_mut(&mut self) -> &mut FsRegistry {
        &mut self.registry
    }

    /// Returns the detected partition scheme name (`"GPT"`, `"MBR"`, or `"Raw / Unpartitioned"`).
    pub fn scheme_name(&self) -> String {
        match &self.scan {
            Some(scan) if scan.gpt_header.is_some() => "GPT".to_string(),
            Some(scan) => format!("{:?}", scan.mbr_kind),
            None => "Raw / Unpartitioned".to_string(),
        }
    }

    /// Returns the raw [`PartitionInfo`] slice if a partition table was detected.
    pub fn raw_partitions(&self) -> &[PartitionInfo] {
        self.scan
            .as_ref()
            .map(|s| s.partitions.as_slice())
            .unwrap_or(&[])
    }

    /// Resolves a 1-based optional partition selector into `(byte_offset, byte_len)`.
    pub fn resolve_partition_bounds(&self, selector: Option<usize>) -> anyhow::Result<(u64, u64)> {
        if let Some(scan) = &self.scan {
            if let Some(idx) = selector {
                if idx == 0 || idx > scan.partitions.len() {
                    let max_p = scan.partitions.len();
                    anyhow::bail!(
                        "Partition {idx} does not exist in '{}' (available: 1..={max_p})",
                        self.path.display()
                    );
                }
                let part = &scan.partitions[idx - 1];
                return Ok((part.start_lba * scan.sector_size, part.size_bytes));
            }
            if scan.partitions.len() == 1 {
                let part = &scan.partitions[0];
                return Ok((part.start_lba * scan.sector_size, part.size_bytes));
            }
            let mut desc = Vec::new();
            for (i, p) in scan.partitions.iter().enumerate() {
                let num = i + 1;
                let name = if p.name.is_empty() {
                    "unnamed"
                } else {
                    &p.name
                };
                desc.push(format!(
                    "  [{num}] {name} (type: {}, size: {} bytes)",
                    p.kind, p.size_bytes
                ));
            }
            anyhow::bail!(
                "Image '{}' contains {} partitions, but no partition was specified.\nSpecify a partition with '<image>:<partition>:<path>' (e.g. {}:1:/).\nAvailable partitions:\n{}",
                self.path.display(),
                scan.partitions.len(),
                self.path.display(),
                desc.join("\n")
            );
        } else {
            if let Some(idx) = selector {
                anyhow::bail!(
                    "Partition selector ':{idx}' was specified, but '{}' has no partition table",
                    self.path.display()
                );
            }
            Ok((0, self.logical_len))
        }
    }

    /// Probes all partitions (or the raw unpartitioned volume) using [`FsRegistry`].
    pub fn summarize_partitions(&self) -> anyhow::Result<Vec<PartitionSummary>> {
        let file = File::open(&self.path)?;
        let mut ro_io = ReadOnlyFileRimIO::from_file(file)?;
        let mut img_io = open_image_read_io(&mut ro_io)
            .map_err(|e| anyhow::anyhow!("Failed to open container: {e}"))?;

        let hint = self.hint.as_deref();
        let mut out = Vec::new();

        if let Some(scan) = &self.scan {
            for (i, p) in scan.partitions.iter().enumerate() {
                let offset = p.start_lba * scan.sector_size;
                let opened_id = {
                    let bounded = BoundedRimRead::new(&mut img_io, offset, p.size_bytes);
                    self.registry
                        .open_read(Box::new(bounded), None)
                        .ok()
                        .map(|vfs| vfs.identifier().to_string())
                };
                let fs_id = match opened_id {
                    Some(id) => id,
                    None => {
                        let mut bounded_probe =
                            BoundedRimRead::new(&mut img_io, offset, p.size_bytes);
                        match self.registry.probe(&mut bounded_probe, None) {
                            Ok(drv) => drv.identifier().to_string(),
                            Err(_) => "Raw / Unknown".to_string(),
                        }
                    }
                };
                out.push(PartitionSummary {
                    index: i + 1,
                    name: p.name.clone(),
                    kind: p.kind.to_string(),
                    start_lba: p.start_lba,
                    size_bytes: p.size_bytes,
                    offset_bytes: offset,
                    fs_identifier: fs_id,
                });
            }
        } else {
            let opened_id = {
                let bounded = BoundedRimRead::new(&mut img_io, 0, self.logical_len);
                self.registry
                    .open_read(Box::new(bounded), hint)
                    .ok()
                    .map(|vfs| vfs.identifier().to_string())
            };
            let fs_id = match opened_id {
                Some(id) => id,
                None => {
                    let mut bounded_probe = BoundedRimRead::new(&mut img_io, 0, self.logical_len);
                    match self.registry.probe(&mut bounded_probe, hint) {
                        Ok(drv) => drv.identifier().to_string(),
                        Err(_) => "Raw / Unknown".to_string(),
                    }
                }
            };
            out.push(PartitionSummary {
                index: 1,
                name: String::new(),
                kind: "Unpartitioned".to_string(),
                start_lba: 0,
                size_bytes: self.logical_len,
                offset_bytes: 0,
                fs_identifier: fs_id,
            });
        }

        Ok(out)
    }

    /// Runs a closure with a read-only [`FsVfs`] opened on the selected partition
    /// (strictly read-only handle; no `RimWrite` required).
    pub fn with_vfs_read<T, F>(&self, partition: Option<usize>, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut dyn FsVfs) -> anyhow::Result<T>,
    {
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let file = File::open(&self.path)
            .with_context(|| format!("Failed to open '{}'", self.path.display()))?;
        let mut ro_io = ReadOnlyFileRimIO::from_file(file)?;
        let mut img_io = open_image_read_io(&mut ro_io)
            .map_err(|e| anyhow::anyhow!("Failed to open container: {e}"))?;

        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };
        let bounded = BoundedRimRead::new(&mut img_io, offset, len);
        let mut vfs = self
            .registry
            .open_read(Box::new(bounded), hint)
            .map_err(|e| anyhow::anyhow!("Failed to open filesystem: {e}"))?;
        f(vfs.as_mut())
    }

    /// Runs a closure with a mutable [`FsVfsMut`] opened on the selected partition.
    ///
    /// Respects [`SessionMode::ReadWrite`] (writes directly) and [`SessionMode::Sandbox`]
    /// (in-memory [`OverlayRimIO`], base file never modified). Rejects [`SessionMode::ReadOnly`].
    pub fn with_vfs_mut<T, F>(&self, partition: Option<usize>, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut dyn FsVfsMut) -> anyhow::Result<T>,
    {
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        match self.mode {
            SessionMode::ReadOnly => {
                anyhow::bail!("Session was opened read-only; reopen in ReadWrite or Sandbox mode")
            }
            SessionMode::ReadWrite => {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&self.path)
                    .with_context(|| {
                        format!("Failed to open '{}' for writing", self.path.display())
                    })?;
                let mut rw_io = FileRimIO::new(file);
                let mut img_io = open_image_io(&mut rw_io)
                    .map_err(|e| anyhow::anyhow!("Failed to open container for writing: {e}"))?;
                let bounded = BoundedRimIO::new(&mut img_io, offset, len);
                let mut vfs = self
                    .registry
                    .open_mut(Box::new(bounded), hint)
                    .map_err(|e| anyhow::anyhow!("Failed to open writable filesystem: {e}"))?;
                f(vfs.as_mut())
            }
            SessionMode::Sandbox => {
                let file = File::open(&self.path)
                    .with_context(|| format!("Failed to open '{}'", self.path.display()))?;
                let mut ro_io = ReadOnlyFileRimIO::from_file(file)?;
                let mut img_io = open_image_read_io(&mut ro_io)
                    .map_err(|e| anyhow::anyhow!("Failed to open container: {e}"))?;
                let bounded = BoundedRimRead::new(&mut img_io, offset, len);
                let overlay = OverlayRimIO::new(bounded, len);
                let mut vfs = self
                    .registry
                    .open_mut(Box::new(overlay), hint)
                    .map_err(|e| anyhow::anyhow!("Failed to open sandbox filesystem: {e}"))?;
                f(vfs.as_mut())
            }
        }
    }

    /// Runs a strictly read-only integrity check via [`FsRegistry::check`].
    pub fn check_partition(&self, partition: Option<usize>) -> anyhow::Result<VerifyReport> {
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let file = File::open(&self.path)?;
        let mut ro_io = ReadOnlyFileRimIO::from_file(file)?;
        let mut img_io = open_image_read_io(&mut ro_io)
            .map_err(|e| anyhow::anyhow!("Failed to open container: {e}"))?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };
        let mut bounded = BoundedRimRead::new(&mut img_io, offset, len);
        self.registry
            .check(&mut bounded, hint)
            .map_err(|e| anyhow::anyhow!("Integrity check failed: {e}"))
    }
}
