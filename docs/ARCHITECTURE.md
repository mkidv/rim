# RIM Architecture Overview

**RIM (Rust Image Maker)** is a modular, pure-Rust toolkit and engine designed for **generating, manipulating, converting, verifying, and analyzing disk images and filesystems**.

This document describes the high-level architecture, design philosophy, layered system decomposition, and runtime execution models across the 16 workspace crates.

---

## 1. Design Philosophy & Core Principles

RIM is built from first principles to address the limitations of legacy storage utilities (such as `losetup`, `e2fsprogs`, `ntfs-3g`, `mkisofs`, `xorriso`, and `qemu-img`):

- **100% Userspace & Rootless Execution**:
  RIM never requires root (`sudo`) privileges, kernel loopback devices (`/dev/loop*`), or OS mount points. All partition parsing, container decapsulation, and filesystem formatting/injection occur directly in userspace via random-access positioned I/O.
- **Zero External C Dependencies**:
  Every partition table (MBR, GPT), container format (RAW, VHD, VMDK, VDI, QCOW2), and filesystem driver (FAT12/16/32, RimFAT, ExFAT, EXT2/3/4, NTFS 3.1, ISO 9660, TAR, ZIP) is written in 100% pure, safe Rust. RIM compiles seamlessly on any platform without requiring external C toolchains or dynamic libraries.
- **Cross-Platform Determinism**:
  Identical layout specifications produce bit-for-bit or logically equivalent output regardless of whether RIM is executed on **Linux**, **macOS** (Apple Silicon or Intel), or **Windows**.
- **Positioned, Streaming I/O Model**:
  Storage operations are abstracted through [`RimRead`](../rimio/src/lib.rs), [`RimWrite`](../rimio/src/lib.rs), and [`RimIO`](../rimio/src/lib.rs), a random-access positioned I/O family. Read-only probing, VFS reads, and integrity checks operate strictly on `RimRead` / `BoundedRimRead`, decoupling storage logic from OS file descriptors and allowing transparent execution over memory buffers, memory-mapped files, bounded sparse page overlays (`BorrowedOverlayRimIO`), or bare-metal firmware.
