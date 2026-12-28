// SPDX-License-Identifier: MIT

use super::*;
use crate::ExFatFormatter;
use crate::core::formatter::FsFormatter;
use crate::core::resolver::FsNode;
use crate::core::vfs::MutationState;
use rimio::{MemRimIO, SliceRimIO};

#[test]
fn exfat_vfs_mut_batch_interactive_and_single_pass_listing() {
    let meta = ExFatMeta::new(16 * 1024 * 1024, Some("EXVFS")).unwrap();
    let mut buf = vec![0u8; meta.volume_size_bytes as usize];
    {
        let mut io = MemRimIO::new(&mut buf);
        ExFatFormatter::new(&mut io, &meta).format(false).unwrap();
    }

    // Batch import_node
    let mut tree = FsNode::Container {
        children: vec![
            FsNode::new_file("readme.txt", b"hello exfat".to_vec()),
            FsNode::Dir {
                name: "docs".to_string(),
                children: vec![FsNode::new_file("spec.md", vec![0x42u8; 4096])],
                attr: FileAttributes::new_dir(),
            },
        ],
        attr: FileAttributes::new_dir(),
    };
    {
        let mut vfs = ExFatVfs::open_mut(MemRimIO::new(&mut buf)).unwrap();
        let counts = vfs.import_node(&mut tree, "/").unwrap();
        assert_eq!(counts.files, 2);
        assert_eq!(vfs.mutation_state(), MutationState::Ready);

        // Interactive create_dir & write_file
        vfs.create_dir("/extra", &FileAttributes::new_dir())
            .unwrap();
        let mut data = SliceRimIO::new(b"interactive");
        vfs.write_file(
            "/extra/note.txt",
            &mut data,
            11,
            &FileAttributes::new_file(),
            false,
        )
        .unwrap();

        // Native single-pass read_dir_entries
        let entries = vfs.read_dir_entries("/").unwrap();
        assert_eq!(entries.len(), 3);
        let readme = entries.iter().find(|e| e.name == "readme.txt").unwrap();
        assert_eq!(readme.stat.size, Some(11));
        assert_eq!(vfs.read_file("/extra/note.txt").unwrap(), b"interactive");

        // Safe overwrite/replace
        let mut replacement = SliceRimIO::new(b"updated exfat content");
        vfs.write_file(
            "/readme.txt",
            &mut replacement,
            21,
            &FileAttributes::new_file(),
            true,
        )
        .unwrap();
        assert_eq!(
            vfs.read_file("/readme.txt").unwrap(),
            b"updated exfat content"
        );

        // Case-only rename in same directory
        vfs.rename("/readme.txt", "/README.TXT").unwrap();
        let root_names = vfs.read_dir("/").unwrap();
        assert!(root_names.iter().any(|n| n == "README.TXT"));

        // Cross-directory rename (file & directory)
        vfs.rename("/extra/note.txt", "/docs/moved.txt").unwrap();
        assert_eq!(vfs.read_file("/docs/moved.txt").unwrap(), b"interactive");
        assert!(matches!(
            vfs.stat("/extra/note.txt"),
            Err(FsVfsError::NotFound)
        ));

        // Non-empty directory remove must fail with NotEmpty
        assert!(matches!(
            vfs.remove("/docs"),
            Err(FsVfsError::DirectoryNotEmpty)
        ));

        // Remove empty directory and file
        vfs.remove("/extra").unwrap();
        assert!(matches!(vfs.stat("/extra"), Err(FsVfsError::NotFound)));
        vfs.remove("/docs/moved.txt").unwrap();
        assert!(matches!(
            vfs.stat("/docs/moved.txt"),
            Err(FsVfsError::NotFound)
        ));
    }

    // Strictly read-only integrity check after all mutations (bitmap + FAT + dir checksums)
    let driver = ExFatFsDriver::new();
    let rep = driver.check(&mut SliceRimIO::new(&buf), None).unwrap();
    assert!(!rep.has_error(), "exFAT check failed: {rep:?}");
}
