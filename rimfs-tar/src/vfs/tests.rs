// SPDX-License-Identifier: MIT

//! TAR `FsVfsMut` CRUD, batch, streaming rebuild, unpreservable-type refusal, and fault tests.

use super::*;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::FsNode;
use crate::types::{USTAR_VERSION, format_octal};
use rimio::prelude::{MemRimIO, RimIOError, RimIOResult, SliceRimIO};
use zerocopy::IntoBytes;

fn build_sample_tar() -> Vec<u8> {
    let mut buf = vec![0u8; 128 * 1024];
    let meta = TarMeta::new(buf.len() as u64, None).unwrap();
    let written = {
        let mut io = MemRimIO::new(&mut buf);
        let mut tree = FsNode::new_container(vec![
            FsNode::new_file("keep.txt", b"unchanged tar payload ".repeat(150)),
            FsNode::new_file("replace_me.txt", b"old tar version".to_vec()),
            FsNode::new_file("delete_me.txt", b"delete tar".to_vec()),
            FsNode::Dir {
                name: "sub".to_string(),
                attr: FileAttributes::new_dir(),
                children: vec![FsNode::new_file("nested.txt", b"nested tar".to_vec())],
            },
            FsNode::new_symlink("link.txt", "keep.txt"),
        ]);
        let mut inj = TarInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut tree).unwrap();
        inj.flush().unwrap();
        inj.bytes_written()
    };
    buf.truncate(written as usize);
    buf
}

#[test]
fn tar_vfs_mut_full_crud_read_your_own_writes_and_streaming_rebuild() {
    let mut src_bytes = build_sample_tar();
    let mut dst_bytes = vec![0u8; 128 * 1024];

    let long_name = format!("added/{}.txt", "long_segment_".repeat(10));
    let written_len = {
        let mut vfs = TarVfs::open_editable(MemRimIO::new(&mut src_bytes)).unwrap();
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

        vfs.create_dir("/added", &FileAttributes::new_dir())
            .unwrap();
        let mut new_data = SliceRimIO::new(b"brand new tar file");
        vfs.write_file(
            &long_name,
            &mut new_data,
            18,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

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

        let mut repl = SliceRimIO::new(b"replaced tar payload");
        vfs.write_file(
            "/replace_me.txt",
            &mut repl,
            20,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();

        vfs.write_symlink(
            "/added/new_link",
            "../replace_me.txt",
            &FileAttributes::new_symlink(),
        )
        .unwrap();

        vfs.remove("/delete_me.txt").unwrap();
        assert_eq!(vfs.remove("/sub"), Err(FsVfsError::DirectoryNotEmpty));
        vfs.rename("/sub", "/sub_renamed").unwrap();

        // Read-your-own-writes BEFORE rebuild_to
        assert_eq!(vfs.read_file(&long_name).unwrap(), b"brand new tar file");
        assert_eq!(
            vfs.read_file("/replace_me.txt").unwrap(),
            b"replaced tar payload"
        );
        assert_eq!(vfs.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
        assert_eq!(
            vfs.read_file("/sub_renamed/nested.txt").unwrap(),
            b"nested tar"
        );
        assert_eq!(
            vfs.read_link("/added/new_link").unwrap(),
            "../replace_me.txt"
        );
        assert_eq!(vfs.read_dir_entries("/added").unwrap().len(), 2);

        let mut dst_io = MemRimIO::new(&mut dst_bytes);
        vfs.rebuild_to(&mut dst_io).unwrap()
    };

    dst_bytes.truncate(written_len as usize);

    let rep = TarFsDriver::new()
        .check(&mut SliceRimIO::new(&dst_bytes), None)
        .unwrap();
    assert!(!rep.has_error(), "rebuilt TAR checker failed: {rep:?}");

    let mut ro = TarVfs::open(SliceRimIO::new(&dst_bytes)).unwrap();
    assert_eq!(
        ro.read_file("/keep.txt").unwrap(),
        b"unchanged tar payload ".repeat(150)
    );
    assert_eq!(
        ro.read_file("/replace_me.txt").unwrap(),
        b"replaced tar payload"
    );
    assert_eq!(ro.read_file(&long_name).unwrap(), b"brand new tar file");
    assert_eq!(
        ro.read_file("/sub_renamed/nested.txt").unwrap(),
        b"nested tar"
    );
    assert_eq!(ro.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
    assert_eq!(ro.read_link("/link.txt").unwrap(), "keep.txt");
    assert_eq!(
        ro.read_link("/added/new_link").unwrap(),
        "../replace_me.txt"
    );
}

#[test]
fn tar_open_editable_rejects_unpreservable_pax_and_hardlink_entries() {
    for unsupported_type in *b"xg1S" {
        let mut hdr = UstarHeader::default();
        hdr.name[..4].copy_from_slice(b"test");
        format_octal(&mut hdr.mode, 0o644);
        format_octal(&mut hdr.size, 0);
        hdr.typeflag = unsupported_type;
        hdr.magic.copy_from_slice(USTAR_MAGIC);
        hdr.version.copy_from_slice(USTAR_VERSION);
        let chk = hdr.calculate_checksum();
        format_octal(&mut hdr.checksum, chk as u64);

        let mut buf = vec![0u8; 2048];
        buf[..512].copy_from_slice(hdr.as_bytes());
        let err = TarVfs::open_editable(MemRimIO::new(&mut buf))
            .err()
            .expect("unsupported TAR typeflag must be rejected");
        assert!(
            matches!(err, FsVfsError::Unsupported(_)),
            "expected Unsupported for typeflag {}, got {err:?}",
            unsupported_type as char
        );
    }
}

#[test]
fn tar_batch_abort_staging_budget_and_output_fault_poison() {
    let src_bytes = build_sample_tar();

    // 1. Batch abort reclaims staging budget and rejects reads during batch
    {
        let mut src_clone = src_bytes.clone();
        let mut vfs = TarVfs::open_editable(MemRimIO::new(&mut src_clone))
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
        TarVfs::open_mut_into(MemRimIO::new(&mut src_bytes), Box::new(TinyFaultDst)).unwrap();
    vfs.begin_batch().unwrap();
    let mut f = SliceRimIO::new(b"hi");
    vfs.write_file("/hi.txt", &mut f, 2, &FileAttributes::new_file(), false)
        .unwrap();
    assert!(vfs.commit_batch().is_err());
    assert!(vfs.is_poisoned());
    assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
    assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
}
