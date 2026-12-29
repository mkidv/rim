// SPDX-License-Identifier: MIT

//! ZIP `FsVfsMut` CRUD, batch, non-recompression, fault-injection, and staging budget tests.

use super::*;
use crate::ZipFormatter;
use crate::core::formatter::FsFormatter;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::FsNode;
use rimio::prelude::{MemRimIO, RimIOError, RimIOResult, SliceRimIO};

fn build_sample_zip(compression_method: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut meta = ZipMeta::new(buf.len() as u64, None).unwrap();
    meta.compression_method = compression_method;
    {
        let mut io = MemRimIO::new(&mut buf);
        ZipFormatter::new(&mut io, &meta).format(false).unwrap();
        let mut tree = FsNode::new_container(vec![
            FsNode::new_file("keep.txt", b"unchanged payload ".repeat(200)),
            FsNode::new_file("replace_me.txt", b"old version".to_vec()),
            FsNode::new_file("delete_me.txt", b"to be deleted".to_vec()),
            FsNode::Dir {
                name: "sub".to_string(),
                attr: FileAttributes::new_dir(),
                children: vec![FsNode::new_file("nested.txt", b"nested content".to_vec())],
            },
            FsNode::new_symlink("link.txt", "keep.txt"),
        ]);
        let mut inj = ZipInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut tree).unwrap();
        inj.flush().unwrap();
    }
    buf
}

