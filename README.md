# RIM (Rust Image Maker)

**RIM** is a modular, pure-Rust toolkit and engine for **generating, copying, manipulating, converting, verifying, and analyzing disk images and filesystems**.

Designed from the ground up for high reliability, streaming I/O, rootless userspace execution, cross-platform portability (Linux, macOS, Windows), and resource-constrained environments (`no_std`, `alloc`, and **UEFI firmware**).

[![CI](https://github.com/mkidv/rim/actions/workflows/ci.yml/badge.svg)](https://github.com/mkidv/rim/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Live Demo](https://img.shields.io/badge/Live%20Demo-mki.dev%2Frim-ff4081?style=flat-square&logo=googlechrome&logoColor=white)](https://mki.dev/rim)
[![WASM Playground](https://img.shields.io/badge/WASM%20Playground-Try%20it%20Online-00e5ff?style=flat-square&logo=webassembly&logoColor=white)](https://mki.dev/rim)

> 🚀 **Try RIM live in your browser — zero install, 100% client-side WebAssembly:**
> Test the interactive `layout.toml` playground with real-time partition visualizer, instant disk downloads, and in-browser UEFI x86_64 VM booting:
> 👉 **[mki.dev/rim](https://mki.dev/rim)**

---

## 📦 Modular Ecosystem (16 Workspace Crates + Forensic Analyzer)

The project is structured into modular, decoupled crates:

| Crate | Role & Capabilities |
|---|---|
| **[`rimcli`](rimcli)** | Unified modern CLI producing the **`rim`** binary (`generate`, `convert`, `check`, `partition`, `inspect`, `ls`, `tree`, `cat`, `stat`, `shell`, `copy`). |
| **[`rimdisk`](rimdisk)** | Portable `no_std + alloc` disk session (`DiskSession<'a>`), `SessionOptions`, bounded CoW sandbox overlay, non-destructive archive editing, and logical transfer engine. |
| **[`rimgen`](rimgen)** | Pure library-first declarative storage synthesis engine (`Layout`, `LayoutConfig`, `build_on_io`). |
| **[`rimimg`](rimimg)** | `no_std`-capable virtual machine disk containers (**RAW**, **VHD**, **VMDK**, **QCOW2**, **VDI**), detection, logical image I/O adapters, wrap/unwrap, and conversions. |
| **[`rimhost`](rimhost)** | OS-native tooling integration (Windows PowerShell/Storage, Linux `losetup`/`mkfs`, macOS `diskutil`). |
| **[`rimfs`](rimfs)** | Unified public facade crate and modular `FsRegistry` (`default_registry()`) for all 7 filesystems. |
| **[`rimfs-core`](rimfs-core)** | Core traits (`FsVfs`, `FsVfsMut`, `FsDriver`, `FsRegistry`, `FsFormatter`, `FsAllocator`, `FsTreeInjector`, `FsChecker`), `StdVfs`, `DryRunVfs`, `copy_vfs`, and shared archive mutation core. |
| **[`rimfs-fat`](rimfs-fat)** | FAT12, FAT16, FAT32 implementation, plus the 64-bit optimized **RimFAT** integrity extension. |
| **[`rimfs-exfat`](rimfs-exfat)** | ExFAT implementation with allocation bitmap tracking, upcase table compilation, and consistency checker. |
| **[`rimfs-ext`](rimfs-ext)** | Ext2, Ext3, and Ext4 with 48-bit physical extent trees, indirect block maps, 32-bit UID/GID, and fast/slow symlinks. |
| **[`rimfs-ntfs`](rimfs-ntfs)** | Pure-Rust NTFS 3.1 ($Boot, $MFT, non-resident $UpCase, $Secure, B-tree directory indexing, data runs). |
| **[`rimfs-tar`](rimfs-tar)** | POSIX UStar / GNU `@LongLink` archive filesystem driver (`no_std + alloc`) with streaming `FsVfs` / `FsVfsMut` CRUD and checker support. |
| **[`rimfs-zip`](rimfs-zip)** | ZIP archive filesystem driver (`no_std + alloc`) with Central Directory, ZIP64, zero-recompression `FsVfsMut` rebuild, and POSIX metadata. |
| **[`rimfs-iso`](rimfs-iso)** | ISO 9660 optical disk driver with Joliet (Unicode), Rock Ridge (POSIX), El Torito (UEFI/BIOS), and streaming `FsVfsMut` remastering. |
| **[`rimpart`](rimpart)** | Partition table management for GPT, streaming GPT (`gpt_stream` on-the-fly CRC32), and MBR (`512` B & `4096` B `4Kn` sectors). |
| **[`rimio`](rimio)** | Low-level I/O abstraction (`RimRead`, `RimWrite`, `RimIO`, `BoundedRimRead`, `BoundedRimIO`, `BorrowedOverlayRimIO`, `FileRimIO`, `MemRimIO`, `MmapRimIO`, `UefiRimIO`). |
| **[`sector-analyzer`](sector-analyzer)** | Forensic analysis tool (signatures, entropy, MFT/$Secure dumping, sector diffing). |

---

## ⚡ Key Features

- **Rootless & Zero-Dependency**:
  - Operates 100% in userspace: no `sudo`, no `losetup`, no kernel `mount`, no external C toolchains (`e2fsprogs`, `ntfs-3g`, `mkisofs`, `xorriso`).
  - Completely safe to run inside non-privileged Docker containers and CI/CD pipelines (GitHub Actions, GitLab CI).
- **Universal Portability**:
  - Identical behavior and deterministic output on **Linux**, **macOS** (Apple Silicon & Intel), and **Windows**.
- **Universal Logical Filesystem Copy (`rim copy`)**:
  - Direct logical transfers between host filesystems and disk image partitions (or between two disk images) without kernel mounting or root privileges.
  - Strict 1-based partition addressing (`disk.img:1:/path`) with deterministic multi-partition error reporting.
  - In-memory `--dry-run` simulation using sparse copy-on-write page overlays (`OverlayRimIO`) with zero destination disk writes.
  - Destination-aware case-collision detection, metadata preservation policies, and cross-platform error handling.
- **Supported Filesystems & Archives**:
  - **FAT**: FAT12, FAT16, FAT32, and RimFAT.
  - **ExFAT**: Full formatting, directory injection, and consistency verification.
  - **EXT**: Ext2, Ext3, Ext4 (48-bit extent trees, block group descriptors, POSIX permissions & symlinks).
  - **NTFS**: Pure-Rust NTFS 3.1 ($MFT records, non-resident $UpCase, `$Secure` security descriptors, INDX B-tree directories).
  - **TAR**: POSIX UStar streaming archive creation, injection, extraction, and validation.
  - **ZIP**: Streaming creation, Central Directory parsing, ZIP64, Store/Deflate, and POSIX Unix extensions.
  - **ISO 9660**: Optical and hybrid disk creation with Joliet (UTF-16), Rock Ridge (POSIX permissions & symlinks), and El Torito UEFI/BIOS booting.
- **Supported Disk & Container Formats**:
  - Raw images: `.img`, `.raw` (Read & Write)
  - Microsoft VHD: `.vhd` (fixed VHD, Read & Write)
  - VMware VMDK: `.vmdk` (monolithicFlat, Read & Write)
  - VirtualBox VDI: `.vdi` (fixed VDI 1.1, Read & Write)
  - QEMU QCOW2: `.qcow2` (v2 & v3 Dynamic Sparse Allocator, Read & Write, lazy L2, zero clusters, direct injection via `rim copy`)
- **Bare-Metal & Embedded Ready**:
  - `no_std`, `alloc`, **WebAssembly** (`wasm32-unknown-unknown`), and native **UEFI** firmware (`EFI_BLOCK_IO_PROTOCOL`) support.

---

## 🚀 Installation

Install the **`rim`** CLI from source or via Cargo:

```bash
cargo install --path rimcli
```

---

## 🛠️ CLI Usage (`rim`)

The `rim` command-line tool provides 6 core subcommands:

### 1. Generating a Disk Image (`generate` / `build`)

Declare your disk layout in a `layout.toml` file:

```toml
[disk]
size = "1G"
table = "gpt"
alignment = "1M"

[[partitions]]
name = "ESP"
fs = "fat32"
size = "64M"
bootable = true
type = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" # EFI System Partition GUID
mountpoint = "efi" # Local folder to inject

[[partitions]]
name = "ROOTFS"
fs = "ext4"
size = "auto" # Automatically occupies remaining disk space
label = "rootfs"
mountpoint = "rootfs"
```

Generate the disk image (format is auto-detected from output extension):

```bash
# Generate raw disk image
rim generate layout.toml --output disk.img

# Generate VMDK or VHD image directly
rim generate layout.toml --output disk.vmdk
rim generate layout.toml --output disk.vhd
```

### 2. Converting Disk Formats (`convert`)

Convert between disk container formats with fast streaming I/O and zero intermediate temp files:

```bash
# Wrap raw image into a fixed VHD
rim convert disk.img disk.vhd

# Convert VHD to raw image
rim convert disk.vhd disk.img

# Convert raw image into VirtualBox VDI or VMware VMDK
rim convert disk.img disk.vdi
rim convert disk.img disk.vmdk
```

### 3. Inspecting Disk Images (`inspect`)

Inspect container metadata, partition tables, and embedded filesystems in a single unified view:

```bash
rim inspect disk.img
rim inspect disk.vhd
```

### 4. Partition Table Inspection (`partition`)

Display partition tables (GPT / MBR) with start/end LBAs, sector counts, partition GUIDs, and human-readable sizes:

```bash
rim partition disk.img
```

### 5. Filesystem Integrity Check (`check`)

Verify structural consistency of filesystems embedded in raw images or disk partitions:

```bash
rim check disk.img
```

### 6. Logical Filesystem Copy (`copy`)

Perform high-performance, logical transfers between host filesystems and disk image partitions (or between two disk images) without mounting or requiring root privileges:

```bash
# Inject a host folder into a FAT32 partition within a disk image
rim copy ./efi_payload/ disk.img:1:/EFI/BOOT/

# Extract a directory from an EXT4 partition to the host
rim copy disk.img:2:/etc/ ./extracted_etc/

# Transfer logically between partitions or disk images (e.g. FAT to EXT4)
rim copy disk1.img:1:/data disk2.img:2:/backup

# Dry-run simulation (purely in-memory verification without touching destination)
rim copy ./dist/ disk.img:1:/ --dry-run

# Overwrite policy and metadata handling for host extraction
rim copy disk.img:2:/etc/ ./extracted_etc/ --overwrite replace --metadata preserve-all --unsupported warn

# Overwrite policy on image destination (error or skip)
rim copy ./source/ disk.img:1:/ --overwrite skip --metadata preserve-basic --unsupported warn
```

---

## 💻 Library Usage (`rimgen`)

`rimgen` can be embedded directly into any Rust application to synthesize storage layouts in memory or over custom `RimIO` streams without writing temporary files to disk:

```rust
use rimgen::{build_config_on_io, LayoutConfig};
use rimio::prelude::MemRimIO;

let layout = LayoutConfig::from_file(std::path::Path::new("layout.toml"))?;
let raw_len = rimgen::builder::gpt::calculate_total_disk_sectors_from_config(&layout) * 512;

let mut buffer = vec![0u8; raw_len as usize];
let mut memory_disk = MemRimIO::new(&mut buffer);
let report = build_config_on_io(&layout, &mut memory_disk)?;

println!("Synthesized {} bytes in {:?}", report.total_bytes, report.total_duration);
```

---

## Support Matrix

| Format | Format | Inject | Streaming `FsVfs` | Interactive `FsVfsMut` | Fast / Deep check | `no_std + alloc` | Known limitations |
|---|---:|---:|---:|---:|---:|---:|---|
| FAT12/16/32 | Yes | Yes | Yes | Yes (in-place + batch) | Yes | Yes | FAT32 file sizes are bounded by the on-disk 32-bit file size field; batch mode disallows unsafe in-place replace. |
| RimFAT | Yes | Yes | Yes | Yes (in-place + batch) | Yes | Yes | RIM integrity extensions are RIM-specific and not a portable FAT extension. |
| exFAT | Yes | Yes | Yes | Yes (in-place + batch) | Yes | Yes | Full 64-bit file sizes (>4 GiB verified on 32-bit); advanced vendor extensions are outside scope. |
| EXT2/3/4 | Yes | Yes | Yes | Yes (in-place + batch + symlinks) | Yes | Yes | Focuses on generated images, extents/block maps, sparse holes, POSIX metadata and symlinks; not a kernel-grade EXT driver. |
| NTFS 3.1 | Yes | Yes | Yes | Yes (in-place + batch) | Yes | Yes | Supports resident/non-resident data, runlists, INDX B-trees, `$Secure`; not every Windows NTFS feature is implemented. |
| TAR UStar | Yes | Yes | Yes | Yes (streaming `rebuild_to`) | Yes | Yes | USTAR & GNU `@LongLink`; PAX/sparse/hardlink entries are refused fail-closed on edit. |
| ZIP | Yes | Yes | Yes | Yes (zero-recompress `rebuild_to`) | Yes | Yes | Store/Deflate streaming and ZIP64 supported; encrypted archives are not supported. |
| ISO 9660 | Yes | Yes | Yes | Yes (streaming remaster `rebuild_to`) | Yes | Yes | Preserves Joliet, Rock Ridge, and standard El Torito boot images; hybrid MBR/GPT ISOs are refused fail-closed on edit. |

---

## 📚 Architecture & Technical Documentation

For in-depth architectural specifications, design principles, and component deep dives, consult the dedicated technical guides in [`docs/`](docs/):

- **[Architecture Overview (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md)**: System design philosophy, 7-layer architecture diagram (`rimdisk`, `FsVfs`/`FsVfsMut`), runtime profiles (`no_std`, UEFI, WASM), and data flow pipelines.
- **[Filesystem Engines & Contracts (`docs/FILESYSTEMS.md`)](docs/FILESYSTEMS.md)**: `rimfs-core` unified contracts (`FsVfs`, `FsVfsMut`, `FsFilesystem`, `FsFormatter`, `FsTreeInjector`, `FsChecker`) and technical specifications for the 7 filesystem and archive drivers.
- **[Containers, Partitions & Storage I/O (`docs/CONTAINERS.md`)](docs/CONTAINERS.md)**: The `RimRead`/`RimWrite`/`RimIO` positioned I/O layer, `BoundedRimRead`, `BorrowedOverlayRimIO` bounded sandbox engine, MBR/GPT (`512` B & `4Kn`) partition tables (`rimpart`), and VM disk formats (`rimimg`).
- **[Synthesis, Session & Transfer Engine (`docs/SYNTHESIS_AND_TRANSFER.md`)](docs/SYNTHESIS_AND_TRANSFER.md)**: Declarative storage synthesis with `rimgen`, portable `rimdisk::DiskSession` & `SessionOptions`, universal rootless `rim copy` / `rim shell`, and `rimhost` OS integration.
- **[Migration Guide 0.11.x → 0.12.0 (`docs/MIGRATION_0_12.md`)](docs/MIGRATION_0_12.md)**: Step-by-step migration from legacy `*Resolver` / `StdInjector` / `copy_tree` APIs to `FsVfs`, `FsVfsMut`, `copy_vfs`, and `DiskSession`.

---

## 📄 License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.
