// SPDX-License-Identifier: MIT

use std::fs;
use std::path::PathBuf;

use rimfs::core::formatter::FsFormatter;
use rimfs::ext;
use rimio::MemRimIO;

#[test]
fn test_multi_partition_addressing_and_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("disk.img");

    let layout = rimgen::LayoutConfig {
        base_dir: PathBuf::from("."),
        partitions: vec![
            rimgen::PartitionConfig {
                name: "PART_FAT".to_string(),
                size: rimgen::Size::Fixed(32),
                fs: rimgen::Filesystem::Fat32,
                mountpoint: None,
                index: None,
                bootable: false,
                kind: None,
                guid: None,
                payload: None,
                label: Some("P1".to_string()),
                uuid: None,
            },
            rimgen::PartitionConfig {
                name: "PART_EXT".to_string(),
                size: rimgen::Size::Fixed(32),
                fs: rimgen::Filesystem::Ext4,
                mountpoint: None,
                index: None,
                bootable: false,
                kind: None,
                guid: None,
                payload: None,
                label: Some("P2".to_string()),
                uuid: None,
            },
        ],
        disk: None,
    };

    let total_sectors = rimgen::builder::gpt::calculate_total_disk_sectors_from_config(&layout);
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&img_path)
        .unwrap();
    file.set_len(total_sectors * 512).unwrap();
    {
        let mut io = rimio::prelude::StdRimIO::new(&mut file);
        rimgen::build_config_on_io(&layout, &mut io).unwrap();
    }
    drop(file);

    // Populate partition 1 with a.txt
    let src_a = dir.path().join("src_a");
    fs::create_dir_all(&src_a).unwrap();
    fs::write(src_a.join("a.txt"), b"Partition 1 FAT32 content").unwrap();

    rimcli::commands::copy::run(
        src_a.to_str().unwrap().to_string(),
        format!("{}:1:/", img_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    // Populate partition 2 with b.txt
    let src_b = dir.path().join("src_b");
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_b.join("b.txt"), b"Partition 2 EXT4 content").unwrap();

    rimcli::commands::copy::run(
        src_b.to_str().unwrap().to_string(),
        format!("{}:2:/", img_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out_a = dir.path().join("out_a");
    rimcli::commands::copy::run(
        format!("{}:1:/", img_path.display()),
        out_a.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out_a.join("a.txt")).unwrap(),
        b"Partition 1 FAT32 content"
    );
    assert!(!out_a.join("b.txt").exists());

    let out_b = dir.path().join("out_b");
    rimcli::commands::copy::run(
        format!("{}:2:/", img_path.display()),
        out_b.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out_b.join("b.txt")).unwrap(),
        b"Partition 2 EXT4 content"
    );
    assert!(!out_b.join("a.txt").exists());

    // Destination selection isolation test:
    // Snapshot partition 1 bytes
    let (p1_start, p1_size) = {
        let mut file = fs::File::open(&img_path).unwrap();
        let mut io = rimio::prelude::StdRimIO::new(&mut file);
        let scan = rimpart::scan_disk_with_sector(&mut io, 512).unwrap();
        (
            (scan.partitions[0].start_lba * 512) as usize,
            scan.partitions[0].size_bytes as usize,
        )
    };

    let img_bytes_before = fs::read(&img_path).unwrap();
    let p1_bytes_before = img_bytes_before[p1_start..p1_start + p1_size].to_vec();

    // Inject new payload into partition 2
    let src_new = dir.path().join("src_new");
    fs::create_dir_all(&src_new).unwrap();
    fs::write(src_new.join("NEW.TXT"), b"New payload for partition 2").unwrap();

    rimcli::commands::copy::run(
        src_new.to_str().unwrap().to_string(),
        format!("{}:2:/", img_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out_b2 = dir.path().join("out_b2");
    rimcli::commands::copy::run(
        format!("{}:2:/", img_path.display()),
        out_b2.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out_b2.join("NEW.TXT")).unwrap(),
        b"New payload for partition 2"
    );

    let img_bytes_after = fs::read(&img_path).unwrap();
    let p1_bytes_after = &img_bytes_after[p1_start..p1_start + p1_size];
    assert_eq!(
        p1_bytes_before.as_slice(),
        p1_bytes_after,
        "Partition 1 bytes must remain identical when writing to partition 2"
    );

    // Test missing selector on multi-partition image fails deterministically
    let out_missing = dir.path().join("out_missing");
    let err_missing = rimcli::commands::copy::run(
        img_path.display().to_string(),
        out_missing.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_missing.contains("contains 2 partitions, but no partition was specified"),
        "Error should list missing selector: {err_missing}"
    );
    assert!(err_missing.contains("[1]"));
    assert!(err_missing.contains("[2]"));

    // Test nonexistent partition (partition 3 on 2-partition image) fails deterministically
    let err_p3 = rimcli::commands::copy::run(
        format!("{}:3:/", img_path.display()),
        out_missing.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_p3.contains("Partition 3 does not exist in image"),
        "Error should report partition 3 nonexistence: {err_p3}"
    );

    // Test partition 0 fails deterministically
    let err_p0 = rimcli::commands::copy::run(
        format!("{}:0:/", img_path.display()),
        out_missing.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(err_p0.contains("Invalid partition number 0"));

    // Test malformed partition selector fails deterministically
    let err_bad = rimcli::commands::copy::run(
        format!("{}:abc:/", img_path.display()),
        out_missing.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(err_bad.contains("Invalid partition selector 'abc'"));
}

#[test]
fn test_unpartitioned_raw_fs_copy_and_missing_selector() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("rootfs.ext4");

    let mut bytes = vec![0u8; 32 * 1024 * 1024];
    {
        let len = bytes.len() as u64;
        let mut io = MemRimIO::new(&mut bytes);
        let meta = ext::ExtMeta::new(len, Some("ROOTFS")).unwrap();
        ext::ExtFormatter::new(&mut io, &meta)
            .format(false)
            .unwrap();
    }
    fs::write(&img_path, &bytes).unwrap();

    // Inject host folder into unpartitioned image: rootfs.ext4:/
    let src = dir.path().join("src_unpart");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("data.txt"), b"Hello unpartitioned raw disk").unwrap();

    rimcli::commands::copy::run(
        src.to_str().unwrap().to_string(),
        format!("{}:/", img_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out = dir.path().join("out_unpart");
    rimcli::commands::copy::run(
        format!("{}:/", img_path.display()),
        out.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    assert_eq!(
        fs::read(out.join("data.txt")).unwrap(),
        b"Hello unpartitioned raw disk"
    );

    // Specifying partition on unpartitioned image fails deterministically
    let err_part_on_raw = rimcli::commands::copy::run(
        format!("{}:1:/", img_path.display()),
        out.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_part_on_raw.contains("contains no partition table")
            || err_part_on_raw.contains("does not have a valid partition table")
    );
}

#[test]
fn test_container_copy_vhd_and_vmdk() {
    let dir = tempfile::tempdir().unwrap();

    let raw_path = dir.path().join("raw.img");
    let vhd_path = dir.path().join("disk.vhd");
    let vmdk_path = dir.path().join("disk.vmdk");
    let qcow2_path = dir.path().join("disk.qcow2");

    let layout = rimgen::LayoutConfig {
        base_dir: PathBuf::from("."),
        partitions: vec![rimgen::PartitionConfig {
            name: "DATA".to_string(),
            size: rimgen::Size::Fixed(16),
            fs: rimgen::Filesystem::Fat32,
            mountpoint: None,
            index: None,
            bootable: false,
            kind: None,
            guid: None,
            payload: None,
            label: None,
            uuid: None,
        }],
        disk: None,
    };

    let total_sectors = rimgen::builder::gpt::calculate_total_disk_sectors_from_config(&layout);
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&raw_path)
        .unwrap();
    file.set_len(total_sectors * 512).unwrap();
    {
        let mut io = rimio::prelude::StdRimIO::new(&mut file);
        rimgen::build_config_on_io(&layout, &mut io).unwrap();
    }
    drop(file);

    // Convert raw to VHD, VMDK, and QCOW2
    rimcli::commands::convert::run(raw_path.clone(), vhd_path.clone(), 0, true).unwrap();

    rimcli::commands::convert::run(raw_path.clone(), vmdk_path.clone(), 0, true).unwrap();

    rimcli::commands::convert::run(raw_path.clone(), qcow2_path.clone(), 0, true).unwrap();

    // Write to VHD container via rim copy (testing streaming container write)
    let src = dir.path().join("src_vhd");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("vhd_file.txt"), b"VHD container write payload").unwrap();

    rimcli::commands::copy::run(
        src.to_str().unwrap().to_string(),
        format!("{}:1:/", vhd_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out = dir.path().join("out_vhd");
    rimcli::commands::copy::run(
        format!("{}:1:/", vhd_path.display()),
        out.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out.join("vhd_file.txt")).unwrap(),
        b"VHD container write payload"
    );

    let src_vmdk = dir.path().join("src_vmdk");
    fs::create_dir_all(&src_vmdk).unwrap();
    fs::write(
        src_vmdk.join("vmdk_file.txt"),
        b"VMDK container write payload",
    )
    .unwrap();

    rimcli::commands::copy::run(
        src_vmdk.to_str().unwrap().to_string(),
        format!("{}:1:/", vmdk_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out_vmdk = dir.path().join("out_vmdk");
    rimcli::commands::copy::run(
        format!("{}:1:/", vmdk_path.display()),
        out_vmdk.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out_vmdk.join("vmdk_file.txt")).unwrap(),
        b"VMDK container write payload"
    );

    // Write to QCOW2 container via rim copy (testing dynamic sparse container write)
    let src_qcow2 = dir.path().join("src_qcow2");
    fs::create_dir_all(&src_qcow2).unwrap();
    fs::write(
        src_qcow2.join("qcow2_file.txt"),
        b"QCOW2 container write payload",
    )
    .unwrap();

    rimcli::commands::copy::run(
        src_qcow2.to_str().unwrap().to_string(),
        format!("{}:1:/", qcow2_path.display()),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();

    let out_qcow2 = dir.path().join("out_qcow2");
    rimcli::commands::copy::run(
        format!("{}:1:/", qcow2_path.display()),
        out_qcow2.to_str().unwrap().to_string(),
        "/".to_string(),
        "preserve-all".to_string(),
        "warn".to_string(),
        None,
        false,
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        fs::read(out_qcow2.join("qcow2_file.txt")).unwrap(),
        b"QCOW2 container write payload"
    );
}

#[test]
fn test_cli_copy_into_existing_zip_tar_and_iso_archives() {
    use rimfs::core::injector::FsTreeInjector;
    use rimfs::core::resolver::FsNode;
    use rimfs::core::resolver::attr::FileAttributes;

    let tmp = tempfile::tempdir().unwrap();
    let host_src = tmp.path().join("host_in");
    fs::create_dir_all(&host_src).unwrap();
    fs::write(host_src.join("added.txt"), b"from cli copy").unwrap();
    fs::write(host_src.join("existing.txt"), b"replaced via cli").unwrap();

    let init_tree = || {
        FsNode::new_container(vec![
            FsNode::new_file("keep.txt", b"untouched".to_vec()),
            FsNode::new_file("existing.txt", b"old value".to_vec()),
        ])
    };

    let zip_path = tmp.path().join("test.zip");
    {
        let mut buf = vec![0u8; 64 * 1024];
        let meta = rimfs::zip::ZipMeta::new(buf.len() as u64, None).unwrap();
        let mut io = MemRimIO::new(&mut buf);
        rimfs::zip::ZipFormatter::new(&mut io, &meta)
            .format(false)
            .unwrap();
        let mut inj = rimfs::zip::ZipInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut init_tree()).unwrap();
        inj.flush().unwrap();
        fs::write(&zip_path, &buf).unwrap();
    }

    let tar_path = tmp.path().join("test.tar");
    {
        let mut buf = vec![0u8; 64 * 1024];
        let meta = rimfs::tar::TarMeta::new(buf.len() as u64, None).unwrap();
        let mut io = MemRimIO::new(&mut buf);
        let mut inj = rimfs::tar::TarInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut init_tree()).unwrap();
        inj.flush().unwrap();
        fs::write(&tar_path, &buf).unwrap();
    }

    let iso_path = tmp.path().join("test.iso");
    {
        let mut buf = vec![0u8; 256 * 1024];
        let meta = rimfs::iso::IsoMeta {
            volume_id: "CLI_ISO".to_string(),
            total_size: buf.len() as u64,
            ..rimfs::iso::IsoMeta::default()
        };
        let mut io = MemRimIO::new(&mut buf);
        let mut inj = rimfs::iso::IsoInjector::new(&mut io, &meta).unwrap();
        inj.inject_tree(&mut init_tree()).unwrap();
        inj.flush().unwrap();
        fs::write(&iso_path, &buf).unwrap();
    }

    for archive_path in [&zip_path, &tar_path, &iso_path] {
        // 1. Dry-run leaves archive untouched
        rimcli::commands::copy::run(
            host_src.to_str().unwrap().to_string(),
            format!("{}:/", archive_path.display()),
            "/*".to_string(),
            "preserve-basic".to_string(),
            "warn".to_string(),
            Some("replace".to_string()),
            true,
            false,
            0,
            true,
        )
        .unwrap();
        {
            let mut s =
                rimdisk::DiskSession::open(archive_path, rimdisk::SessionMode::ReadOnly).unwrap();
            assert_eq!(s.read_file(None, "/existing.txt").unwrap(), b"old value");
            assert!(s.stat(None, "/added.txt").is_err());
        }

        // 2. Real copy with --overwrite replace updates the archive atomically
        rimcli::commands::copy::run(
            host_src.to_str().unwrap().to_string(),
            format!("{}:/", archive_path.display()),
            "/*".to_string(),
            "preserve-basic".to_string(),
            "warn".to_string(),
            Some("replace".to_string()),
            false,
            false,
            0,
            true,
        )
        .unwrap();
        {
            let mut s =
                rimdisk::DiskSession::open(archive_path, rimdisk::SessionMode::ReadOnly).unwrap();
            let rep = s.check_partition(None).unwrap();
            assert!(
                !rep.has_error(),
                "checker failed for {}: {rep:?}",
                archive_path.display()
            );
            assert_eq!(s.read_file(None, "/keep.txt").unwrap(), b"untouched");
            assert_eq!(s.read_file(None, "/added.txt").unwrap(), b"from cli copy");
            assert_eq!(
                s.read_file(None, "/existing.txt").unwrap(),
                b"replaced via cli"
            );
        }

        // 3. DiskSession::edit_archive_file (used by rim shell) also supports mkdir + rm + mv
        {
            let mut s =
                rimdisk::DiskSession::open(archive_path, rimdisk::SessionMode::ReadWrite).unwrap();
            s.edit_archive_file(|vfs| {
                vfs.create_dir("/shell_dir", &FileAttributes::new_dir())?;
                vfs.rename("/keep.txt", "/shell_dir/kept.txt")?;
                vfs.remove("/added.txt")?;
                Ok(())
            })
            .unwrap();
            assert_eq!(
                s.read_file(None, "/shell_dir/kept.txt").unwrap(),
                b"untouched"
            );
            assert!(s.stat(None, "/added.txt").is_err());
        }
    }
}
