// SPDX-License-Identifier: MIT

//! ISO 9660 `FsVfsMut` CRUD, El Torito boot preservation, hybrid boot refusal, batch & fault tests.

use super::*;
use crate::core::injector::FsTreeInjector;
use crate::core::resolver::FsNode;
use rimio::prelude::{MemRimIO, RimIOError, RimIOResult, SliceRimIO};

fn build_sample_iso(boot_efi: Option<Vec<u8>>) -> Vec<u8> {
    let mut buf = vec![0u8; 2 * 1024 * 1024];
    let meta = IsoMeta {
        volume_id: "RIM_ISO_MUT".to_string(),
        enable_joliet: true,
        enable_rock_ridge: true,
        boot_efi,
        boot_bios: None,
        total_size: buf.len() as u64,
        ..IsoMeta::default()
    };
    {
        let mut io = MemRimIO::new(&mut buf);
        let mut tree = FsNode::new_container(vec![
            FsNode::new_file("keep.txt", b"unchanged iso payload ".repeat(100)),
            FsNode::new_file("replace_me.txt", b"old iso version".to_vec()),
            FsNode::new_file("delete_me.txt", b"delete iso".to_vec()),
            FsNode::Dir {
                name: "sub".to_string(),
                attr: FileAttributes::new_dir(),
                children: vec![FsNode::new_file("nested.txt", b"nested iso".to_vec())],
            },
            FsNode::new_symlink("link.txt", "keep.txt"),
        ]);
        let mut inj = IsoInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut tree).unwrap();
        inj.flush().unwrap();
    }
    buf
}

#[test]
fn iso_vfs_mut_full_crud_preserves_el_torito_efi_boot_and_remasters() {
    // Include a synthetic EFI boot image payload (4 KiB) to verify boot preservation across remastering
    let efi_boot_payload = vec![0xE5u8; 4096];
    let mut src_bytes = build_sample_iso(Some(efi_boot_payload.clone()));
    let mut dst_bytes = vec![0u8; 2 * 1024 * 1024];

    let written_len = {
        let mut vfs = IsoVfs::open_editable(MemRimIO::new(&mut src_bytes)).unwrap();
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
        let mut new_data = SliceRimIO::new(b"brand new iso file");
        vfs.write_file(
            "/added/new.txt",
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

        let mut repl = SliceRimIO::new(b"replaced iso payload");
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
        assert_eq!(
            vfs.read_file("/added/new.txt").unwrap(),
            b"brand new iso file"
        );
        assert_eq!(
            vfs.read_file("/replace_me.txt").unwrap(),
            b"replaced iso payload"
        );
        assert_eq!(vfs.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
        assert_eq!(
            vfs.read_file("/sub_renamed/nested.txt").unwrap(),
            b"nested iso"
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

    // Reopen remastered ISO and verify checker, files, symlinks, AND El Torito EFI boot image!
    let rep = IsoFsDriver::new()
        .check(&mut SliceRimIO::new(&dst_bytes), None)
        .unwrap();
    assert!(!rep.has_error(), "remastered ISO checker failed: {rep:?}");

    let mut ro = IsoVfs::open(SliceRimIO::new(&dst_bytes)).unwrap();
    assert_eq!(
        ro.read_file("/keep.txt").unwrap(),
        b"unchanged iso payload ".repeat(100)
    );
    assert_eq!(
        ro.read_file("/replace_me.txt").unwrap(),
        b"replaced iso payload"
    );
    assert_eq!(
        ro.read_file("/added/new.txt").unwrap(),
        b"brand new iso file"
    );
    assert_eq!(
        ro.read_file("/sub_renamed/nested.txt").unwrap(),
        b"nested iso"
    );
    assert_eq!(ro.stat("/delete_me.txt"), Err(FsVfsError::NotFound));
    assert_eq!(ro.read_link("/link.txt").unwrap(), "keep.txt");
    assert_eq!(
        ro.read_link("/added/new_link").unwrap(),
        "../replace_me.txt"
    );

    // Verify El Torito EFI boot entry and embedded FAT12 /EFI/BOOT/BOOTX64.EFI survived remastering intact
    let boot_entry = ro
        .el_torito_efi_boot_entry()
        .unwrap()
        .expect("El Torito EFI boot entry must be preserved");
    assert_eq!(boot_entry.platform_id, 0xEF);
    let boot_stream = ro
        .open_el_torito_efi_image()
        .unwrap()
        .expect("El Torito EFI boot stream must open");
    let mut efi_vfs = rimfs_fat::FatVfs::open(boot_stream).unwrap();
    assert_eq!(
        efi_vfs.read_file("/EFI/BOOT/BOOTX64.EFI").unwrap(),
        efi_boot_payload
    );
}

#[test]
fn iso_open_editable_fails_closed_on_hybrid_mbr_and_gpt_boot_layouts() {
    // 1. Hybrid MBR in sector 0 -> must be rejected with Unsupported
    let mut hybrid_mbr = build_sample_iso(None);
    hybrid_mbr[450] = 0x17; // non-zero MBR partition type
    hybrid_mbr[510] = 0x55;
    hybrid_mbr[511] = 0xAA;
    let err = IsoVfs::open_editable(MemRimIO::new(&mut hybrid_mbr))
        .err()
        .expect("hybrid MBR ISO must be rejected");
    assert!(matches!(err, FsVfsError::Unsupported(_)));

    // 2. Hybrid GPT signature at LBA 1 (offset 512) -> must be rejected with Unsupported
    let mut hybrid_gpt = build_sample_iso(None);
    hybrid_gpt[512..520].copy_from_slice(b"EFI PART");
    let err = IsoVfs::open_editable(MemRimIO::new(&mut hybrid_gpt))
        .err()
        .expect("hybrid GPT ISO must be rejected");
    assert!(matches!(err, FsVfsError::Unsupported(_)));
}

#[test]
fn iso_batch_abort_staging_budget_and_output_fault_poison() {
    let src_bytes = build_sample_iso(None);

    // 1. Batch abort reclaims staging budget and rejects reads during batch
    {
        let mut src_clone = src_bytes.clone();
        let mut vfs = IsoVfs::open_editable(MemRimIO::new(&mut src_clone))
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
        IsoVfs::open_mut_into(MemRimIO::new(&mut src_bytes), Box::new(TinyFaultDst)).unwrap();
    vfs.begin_batch().unwrap();
    let mut f = SliceRimIO::new(b"hi");
    vfs.write_file("/hi.txt", &mut f, 2, &FileAttributes::new_file(), false)
        .unwrap();
    assert!(vfs.commit_batch().is_err());
    assert!(vfs.is_poisoned());
    assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
    assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
}
