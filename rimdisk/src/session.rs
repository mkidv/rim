// SPDX-License-Identifier: MIT

//! Portable disk image session (`DiskSession`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};
#[cfg(feature = "std")]
use std::{
    boxed::Box,
    collections::BTreeMap,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    string::String,
    vec::Vec,
};

use rimfs::core::checker::VerifyReport;
use rimfs::core::resolver::attr::FileAttributes;
use rimfs::core::vfs::{FsRegistry, FsVfs, FsVfsMut, VfsDirEntry, VfsStat};
use rimimg::{ImageFormat, open_image_io, open_image_read_io};
use rimio::prelude::{BoundedRimIO, RimIO, RimRead, SliceRimIO};
#[cfg(feature = "std")]
use rimio::prelude::{FileRimIO, ReadOnlyFileRimIO};
use rimpart::scan_disk_with_sector;
use rimpart::scanner::{DiskInfo, PartitionInfo};

use crate::error::{DiskError, DiskResult};
use crate::io::{BoundedRimRead, OwnedMemRimIO, SANDBOX_PAGE_SIZE, SessionSandboxIO};

/// Access mode for opening a [`DiskSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Strictly read-only handle (`RimRead`); no writes possible.
    ReadOnly,
    /// Direct read-write handle (`RimIO`).
    ReadWrite,
    /// Read-only base wrapped in a persistent in-memory copy-on-write 4 KiB page overlay.
    Sandbox,
}

/// Summary of a detected partition (or raw unpartitioned volume).
#[derive(Debug, Clone, PartialEq, Eq)]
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

enum SessionBackend {
    ReadOnly(Box<dyn RimRead>),
    ReadWrite(Box<dyn RimIO>),
}

impl SessionBackend {
    fn as_read_mut(&mut self) -> &mut dyn RimRead {
        match self {
            Self::ReadOnly(r) => r.as_mut(),
            Self::ReadWrite(rw) => rw.as_mut(),
        }
    }

    fn as_io_mut(&mut self) -> Option<&mut dyn RimIO> {
        match self {
            Self::ReadOnly(_) => None,
            Self::ReadWrite(rw) => Some(rw.as_mut()),
        }
    }
}

/// Portable disk image session encapsulating container format, partition table,
/// access mode, persistent sandbox overlay, poison tracking, and modular [`FsRegistry`].
pub struct DiskSession {
    backend: SessionBackend,
    #[cfg(feature = "std")]
    path: Option<PathBuf>,
    label: String,
    mode: SessionMode,
    backing_size: u64,
    format: ImageFormat,
    logical_len: u64,
    scan: Option<DiskInfo>,
    registry: FsRegistry,
    hint: Option<String>,
    sandbox_pages: BTreeMap<u64, Box<[u8]>>,
    poisoned: bool,
}

impl DiskSession {
    /// Creates a session directly from an owned in-memory `Vec<u8>` buffer (`ReadOnly`, `ReadWrite`, or `Sandbox`).
    pub fn from_vec(bytes: Vec<u8>, mode: SessionMode, hint: Option<String>) -> DiskResult<Self> {
        Self::from_io(Box::new(OwnedMemRimIO::new(bytes)), mode, hint)
    }

    /// Creates a session from any read-only [`RimRead`] backend (`ReadOnly` or `Sandbox` mode).
    pub fn from_read(
        io: Box<dyn RimRead>,
        mode: SessionMode,
        hint: Option<String>,
    ) -> DiskResult<Self> {
        Self::from_read_with_registry(io, mode, hint, rimfs::default_registry())
    }

    /// Creates a session from any read-only [`RimRead`] backend with a custom [`FsRegistry`].
    pub fn from_read_with_registry(
        io: Box<dyn RimRead>,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        if mode == SessionMode::ReadWrite {
            return Err(DiskError::ReadOnly);
        }
        Self::init(
            SessionBackend::ReadOnly(io),
            #[cfg(feature = "std")]
            None,
            "<memory>".to_string(),
            mode,
            hint,
            registry,
        )
    }

    /// Creates a session from any read-write [`RimIO`] backend (`ReadOnly`, `ReadWrite`, or `Sandbox`).
    pub fn from_io(
        io: Box<dyn RimIO>,
        mode: SessionMode,
        hint: Option<String>,
    ) -> DiskResult<Self> {
        Self::from_io_with_registry(io, mode, hint, rimfs::default_registry())
    }

    /// Creates a session from any read-write [`RimIO`] backend with a custom [`FsRegistry`].
    pub fn from_io_with_registry(
        io: Box<dyn RimIO>,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        Self::init(
            SessionBackend::ReadWrite(io),
            #[cfg(feature = "std")]
            None,
            "<memory>".to_string(),
            mode,
            hint,
            registry,
        )
    }

    /// Opens a host image file in the requested [`SessionMode`], detects its container format,
    /// and scans its partition table.
    #[cfg(feature = "std")]
    pub fn open(path: impl AsRef<Path>, mode: SessionMode) -> DiskResult<Self> {
        Self::open_with_registry(path, mode, rimfs::default_registry())
    }

