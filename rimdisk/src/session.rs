// SPDX-License-Identifier: MIT

//! Portable disk image session (`DiskSession`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
#[cfg(feature = "std")]
use std::{
    boxed::Box,
    collections::BTreeMap,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    string::String,
    vec,
    vec::Vec,
};

use core::ops::{Deref, DerefMut};

use rimfs::core::checker::VerifyReport;
use rimfs::core::resolver::attr::FileAttributes;
use rimfs::core::vfs::{
    AbortOutcome, FsRegistry, FsVfs, FsVfsMut, MutationState, VfsDirEntry, VfsStat,
};
use rimimg::{ImageFormat, open_image_io, open_image_read_io};
use rimio::prelude::{
    BorrowedOverlayRimIO, BoundedRimIO, BoundedRimRead, DEFAULT_SPARSE_PAGE_SIZE, RimIO, RimRead,
    RimWrite, SliceRimIO,
};
#[cfg(feature = "std")]
use rimio::prelude::{FileRimIO, ReadOnlyFileRimIO};
use rimpart::mbr::MbrKind;
use rimpart::scanner::{DiskInfo, PartitionInfo};
use rimpart::{DEFAULT_SECTOR_SIZE, scan_disk_with_sector, validate_sector_size};

use crate::error::{DiskError, DiskResult};
use crate::io::OwnedMemRimIO;

/// Default upper bound for in-memory sandbox dirty pages (64 MiB).
pub const DEFAULT_SANDBOX_MAX_BYTES: u64 = 64 * 1024 * 1024;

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

/// Configuration options for opening a [`DiskSession`].
///
/// Allows specifying an explicit logical sector size (e.g. from UEFI `BlockIO` media geometry
/// to disambiguate 4Kn Legacy MBR disks), a format hint, a custom sandbox memory cap, and a
/// custom [`FsRegistry`].
pub struct SessionOptions {
    pub mode: SessionMode,
    pub hint: Option<String>,
    pub sector_size: Option<u64>,
    pub sandbox_max_bytes: Option<u64>,
    pub registry: FsRegistry,
}

impl SessionOptions {
    pub fn new(mode: SessionMode) -> Self {
        Self {
            mode,
            hint: None,
            sector_size: None,
            sandbox_max_bytes: Some(DEFAULT_SANDBOX_MAX_BYTES),
            registry: rimfs::default_registry(),
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_sector_size(mut self, sector_size: u64) -> Self {
        self.sector_size = Some(sector_size);
        self
    }

    pub fn with_sandbox_limit(mut self, max_bytes: Option<u64>) -> Self {
        self.sandbox_max_bytes = max_bytes;
        self
    }

    pub fn with_registry(mut self, registry: FsRegistry) -> Self {
        self.registry = registry;
        self
    }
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

enum SessionBackend<'a> {
    Memory(OwnedMemRimIO),
    ReadOnly(Box<dyn RimRead + 'a>),
    ReadWrite(Box<dyn RimIO + 'a>),
}

impl<'a> SessionBackend<'a> {
    fn as_read_mut(&mut self) -> &mut dyn RimRead {
        match self {
            Self::Memory(m) => m,
            Self::ReadOnly(r) => r.as_mut(),
            Self::ReadWrite(rw) => rw.as_mut(),
        }
    }

    fn as_io_mut(&mut self) -> Option<&mut dyn RimIO> {
        match self {
            Self::Memory(m) => Some(m),
            Self::ReadOnly(_) => None,
            Self::ReadWrite(rw) => Some(rw.as_mut()),
        }
    }
}

fn auto_scan_disk(io: &mut dyn RimRead) -> DiskResult<Option<DiskInfo>> {
    if io.total_size().unwrap_or(0) < 512 {
        return Ok(None);
    }
    // Try standard 512-byte sectors first, then 4096-byte (4Kn) Advanced Format sectors.
    // Distinguish raw volumes (MbrKind::Empty -> Ok(None)) from detected-but-corrupted tables (Err).
    let mut last_err = None;
    for sector_size in [512u64, 4096u64] {
        match scan_disk_with_sector(io, sector_size) {
            Ok(info) if !info.partitions.is_empty() => return Ok(Some(info)),
            Ok(info) if matches!(info.mbr_kind, MbrKind::Empty) => return Ok(None),
            Ok(_) => {}
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }
    if let Some(err) = last_err {
        return Err(DiskError::Partition(err));
    }
    Ok(None)
}

/// Persistent mutable VFS handle opened on a [`DiskSession`] partition.
///
/// Keeps the container and filesystem state (including archive indexes and allocator caches)
/// alive across multiple operations, and automatically propagates [`FsVfsMut::is_poisoned`]
/// back to the parent [`DiskSession`] on drop.
pub struct MountedVfsMut<'a> {
    vfs: Box<dyn FsVfsMut + 'a>,
    session_poisoned: &'a mut bool,
}

impl<'a> Deref for MountedVfsMut<'a> {
    type Target = dyn FsVfsMut + 'a;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.vfs.as_ref()
    }
}

impl<'a> DerefMut for MountedVfsMut<'a> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.vfs.as_mut()
    }
}

impl Drop for MountedVfsMut<'_> {
    fn drop(&mut self) {
        if self.vfs.mutation_state() == MutationState::BatchActive {
            match self.vfs.abort_batch() {
                Ok(AbortOutcome::Clean) => {}
                _ => *self.session_poisoned = true,
            }
        }
        if self.vfs.is_poisoned() {
            *self.session_poisoned = true;
        }
    }
}

