// SPDX-License-Identifier: MIT

//! Shared VFS path normalization, splitting, and hierarchy helpers (`no_std + alloc`).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    string::{String, ToString},
    vec::Vec,
};

#[cfg(feature = "std")]
use std::{
    string::{String, ToString},
    vec::Vec,
};

use super::{FsVfsError, FsVfsResult};

/// Normalize a VFS path into canonical slash-separated form (`/` or `/a/b/c`).
///
/// Rejects empty paths and any `..` parent traversal segment.
pub fn normalize_vfs_path(path: &str) -> FsVfsResult<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(FsVfsError::InvalidPath("Empty path"));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(FsVfsError::InvalidPath(
                    "Parent traversal '..' is not permitted",
                ));
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        let mut out = String::new();
        for p in parts {
            out.push('/');
            out.push_str(p);
        }
        Ok(out)
    }
}

/// Split a non-root VFS path into `(parent_dir, entry_name)`.
///
/// Rejects root `/`, empty paths, and invalid entry names (`.`, `..`).
pub fn split_parent_and_name(path: &str) -> FsVfsResult<(String, String)> {
    let norm = normalize_vfs_path(path)?;
    if norm == "/" {
        return Err(FsVfsError::InvalidPath(
            "Operation cannot target root directory",
        ));
    }
    let idx = norm.rfind('/').unwrap_or(0);
    let parent = if idx == 0 {
        "/".to_string()
    } else {
        norm[..idx].to_string()
    };
    let name = norm[idx + 1..].to_string();
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsVfsError::InvalidPath("Invalid entry name"));
    }
    Ok((parent, name))
}

/// Returns `true` if `ancestor` is equal to `descendant` or is a parent/ancestor directory of it.
///
/// Both arguments should be normalized paths (`/` or `/a/b`).
pub fn is_ancestor_or_same_dir(ancestor: &str, descendant: &str, case_sensitive: bool) -> bool {
    if ancestor == "/" {
        return true;
    }
    let eq = |a: &str, b: &str| {
        if case_sensitive {
            a == b
        } else {
            a.eq_ignore_ascii_case(b)
        }
    };
    if eq(ancestor, descendant) {
        return true;
    }
    descendant.len() > ancestor.len()
        && descendant.as_bytes()[ancestor.len()] == b'/'
        && eq(&descendant[..ancestor.len()], ancestor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_split_paths() {
        assert_eq!(normalize_vfs_path("/").unwrap(), "/");
        assert_eq!(normalize_vfs_path("///a//./b\\c/").unwrap(), "/a/b/c");
        assert!(matches!(
            normalize_vfs_path(""),
            Err(FsVfsError::InvalidPath(_))
        ));
        assert!(matches!(
            normalize_vfs_path("/a/../b"),
            Err(FsVfsError::InvalidPath(_))
        ));

        assert_eq!(
            split_parent_and_name("/foo.txt").unwrap(),
            ("/".to_string(), "foo.txt".to_string())
        );
        assert_eq!(
            split_parent_and_name("/a/b/c.txt").unwrap(),
            ("/a/b".to_string(), "c.txt".to_string())
        );
        assert!(matches!(
            split_parent_and_name("/"),
            Err(FsVfsError::InvalidPath(_))
        ));
    }

    #[test]
    fn ancestor_checks_respect_case_sensitivity() {
        assert!(is_ancestor_or_same_dir("/", "/a/b", true));
        assert!(is_ancestor_or_same_dir("/a", "/a", true));
        assert!(is_ancestor_or_same_dir("/a", "/a/b", true));
        assert!(!is_ancestor_or_same_dir("/a", "/ab", true));
        assert!(!is_ancestor_or_same_dir("/a", "/A/b", true));
        assert!(is_ancestor_or_same_dir("/a", "/A/b", false));
    }
}
