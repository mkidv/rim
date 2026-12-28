// SPDX-License-Identifier: MIT

//! exFAT directory entry scanning helpers used by `ExFatVfs`.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{vec, vec::Vec};

use rimio::prelude::*;

use crate::core::cursor::ClusterCursor;
pub use crate::core::resolver::*;

use crate::core::FsCursorError;
use crate::{constant::*, meta::*, types::*};

fn for_each_dir_run<IO, F>(
    io: &mut IO,
    meta: &ExFatMeta,
    dir_cluster: u32,
    is_contiguous: bool,
    data_len: u64,
    mut f: F,
) -> Result<(), FsCursorError>
where
    IO: RimRead + ?Sized,
    F: FnMut(&mut IO, u32, u32) -> Result<(), FsCursorError>,
{
    if is_contiguous {
        let cs = meta.unit_size();
        let num_clusters = if data_len > 0 {
            data_len.div_ceil(cs) as u32
        } else {
            1
        };
        f(io, dir_cluster, num_clusters)
    } else {
        let mut cur = ClusterCursor::new(meta, dir_cluster);
        cur.for_each_run(io, f)
    }
}

fn name_matches(
    entry: &ExFatEntries,
    target: &str,
    upcase: Option<&crate::upcase::UpcaseHandle>,
) -> bool {
    if let Ok(name) = entry.name() {
        if let Some(u) = upcase {
            let n_chars = name.encode_utf16();
            let t_chars = target.encode_utf16();
            n_chars.map(|c| u.upper(c)).eq(t_chars.map(|c| u.upper(c)))
        } else {
            name.eq_ignore_ascii_case(target)
        }
    } else {
        false
    }
}

pub(crate) fn read_dir_entries<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &ExFatMeta,
    start_cluster: u32,
    is_contiguous: bool,
    data_len: u64,
) -> FsResolverResult<Vec<ExFatEntries>> {
    const ERR_EOD: &str = "eod";

    let cs = meta.unit_size() as usize;
    let mut entries: Vec<ExFatEntries> = Vec::new();

    let mut lfn_stack: Vec<[u8; 32]> = Vec::with_capacity(16);

    let mut raw_primary: Option<[u8; 32]> = None;
    let mut raw_stream: Option<[u8; 32]> = None;

    let mut buf: Vec<u8> = Vec::new();

    let res = for_each_dir_run(
        io,
        meta,
        start_cluster,
        is_contiguous,
        data_len,
        |io, run_start, run_len| {
            let total = (run_len as usize) * cs;

            if buf.len() != total {
                buf.resize(total, 0u8);
            }
            let off0 = meta.unit_offset(run_start);
            io.read_block_best_effort(off0, &mut buf[..], total)?;

            for chunk in buf[..].chunks_exact(32) {
                match chunk[0] {
                    EXFAT_ENTRY_PRIMARY => {
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take())
                            && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
                        {
                            entries.push(e);
                        }
                        lfn_stack.clear();
                        raw_primary = Some(chunk.try_into().unwrap_or([0u8; 32]));
                        raw_stream = None;
                    }
                    EXFAT_ENTRY_STREAM => {
                        raw_stream = Some(chunk.try_into().unwrap_or([0u8; 32]));
                    }
                    EXFAT_ENTRY_NAME => {
                        lfn_stack.push(chunk.try_into().unwrap_or([0u8; 32]));
                    }
                    EXFAT_EOD => {
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take()) {
                            let e = ExFatEntries::from_raw(&lfn_stack, &p, &s)?;
                            entries.push(e);
                        }
                        lfn_stack.clear();
                        return Err(FsCursorError::Other(ERR_EOD));
                    }
                    _ => {
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take())
                            && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
                        {
                            entries.push(e);
                        }
                        lfn_stack.clear();
                    }
                }
            }
            Ok(())
        },
    );

    match res {
        Ok(()) => {}
        Err(FsCursorError::Other("eod")) => {}
        Err(e) => return Err(FsResolverError::Cursor(e)),
    }

    if let (Some(p), Some(s)) = (raw_primary, raw_stream)
        && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
    {
        entries.push(e);
    }

    entries.sort_by(|a, b| {
        let na = a.name().unwrap_or_default();
        let nb = b.name().unwrap_or_default();
        na.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(nb.bytes().map(|c| c.to_ascii_lowercase()))
    });

    Ok(entries)
}