/// Portable disk image session encapsulating container format, partition table,
/// access mode, bounded persistent sandbox overlay (backed by `rimio::BorrowedOverlayRimIO`),
/// poison tracking, and modular [`FsRegistry`].
pub struct DiskSession<'a> {
    backend: SessionBackend<'a>,
    #[cfg(feature = "std")]
    path: Option<PathBuf>,
    label: String,
    mode: SessionMode,
    backing_size: u64,
    format: ImageFormat,
    logical_len: u64,
    sector_size: u64,
    scan: Option<DiskInfo>,
    registry: FsRegistry,
    hint: Option<String>,
    sandbox_pages: BTreeMap<u64, Box<[u8]>>,
    sandbox_max_bytes: Option<u64>,
    poisoned: bool,
}

impl<'a> DiskSession<'a> {
    /// Creates a session directly from an owned in-memory `Vec<u8>` buffer (`ReadOnly`, `ReadWrite`, or `Sandbox`).
    ///
    /// Use [`DiskSession::into_container_bytes`], [`DiskSession::export_logical_bytes`], or
    /// [`DiskSession::export_logical_to`] to retrieve the modified image.
    pub fn from_vec(bytes: Vec<u8>, mode: SessionMode, hint: Option<String>) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode);
        opts.hint = hint;
        Self::from_vec_with_options(bytes, opts)
    }

    /// Creates an in-memory `Vec<u8>` session with a custom [`FsRegistry`].
    pub fn from_vec_with_registry(
        bytes: Vec<u8>,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode).with_registry(registry);
        opts.hint = hint;
        Self::from_vec_with_options(bytes, opts)
    }

    /// Creates an in-memory `Vec<u8>` session with explicit [`SessionOptions`] (including optional sector size).
    pub fn from_vec_with_options(bytes: Vec<u8>, options: SessionOptions) -> DiskResult<Self> {
        Self::init(
            SessionBackend::Memory(OwnedMemRimIO::new(bytes)),
            #[cfg(feature = "std")]
            None,
            "<memory>".to_string(),
            options,
        )
    }

    /// Creates a session from any read-only [`RimRead`] backend (`ReadOnly` or `Sandbox` mode),
    /// including borrowed streams returned by [`FsVfs::open_file`] for recursive image nesting.
    pub fn from_read(
        io: Box<dyn RimRead + 'a>,
        mode: SessionMode,
        hint: Option<String>,
    ) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode);
        opts.hint = hint;
        Self::from_read_with_options(io, opts)
    }

    /// Creates a session from any read-only [`RimRead`] backend with a custom [`FsRegistry`].
    pub fn from_read_with_registry(
        io: Box<dyn RimRead + 'a>,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode).with_registry(registry);
        opts.hint = hint;
        Self::from_read_with_options(io, opts)
    }

    /// Creates a session from any read-only [`RimRead`] backend with explicit [`SessionOptions`].
    pub fn from_read_with_options(
        io: Box<dyn RimRead + 'a>,
        options: SessionOptions,
    ) -> DiskResult<Self> {
        if options.mode == SessionMode::ReadWrite {
            return Err(DiskError::ReadOnly);
        }
        Self::init(
            SessionBackend::ReadOnly(io),
            #[cfg(feature = "std")]
            None,
            "<memory>".to_string(),
            options,
        )
    }

    /// Creates a session from any read-write [`RimIO`] backend (`ReadOnly`, `ReadWrite`, or `Sandbox`).
    pub fn from_io(
        io: Box<dyn RimIO + 'a>,
        mode: SessionMode,
        hint: Option<String>,
    ) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode);
        opts.hint = hint;
        Self::from_io_with_options(io, opts)
    }

    /// Creates a session from any read-write [`RimIO`] backend with a custom [`FsRegistry`].
    pub fn from_io_with_registry(
        io: Box<dyn RimIO + 'a>,
        mode: SessionMode,
        hint: Option<String>,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        let mut opts = SessionOptions::new(mode).with_registry(registry);
        opts.hint = hint;
        Self::from_io_with_options(io, opts)
    }

    /// Creates a session from any read-write [`RimIO`] backend with explicit [`SessionOptions`].
    pub fn from_io_with_options(
        io: Box<dyn RimIO + 'a>,
        options: SessionOptions,
    ) -> DiskResult<Self> {
        Self::init(
            SessionBackend::ReadWrite(io),
            #[cfg(feature = "std")]
            None,
            "<memory>".to_string(),
            options,
        )
    }

    /// Opens a host image file in the requested [`SessionMode`], detects its container format,
    /// and scans its partition table (512-byte and 4096-byte sectors).
    #[cfg(feature = "std")]
    pub fn open(path: impl AsRef<Path>, mode: SessionMode) -> DiskResult<Self> {
        Self::open_with_options(path, SessionOptions::new(mode))
    }

    /// Opens a host image file with a custom [`FsRegistry`].
    #[cfg(feature = "std")]
    pub fn open_with_registry(
        path: impl AsRef<Path>,
        mode: SessionMode,
        registry: FsRegistry,
    ) -> DiskResult<Self> {
        Self::open_with_options(path, SessionOptions::new(mode).with_registry(registry))
    }

    /// Opens a host image file with explicit [`SessionOptions`] (including optional sector size).
    #[cfg(feature = "std")]
    pub fn open_with_options(
        path: impl AsRef<Path>,
        mut options: SessionOptions,
    ) -> DiskResult<Self> {
        let path = path.as_ref().to_path_buf();
        if options.hint.is_none() {
            options.hint = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
        }
        let label = path.display().to_string();

        let backend = match options.mode {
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

        Self::init(backend, Some(path), label, options)
    }

    fn init(
        mut backend: SessionBackend<'a>,
        #[cfg(feature = "std")] path: Option<PathBuf>,
        label: String,
        options: SessionOptions,
    ) -> DiskResult<Self> {
        if let Some(sector_size) = options.sector_size {
            validate_sector_size(sector_size)?;
        }
        let backing_size = backend.as_read_mut().total_size()?;
        let (format, logical_len, sector_size, scan) = {
            let mut img_io = open_image_read_io(backend.as_read_mut())?;
            let format = img_io.format();
            let logical_len = img_io.total_size().unwrap_or(backing_size);
            let (sector_size, scan) = if let Some(sector_size) = options.sector_size {
                let scan = if logical_len < 512 {
                    None
                } else {
                    let info = scan_disk_with_sector(&mut img_io, sector_size)?;
                    (!info.partitions.is_empty()).then_some(info)
                };
                (sector_size, scan)
            } else {
                let scan = auto_scan_disk(&mut img_io)?;
                let sector_size = scan
                    .as_ref()
                    .map(|s| s.sector_size)
                    .unwrap_or(DEFAULT_SECTOR_SIZE);
                (sector_size, scan)
            };
            (format, logical_len, sector_size, scan)
        };

        Ok(Self {
            backend,
            #[cfg(feature = "std")]
            path,
            label,
            mode: options.mode,
            backing_size,
            format,
            logical_len,
            sector_size,
            scan,
            registry: options.registry,
            hint: options.hint,
            sandbox_pages: BTreeMap::new(),
            sandbox_max_bytes: options.sandbox_max_bytes,
            poisoned: false,
        })
    }

    /// Configures an explicit upper bound in bytes for dirty sandbox pages (`None` = unlimited).
    pub fn with_sandbox_limit(mut self, max_bytes: Option<u64>) -> Self {
        self.sandbox_max_bytes = max_bytes;
        self
    }

    /// Sets the upper bound in bytes for dirty sandbox pages (`None` = unlimited).
    pub fn set_sandbox_limit(&mut self, max_bytes: Option<u64>) {
        self.sandbox_max_bytes = max_bytes;
    }

    /// Returns the configured sandbox memory limit in bytes, if any.
    #[inline]
    pub fn sandbox_limit(&self) -> Option<u64> {
        self.sandbox_max_bytes
    }

    /// Re-scans the partition table using an explicit logical sector size (e.g. `512`, `2048`, `4096`).
    pub fn rescan_with_sector_size(&mut self, sector_size: u64) -> DiskResult<()> {
        validate_sector_size(sector_size)?;
        if self.logical_len < 512 {
            self.scan = None;
            self.sector_size = sector_size;
            return Ok(());
        }
        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
        let info = scan_disk_with_sector(&mut img_io, sector_size)?;
        self.scan = (!info.partitions.is_empty()).then_some(info);
        self.sector_size = sector_size;
        Ok(())
    }

    /// Consumes a session created with [`DiskSession::from_vec`] and returns the original container
    /// `Vec<u8>` buffer.
    ///
    /// Rejects poisoned sessions and `Sandbox` sessions with unmaterialized dirty pages — use
    /// [`DiskSession::export_logical_bytes`] or [`DiskSession::export_logical_to`] to export
    /// the modified logical image, or [`DiskSession::discard_sandbox`] first.
    pub fn into_container_bytes(self) -> DiskResult<Vec<u8>> {
        self.ensure_not_poisoned()?;
        if self.mode == SessionMode::Sandbox && !self.sandbox_pages.is_empty() {
            return Err(DiskError::Unsupported(
                "Sandbox session has dirty overlay pages; use export_logical_bytes()/export_logical_to() or discard_sandbox() first",
            ));
        }
        match self.backend {
            SessionBackend::Memory(mem) => Ok(mem.into_vec()),
            _ => Err(DiskError::Unsupported(
                "into_container_bytes is only supported for sessions created via DiskSession::from_vec",
            )),
        }
    }

    /// Streams the full logical RAW disk image (applying any dirty sandbox overlay pages) into `dst`
    /// using a bounded 64 KiB scratch buffer without allocating the entire disk in memory.
    ///
    /// Returns the total number of bytes written.
    pub fn export_logical_to(&mut self, dst: &mut dyn RimWrite) -> DiskResult<u64> {
        self.ensure_not_poisoned()?;
        let total = self.logical_len;
        if total == 0 {
            dst.flush()?;
            return Ok(0);
        }
        let chunk_size = (64 * 1024usize).min(usize::try_from(total).unwrap_or(64 * 1024));
        let mut buf = vec![0u8; chunk_size];
        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;

        if self.mode == SessionMode::Sandbox && !self.sandbox_pages.is_empty() {
            let mut overlay = BorrowedOverlayRimIO::<_, DEFAULT_SPARSE_PAGE_SIZE>::new_borrowed(
                &mut img_io,
                total,
                &mut self.sandbox_pages,
            );
            rimio::copy_range(&mut overlay, dst, 0, 0, total, &mut buf)?;
        } else {
            rimio::copy_range(&mut img_io, dst, 0, 0, total, &mut buf)?;
        }
        dst.flush()?;
        Ok(total)
    }

    /// Exports the full logical RAW disk image bytes (applying any dirty sandbox overlay pages).
    pub fn export_logical_bytes(&mut self) -> DiskResult<Vec<u8>> {
        self.ensure_not_poisoned()?;
        let len = usize::try_from(self.logical_len)
            .map_err(|_| DiskError::Unsupported("Logical image exceeds addressable memory"))?;
        let mut out = vec![0u8; len];
        let mut mem = rimio::MemRimIO::new(&mut out);
        self.export_logical_to(&mut mem)?;
        Ok(out)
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
        self.sandbox_pages.len() * DEFAULT_SPARSE_PAGE_SIZE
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
    pub fn sector_size(&self) -> u64 {
        self.sector_size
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

    /// Opens a persistent read-only [`FsVfs`] handle on the selected partition.
    ///
    /// Prefer this over repeated [`DiskSession::stat`] / [`DiskSession::read_dir_entries`]
    /// calls when performing many operations on the same partition (especially archives like
    /// ZIP, TAR, or ISO 9660 whose index is built once at open time).
    pub fn open_vfs_read(&mut self, partition: Option<usize>) -> DiskResult<Box<dyn FsVfs + '_>> {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        let img_io = open_image_read_io(self.backend.as_read_mut())?;
        if self.mode == SessionMode::Sandbox {
            let overlay = BorrowedOverlayRimIO::<_, DEFAULT_SPARSE_PAGE_SIZE>::new_borrowed(
                img_io,
                self.logical_len,
                &mut self.sandbox_pages,
            )
            .with_max_bytes(self.sandbox_max_bytes);
            let bounded = BoundedRimIO::new(overlay, offset, len);
            Ok(self.registry.open_read(Box::new(bounded), hint)?)
        } else {
            let bounded = BoundedRimRead::new(img_io, offset, len);
            Ok(self.registry.open_read(Box::new(bounded), hint)?)
        }
    }

    /// Opens a persistent mutable [`MountedVfsMut`] handle on the selected partition.
    ///
    /// Keeps the underlying container, filesystem metadata, and sandbox overlay alive across
    /// multiple mutations and automatically propagates [`FsVfsMut::is_poisoned`] back to this
    /// session when the handle is dropped.
    pub fn open_vfs_mut(&mut self, partition: Option<usize>) -> DiskResult<MountedVfsMut<'_>> {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        let vfs = match self.mode {
            SessionMode::ReadOnly => return Err(DiskError::ReadOnly),
            SessionMode::ReadWrite => {
                let rw = self.backend.as_io_mut().ok_or(DiskError::ReadOnly)?;
                let img_io = open_image_io(rw)?;
                let bounded = BoundedRimIO::new(img_io, offset, len);
                self.registry.open_mut(Box::new(bounded), hint)?
            }
            SessionMode::Sandbox => {
                let img_io = open_image_read_io(self.backend.as_read_mut())?;
                let overlay = BorrowedOverlayRimIO::<_, DEFAULT_SPARSE_PAGE_SIZE>::new_borrowed(
                    img_io,
                    self.logical_len,
                    &mut self.sandbox_pages,
                )
                .with_max_bytes(self.sandbox_max_bytes);
                let bounded = BoundedRimIO::new(overlay, offset, len);
                self.registry.open_mut(Box::new(bounded), hint)?
            }
        };

        Ok(MountedVfsMut {
            vfs,
            session_poisoned: &mut self.poisoned,
        })
    }

    /// Runs a closure with a read-only [`FsVfs`] opened on the selected partition.
    pub fn with_vfs_read<T, F>(&mut self, partition: Option<usize>, f: F) -> DiskResult<T>
    where
        F: FnOnce(&mut dyn FsVfs) -> DiskResult<T>,
    {
        let mut vfs = self.open_vfs_read(partition)?;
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
        let res = {
            let mut vfs = self.open_vfs_mut(partition)?;
            f(&mut *vfs)
        };
        if res.is_ok() && self.poisoned {
            return Err(DiskError::Poisoned);
        }
        res
    }

    /// Non-destructively edits an existing archive (`ZIP`, `TAR`, or `ISO9660`) opened in this
    /// session and streams the rebuilt archive into a separate `dst` backend.
    ///
    /// Unlike in-place block filesystem mutations ([`DiskSession::open_vfs_mut`]), the rebuilt
    /// archive may freely grow or shrink; the source backend is never modified.
    ///
    /// Returns the exact logical size in bytes written to `dst`.
    pub fn edit_archive_to<F>(
        &mut self,
        partition: Option<usize>,
        dst: &mut dyn RimIO,
        f: F,
    ) -> DiskResult<u64>
    where
        F: FnOnce(&mut dyn FsVfsMut) -> DiskResult<()>,
    {
        self.ensure_not_poisoned()?;
        let (offset, len) = self.resolve_partition_bounds(partition)?;
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };

        let mut img_io = open_image_read_io(self.backend.as_read_mut())?;
        let driver_id = {
            let mut probe_io = BoundedRimRead::new(&mut img_io, offset, len);
            self.registry.probe(&mut probe_io, hint)?.identifier()
        };

        struct ReadOnlySourceAdapter<R>(R);
        impl<R: RimRead> RimRead for ReadOnlySourceAdapter<R> {
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
                self.0.read_at(offset, buf)
            }
            fn total_size(&mut self) -> rimio::RimIOResult<u64> {
                self.0.total_size()
            }
        }
        impl<R: RimRead> RimWrite for ReadOnlySourceAdapter<R> {
            fn write_at(&mut self, _: u64, _: &[u8]) -> rimio::RimIOResult {
                Err(rimio::RimIOError::Unsupported)
            }
            fn flush(&mut self) -> rimio::RimIOResult {
                Ok(())
            }
        }
        impl<R: RimRead> RimIO for ReadOnlySourceAdapter<R> {
            fn set_offset(&mut self, _: u64) -> u64 {
                0
            }
            fn partition_offset(&self) -> u64 {
                0
            }
        }

        let bounded = ReadOnlySourceAdapter(BoundedRimRead::new(img_io, offset, len));
        match driver_id {
            #[cfg(feature = "zip")]
            "ZIP" => {
                let mut vfs = rimfs::zip::ZipVfs::open_editable(bounded)?;
                f(&mut vfs)?;
                if vfs.mutation_state() != rimfs::core::vfs::MutationState::Ready {
                    return Err(DiskError::Poisoned);
                }
                Ok(vfs.rebuild_to(dst)?)
            }
            #[cfg(feature = "tar")]
            "TAR" => {
                let mut vfs = rimfs::tar::TarVfs::open_editable(bounded)?;
                f(&mut vfs)?;
                if vfs.mutation_state() != rimfs::core::vfs::MutationState::Ready {
                    return Err(DiskError::Poisoned);
                }
                Ok(vfs.rebuild_to(dst)?)
            }
            #[cfg(feature = "iso")]
            "ISO9660" => {
                let mut vfs = rimfs::iso::IsoVfs::open_editable(bounded)?;
                f(&mut vfs)?;
                if vfs.mutation_state() != rimfs::core::vfs::MutationState::Ready {
                    return Err(DiskError::Poisoned);
                }
                Ok(vfs.rebuild_to(dst)?)
            }
            _ => {
                let _ = (bounded, dst, f);
                Err(DiskError::Unsupported(
                    "edit_archive_to is only supported for ZIP, TAR, and ISO9660 archives",
                ))
            }
        }
    }

    /// Returns `true` if the selected partition/volume is an editable archive format
    /// (`ZIP`, `TAR`, or `ISO9660`).
    pub fn is_archive(&mut self, partition: Option<usize>) -> bool {
        let Ok((offset, len)) = self.resolve_partition_bounds(partition) else {
            return false;
        };
        let hint = if self.scan.is_none() {
            self.hint.as_deref()
        } else {
            None
        };
        let Ok(mut img_io) = open_image_read_io(self.backend.as_read_mut()) else {
            return false;
        };
        let mut probe_io = BoundedRimRead::new(&mut img_io, offset, len);
        matches!(
            self.registry
                .probe(&mut probe_io, hint)
                .map(|d| d.identifier()),
            Ok("ZIP" | "TAR" | "ISO9660")
        )
    }

    /// Non-destructively edits an unpartitioned host archive file (`ZIP`, `TAR`, or `ISO9660`)
    /// opened via [`DiskSession::open`] in [`SessionMode::ReadWrite`].
    ///
    /// Rebuilds the archive into a sibling temporary file (`<path>.rim.tmp`), truncates it to the
    /// exact logical size, syncs it to disk, atomically replaces the target file, and reopens the
    /// session backend. On any error the temporary file is removed and the original file remains
    /// untouched.
    #[cfg(feature = "std")]
    pub fn edit_archive_file<F>(&mut self, f: F) -> DiskResult<u64>
    where
        F: FnOnce(&mut dyn FsVfsMut) -> DiskResult<()>,
    {
        self.ensure_not_poisoned()?;
        if self.mode != SessionMode::ReadWrite {
            return Err(DiskError::ReadOnly);
        }
        if self.scan.is_some() {
            return Err(DiskError::Unsupported(
                "edit_archive_file only supports unpartitioned archive files",
            ));
        }
        let target_path = self.path.clone().ok_or(DiskError::Unsupported(
            "edit_archive_file requires a host file session opened via DiskSession::open",
        ))?;

        let base_name = target_path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        let pid = std::process::id();
        static TMP_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

        // Exclusively create a unique sibling temp file (`create_new(true)` = O_CREAT | O_EXCL)
        // so we never follow an existing symlink or truncate an unrelated `.rim.tmp` file.
        let mut created: Option<(std::path::PathBuf, std::fs::File)> = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let mut tmp_name = base_name.clone();
            tmp_name.push(alloc::format!(".rim.{pid}.{seq}.tmp"));
            let candidate = target_path.with_file_name(tmp_name);
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(DiskError::from(err)),
            }
        }
        let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
            DiskError::from(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to allocate unique temporary sibling file",
            ))
        })?;

        let rebuild_res = (|| -> DiskResult<u64> {
            let written = {
                let mut tmp_io = rimio::prelude::StdRimIO::new(&mut tmp_file);
                self.edit_archive_to(None, &mut tmp_io, f)?
            };
            tmp_file.set_len(written)?;
            tmp_file.sync_all()?;
            drop(tmp_file);
            Ok(written)
        })();

        let written = match rebuild_res {
            Ok(w) => w,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        };

        // Release the open file handle before replacing the target file (required on Windows).
        self.backend = SessionBackend::Memory(OwnedMemRimIO::new(Vec::new()));
        if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
            let _ = std::fs::remove_file(&tmp_path);
            self.poisoned = true;
            return Err(DiskError::from(err));
        }

        let reopened = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target_path)?;
        self.backend = SessionBackend::ReadWrite(Box::new(FileRimIO::new(reopened)));
        self.backing_size = written;
        self.logical_len = written;
        Ok(written)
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
            let overlay = BorrowedOverlayRimIO::<_, DEFAULT_SPARSE_PAGE_SIZE>::new_borrowed(
                &mut img_io,
                self.logical_len,
                &mut self.sandbox_pages,
            )
            .with_max_bytes(self.sandbox_max_bytes);
            let mut bounded = BoundedRimIO::new(overlay, offset, len);
            Ok(self.registry.check(&mut bounded, hint)?)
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
