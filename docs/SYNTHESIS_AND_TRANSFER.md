# Storage Synthesis, Disk Sessions & Transfer Engine (`rimgen`, `rimdisk`, `rimcli`, `rimhost`)

This document details the high-level orchestration components of RIM: the declarative synthesis engine ([`rimgen`](../rimgen)), the portable session & sandbox crate ([`rimdisk`](../rimdisk)), the universal rootless transfer & shell CLI ([`rimcli`](../rimcli)), and the host operating system integration layer ([`rimhost`](../rimhost)).

---

## 1. Declarative Storage Synthesis (`rimgen`)

[`rimgen`](../rimgen) is a library-first storage layout synthesis engine that transforms declarative TOML configuration files into complete, bootable virtual disks or physical media images.

```mermaid
graph TD
    TOML["layout.toml<br/>(Disk size, table type, partitions, files)"] --> PARSE["rimgen Layout Parser<br/>(Validates geometry, alignment & formats)"]
    PARSE --> RESOLVE["Boundary & Alignment Resolver<br/>(1 MiB / 4 KiB boundaries, auto-sizing)"]
    RESOLVE --> STAGE1["Stage 1: Allocate Disk Storage (RimIO)"]
    STAGE1 --> STAGE2["Stage 2: Write Primary Partition Table (rimpart)"]
    STAGE2 --> STAGE3["Stage 3: Format Filesystems (rimfs-*)"]
    STAGE3 --> STAGE4["Stage 4: Inject Payload Files & Permissions"]
    STAGE4 --> STAGE5["Stage 5: Finalize CRC32 & Backup Partition Table"]
    STAGE5 --> OUTPUT["Final Virtual Disk Image<br/>(RAW / QCOW2 / VHD / VMDK / VDI)"]
```

### 1.1 The `layout.toml` Specification

The declarative schema defines disk geometry, partition layouts, filesystems, and payload injection mappings:

```toml
[disk]
size = "2G"             # Supports units: B, K, M, G, T, or auto
table = "gpt"           # Partition table: 'gpt' or 'mbr'
alignment = "1M"        # Default partition alignment: 1M (1,048,576 bytes)

[[partitions]]
name = "ESP"
fs = "fat32"            # fat12, fat16, fat32, exfat, ext2, ext3, ext4, ntfs, iso9660
size = "256M"
bootable = true

[partitions.files]
"/EFI/BOOT/BOOTX64.EFI" = "target/x86_64-unknown-uefi/release/boot.efi"
"/loader/entries.conf"  = "config/entries.conf"

[[partitions]]
name = "rootfs"
fs = "ext4"
size = "auto"           # Automatically calculated from injected payloads + overhead

[partitions.files]
"/" = "build/rootfs_tree/"
```

### 1.2 Layout Resolution Algorithms

During the parsing phase, `rimgen` performs mathematical validation on the partition layout:

1. **Alignment Enforcement**:
   Partitions are aligned to configurable block boundaries (default: `1 MiB` = $2,048$ sectors of 512 bytes). This eliminates misaligned I/O performance penalties on physical SSDs, NVMe drives, and virtual hypervisors.
2. **Dynamic `size = "auto"` Calculation**:
   When a partition specifies `size = "auto"`, `rimgen`:
   - Walks the host source directories to compute total file payload size.
   - Computes filesystem metadata overhead:
     - **FAT32**: Reserved sectors, FAT1/FAT2 tables, root cluster.
     - **Ext4**: Superblock copies, Block Group Descriptor Tables (BGDT), inode allocation tables, and journal reservation.
     - **NTFS**: `$MFT` initial reservation (typically 12.5% of volume), `$LogFile`, `$Bitmap`, and directory B-trees.
   - Rounds up the computed size to the next partition alignment boundary.
3. **Collision Detection**:
   Ensures that partition ranges never overlap and that the final partition does not exceed the designated disk capacity or collide with the secondary GPT array at `LBA END-33`.

### 1.3 The Multi-Stage Build Pipeline

Synthesis is executed by [`rimgen::build_on_io`](../rimgen/src/builder/mod.rs) using zero-allocation sub-slicing:

- **Step 1: Partition Table Initialization**:
  Emits the Protective MBR and Primary GPT Header (or standard MBR).
- **Step 2: Partition Slicing**:
  For each partition, a [`BoundedRimIO`](../rimio/src/mem.rs) view is constructed covering exactly the partition's allocated sector range $[LBA_{start}, LBA_{end}]$.