- **Resource-Constrained & Bare-Metal Compatibility**:
  Core crates support `#![no_std]` and `alloc`-only execution. RIM can be compiled for native **UEFI firmware** (`x86_64-unknown-uefi`) and **WebAssembly** (`wasm32-unknown-unknown`), enabling in-browser disk generation at [mki.dev/rim](https://mki.dev/rim).

---

## 2. The 7-Layer Architecture

The RIM ecosystem is organized into seven decoupled, hierarchical layers:

```mermaid
graph TD
    subgraph L6["Layer 6: CLI & User Interfaces"]
        CLI["rimcli<br/>(rim binary: build, convert, check, copy, inspect, ls/tree/cat/stat, shell)"]
    end

    subgraph L5["Layer 5: Portable Session & Host Interop"]
        DISK["rimdisk<br/>(DiskSession&lt;'a&gt;, SessionOptions, Sandbox Overlay, Archive Edit)"]
        HOST["rimhost<br/>(Windows PowerShell, Linux losetup, macOS diskutil)"]
    end

    subgraph L4["Layer 4: Storage Synthesis & Orchestration"]
        GEN["rimgen<br/>(Declarative layout engine, boundary resolution, build_on_io)"]
    end

    subgraph L3["Layer 3: Filesystem & Archive Implementations"]
        FS_FACADE["rimfs (Facade &amp; FsRegistry)"]
        FAT["rimfs-fat<br/>(FAT12/16/32 &amp; RimFAT)"]
        EXFAT["rimfs-exfat<br/>(ExFAT)"]
        EXT["rimfs-ext<br/>(Ext2/3/4)"]
        NTFS["rimfs-ntfs<br/>(NTFS 3.1)"]
        ISO["rimfs-iso<br/>(ISO 9660 / Joliet / Rock Ridge)"]
        TAR["rimfs-tar<br/>(POSIX UStar)"]
        ZIP["rimfs-zip<br/>(ZIP / ZIP64)"]
    end

    subgraph L2["Layer 2: Core Filesystem Abstractions"]
        CORE["rimfs-core<br/>(FsVfs, FsVfsMut, FsDriver, FsFilesystem, FsFormatter, FsTreeInjector, FsChecker)"]
    end

    subgraph L1["Layer 1: Partitioning & Virtual Disk Containers"]
        PART["rimpart<br/>(MBR, GPT, gpt_stream, 512B/4Kn)"]
        IMG["rimimg<br/>(RAW, VHD, VMDK, VDI, QCOW2 dynamic sparse)"]
    end

    subgraph L0["Layer 0: Low-Level Storage & I/O Abstraction"]
        IO["rimio<br/>(RimRead, RimWrite, RimIO, BoundedRimRead, BorrowedOverlayRimIO, FileRimIO, MemRimIO, MmapRimIO, UefiRimIO)"]
    end

    CLI --> DISK
    CLI --> GEN
    DISK --> FS_FACADE
    DISK --> IMG
    DISK --> PART
    GEN --> FS_FACADE
    GEN --> PART
    FS_FACADE --> FAT & EXFAT & EXT & NTFS & ISO & TAR & ZIP
    FAT & EXFAT & EXT & NTFS & ISO & TAR & ZIP --> CORE
    CORE --> IO
    PART --> IO
    IMG --> IO
    HOST -.-> CLI
```

### Layer Breakdown & Responsibilities

| Layer | Crates | Primary Responsibility |
|---|---|---|
| **Layer 0: Storage & I/O** | [`rimio`](../rimio) | Positioned zero-allocation I/O primitives (`RimRead`, `RimWrite`, `RimIO`), read-only windows (`BoundedRimRead`), bounded copy-on-write sparse overlays (`BorrowedOverlayRimIO`), and environment backends (`std`, `mem`, `mmap`, `uefi`). |
| **Layer 1: Partitioning & Containers** | [`rimpart`](../rimpart), [`rimimg`](../rimimg) | MBR/GPT partition tables (including single-pass streaming GPT and `512` B / `4Kn` scanning) and virtual machine disk container encap/decap (RAW, VHD, VMDK, VDI, QCOW2). |
| **Layer 2: Core FS Abstractions** | [`rimfs-core`](../rimfs-core) | Object-safe `FsVfs` / `FsVfsMut` / `FsDriver` / `FsRegistry` contracts, `StdVfs`, `DryRunVfs`, `copy_vfs`, shared `ArchiveMutationState`, and lifecycle traits (`FsFilesystem`, `FsFormatter`, `FsTreeInjector`, `FsChecker`). |
| **Layer 3: FS Implementations** | [`rimfs-*`](../rimfs), [`rimfs`](../rimfs) | Concrete drivers for 7 filesystem and archive formats, plus a unified facade with `default_registry()` signature probing. |
| **Layer 4: Storage Synthesis** | [`rimgen`](../rimgen) | Declarative layout compiler parsing `layout.toml`, calculating partition boundaries/alignments, and orchestrating formatting and payload injection. |
| **Layer 5: Portable Session & Host Interop** | [`rimdisk`](../rimdisk), [`rimhost`](../rimhost) | `no_std + alloc` `DiskSession<'a>` (container + partition + VFS lifecycle, `SessionOptions`, bounded sandbox, archive rebuilds, recursive nesting) and native platform command generation (`rimhost`). |
| **Layer 6: Applications & CLI** | [`rimcli`](../rimcli) | Unified `rim` executable providing `build`, `convert`, `check`, `inspect`, `partition`, `ls`/`tree`/`cat`/`stat`, interactive `shell` (with optional `ratatui` TUI), and universal rootless `copy`. |

---

## 3. High-Level Data Flows

### Synthesis Pipeline (`rim build`)

When synthesizing a disk image from a declarative specification:

```mermaid
sequenceDiagram
    autonumber
    participant User as User / CLI (rim build)
    participant RimGen as rimgen (Engine)
    participant RimIO as Target RimIO (File/Mem/QCOW2)
    participant RimPart as rimpart (GPT/MBR)
    participant RimFS as rimfs-* (Driver)

    User->>RimGen: Parse layout.toml
    RimGen->>RimIO: Allocate / Set disk size & alignment
    RimGen->>RimPart: Initialize partition table (LBA 0..33)
    loop For each declared partition
        RimGen->>RimIO: Slice partition sub-range (BoundedRimIO)
        RimGen->>RimFS: Formatter::format(partition_io, meta)
        RimGen->>RimFS: Injector::inject_tree(partition_io, files)
    end
    RimGen->>RimPart: Finalize CRC32 & write backup GPT table
    RimGen->>RimIO: Flush target storage
    RimGen-->>User: Complete disk image ready
```

### Universal Logical Transfer (`rim copy`)

When transferring files between host and disk image partitions without root privileges:

```mermaid
sequenceDiagram
    autonumber
    participant CLI as rim copy
    participant Session as rimdisk::DiskSession
    participant SrcVfs as FsVfs (Source)
    participant DstVfs as FsVfsMut / DryRunVfs (Destination)
    participant CoW as BorrowedOverlayRimIO (Sandbox)

    CLI->>Session: Open source & target (e.g. disk.img:1:/etc)
    alt Sandbox / Dry-Run Mode
        Session->>CoW: Wrap destination backend with bounded CoW overlay
    end
    CLI->>SrcVfs: stat(), read_dir(), open_file() (bounded RimRead stream)
    CLI->>DstVfs: copy_vfs(): create_dir, write_file, write_symlink, replace
    alt Archive Destination (ZIP / TAR / ISO)
        Session->>Session: edit_archive_file(): rebuild to .rim.tmp + sync_all + rename
    else Block Filesystem Live Mode
        DstVfs->>Session: Flush allocations & verify clean MutationState
    end
```

---

## 4. Runtime Profiles & Environment Targets

RIM is designed to execute seamlessly across three distinct target environments:

```mermaid
graph LR
    subgraph Host["Standard Host OS"]
        STD["Linux / macOS / Windows<br/>(std feature enabled)<br/>FileRimIO, MmapRimIO, rimcli"]
    end

    subgraph Firmware["Bare-Metal Firmware"]
        UEFI["UEFI x86_64<br/>(no_std + alloc + uefi)<br/>UefiRimIO over EFI_BLOCK_IO"]
    end

    subgraph Browser["WebAssembly Client"]
        WASM["Browser Engine<br/>(no_std + alloc + wasm32)<br/>MemRimIO / mki.dev/rim"]
    end
```

1. **Standard Host OS (`std`)**:
   Full CLI capabilities, positioned file I/O (`FileRimIO`), memory mapping (`MmapRimIO`), multi-threading, and native OS fallbacks.
2. **Embedded & UEFI Firmware (`no_std + alloc + uefi`)**:
   Runs inside pre-boot UEFI environments. `UefiRimIO` bridges `RimIO` calls directly to the UEFI firmware's `EFI_BLOCK_IO_PROTOCOL` to synthesize or verify boot partitions before the OS kernel boots.
3. **WebAssembly (`wasm32-unknown-unknown`)**:
   Runs 100% client-side in standard web browsers. Powers the interactive playground at [mki.dev/rim](https://mki.dev/rim) using in-memory virtual disks (`MemRimIO`).

---

## 5. Architectural Deep Dives

For exhaustive implementation details on each subsystem, consult the specialized architecture guides:

- **[Filesystem Engines & Contracts (`docs/FILESYSTEMS.md`)](FILESYSTEMS.md)**:
  Exhaustive specification of `rimfs-core` traits (`FsVfs`, `FsVfsMut`, `FsDriver`, `FsFilesystem`, `FsFormatter`, `FsTreeInjector`, `FsChecker`) and internal architecture of the 7 filesystem and archive drivers (FAT/RimFAT, ExFAT, EXT2/3/4, NTFS 3.1, ISO 9660, TAR, ZIP).
- **[Containers, Partitions & Storage I/O (`docs/CONTAINERS.md`)](CONTAINERS.md)**:
  Technical details of the `RimRead`/`RimWrite`/`RimIO` abstraction layer, `BoundedRimRead`, `BorrowedOverlayRimIO` bounded sandbox engine, MBR/GPT (`512` B & `4Kn`) partition tables (`rimpart`), and virtual machine disk container formats (`rimimg`).
- **[Synthesis, Session & Transfer Engine (`docs/SYNTHESIS_AND_TRANSFER.md`)](SYNTHESIS_AND_TRANSFER.md)**:
  Declarative image synthesis with `rimgen`, portable `rimdisk::DiskSession` & `SessionOptions`, universal rootless `rim copy` / `rim shell`, and `rimhost` platform integration.
- **[Migration Guide 0.11.x → 0.12.0 (`docs/MIGRATION_0_12.md`)](MIGRATION_0_12.md)**:
  Step-by-step guide for migrating from removed `*Resolver` / `StdInjector` / `copy_tree` APIs to `FsVfs`, `FsVfsMut`, `copy_vfs`, and `DiskSession`.