    /// Opens a host image file with a custom [`FsRegistry`].
    #[cfg(feature = "std")]
    pub fn open_with_registry(
        path: impl AsRef<Path>,
        mode: SessionMode,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        let path = path.as_ref().to_path_buf();
        let hint = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        let label = path.display().to_string();

        let backend = match mode {
            SessionMode::ReadOnly | SessionMode::Sandbox => {
                let file = File::open(&path)?;
                let ro = ReadOnlyFileRimIO::from_file(file)?;
                SessionBackend::ReadOnly(Box::new(ro))
            }
            SessionMode::ReadWrite => {
                let file = OpenOptions::new().read(true).write(true).open(&path)?;
                let rw = FileRimIO::new(file);
                SessionBackend::ReadWrite(Box::new(rw))
            }
        };

        Self::init(backend, Some(path), label, mode, hint, registry)
    }

    fn init(
        mut backend: SessionBackend,
        #[cfg(feature = "std")] path: Option<PathBuf>,
        label: String,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        let backing_size = backend.as_read_mut().total_size()?;
        let (format, logical_len, scan) = {
            let mut img_io = open_image_read_io(backend.as_read_mut())?;
            let format = img_io.format();
            let logical_len = img_io.total_size().unwrap_or(backing_size);
            let scan = scan_disk_with_sector(&mut img_io, 512)
                .ok()
                .filter(|s| !s.partitions.is_empty());
            (format, logical_len, scan)
        };

        Ok(Self {
            backend,
            #[cfg(feature = "std")]
            path,
            label,
            mode,
            backing_size,
            format,
            logical_len,
            scan,
            registry,
            hint,
            sandbox_pages: BTreeMap::new(),
            poisoned: false,
        })
    }

    /// Returns `true` if a previous write mutation poisoned the active volume state.
    #[inline]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Returns `true` if mutations are permitted (`ReadWrite` or `Sandbox`).
    #[inline]
    pub fn is_writable(&self) -> bool {
        matches!(self.mode, SessionMode::ReadWrite | SessionMode::Sandbox)
    }

    /// Human-readable label for this session (file path or `"<memory>"`).
    #[inline]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Host file path, if opened via [`DiskSession::open`].
    #[cfg(feature = "std")]
    #[inline]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    #[inline]
    pub fn mode(&self) -> SessionMode {
        self.mode
    }

    #[inline]
    pub fn sandbox_dirty_pages(&self) -> usize {
        self.sandbox_pages.len()
    }

    #[inline]
    pub fn sandbox_dirty_bytes(&self) -> usize {
        self.sandbox_pages.len() * SANDBOX_PAGE_SIZE
    }

    /// Discards all dirty in-memory sandbox overlay pages and clears `Poisoned` in `Sandbox` mode.
    pub fn discard_sandbox(&mut self) -> DiskResult<()> {
        if self.mode != SessionMode::Sandbox {
            return Err(DiskError::Unsupported(
                "discard_sandbox is only available in Sandbox mode",
            ));
        }
        self.sandbox_pages.clear();
        self.poisoned = false;
        Ok(())
    }