- **Step 3: In-Place Formatting**:
  The appropriate `FsFormatter` formats the filesystem directly into the bounded view.
- **Step 4: Tree Injection**:
  The `FsTreeInjector` ingests host files and directory trees into the partition.
- **Step 5: Integrity Finalization**:
  Calculates partition entry array CRC32 checksums, updates the Primary GPT Header, and writes the Secondary Backup GPT at the end of the disk.

---

## 2. Portable Disk Session & Sandbox Architecture (`rimdisk`)

[`rimdisk`](../rimdisk) provides `DiskSession<'a>`, a `no_std + alloc` session facade that coordinates `rimimg` container decapsulation, `rimpart` partition scanning, and `rimfs` VFS lifecycle management across host CLIs, WebAssembly, and UEFI firmware.

### 2.1 Session Modes & Bounded Sandbox (`SessionMode`, `SessionOptions`)

| Mode | Underlying Storage | Mutation Behavior |
|---|---|---|
| `SessionMode::ReadOnly` | `&mut dyn RimRead` (or owned `FileRimIO` / `Vec`) | Read-only probing, `open_vfs_read()`, and `check_partition()`; all writes rejected. |
| `SessionMode::ReadWrite` | `&mut dyn RimIO` (or owned RW file / `Vec`) | Direct in-place `FsVfsMut` mutations on block filesystems; atomic `.rim.tmp` rebuild via `edit_archive_file()` on archives. |
| `SessionMode::Sandbox` | `BorrowedOverlayRimIO` over base backend | All writes stay in an ephemeral sparse memory page table; the underlying file/buffer is never modified. |

`SessionOptions` controls geometry and safety limits before opening:
- **`with_sector_size(bytes)`**: Explicitly sets logical sector size (`512`, `1024`, `2048`, or `4096` — validated via `rimpart::validate_sector_size`). Essential for `4Kn` MBR images or UEFI `EFI_BLOCK_IO_PROTOCOL` media where auto-detection would otherwise be ambiguous. Preserved even on unpartitioned raw volumes.
- **`with_sandbox_limit(max_bytes)`**: Caps total dirty RAM consumed by `SessionMode::Sandbox`. Exceeding the budget fails closed without corrupting the base image.

### 2.2 Fail-Closed Safety & Lifecycle Guarantees

- **Corrupted Partition Tables**: `DiskSession` distinguishes clean unpartitioned raw volumes from corrupted MBR/GPT tables and refuses to silently fall back to raw probing when a corrupt partition table is detected.
- **Poison & Abandoned-Batch Propagation**: `open_vfs_mut()` returns a `MountedVfsMut` guard. If a mutation poisons the VFS or the caller drops the handle while a batch is still `BatchActive`, `MountedVfsMut::drop` marks the entire `DiskSession` as poisoned (`DiskError::Poisoned`), and `with_vfs_mut()` checks the post-drop session state before returning `Ok`.
- **Recursive Nesting**: Because `DiskSession<'a>` borrows any `RimRead` / `RimIO` for lifetime `'a`, callers can open an inner `.vhd`, `.qcow2`, `.img`, or `.iso` directly from `outer_vfs.open_file("/nested.vhd")?`.
- **Logical Export vs. Container Recovery**:
  - `export_logical_to(&mut writer)` / `export_logical_bytes()`: streams the logical disk bytes (including sandbox edits) via `rimio::copy_range` (safe for >4 GiB on 32-bit targets).
  - `into_container_bytes()`: recovers the original container buffer (documented as raw container bytes, not merged with sandbox edits).
- **Non-Destructive Archive Editing**:
  - `edit_archive_to(partition, dst, f)`: opens `ZIP`, `TAR`, or `ISO 9660` via `open_editable()`, executes `f(&mut dyn FsVfsMut)`, and streams the rebuilt archive to `dst`.
  - `edit_archive_file(f)` (`std`): rebuilds into `<path>.rim.tmp`, truncates to exact logical length, calls `sync_all()`, releases the open OS handle, atomically replaces the target via `rename`, and reopens the session.

---

## 3. Rootless Logical Transfer & Interactive Shell (`rim copy`, `rim shell`)

The `rim copy` engine in [`rimcli`](../rimcli) provides universal, rootless logical transfers between host filesystems and disk image partitions (or between two disk images) without kernel drivers or mounting.

