// SPDX-License-Identifier: MIT

//! Filesystem test utilities backed by [`crate::vfs::FsVfs`].

use crate::vfs::FsVfs;
use crate::{FsError, FsResult};

/// Checks if a file exists at the given path.
pub fn check_file_exists<P: FsVfs + ?Sized>(vfs: &mut P, path: &str) -> FsResult {
    let stat = vfs.stat(path).map_err(|e| FsError::Other(e.msg()))?;
    if stat.is_file() {
        Ok(())
    } else {
        Err("Expected file at path, found dir".into())
    }
}

/// Checks if a directory exists at the given path.
pub fn check_dir_exists<P: FsVfs + ?Sized>(vfs: &mut P, path: &str) -> FsResult {
    let stat = vfs.stat(path).map_err(|e| FsError::Other(e.msg()))?;
    if stat.is_dir() {
        Ok(())
    } else {
        Err("Expected dir at path, found file".into())
    }
}

/// Checks if the content of a file at the given path matches `expected_content`.
pub fn check_file_content<P: FsVfs + ?Sized>(
    vfs: &mut P,
    path: &str,
    expected_content: &[u8],
) -> FsResult {
    let content = vfs.read_file(path).map_err(|e| FsError::Other(e.msg()))?;
    if content == expected_content {
        Ok(())
    } else {
        Err("File content mismatch".into())
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::vfs::StdVfs;

    #[test]
    fn test_check_file_and_dir_exists() {
        let mut vfs = StdVfs::new();

        // Should succeed if run in a normal project root.
        check_dir_exists(&mut vfs, "src").expect("Expected 'src' to be a directory");

        // This file must exist in rimfs-core after the flattening.
        check_file_exists(&mut vfs, "src/utils/exists_utils.rs")
            .expect("Expected exists_utils.rs to exist");
    }
}
