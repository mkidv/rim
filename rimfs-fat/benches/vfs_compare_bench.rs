// SPDX-License-Identifier: MIT

//! Head-to-head Criterion benchmark comparing `FatVfs` (read + batch write)
//! against legacy `FatResolver` and `FatInjector`.

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use rimfs_core::resolver::{FileAttributes, FsNode, FsTreeResolver};
use rimfs_core::vfs::{FsVfs, FsVfsMut};
use rimfs_fat::{
    FatFormatter, FatInjector, FatMeta, FatResolver, FatVfs, FsFormatter, FsTreeInjector,
};
use rimio::{MemRimIO, SliceRimIO};

const SIZE_BYTES: u64 = 64 * 1024 * 1024;
const LARGE_FILE_SIZE: usize = 10 * 1024 * 1024;
const MANY_FILES: usize = 200;
const SMALL_FILE_SIZE: usize = 1024;

fn format_fresh_fat32(meta: &FatMeta) -> Vec<u8> {
    let mut disk = vec![0u8; SIZE_BYTES as usize];
    let mut io = MemRimIO::new(&mut disk);
    FatFormatter::new(&mut io, meta).format(false).unwrap();
    disk
}

fn bench_write_10mb(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_vs_injector_write_10mb");
    group.throughput(Throughput::Bytes(LARGE_FILE_SIZE as u64));

    let meta = FatMeta::new_fat32(SIZE_BYTES, Some("BENCH")).unwrap();
    let template = format_fresh_fat32(&meta);
    let payload = vec![0xAAu8; LARGE_FILE_SIZE];

    group.bench_function("FatInjector/inject_tree", |b| {
        b.iter_batched(
            || {
                let disk = template.clone();
                let root = FsNode::Container {
                    children: vec![FsNode::new_file("large.bin", payload.clone())],
                    attr: FileAttributes::new_dir(),
                };
                (disk, root)
            },
            |(mut disk, mut root)| {
                let mut io = MemRimIO::new(&mut disk);
                let mut injector = FatInjector::new(&mut io, &meta).unwrap();
                injector.inject_tree(&mut root).unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("FatVfs/import_node_batch", |b| {
        b.iter_batched(
            || {
                let disk = template.clone();
                let root = FsNode::Container {
                    children: vec![FsNode::new_file("large.bin", payload.clone())],
                    attr: FileAttributes::new_dir(),
                };
                (disk, root)
            },
            |(mut disk, mut root)| {
                let mut vfs = FatVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                vfs.import_node(&mut root, "/").unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

fn build_many_files_tree(payload: &[u8]) -> FsNode<'static> {
    let mut children = Vec::with_capacity(MANY_FILES);
    for i in 0..MANY_FILES {
        children.push(FsNode::new_file(
            format!("file_{i:03}.dat"),
            payload.to_vec(),
        ));
    }
    FsNode::Container {
        children: vec![FsNode::Dir {
            name: "many".to_string(),
            children,
            attr: FileAttributes::new_dir(),
        }],
        attr: FileAttributes::new_dir(),
    }
}

fn bench_write_200_small_files(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_vs_injector_200_small_files");
    group.throughput(Throughput::Elements(MANY_FILES as u64));

    let meta = FatMeta::new_fat32(SIZE_BYTES, Some("BENCH")).unwrap();
    let template = format_fresh_fat32(&meta);
    let payload = vec![0x55u8; SMALL_FILE_SIZE];

    group.bench_function("FatInjector/inject_tree", |b| {
        b.iter_batched(
            || (template.clone(), build_many_files_tree(&payload)),
            |(mut disk, mut root)| {
                let mut io = MemRimIO::new(&mut disk);
                let mut injector = FatInjector::new(&mut io, &meta).unwrap();
                injector.inject_tree(&mut root).unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("FatVfs/import_node_batch", |b| {
        b.iter_batched(
            || (template.clone(), build_many_files_tree(&payload)),
            |(mut disk, mut root)| {
                let mut vfs = FatVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                vfs.import_node(&mut root, "/").unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

fn build_deep_tree(payload: &[u8]) -> FsNode<'static> {
    fn level(depth: usize, payload: &[u8]) -> FsNode<'static> {
        let mut children = Vec::new();
        for i in 0..10 {
            children.push(FsNode::new_file(
                format!("f_{depth}_{i}.txt"),
                payload.to_vec(),
            ));
        }
        if depth > 0 {
            children.push(level(depth - 1, payload));
        }
        FsNode::Dir {
            name: format!("dir_{depth}"),
            children,
            attr: FileAttributes::new_dir(),
        }
    }
    FsNode::Container {
        children: vec![level(5, payload)],
        attr: FileAttributes::new_dir(),
    }
}

fn bench_write_deep_tree(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_vs_injector_deep_tree_60_files");
    group.throughput(Throughput::Elements(60));

    let meta = FatMeta::new_fat32(SIZE_BYTES, Some("BENCH")).unwrap();
    let template = format_fresh_fat32(&meta);
    let payload = vec![0x33u8; SMALL_FILE_SIZE];

    group.bench_function("FatInjector/inject_tree", |b| {
        b.iter_batched(
            || (template.clone(), build_deep_tree(&payload)),
            |(mut disk, mut root)| {
                let mut io = MemRimIO::new(&mut disk);
                let mut injector = FatInjector::new(&mut io, &meta).unwrap();
                injector.inject_tree(&mut root).unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("FatVfs/import_node_batch", |b| {
        b.iter_batched(
            || (template.clone(), build_deep_tree(&payload)),
            |(mut disk, mut root)| {
                let mut vfs = FatVfs::new_mut(MemRimIO::new(&mut disk), meta.clone());
                vfs.import_node(&mut root, "/").unwrap();
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

fn bench_list_200_entries_with_stat(c: &mut Criterion) {
    let mut group = c.benchmark_group("vfs_vs_resolver_list_200_entries");
    group.throughput(Throughput::Elements(MANY_FILES as u64));

    let meta = FatMeta::new_fat32(SIZE_BYTES, Some("BENCH")).unwrap();
    let mut disk = format_fresh_fat32(&meta);
    let payload = vec![0x77u8; SMALL_FILE_SIZE];
    let mut root = build_many_files_tree(&payload);
    {
        let mut io = MemRimIO::new(&mut disk);
        FatInjector::new(&mut io, &meta)
            .unwrap()
            .inject_tree(&mut root)
            .unwrap();
    }

    group.bench_function("FatResolver/read_dir_plus_N_stats", |b| {
        b.iter(|| {
            let mut io = SliceRimIO::new(&disk);
            let mut resolver = FatResolver::new(&mut io, &meta);
            let names = resolver.read_dir("/many").unwrap();
            let mut count = 0usize;
            for name in &names {
                let _attr = resolver.read_attributes(&format!("/many/{name}")).unwrap();
                count += 1;
            }
            count
        });
    });

    group.bench_function("FatVfs/read_dir_entries_single_pass", |b| {
        b.iter(|| {
            let mut vfs = FatVfs::new(SliceRimIO::new(&disk), meta.clone());
            let entries = vfs.read_dir_entries("/many").unwrap();
            entries.len()
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_write_10mb,
    bench_write_200_small_files,
    bench_write_deep_tree,
    bench_list_200_entries_with_stat,
);
criterion_main!(benches);