#[test]
fn zip_vfs_mut_full_crud_read_your_own_writes_and_rebuild() {
    let mut src_bytes = build_sample_zip(crate::types::METHOD_STORE);
    let mut dst_bytes = vec![0u8; 256 * 1024];

    let written_len = {
        let mut vfs = ZipVfs::open_editable(MemRimIO::new(&mut src_bytes)).unwrap();
        let caps = vfs.capabilities();
        assert!(
            caps.can_read
                && caps.can_write
                && caps.can_delete
                && caps.can_rename
                && caps.can_replace
                && caps.can_batch
                && caps.supports_symlinks
        );

        // Create dir & write new file
        vfs.create_dir("/added", &FileAttributes::new_dir())
            .unwrap();
        let mut new_data = SliceRimIO::new(b"brand new file");
        vfs.write_file(
            "/added/new.txt",
            &mut new_data,
            14,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

        // Duplicate without overwrite -> AlreadyExists
        let mut dup = SliceRimIO::new(b"dup");
        assert_eq!(
            vfs.write_file(
                "/replace_me.txt",
                &mut dup,
                3,
                &FileAttributes::new_file(),
                false,
            ),
            Err(FsVfsError::AlreadyExists)
        );

        // Replace existing file
        let mut repl = SliceRimIO::new(b"new version replaced");
        vfs.write_file(
            "/replace_me.txt",
            &mut repl,
            20,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();

        // Write new symlink
        vfs.write_symlink(
            "/added/new_link",
            "../replace_me.txt",
            &FileAttributes::new_symlink(),
        )
        .unwrap();

        // Remove file & reject non-empty dir
        vfs.remove("/delete_me.txt").unwrap();
        assert_eq!(vfs.remove("/sub"), Err(FsVfsError::DirectoryNotEmpty));

        // Rename entire directory subtree
        vfs.rename("/sub", "/sub_renamed").unwrap();

        // Read-your-own-writes BEFORE rebuild_to
        assert_eq!(vfs.read_file("/added/new.txt").unwrap(), b"brand new file");
        assert_eq!(
            vfs.read_file("/replace_me.txt").unwrap(),
            b"new version replaced"
        );
        assert_eq!(vfs.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
        assert_eq!(
            vfs.read_file("/sub_renamed/nested.txt").unwrap(),
            b"nested content"
        );
        assert_eq!(
            vfs.read_link("/added/new_link").unwrap(),
            "../replace_me.txt"
        );
        assert_eq!(vfs.read_link("/link.txt").unwrap(), "keep.txt");

        let entries = vfs.read_dir_entries("/added").unwrap();
        assert_eq!(entries.len(), 2);

        // Non-destructive rebuild into separate destination backend
        let mut dst_io = MemRimIO::new(&mut dst_bytes);
        vfs.rebuild_to(&mut dst_io).unwrap()
    };

    dst_bytes.truncate(written_len as usize);

    // Reopen rebuilt archive strictly read-only and verify checker + contents
    let rep = ZipFsDriver::new()
        .check(&mut SliceRimIO::new(&dst_bytes), None)
        .unwrap();
    assert!(!rep.has_error(), "rebuilt ZIP checker failed: {rep:?}");

    let mut ro = ZipVfs::open(SliceRimIO::new(&dst_bytes)).unwrap();
    assert_eq!(
        ro.read_file("/keep.txt").unwrap(),
        b"unchanged payload ".repeat(200)
    );
    assert_eq!(
        ro.read_file("/replace_me.txt").unwrap(),
        b"new version replaced"
    );
    assert_eq!(ro.read_file("/added/new.txt").unwrap(), b"brand new file");
    assert_eq!(
        ro.read_file("/sub_renamed/nested.txt").unwrap(),
        b"nested content"
    );
    assert_eq!(ro.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
    assert_eq!(ro.read_link("/link.txt").unwrap(), "keep.txt");
    assert_eq!(
        ro.read_link("/added/new_link").unwrap(),
        "../replace_me.txt"
    );
}

#[cfg(feature = "deflate")]
#[test]
fn zip_rebuild_reuses_deflated_payload_without_recompression() {
    let src_bytes = build_sample_zip(crate::types::METHOD_DEFLATE);

    // Extract original raw compressed bytes of keep.txt
    let (orig_crc, orig_comp_size, orig_raw_compressed) = {
        let mut src_io = SliceRimIO::new(&src_bytes);
        let idx = read_ops::load_index(&mut src_io).unwrap();
        let entry = idx.get("keep.txt").unwrap();
        assert_eq!(entry.compression_method, crate::types::METHOD_DEFLATE);
        assert!(entry.compressed_size < entry.uncompressed_size);
        let (off, len) = read_ops::get_data_location(&mut src_io, entry).unwrap();
        let mut raw = vec![0u8; len as usize];
        src_io.read_at(off, &mut raw).unwrap();
        (entry.crc32, entry.compressed_size, raw)
    };

    // Edit archive (rename keep.txt -> kept_renamed.txt and add another file) and rebuild
    let mut src_bytes = src_bytes;
    let mut dst_bytes = vec![0u8; 256 * 1024];
    let written_len = {
        let mut vfs = ZipVfs::open_editable(MemRimIO::new(&mut src_bytes)).unwrap();
        vfs.rename("/keep.txt", "/kept_renamed.txt").unwrap();
        let mut extra = SliceRimIO::new(b"extra");
        vfs.write_file(
            "/extra.txt",
            &mut extra,
            5,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let mut dst_io = MemRimIO::new(&mut dst_bytes);
        vfs.rebuild_to(&mut dst_io).unwrap()
    };
    dst_bytes.truncate(written_len as usize);

    // Verify compressed bytes are bit-for-bit identical without recompression
    let mut dst_io = SliceRimIO::new(&dst_bytes);
    let idx = read_ops::load_index(&mut dst_io).unwrap();
    let entry = idx.get("kept_renamed.txt").unwrap();
    assert_eq!(entry.compression_method, crate::types::METHOD_DEFLATE);
    assert_eq!(entry.crc32, orig_crc);
    assert_eq!(entry.compressed_size, orig_comp_size);
    let (off, len) = read_ops::get_data_location(&mut dst_io, entry).unwrap();
    let mut rebuilt_raw = vec![0u8; len as usize];
    dst_io.read_at(off, &mut rebuilt_raw).unwrap();
    assert_eq!(rebuilt_raw, orig_raw_compressed);
}

#[test]
fn zip_batch_abort_staging_budget_and_output_fault_poison() {
    let src_bytes = build_sample_zip(crate::types::METHOD_STORE);

    // 1. Batch abort reclaims staging budget and restores tree cleanly; reads rejected during batch
    {
        let mut src_clone = src_bytes.clone();
        let mut vfs = ZipVfs::open_editable(MemRimIO::new(&mut src_clone))
            .unwrap()
            .with_staging_limit(64);

        vfs.begin_batch().unwrap();
        assert_eq!(vfs.mutation_state(), MutationState::BatchActive);
        assert!(matches!(vfs.stat("/"), Err(FsVfsError::InvalidState(_))));

        let mut data = SliceRimIO::new(&[0x41u8; 48]);
        vfs.write_file(
            "/tmp.bin",
            &mut data,
            48,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        // Exceeding 64-byte budget fails cleanly with OutOfSpace
        let mut over = SliceRimIO::new(&[0x42u8; 32]);
        assert_eq!(
            vfs.write_file(
                "/over.bin",
                &mut over,
                32,
                &FileAttributes::new_file(),
                false
            ),
            Err(FsVfsError::OutOfSpace)
        );

        assert_eq!(vfs.abort_batch().unwrap(), AbortOutcome::Clean);
        assert_eq!(vfs.mutation_state(), MutationState::Ready);
        assert_eq!(vfs.stat("/tmp.bin"), Err(FsVfsError::NotFound));

        // Budget was reclaimed, so a 48-byte write now succeeds
        let mut again = SliceRimIO::new(&[0x43u8; 48]);
        vfs.write_file(
            "/ok.bin",
            &mut again,
            48,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
    }

    // 2. Output write failure during open_mut_into::commit_batch() poisons the session
    struct TinyFaultDst;
    impl RimRead for TinyFaultDst {
        fn read_at(&mut self, _: u64, _: &mut [u8]) -> RimIOResult {
            Err(RimIOError::OutOfBounds)
        }
        fn total_size(&mut self) -> RimIOResult<u64> {
            Ok(32)
        }
    }
    impl rimio::RimWrite for TinyFaultDst {
        fn write_at(&mut self, _: u64, _: &[u8]) -> RimIOResult {
            Err(RimIOError::OutOfBounds)
        }
        fn flush(&mut self) -> RimIOResult {
            Ok(())
        }
    }
    impl RimIO for TinyFaultDst {
        fn set_offset(&mut self, _: u64) -> u64 {
            0
        }
        fn partition_offset(&self) -> u64 {
            0
        }
    }

    let mut src_bytes = src_bytes;
    let mut vfs =
        ZipVfs::open_mut_into(MemRimIO::new(&mut src_bytes), Box::new(TinyFaultDst)).unwrap();
    vfs.begin_batch().unwrap();
    let mut f = SliceRimIO::new(b"hi");
    vfs.write_file("/hi.txt", &mut f, 2, &FileAttributes::new_file(), false)
        .unwrap();
    assert!(vfs.commit_batch().is_err());
    assert!(vfs.is_poisoned());
    assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
    assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
}
