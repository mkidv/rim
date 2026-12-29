// SPDX-License-Identifier: MIT

//! FAT directory entry scanning helpers used by `FatVfs`.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{vec, vec::Vec};

use rimio::{RimRead, RimReadExt};

use crate::core::cursor::ClusterCursor;
pub use crate::core::resolver::*;

use crate::core::FsCursorError;
use crate::{attr::*, constant::*, meta::*, types::*};

pub(crate) fn read_dir_entries<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &FatMeta,
    start_cluster: u32,
) -> FsResolverResult<Vec<FatEntries>> {
    let cs = meta.unit_size() as usize;
    let mut out = vec![];
    let mut lfn_stack = vec![];

    let mut data: Vec<u8> = Vec::new();
    let mut cur = ClusterCursor::new(meta, start_cluster);
    cur.for_each_run(io, |io, run_start, run_len| {
        let total = (run_len as usize) * cs;
        if data.len() != total {
            data.resize(total, 0);
        }
        let off0 = meta.unit_offset(run_start);
        io.read_block_best_effort(off0, &mut data, total)?;

        for chunk in data.chunks_exact(32) {
            let first = chunk[0];
            if first == FAT_EOD {
                lfn_stack.clear();
                break;
            }
            if first == FAT_ENTRY_DELETED {
                lfn_stack.clear();
                continue;
            }
            let attr = chunk[11];

            if attr == FatFileAttributes::LFN.bits() {
                // Safe: chunks_exact(32) guarantees length 32
                if let Ok(arr) = chunk.try_into() {
                    lfn_stack.push(arr);
                }
                continue;
            }

            if attr & FatFileAttributes::VOLUME_ID.bits() != 0 {
                lfn_stack.clear();
                continue;
            }

            let name11 = &chunk[0..11];

            if attr & FatFileAttributes::DIRECTORY.bits() != 0
                && (name11 == FAT_DOT_NAME || name11 == FAT_DOTDOT_NAME)
            {
                lfn_stack.clear();
                continue;
            }

            let e = FatEntries::from_raw(meta, &lfn_stack, chunk)?;
            lfn_stack.clear();
            out.push(e);
        }
        Ok(())
    })?;

    out.sort_by(|a, b| {
        let na = a.name().unwrap_or_default();
        let nb = b.name().unwrap_or_default();
        na.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(nb.bytes().map(|c| c.to_ascii_lowercase()))
    });
    Ok(out)
}

/// Search for `target` (case-insensitive if handled by `FatEntries`) in directory `dir_cluster`.
/// Returns the first matching entry, or `None`.
pub fn find_in_dir<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &FatMeta,
    dir_cluster: u32,
    target: &str,
) -> FsResolverResult<Option<FatEntries>> {
    let cs = meta.unit_size() as usize;

    // Directories -> allow system clusters (root=2)
    let mut cur = ClusterCursor::new(meta, dir_cluster);

    // LFNs persistent across clusters AND across runs
    let mut lfn_stack: Vec<[u8; 32]> = Vec::new();
    let mut found: Option<FatEntries> = None;

    // We read a full run in a single operation, reusing the buffer across runs
    let mut data: Vec<u8> = Vec::new();
    let res = cur.for_each_run(io, |io, run_start, run_len| {
        let total = (run_len as usize) * cs;
        if data.len() != total {
            data.resize(total, 0);
        }
        let off0 = meta.unit_offset(run_start);
        io.read_block_best_effort(off0, &mut data, total)?;

        for chunk in data.chunks_exact(32) {
            let first = chunk[0];
            if first == FAT_EOD {
                return Ok(());
            }
            if first == FAT_ENTRY_DELETED {
                lfn_stack.clear();
                continue;
            }

            let attr = chunk[11];

            if attr == FatFileAttributes::LFN.bits() {
                // Safe: chunks_exact(32) guarantees length 32
                if let Ok(arr) = chunk.try_into() {
                    lfn_stack.push(arr);
                }
                continue;
            }

            if attr & FatFileAttributes::VOLUME_ID.bits() != 0 {
                lfn_stack.clear();
                continue;
            }

            let name11 = &chunk[0..11];

            if attr & FatFileAttributes::DIRECTORY.bits() != 0
                && (name11 == FAT_DOT_NAME || name11 == FAT_DOTDOT_NAME)
            {
                lfn_stack.clear();
                continue;
            }

            // SFN entry
            let e = FatEntries::from_raw(meta, &lfn_stack, chunk)?;
            lfn_stack.clear();

            if e.name_bytes_eq(target) {
                found = Some(e);
                // Early-exit from the run (and thus from for_each_run) via a "sentinel" error
                return Err(FsCursorError::Other("found"));
            }
        }
        Ok(())
    });

    match res {
        Ok(()) => Ok(found),
        Err(FsCursorError::Other("found")) => Ok(found),
        Err(e) => Err(FsResolverError::Cursor(e)),
    }
}