/// Search for `target` in directory `dir_cluster` (exFAT).
/// Returns the first matching entry, or `None`.
/// - Traversal by runs to minimize I/O.
/// - Allows system clusters (root directory, etc.).
/// - Maintains PRIMARY/STREAM/NAME state across clusters and runs.
pub fn find_in_dir<IO: RimRead + ?Sized>(
    io: &mut IO,
    meta: &ExFatMeta,
    dir_cluster: u32,
    is_contiguous: bool,
    data_len: u64,
    target: &str,
    upcase: Option<&crate::upcase::UpcaseHandle>,
) -> FsResolverResult<Option<ExFatEntries>> {
    let cs = meta.unit_size() as usize;

    // Assembly state persistent across runs
    let mut lfn_stack = vec![];
    let mut raw_primary: Option<[u8; 32]> = None;
    let mut raw_stream: Option<[u8; 32]> = None;

    // Captured result + sentinel for early-exit
    let mut found: Option<ExFatEntries> = None;

    let mut data: Vec<u8> = Vec::new();
    let res = for_each_dir_run(
        io,
        meta,
        dir_cluster,
        is_contiguous,
        data_len,
        |io, run_start, run_len| {
            let total = (run_len as usize) * cs;
            if data.len() != total {
                data.resize(total, 0u8);
            }
            let off0 = meta.unit_offset(run_start);
            io.read_block_best_effort(off0, &mut data, total)?;

            // Traverse 32-byte entries
            for chunk in data.chunks_exact(32) {
                match chunk[0] {
                    EXFAT_ENTRY_PRIMARY => {
                        // Try to finalize the entry currently being assembled
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take())
                            && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
                            && name_matches(&e, target, upcase)
                        {
                            found = Some(e);
                            return Err(FsCursorError::Other("found"));
                        }
                        // Start assembling a new entry
                        lfn_stack.clear();
                        raw_primary = Some(chunk.try_into().unwrap_or([0u8; 32]));
                        raw_stream = None;
                    }
                    EXFAT_ENTRY_STREAM => {
                        // Associate with the current PRIMARY (if it exists)
                        raw_stream = Some(chunk.try_into().unwrap_or([0u8; 32]));
                    }
                    EXFAT_ENTRY_NAME => {
                        // Accumulate fragments of the NAME entry (UTF-16LE)
                        lfn_stack.push(chunk.try_into().unwrap_or([0u8; 32]));
                    }
                    EXFAT_EOD => {
                        // Logical end of directory: flush the last potential entry
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take()) {
                            let e = ExFatEntries::from_raw(&lfn_stack, &p, &s)?;
                            if name_matches(&e, target, upcase) {
                                found = Some(e);
                                return Err(FsCursorError::Other("found"));
                            }
                        }
                        return Err(FsCursorError::Other("eod")); // Stop the entire chain
                    }
                    _ => {
                        // Deleted or non-file entry -> finalize any completed entry set first
                        if let (Some(p), Some(s)) = (raw_primary.take(), raw_stream.take())
                            && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
                            && name_matches(&e, target, upcase)
                        {
                            found = Some(e);
                            return Err(FsCursorError::Other("found"));
                        }
                        lfn_stack.clear();
                    }
                }
            }
            Ok(())
        },
    );

    match res {
        Err(FsCursorError::Other("eod")) => Ok(None),
        Ok(()) => {
            // End of chain without EOD: final flush in case PRIMARY/STREAM was in progress
            if let (Some(p), Some(s)) = (raw_primary, raw_stream)
                && let Ok(e) = ExFatEntries::from_raw(&lfn_stack, &p, &s)
                && name_matches(&e, target, upcase)
            {
                return Ok(Some(e));
            }
            Ok(found)
        }
        Err(FsCursorError::Other("found")) => Ok(found),
        Err(e) => Err(FsResolverError::Cursor(e)),
    }
}
