# Migration Guide: RIM 0.11.x → 0.12.0

RIM **0.12.0** unifies all read-only and mutable filesystem access under object-safe `FsVfs` and `FsVfsMut` traits, introduces the portable `rimdisk` session crate (`DiskSession<'a>`), adds `RimRead` / `BoundedRimRead` streaming I/O, and extends full CRUD support to ZIP, TAR, and ISO 9660 archives.

---

## 1. Quick Symbol Mapping

| Removed in 0.12.0 (`0.11.x`) | Replacement in 0.12.0 | Crate |
|---|---|---|
| `FsResolver`, `FsTreeResolver` | `FsVfs` (read-only) & `FsVfsMut` (read-write) | `rimfs-core::vfs` |
| `FsFilesystem::Resolver` / `FsFilesystem::resolver()` | `FsFilesystem::Vfs` / `FsFilesystem::vfs()` | `rimfs-core` |
| `FatResolver`, `ExFatResolver`, `ExtResolver`, `NtfsResolver`, `TarResolver`, `ZipResolver`, `IsoResolver` | `FatVfs`, `ExFatVfs`, `ExtVfs`, `NtfsVfs`, `TarVfs`, `ZipVfs`, `IsoVfs` | `rimfs-*` / `rimfs` |
| `StdResolver`, `StdInjector`, `SubpathInjector` | `StdVfs` (strictly root-confined) | `rimfs-core::vfs::std_vfs` |
| `DryRunStdInjector` | `DryRunVfs` | `rimfs-core::vfs::dry_run` |
| `copy_tree` | `copy_vfs` (`CopyOptions`, `CopyReport`, `CopyError`) | `rimfs-core::vfs::copy` |
| `FsTreeInjector::inject_tree_from_resolver` | `FsTreeInjector::inject_tree_from_vfs` | `rimfs-core` |
| Ad-hoc CLI session & overlay | `DiskSession<'a>`, `SessionOptions`, `SessionMode::Sandbox` | `rimdisk` |

---

## 2. Migrating Read-Only Code (`*Resolver` → `FsVfs`)

### Before (0.11.x)
```rust
use rimfs::fat::{FatMeta, FatResolver};
use rimfs_core::resolver::FsTreeResolver;

let meta = FatMeta::from_io(&mut io)?;
let mut resolver = FatResolver::new(&mut io, &meta);
let data = resolver.read_file("/EFI/BOOT/BOOTX64.EFI")?;
```

### After (0.12.0)
Open a typed VFS directly, or let `rimfs::default_registry()` probe and open any supported filesystem via `RimRead`:

```rust
use rimfs::core::vfs::FsVfs;
use rimfs::default_registry;

let registry = default_registry();
let driver = registry.probe(&mut reader, None)?;
let mut vfs = driver.open_read(&mut reader)?;

// Stat and list directories
let stat = vfs.stat("/EFI/BOOT/BOOTX64.EFI")?;
let entries = vfs.read_dir("/EFI/BOOT")?;

// Stream file contents with bounded memory (zero full-file RAM buffering)
let mut stream = vfs.open_file("/EFI/BOOT/BOOTX64.EFI")?;
let mut buf = [0u8; 4096];
stream.read_at(0, &mut buf)?;
```

Key behavioral changes:
- **`RimRead` for read-only drivers**: `open_read()` and `FsChecker::check_read()` take `&mut dyn RimRead` instead of `&mut dyn RimIO`, enforcing read-only access at the type level.
- **64-bit sizes (`u64`)**: `VfsStat::size`, `VfsDirEntry::size`, and stream offsets are strictly `u64` across all engines (safe on `wasm32` and 32-bit targets for >4 GiB files).
- **Streaming `open_file()`**: All 7 engines return bounded-memory `Box<dyn RimRead + '_>` streams (including EXT sparse holes, NTFS non-resident runs, TAR/ISO extents, ZIP Store CRC32, and ZIP Deflate 32 KiB streaming ring buffer).

---

## 3. Migrating Mutations & Transfers (`FsVfsMut` & `copy_vfs`)

### Interactive CRUD & Batches
Block filesystems (`FAT`, `exFAT`, `EXT2/3/4`, `NTFS`) support in-place `FsVfsMut` mutations with explicit batch mode and poison-state protection:

```rust
use rimfs::core::vfs::{FsVfsMut, WriteOptions};
use rimfs::core::resolver::attr::FileAttributes;

vfs.begin_batch()?;
vfs.create_dir("/config", &FileAttributes::new_dir())?;
vfs.write_file(
    "/config/app.toml",
    &mut rimio::VecRimIO::new(b"mode = \"prod\"\n".to_vec()),
    &FileAttributes::new_file(),
    WriteOptions { overwrite: true },
)?;
vfs.commit_batch()?;
```

> **Important contract**: While `BatchActive`, read methods (`stat`, `read_dir`, `open_file`) return `VfsError::InvalidState` to prevent observing partially-flushed on-disk state. Always call `commit_batch()` or `abort_batch()` before reading or dropping the VFS handle.

### VFS-to-VFS Copy (`copy_vfs`)
```rust
use rimfs::core::vfs::copy::{copy_vfs, CopyOptions};
use rimfs::core::vfs::std_vfs::StdVfs;

let mut host = StdVfs::open("./payload")?;
let report = copy_vfs(&mut host, "/", vfs, "/app", &CopyOptions::default())?;
```

### Non-Destructive Archive Editing (ZIP, TAR, ISO 9660)
Archives cannot safely be mutated in place when their logical size changes. Use `open_editable()` + `rebuild_to()` (or `DiskSession::edit_archive_to` / `edit_archive_file`):

```rust
use rimfs::zip::ZipVfs;
use rimfs::core::vfs::{FsVfsMut, WriteOptions};
use rimfs::core::resolver::attr::FileAttributes;

let mut vfs = ZipVfs::open_editable(source_io)?;
vfs.remove("/old.txt")?;
vfs.write_file(
    "/new.txt",
    &mut rimio::VecRimIO::new(b"updated".to_vec()),
    &FileAttributes::new_file(),
    WriteOptions { overwrite: true },
)?;
let written_bytes = vfs.rebuild_to(&mut destination_io)?;
```

- **ZIP**: Unchanged compressed payloads are streamed verbatim without recompression.
- **TAR**: Rebuilt in streaming USTAR / GNU `@LongLink` format without full-archive RAM buffering.
- **ISO 9660**: Remastered in streaming mode preserving Joliet, Rock Ridge, and standard El Torito boot images; hybrid MBR/GPT ISOs are refused fail-closed.

---

## 4. Adopting `rimdisk::DiskSession<'a>`

For host files, in-memory images, UEFI `BlockIO`, or nested images opened directly from `vfs.open_file()`, use `rimdisk::DiskSession`:

```rust
use rimdisk::{DiskSession, SessionMode, SessionOptions};

// Open with explicit sector geometry and a 32 MiB sandbox memory budget
let opts = SessionOptions::new()
    .with_sector_size(4096)
    .with_sandbox_limit(32 * 1024 * 1024);

let mut session = DiskSession::open_with_options("disk.qcow2", SessionMode::Sandbox, opts)?;
let entries = session.read_dir(Some(1), "/")?;

// Mutations stay in the bounded CoW overlay; disk.qcow2 is untouched
session.with_vfs_mut(Some(1), |vfs| {
    vfs.create_dir("/sandbox_test", &rimfs::core::resolver::attr::FileAttributes::new_dir())?;
    Ok(())
})?;

// Export modified logical disk in streaming mode, or discard changes
session.discard_sandbox();
```
