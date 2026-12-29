# rimdisk

[![crates.io](https://img.shields.io/crates/v/rimdisk.svg)](https://crates.io/crates/rimdisk)
[![Documentation](https://docs.rs/rimdisk/badge.svg)](https://docs.rs/rimdisk)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../LICENSE)
[![no_std](https://img.shields.io/badge/no__std-supported-green.svg)](#cargo-features)

**`rimdisk`** is the portable disk image session, sandbox overlay, and logical transfer engine of the **[RIM](../README.md)** toolkit.

It unifies container decapsulation (`rimimg`), partition table scanning (`rimpart`), and filesystem VFS access (`rimfs`) behind a single `no_std + alloc` **`DiskSession<'a>`** abstraction usable from host CLIs, WebAssembly, and UEFI firmware.

---

## Key Capabilities

- **Owned or Borrowed Backends (`DiskSession<'a>`)**:
  - `DiskSession::open(path, mode)` (`std`): opens host disk images or archives (`RAW`, `VHD`, `VMDK`, `VDI`, `QCOW2`, `ZIP`, `TAR`, `ISO 9660`).
  - `DiskSession::from_vec(bytes, mode)` / `from_read(reader)` / `from_io(io, mode)` (`no_std + alloc`): works over any `RimRead` or `RimIO` backend, including **recursive nesting** (opening a `.vhd`/`.qcow2`/`.img` directly from `vfs.open_file()`).
- **Explicit Sector Geometry (`SessionOptions`)**:
  - Automatic `512` B / `4096` B (`4Kn`) detection by default, or explicit sector size via `SessionOptions::new().with_sector_size(4096)` (validated centrally via `rimpart::validate_sector_size`).
  - Distinguishes clean raw volumes from corrupted MBR/GPT partition tables (fail-closed).
- **Bounded Copy-on-Write Sandbox (`SessionMode::Sandbox`)**:
  - Backed by `rimio::BorrowedOverlayRimIO`, keeping all mutations in an ephemeral sparse page table without modifying the underlying image.
  - Configurable RAM cap via `SessionOptions::with_sandbox_limit(bytes)` and instant reset via `discard_sandbox()`.
  - Streaming logical export via `export_logical_to(&mut writer)` / `export_logical_bytes()`, or container recovery via `into_container_bytes()`.
- **Fail-Closed Poison Propagation**:
  - Persistent `open_vfs_read()` and `MountedVfsMut` handles propagate poison state and abandoned active batches back to the session on `Drop`.
- **Non-Destructive Archive Editing**:
  - `edit_archive_to(partition, dst, f)` (`no_std + alloc`): rebuilds `ZIP`, `TAR`, or `ISO 9660` archives into a separate destination backend without modifying the source.
  - `edit_archive_file(f)` (`std`): atomic sibling `.rim.tmp` rebuild + `set_len` + `sync_all` + handle release + rename.
- **High-Level Transfers**:
  - `copy_between_sessions`, `copy_from_host`, and `copy_to_host` built on `rimfs_core::vfs::copy_vfs`.

---

## Installation

```bash
cargo add rimdisk
```

For `no_std + alloc` environments (e.g., WASM or UEFI):

```bash
cargo add rimdisk --no-default-features --features alloc,fat,ext,ntfs,exfat,tar,zip,iso
```

---

## Quick Example

```rust
use rimdisk::{DiskSession, SessionMode, SessionOptions};
use rimfs::core::resolver::attr::FileAttributes;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let opts = SessionOptions::new()
        .with_sandbox_limit(16 * 1024 * 1024);

    let mut session = DiskSession::open_with_options("disk.vhd", SessionMode::Sandbox, opts)?;

    // Inspect partitions and list root of partition #1
    for entry in session.read_dir(Some(1), "/")? {
        println!("{} ({} bytes)", entry.name, entry.size);
    }

    // Mutate inside the bounded CoW sandbox (disk.vhd on disk stays untouched)
    session.with_vfs_mut(Some(1), |vfs| {
        vfs.create_dir("/demo", &FileAttributes::new_dir())?;
        Ok(())
    })?;

    Ok(())
}
```

---

## Cargo Features

- **`std`** (default): Enables host file constructors (`DiskSession::open`, `edit_archive_file`, `copy_from_host`, `copy_to_host`).
- **`alloc`**: Enables `DiskSession` in `no_std` environments.
- **`fat`**, **`exfat`**, **`ext`**, **`ntfs`**, **`tar`**, **`zip`**, **`iso`**: Forwarded to `rimfs` to select active filesystem drivers.

---

## Related Documentation

- **[Architecture Overview](../docs/ARCHITECTURE.md)**
- **[Containers, Partitions & Storage I/O](../docs/CONTAINERS.md)**
- **[Migration Guide 0.11.x → 0.12.0](../docs/MIGRATION_0_12.md)**
- **[Workspace Overview](../README.md)**