```mermaid
graph LR
    subgraph Sources["Transfer Topologies"]
        SRC_HOST["Host Filesystem<br/>(/var/data)"]
        SRC_IMG["Image Partition<br/>(disk1.img:1:/var)"]
    end

    subgraph Transfer["rim copy Engine"]
        DETECT["Container & FS Detection"]
        COW["OverlayRimIO (CoW)<br/>(Active during --dry-run)"]
        STREAM["Streaming Pipeline &<br/>Case Collision Detector"]
    end

    subgraph Destinations["Destinations"]
        DST_HOST["Host Filesystem<br/>(C:\backup)"]
        DST_IMG["Image Partition<br/>(disk2.qcow2:2:/backup)"]
    end

    SRC_HOST --> DETECT
    SRC_IMG --> DETECT
    DETECT --> COW --> STREAM
    STREAM --> DST_HOST
    STREAM --> DST_IMG
```

### 3.1 Universal Path Addressing

`rim copy` introduces strict, deterministic 1-based partition syntax:

```bash
# Copy from host to partition 1 of a raw disk image
rim copy ./payload.bin disk.img:1:/boot/payload.bin

# Copy from partition 2 of a QCOW2 image to local host directory
rim copy disk.qcow2:2:/etc/nginx/nginx.conf ./nginx.conf

# Cross-image transfer between two different filesystem types (e.g. EXT4 -> NTFS)
rim copy linux.img:2:/data/file.db windows.vhd:1:/data/file.db
```

### 3.2 In-Memory Simulation (`--dry-run`) & Archive Destinations

When `--dry-run` is specified:
- For **block filesystems** (`FAT`, `exFAT`, `EXT2/3/4`, `NTFS`), `rim copy` uses `DryRunVfs` / `SessionMode::Sandbox` (`BorrowedOverlayRimIO`), validating paths, case collisions, and free space with **zero writes to the target image**.
- For **archive destinations** (`ZIP`, `TAR`, `ISO 9660`), `rim copy --dry-run` executes `edit_archive_to` against a zero-allocation `DiscardRimIO` sink, and real runs execute `edit_archive_file` with atomic sibling `.rim.tmp` replacement.

### 3.3 Cross-Filesystem Semantic Translation

Different filesystems enforce incompatible metadata models. `rim copy` bridges these semantics automatically:

| Semantic Attribute | Source: EXT2/3/4 | Target: FAT / ExFAT | Target: NTFS 3.1 |
|---|---|---|---|
| **Case Sensitivity** | Case-sensitive (`File.txt` $\neq$ `file.txt`) | Case-preserving, case-insensitive | Case-preserving, case-insensitive |
| **Collision Handling** | Allowed | Collision Error flagged | Collision Error flagged |
| **Permissions** | Full POSIX mode (rwxr-xr-x) | Read-Only attribute mapping | Windows Security Descriptor (DACL) |
| **Timestamps** | Nanosecond atime/mtime/ctime | 10-ms (FAT32) / 10-ms (ExFAT) | 100-ns FILETIME |
| **Symlinks** | POSIX symlink (fast/slow) | Materialized / copied or skipped | Reparse point / Symbolic link |

---

## 4. Host System Interoperability (`rimhost`)

While RIM operates 100% rootless in userspace by default, [`rimhost`](../rimhost) provides native command generation when host-native mounting or OS-level device integration is explicitly requested.

```mermaid
graph TD
    RIMHOST["rimhost Command Builder"]
    WIN["Windows Builder<br/>(PowerShell Storage Module)"]
    LNX["Linux Builder<br/>(losetup, parted, mkfs)"]
    MAC["macOS Builder<br/>(hdiutil, diskutil)"]

    RIMHOST --> WIN & LNX & MAC
```

- **Windows (`rimhost::windows`)**:
  Generates idempotent PowerShell scripts utilizing the `Storage` and `Hyper-V` modules:
  - `New-VHD`, `Mount-VHD`, `Initialize-Disk`, `New-Partition`, `Format-Volume`.
- **Linux (`rimhost::linux`)**:
  Generates POSIX shell sequences for loopback device setup:
  - `losetup -Pf --show <image>`, `parted -s`, `mkfs.ext4`, `mount -o loop`.
- **macOS (`rimhost::macos`)**:
  Generates macOS disk management sequences:
  - `hdiutil attach -nomount`, `diskutil partitionDisk`, `newfs_msdos`, `hdiutil detach`.