    #[inline]
    pub fn file_size(&self) -> u64 {
        self.backing_size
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

    #[inline]
    pub fn disk_info(&self) -> Option<&DiskInfo> {
        self.scan.as_ref()
    }

    #[inline]
    pub fn is_partitioned(&self) -> bool {
        self.scan.is_some()
    }

    #[inline]
    pub fn partition_count(&self) -> usize {
        self.scan.as_ref().map(|s| s.partitions.len()).unwrap_or(1)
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

    fn ensure_not_poisoned(&self) -> DiskResult<()> {
        if self.poisoned {
            return Err(DiskError::Poisoned);
        }
        Ok(())
    }

    /// Resolves a 1-based optional partition selector into `(byte_offset, byte_len)`.
    pub fn resolve_partition_bounds(&self, selector: Option<usize>) -> DiskResult<(u64, u64)> {
        if let Some(scan) = &self.scan {
            if let Some(idx) = selector {
                if idx == 0 || idx > scan.partitions.len() {
                    return Err(DiskError::InvalidPartition {
                        requested: idx,
                        available: scan.partitions.len(),
                    });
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
            Err(DiskError::AmbiguousPartition {
                count: scan.partitions.len(),
                details: desc.join("\n"),
            })
        } else {
            if let Some(idx) = selector {
                return Err(DiskError::Unpartitioned { requested: idx });
            }
            Ok((0, self.logical_len))
        }
    }

    /// Probes all partitions (or the raw unpartitioned volume) using [`FsRegistry`].
    pub fn summarize_partitions(&mut self) -> DiskResult<Vec<PartitionSummary>> {
        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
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

    /// Runs a closure with a read-only [`FsVfs`] opened on the selected partition.
    pub fn with_vfs_read<T, F>(&mut self, partition: Option<usize>, f: F) -> DiskResult<T>
    where
        F: FnOnce(&mut dyn FsVfs) -> DiskResult<T>,
    {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
        let mut vfs = if self.mode == SessionMode::Sandbox {
            let sandbox_io =
                SessionSandboxIO::new(&mut img_io, &mut self.sandbox_pages, offset, len);
            self.registry.open_read(Box::new(sandbox_io), hint)?
        } else {
            let bounded = BoundedRimRead::new(&mut img_io, offset, len);
            self.registry.open_read(Box::new(bounded), hint)?
        };
        f(vfs.as_mut())
    }

    /// Runs a closure with a mutable [`FsVfsMut`] opened on the selected partition.
    ///
    /// Respects [`SessionMode::ReadWrite`] and [`SessionMode::Sandbox`]; rejects [`SessionMode::ReadOnly`].
    /// Propagates [`FsVfsMut::is_poisoned`] to the session.
    pub fn with_vfs_mut<T, F>(&mut self, partition: Option<usize>, f: F) -> DiskResult<T>
    where
        F: FnOnce(&mut dyn FsVfsMut) -> DiskResult<T>,
    {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        match self.mode {
            SessionMode::ReadOnly => Err(DiskError::ReadOnly),
            SessionMode::ReadWrite => {
                let rw = self.backend.as_io_mut().ok_or(DiskError::ReadOnly)?;
                let mut img_io = open_image_io(rw)?;
                let bounded = BoundedRimIO::new(&mut img_io, offset, len);
                let mut vfs = self.registry.open_mut(Box::new(bounded), hint)?;
                let res = f(vfs.as_mut());
                if vfs.is_poisoned() {
                    self.poisoned = true;
                }
                res
            }
            SessionMode::Sandbox => {
                let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
                let sandbox_io =
                    SessionSandboxIO::new(&mut img_io, &mut self.sandbox_pages, offset, len);
                let mut vfs = self.registry.open_mut(Box::new(sandbox_io), hint)?;
                let res = f(vfs.as_mut());
                if vfs.is_poisoned() {
                    self.poisoned = true;
                }
                res
            }
        }
    }

    /// Runs a strictly read-only integrity check via [`FsRegistry::check`].
    pub fn check_partition(&mut self, partition: Option<usize>) -> DiskResult<VerifyReport> {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };
        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
        if self.mode == SessionMode::Sandbox {
            let mut sandbox_io =
                SessionSandboxIO::new(&mut img_io, &mut self.sandbox_pages, offset, len);
            Ok(self.registry.check(&mut sandbox_io, hint)?)
        } else {
            let mut bounded = BoundedRimRead::new(&mut img_io, offset, len);
            Ok(self.registry.check(&mut bounded, hint)?)
        }
    }

    // -------------------------------------------------------------------------
    // Ergonomic VFS shortcuts for CLI / GUI / WASM frontends
    // -------------------------------------------------------------------------

    pub fn stat(&mut self, partition: Option<usize>, path: &str) -> DiskResult<VfsStat> {
        self.with_vfs_read(partition, |vfs| Ok(vfs.stat(path)?))
    }

    pub fn read_dir(&mut self, partition: Option<usize>, path: &str) -> DiskResult<Vec<String>> {
        self.with_vfs_read(partition, |vfs| Ok(vfs.read_dir(path)?))
    }

    pub fn read_dir_entries(
        &mut self,
        partition: Option<usize>,
        path: &str,
    ) -> DiskResult<Vec<VfsDirEntry>> {
        self.with_vfs_read(partition, |vfs| Ok(vfs.read_dir_entries(path)?))
    }

    pub fn read_file(&mut self, partition: Option<usize>, path: &str) -> DiskResult<Vec<u8>> {
        self.with_vfs_read(partition, |vfs| Ok(vfs.read_file(path)?))
    }

    pub fn read_link(&mut self, partition: Option<usize>, path: &str) -> DiskResult<String> {
        self.with_vfs_read(partition, |vfs| Ok(vfs.read_link(path)?))
    }

    pub fn create_dir(
        &mut self,
        partition: Option<usize>,
        path: &str,
        attr: &FileAttributes,
    ) -> DiskResult<()> {
        self.with_vfs_mut(partition, |vfs| {
            vfs.create_dir(path, attr)?;
            vfs.sync()?;
            Ok(())
        })
    }

    pub fn write_file_bytes(
        &mut self,
        partition: Option<usize>,
        path: &str,
        data: &[u8],
        attr: &FileAttributes,
        overwrite: bool,
    ) -> DiskResult<()> {
        self.with_vfs_mut(partition, |vfs| {
            let mut reader = SliceRimIO::new(data);
            vfs.write_file(path, &mut reader, data.len() as u64, attr, overwrite)?;
            vfs.sync()?;
            Ok(())
        })
    }

    pub fn remove(&mut self, partition: Option<usize>, path: &str) -> DiskResult<()> {
        self.with_vfs_mut(partition, |vfs| {
            vfs.remove(path)?;
            vfs.sync()?;
            Ok(())
        })
    }

    pub fn rename(&mut self, partition: Option<usize>, from: &str, to: &str) -> DiskResult<()> {
        self.with_vfs_mut(partition, |vfs| {
            vfs.rename(from, to)?;
            vfs.sync()?;
            Ok(())
        })
    }
}
