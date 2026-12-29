// SPDX-License-Identifier: MIT

//! Multi-engine Criterion benchmark comparing unified `FsVfs` / `FsVfsMut`
//! single-pass listing and batch import against N+1 `read_dir` + `stat` and `FsTreeInjector`.

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use rimfs::{
    FsFormatter, FsTreeInjector, FsVfs, FsVfsMut,
    core::resolver::{FileAttributes, FsNode},
    exfat::*,
    ext::*,
    fat::*,
    iso::*,
    ntfs::*,
    tar::*,
    zip::*,
};
use rimio::{MemRimIO, SliceRimIO};

const MANY_FILES: usize = 100;
const FILE_SIZE: usize = 1024;

fn build_tree() -> FsNode<'static> {
    let payload = vec![0x55u8; FILE_SIZE];
    let mut children = Vec::with_capacity(MANY_FILES);
    for i in 0..MANY_FILES {
        children.push(FsNode::new_file(
            format!("file_{i:03}.dat"),
            payload.clone(),
        ));
    }
    FsNode::Container {
        children: vec![FsNode::Dir {
            name: "data".to_string(),
            children,
            attr: FileAttributes::new_dir(),
        }],
        attr: FileAttributes::new_dir(),
    }
}

fn bench_batch_write_all_engines(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_all_engines_batch_100_files");
    group.throughput(Throughput::Elements(MANY_FILES as u64));

    // FAT32
    {
        let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut template = vec![0u8; meta.volume_size_bytes as usize];
        FatFormatter::new(&mut MemRimIO::new(&mut template), &meta)
            .format(false)
            .unwrap();

        group.bench_function("FAT32/Injector", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    FatInjector::new(&mut MemRimIO::new(&mut disk), &meta)
                        .unwrap()
                        .inject_tree(&mut tree)
                        .unwrap();
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("FAT32/VfsMut", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = FatVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });
    }

    // ExFAT
    {
        let meta = ExFatMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut template = vec![0u8; meta.volume_size_bytes as usize];
        ExFatFormatter::new(&mut MemRimIO::new(&mut template), &meta)
            .format(false)
            .unwrap();

        group.bench_function("ExFAT/Injector", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    ExFatInjector::new(&mut MemRimIO::new(&mut disk), &meta)
                        .unwrap()
                        .inject_tree(&mut tree)
                        .unwrap();
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("ExFAT/VfsMut", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = ExFatVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });
    }

    // EXT4
    {
        let meta = ExtMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut template = vec![0u8; meta.volume_size_bytes as usize];
        ExtFormatter::new(&mut MemRimIO::new(&mut template), &meta)
            .format(false)
            .unwrap();

        group.bench_function("EXT4/Injector", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    ExtInjector::new(&mut MemRimIO::new(&mut disk), &meta)
                        .unwrap()
                        .inject_tree(&mut tree)
                        .unwrap();
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("EXT4/VfsMut", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = ExtVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });
    }

    // NTFS
    {
        let meta = NtfsMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut template = vec![0u8; meta.volume_size_bytes as usize];
        NtfsFormatter::new(&mut MemRimIO::new(&mut template), &meta)
            .format(false)
            .unwrap();

        group.bench_function("NTFS/Injector", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    NtfsInjector::new(&mut MemRimIO::new(&mut disk), &meta)
                        .unwrap()
                        .inject_tree(&mut tree)
                        .unwrap();
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("NTFS/VfsMut", |b| {
            b.iter_batched(
                || (template.clone(), build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = NtfsVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });
    }

    // TAR / ZIP / ISO
    {
        let tar_meta = TarMeta::new(2 * 1024 * 1024, None).unwrap();
        group.bench_function("TAR/VfsMut", |b| {
            b.iter_batched(
                || (vec![0u8; 2 * 1024 * 1024], build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = TarVfs::new_mut(MemRimIO::new(&mut disk), tar_meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });

        let zip_meta = ZipMeta::new(2 * 1024 * 1024, None).unwrap();
        group.bench_function("ZIP/VfsMut", |b| {
            b.iter_batched(
                || (vec![0u8; 2 * 1024 * 1024], build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = ZipVfs::new_mut(MemRimIO::new(&mut disk), zip_meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });

        let iso_meta = IsoMeta::new(4 * 1024 * 1024, Some("BENCH")).unwrap();
        group.bench_function("ISO9660/VfsMut", |b| {
            b.iter_batched(
                || (vec![0u8; 4 * 1024 * 1024], build_tree()),
                |(mut disk, mut tree)| {
                    let mut vfs = IsoVfs::new_mut(MemRimIO::new(&mut disk), iso_meta.clone());
                    vfs.import_node(&mut tree, "/").unwrap();
                },
                BatchSize::LargeInput,
            );
        });
    }

    group.finish();
}

fn bench_list_100_entries_all_engines(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_all_engines_list_100_entries");
    group.throughput(Throughput::Elements(MANY_FILES as u64));

    // FAT32
    {
        let meta = FatMeta::new_fat32(33 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            FatFormatter::new(&mut io, &meta).format(false).unwrap();
            FatInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut build_tree())
                .unwrap();
        }
        group.bench_function("FAT32/Vfs_N+1", |b| {
            b.iter(|| {
                let mut vfs = FatVfs::new(SliceRimIO::new(&disk), meta.clone());
                let names = vfs.read_dir("/data").unwrap();
                for n in &names {
                    let _ = vfs.stat(&format!("/data/{n}")).unwrap();
                }
                names.len()
            });
        });
        group.bench_function("FAT32/Vfs_single_pass", |b| {
            b.iter(|| {
                let mut vfs = FatVfs::new(SliceRimIO::new(&disk), meta.clone());
                vfs.read_dir_entries("/data").unwrap().len()
            });
        });
    }

    // ExFAT
    {
        let meta = ExFatMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            ExFatFormatter::new(&mut io, &meta).format(false).unwrap();
            ExFatInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut build_tree())
                .unwrap();
        }
        group.bench_function("ExFAT/Vfs_N+1", |b| {
            b.iter(|| {
                let mut vfs = ExFatVfs::new(SliceRimIO::new(&disk), meta.clone());
                let names = vfs.read_dir("/data").unwrap();
                for n in &names {
                    let _ = vfs.stat(&format!("/data/{n}")).unwrap();
                }
                names.len()
            });
        });
        group.bench_function("ExFAT/Vfs_single_pass", |b| {
            b.iter(|| {
                let mut vfs = ExFatVfs::new(SliceRimIO::new(&disk), meta.clone());
                vfs.read_dir_entries("/data").unwrap().len()
            });
        });
    }

    // EXT4
    {
        let meta = ExtMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            ExtFormatter::new(&mut io, &meta).format(false).unwrap();
            ExtInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut build_tree())
                .unwrap();
        }
        group.bench_function("EXT4/Vfs_N+1", |b| {
            b.iter(|| {
                let mut vfs = ExtVfs::new(SliceRimIO::new(&disk), meta.clone());
                let names = vfs.read_dir("/data").unwrap();
                for n in &names {
                    let _ = vfs.stat(&format!("/data/{n}")).unwrap();
                }
                names.len()
            });
        });
        group.bench_function("EXT4/Vfs_single_pass", |b| {
            b.iter(|| {
                let mut vfs = ExtVfs::new(SliceRimIO::new(&disk), meta.clone());
                vfs.read_dir_entries("/data").unwrap().len()
            });
        });
    }

    // NTFS
    {
        let meta = NtfsMeta::new(16 * 1024 * 1024, Some("BENCH")).unwrap();
        let mut disk = vec![0u8; meta.volume_size_bytes as usize];
        {
            let mut io = MemRimIO::new(&mut disk);
            NtfsFormatter::new(&mut io, &meta).format(false).unwrap();
            NtfsInjector::new(&mut io, &meta)
                .unwrap()
                .inject_tree(&mut build_tree())
                .unwrap();
        }
        group.bench_function("NTFS/Vfs_N+1", |b| {
            b.iter(|| {
                let mut vfs = NtfsVfs::new(SliceRimIO::new(&disk), meta.clone());
                let names = vfs.read_dir("/data").unwrap();
                for n in &names {
                    let _ = vfs.stat(&format!("/data/{n}")).unwrap();
                }
                names.len()
            });
        });
        group.bench_function("NTFS/Vfs_single_pass", |b| {
            b.iter(|| {
                let mut vfs = NtfsVfs::new(SliceRimIO::new(&disk), meta.clone());
                vfs.read_dir_entries("/data").unwrap().len()
            });
        });
    }

    group.finish();
}

fn bench_archive_rebuild_100_files(c: &mut Criterion) {
    let mut group = c.benchmark_group("archive_rebuild_100_files");
    group.throughput(Throughput::Elements(MANY_FILES as u64));

    // ZIP (Deflate: rebuild copies 100 unchanged compressed entries without recompression + adds 1 file)
    {
        let mut src = vec![0u8; 256 * 1024];
        let mut meta = ZipMeta::new(src.len() as u64, None).unwrap();
        meta.compression_method = rimfs::zip::types::METHOD_DEFLATE;
        {
            let mut io = MemRimIO::new(&mut src);
            ZipFormatter::new(&mut io, &meta).format(false).unwrap();
            let mut inj = ZipInjector::new(&mut io, &meta).unwrap();
            inj.inject_tree(&mut build_tree()).unwrap();
            inj.flush().unwrap();
        }
        let mut dst = vec![0u8; 256 * 1024];
        group.bench_function("ZIP/rebuild_to_no_recompress", |b| {
            b.iter(|| {
                let mut src_io = MemRimIO::new(&mut src);
                let mut vfs = ZipVfs::open_editable(&mut src_io).unwrap();
                let mut extra = SliceRimIO::new(b"new entry");
                vfs.write_file(
                    "/data/extra.txt",
                    &mut extra,
                    9,
                    &FileAttributes::new_file(),
                    false,
                )
                .unwrap();
                let mut dst_io = MemRimIO::new(&mut dst);
                vfs.rebuild_to(&mut dst_io).unwrap()
            });
        });
    }

    // TAR (streaming copy of 100 unchanged entries + 1 new file)
    {
        let mut src = vec![0u8; 1024 * 1024];
        let meta = TarMeta::new(src.len() as u64, None).unwrap();
        {
            let mut io = MemRimIO::new(&mut src);
            let mut inj = TarInjector::new(&mut io, &meta).unwrap();
            inj.inject_tree(&mut build_tree()).unwrap();
            inj.flush().unwrap();
        }
        let mut dst = vec![0u8; 1024 * 1024];
        group.bench_function("TAR/rebuild_to_streaming", |b| {
            b.iter(|| {
                let mut src_io = MemRimIO::new(&mut src);
                let mut vfs = TarVfs::open_editable(&mut src_io).unwrap();
                let mut extra = SliceRimIO::new(b"new entry");
                vfs.write_file(
                    "/data/extra.txt",
                    &mut extra,
                    9,
                    &FileAttributes::new_file(),
                    false,
                )
                .unwrap();
                let mut dst_io = MemRimIO::new(&mut dst);
                vfs.rebuild_to(&mut dst_io).unwrap()
            });
        });
    }

    // ISO 9660 (streaming remastering of 100 unchanged entries + 1 new file)
    {
        let mut src = vec![0u8; 2 * 1024 * 1024];
        let meta = IsoMeta {
            total_size: src.len() as u64,
            ..IsoMeta::default()
        };
        {
            let mut io = MemRimIO::new(&mut src);
            let mut inj = IsoInjector::new(&mut io, &meta).unwrap();
            inj.inject_tree(&mut build_tree()).unwrap();
            inj.flush().unwrap();
        }
        let mut dst = vec![0u8; 2 * 1024 * 1024];
        group.bench_function("ISO9660/rebuild_to_remaster", |b| {
            b.iter(|| {
                let mut src_io = MemRimIO::new(&mut src);
                let mut vfs = IsoVfs::open_editable(&mut src_io).unwrap();
                let mut extra = SliceRimIO::new(b"new entry");
                vfs.write_file(
                    "/data/extra.txt",
                    &mut extra,
                    9,
                    &FileAttributes::new_file(),
                    false,
                )
                .unwrap();
                let mut dst_io = MemRimIO::new(&mut dst);
                vfs.rebuild_to(&mut dst_io).unwrap()
            });
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_batch_write_all_engines,
    bench_list_100_entries_all_engines,
    bench_archive_rebuild_100_files
);
criterion_main!(benches);
