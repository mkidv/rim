// SPDX-License-Identifier: MIT

//! NTFS-specific VFS tests (generic CRUD/batch/fault contract is in `tests/conformance.rs`).

use super::*;
use crate::NtfsFormatter;
use crate::core::resolver::attr::FileAttributes;
use rimio::{MemRimIO, SliceRimIO};

#[test]
fn ntfs_protects_system_files_from_removal() {
    let meta = NtfsMeta::new(8 * 1024 * 1024, Some("NTFS_SYS")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        NtfsFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    let mut vfs = NtfsVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
    assert!(matches!(
        vfs.remove("/$MFT"),
        Err(FsVfsError::InvalidPath(_))
    ));
}

#[test]
fn ntfs_file_beyond_4gib_stat_and_streaming_read() {
    use crate::utils::datarun::encode_data_run;
    use crate::utils::fixup::{apply_usa_fixup, decode_usa_fixup};
    use crate::view::attr_view::AttrView;

    const FOUR_GIB: u64 = 1u64 << 32;
    const FILE_SIZE: u64 = FOUR_GIB + 8192;
    const HEAD: &[u8] = b"NTFSHEAD";
    const TAIL: &[u8] = b"NTFS>4GB";

    let meta = NtfsMeta::new(8 * 1024 * 1024, Some("BIGNTFS")).unwrap();
    assert_eq!(meta.bytes_per_cluster, 4096);
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        NtfsFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    // Create a 2-cluster (8 KiB) non-resident file with distinct head and tail clusters.
    let mut initial = vec![0u8; 8192];
    initial[..8].copy_from_slice(HEAD);
    initial[4096..4104].copy_from_slice(TAIL);
    let mft_num = {
        let mut vfs = NtfsVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
        let mut src = SliceRimIO::new(&initial);
        vfs.write_file(
            "/big.bin",
            &mut src,
            initial.len() as u64,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();
        let (_, mft_num, _) = vfs.resolve_path_internal("/big.bin").unwrap();
        mft_num
    };

    // Read the MFT record, find its non-resident $DATA attribute, and rewrite its runlist to:
    //   [cluster0 (4 KiB)] + [sparse 4 GiB hole (1_048_576 clusters)] + [cluster1 (4 KiB)]
    let rec_size = meta.mft_record_size as usize;
    let mft_offset = meta.mft_lcn * meta.bytes_per_cluster as u64;
    let rec_off = (mft_offset + mft_num * meta.mft_record_size as u64) as usize;
    let mut rec = buf[rec_off..rec_off + rec_size].to_vec();
    assert!(decode_usa_fixup(&mut rec, meta.bytes_per_sector as usize));

    let first_lcn = match read_ops::find_attribute(&rec, NtfsAttributeType::Data)
        .unwrap()
        .expect("$DATA attribute must exist")
        .as_view()
        .unwrap()
    {
        AttrView::NonResident { runlist, .. } => runlist
            .iter()
            .next()
            .and_then(|r| r.lcn)
            .expect("first run must be allocated"),
        AttrView::Resident { .. } => panic!("expected non-resident $DATA"),
    };

    // Locate non-resident $DATA (0x80) offset inside the MFT record
    let first_attr = u16::from_le_bytes([rec[20], rec[21]]) as usize;
    let mut pos = first_attr;
    let data_pos = loop {
        let attr_type = u32::from_le_bytes([rec[pos], rec[pos + 1], rec[pos + 2], rec[pos + 3]]);
        assert_ne!(attr_type, 0xFFFF_FFFF, "$DATA attribute not found");
        let attr_len =
            u32::from_le_bytes([rec[pos + 4], rec[pos + 5], rec[pos + 6], rec[pos + 7]]) as usize;
        if attr_type == 0x80 && rec[pos + 8] == 1 {
            break pos;
        }
        pos += attr_len;
    };

    let run_off = u16::from_le_bytes([rec[data_pos + 32], rec[data_pos + 33]]) as usize;
    let sparse_clusters = FOUR_GIB / meta.bytes_per_cluster as u64; // 0x10_0000 = 1_048_576
    assert_eq!(sparse_clusters, 0x10_0000);

    let mut new_runs = Vec::new();
    let (r1, r1_len) = encode_data_run(first_lcn as i64, 1);
    new_runs.extend_from_slice(&r1[..r1_len]);
    // Sparse run: header 0x03 (len_size = 3, lcn_size = 0) + 0x10_0000 LE
    new_runs.extend_from_slice(&[0x03, 0x00, 0x00, 0x10]);
    // Delta LCN = +1 from first_lcn -> second allocated cluster
    let (r3, r3_len) = encode_data_run(1, 1);
    new_runs.extend_from_slice(&r3[..r3_len]);
    new_runs.push(0x00);

    // Update last_vcn (+24), allocated_size (+40), real_size (+48), initialized_size (+56),
    // extend $DATA attribute length to fit the 3-run runlist (8-byte aligned), and terminate MFT.
    let last_vcn = 1 + sparse_clusters;
    let new_attr_len = (run_off + new_runs.len()).div_ceil(8) * 8;
    assert!(data_pos + new_attr_len + 8 <= rec_size);
    rec[data_pos + 4..data_pos + 8].copy_from_slice(&(new_attr_len as u32).to_le_bytes());
    rec[data_pos + 24..data_pos + 32].copy_from_slice(&last_vcn.to_le_bytes());
    rec[data_pos + 40..data_pos + 48].copy_from_slice(&FILE_SIZE.to_le_bytes());
    rec[data_pos + 48..data_pos + 56].copy_from_slice(&FILE_SIZE.to_le_bytes());
    rec[data_pos + 56..data_pos + 64].copy_from_slice(&FILE_SIZE.to_le_bytes());
    rec[data_pos + run_off..data_pos + new_attr_len].fill(0);
    rec[data_pos + run_off..data_pos + run_off + new_runs.len()].copy_from_slice(&new_runs);
    let end_marker = data_pos + new_attr_len;
    rec[end_marker..end_marker + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let new_used = (end_marker + 8) as u32;
    rec[24..28].copy_from_slice(&new_used.to_le_bytes());

    apply_usa_fixup(&mut rec, meta.bytes_per_sector as usize);
    buf[rec_off..rec_off + rec_size].copy_from_slice(&rec);

    // Verify stat() and streaming open_file() across the 4 GiB boundary.
    let mut vfs = NtfsVfs::open(SliceRimIO::new(&buf)).unwrap();
    assert_eq!(vfs.stat("/big.bin").unwrap().size, Some(FILE_SIZE));

    let mut stream = vfs.open_file("/big.bin").unwrap();
    assert_eq!(stream.total_size().unwrap(), FILE_SIZE);

    let mut got = [0u8; 8];
    stream.read_at(0, &mut got).unwrap();
    assert_eq!(&got, HEAD);

    let mut hole = [0xFFu8; 8];
    stream.read_at(FOUR_GIB, &mut hole).unwrap();
    assert_eq!(hole, [0u8; 8]);

    stream.read_at(FOUR_GIB + 4096, &mut got).unwrap();
    assert_eq!(&got, TAIL);

    assert!(matches!(
        stream.read_at(FILE_SIZE, &mut [0u8; 1]),
        Err(RimIOError::OutOfBounds)
    ));
}
