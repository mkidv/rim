// SPDX-License-Identifier: MIT

use super::*;
use crate::checker::VerifyReport;
use rimio::{RimIO, RimRead, SliceRimIO};

#[test]
fn mutation_guard_transitions_and_poison() {
    let mut guard = VfsMutationGuard::new();
    assert_eq!(guard.state(), MutationState::Ready);
    assert!(!guard.is_poisoned());
    assert!(guard.ensure_not_poisoned().is_ok());

    // Commit without active batch fails
    assert!(matches!(
        guard.commit_batch(),
        Err(FsVfsError::InvalidState(_))
    ));

    // Begin batch -> reject nested -> commit
    assert!(guard.begin_batch().is_ok());
    assert_eq!(guard.state(), MutationState::BatchActive);
    assert!(matches!(
        guard.begin_batch(),
        Err(FsVfsError::InvalidState(_))
    ));
    assert!(guard.commit_batch().is_ok());
    assert_eq!(guard.state(), MutationState::Ready);

    // Clean abort returns to Ready
    assert!(guard.begin_batch().is_ok());
    assert_eq!(guard.finish_abort(true), AbortOutcome::Clean);
    assert_eq!(guard.state(), MutationState::Ready);

    // Incoherent abort poisons session permanently
    assert!(guard.begin_batch().is_ok());
    assert_eq!(guard.finish_abort(false), AbortOutcome::Poisoned);
    assert!(guard.is_poisoned());
    assert_eq!(guard.ensure_not_poisoned(), Err(FsVfsError::Poisoned));
    assert_eq!(guard.begin_batch(), Err(FsVfsError::Poisoned));
    assert_eq!(guard.commit_batch(), Err(FsVfsError::Poisoned));
    assert_eq!(guard.finish_abort(true), AbortOutcome::Poisoned);
}

struct CorruptedDriver;
impl FsDriver for CorruptedDriver {
    fn identifier(&self) -> &'static str {
        "CORRUPT"
    }
    fn probe(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        Ok(ProbeMatch::Corrupted("damaged header"))
    }
    fn open_read<'a>(
        &self,
        _io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Err(FsVfsError::Corrupted("damaged header"))
    }
    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::Unsupported("ro"))
    }
    fn check(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        Ok(VerifyReport::default())
    }
}

struct AlwaysNoMatchDriver;
impl FsDriver for AlwaysNoMatchDriver {
    fn identifier(&self) -> &'static str {
        "NOMATCH"
    }
    fn probe(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<ProbeMatch> {
        Ok(ProbeMatch::NoMatch)
    }
    fn open_read<'a>(
        &self,
        _io: Box<dyn RimRead + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        Err(FsVfsError::UnrecognizedFormat)
    }
    fn open_mut<'a>(
        &self,
        _io: Box<dyn RimIO + 'a>,
        _hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        Err(FsVfsError::UnrecognizedFormat)
    }
    fn check(&self, _io: &mut dyn RimRead, _hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        Err(FsVfsError::UnrecognizedFormat)
    }
}

#[test]
fn registry_stops_on_corrupted_and_errors_when_unrecognized() {
    let data = [0u8; 64];

    let mut reg = FsRegistry::new();
    reg.register(AlwaysNoMatchDriver);
    assert_eq!(
        reg.probe(&mut SliceRimIO::new(&data), None).err(),
        Some(FsVfsError::UnrecognizedFormat)
    );

    reg.register(CorruptedDriver);
    assert_eq!(
        reg.probe(&mut SliceRimIO::new(&data), None).err(),
        Some(FsVfsError::Corrupted("damaged header"))
    );
}

#[cfg(feature = "std")]
#[test]
fn std_vfs_rooted_read_parity_and_safety() {
    let root = std::env::temp_dir().join(format!("rim_std_vfs_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("empty.txt"), b"").unwrap();
    std::fs::write(root.join("hello.txt"), b"hello rim").unwrap();
    std::fs::write(root.join("sub").join("nested.bin"), [1u8, 2, 3, 4]).unwrap();

    let mut vfs = StdVfs::rooted(&root);

    assert_eq!(vfs.identifier(), "HOST");
    assert!(vfs.capabilities().can_read);
    assert!(!vfs.capabilities().can_write);

    // Empty file has Some(0), directory has None
    let empty_stat = vfs.stat("/empty.txt").unwrap();
    assert_eq!(empty_stat.size, Some(0));
    assert!(empty_stat.is_file());

    let dir_stat = vfs.stat("/sub").unwrap();
    assert_eq!(dir_stat.size, None);
    assert!(dir_stat.is_dir());

    // Single-pass read_dir_entries parity with read_dir
    let entries = vfs.read_dir_entries("/").unwrap();
    let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    let expected = vfs.read_dir("/").unwrap();
    assert_eq!(names, expected);

    let hello_entry = entries.iter().find(|e| e.name == "hello.txt").unwrap();
    assert_eq!(hello_entry.stat.size, Some(9));
    assert_eq!(vfs.read_file("/hello.txt").unwrap(), b"hello rim");

    // try_exists distinguishes NotFound cleanly
    assert!(vfs.try_exists("/hello.txt").unwrap());
    assert!(!vfs.try_exists("/does_not_exist").unwrap());

    // Rooted StdVfs rejects parent traversal
    assert!(matches!(
        vfs.stat("/../escape"),
        Err(FsVfsError::InvalidPath(_))
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(feature = "std")]
#[test]
fn std_vfs_mut_crud_and_readonly_guard() {
    let root = std::env::temp_dir().join(format!("rim_std_vfs_mut_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    // Read-only instance rejects mutations
    let mut ro = StdVfs::rooted(&root);
    assert_eq!(
        ro.create_dir("/dir", &FileAttributes::new_dir()),
        Err(FsVfsError::ReadOnly)
    );

    let mut rw = StdVfs::rooted_mut(&root);
    assert!(rw.capabilities().can_write);
    assert!(rw.capabilities().can_delete);
    assert!(rw.capabilities().can_rename);
    assert!(rw.capabilities().can_replace);

    rw.create_dir("/sub", &FileAttributes::new_dir()).unwrap();
    let mut payload = SliceRimIO::new(b"v1");
    rw.write_file(
        "/sub/a.txt",
        &mut payload,
        2,
        &FileAttributes::new_file(),
        false,
    )
    .unwrap();

    // No overwrite -> AlreadyExists
    let mut payload2 = SliceRimIO::new(b"v2-longer");
    assert_eq!(
        rw.write_file(
            "/sub/a.txt",
            &mut payload2,
            9,
            &FileAttributes::new_file(),
            false
        ),
        Err(FsVfsError::AlreadyExists)
    );
    // Overwrite -> replaces cleanly
    rw.write_file(
        "/sub/a.txt",
        &mut payload2,
        9,
        &FileAttributes::new_file(),
        true,
    )
    .unwrap();
    assert_eq!(rw.read_file("/sub/a.txt").unwrap(), b"v2-longer");

    // Rename & descendant protection
    rw.rename("/sub/a.txt", "/sub/b.txt").unwrap();
    assert!(!rw.try_exists("/sub/a.txt").unwrap());
    assert_eq!(rw.read_file("/sub/b.txt").unwrap(), b"v2-longer");
    assert!(matches!(
        rw.rename("/sub", "/sub/inside"),
        Err(FsVfsError::InvalidPath(_))
    ));

    // Remove non-empty dir fails, then remove file & empty dir succeeds
    assert!(rw.remove("/sub").is_err());
    rw.remove("/sub/b.txt").unwrap();
    rw.remove("/sub").unwrap();
    assert!(!rw.try_exists("/sub").unwrap());

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(feature = "std")]
#[test]
fn std_vfs_confinement_rejects_traversal_nul_and_ads() {
    use rimio::prelude::VecRimIO;

    let root = std::env::temp_dir().join(format!("rim_std_vfs_conf_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let mut vfs = StdVfs::rooted_mut(&root);
    let attr = FileAttributes::new_file();
    let mut payload = VecRimIO::new(b"evil".to_vec());

    assert!(
        vfs.write_file("../escape.txt", &mut payload, 4, &attr, false)
            .is_err()
    );
    assert!(
        vfs.write_file("null\0byte.txt", &mut payload, 4, &attr, false)
            .is_err()
    );
    assert!(
        vfs.write_file("file.txt:evil_stream", &mut payload, 4, &attr, false)
            .is_err()
    );
    assert!(
        vfs.write_file("C:drive_escape.txt", &mut payload, 4, &attr, false)
            .is_err()
    );
    assert!(vfs.write_file("", &mut payload, 4, &attr, false).is_err());

    let _ = std::fs::remove_dir_all(&root);
}
