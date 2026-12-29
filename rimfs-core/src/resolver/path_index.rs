// SPDX-License-Identifier: MIT

//! Generic in-memory path index for filesystem archive and image resolvers.
//!
//! Uses ordered maps for path lookup and immediate directory children.
//! Automatically tracks parent-to-children relations upon insertion without
//! splitting paths into temporary vectors. Owned listings clone names; borrowed listings do not.

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec::Vec,
};

#[cfg(feature = "std")]
use std::collections::{BTreeMap, BTreeSet};

use crate::utils::path_utils::normalize_fs_path;

/// An indexed tree mapping path strings to entries of type `E`, with cached child listings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathIndex<E> {
    entries: BTreeMap<String, E>,
    children: BTreeMap<String, BTreeSet<String>>,
}

impl<E> Default for PathIndex<E> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            children: BTreeMap::new(),
        }
    }
}

impl<E> PathIndex<E> {
    /// Creates a new empty `PathIndex`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts an entry associated with `path`.
    ///
    /// The path is normalized, and all ancestor directories are automatically
    /// recorded in the child index.
    pub fn insert(&mut self, path: &str, entry: E) {
        self.insert_with_kind(path, entry, path.ends_with('/'));
    }

    /// Insert an entry with an explicit directory kind, including empty directories.
    pub fn insert_with_kind(&mut self, path: &str, entry: E, is_dir: bool) {
        let norm_str = normalize_fs_path(path);
        let norm_path = norm_str.to_string();
        if is_dir {
            self.children.entry(norm_path.clone()).or_default();
        } else if self.children.get(norm_str).is_some_and(BTreeSet::is_empty) {
            self.children.remove(norm_str);
        }

        self.entries.insert(norm_path.clone(), entry);

        let mut parent = String::new();
        for component in norm_str.split('/').filter(|c| !c.is_empty()) {
            self.children
                .entry(parent.clone())
                .or_default()
                .insert(component.to_string());
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
        }
    }

    /// Looks up a reference to an entry by its path.
    #[inline]
    pub fn get(&self, path: &str) -> Option<&E> {
        let norm_cow = normalize_fs_path(path);
        let norm_str = norm_cow.trim_end_matches('/');
        self.entries.get(norm_str)
    }

    /// Looks up a mutable reference to an entry by its path.
    #[inline]
    pub fn get_mut(&mut self, path: &str) -> Option<&mut E> {
        let norm_cow = normalize_fs_path(path);
        let norm_str = norm_cow.trim_end_matches('/');
        self.entries.get_mut(norm_str)
    }

    /// Checks whether a path exists in the index (as an entry or as an intermediate directory).
    #[inline]
    pub fn contains_path(&self, path: &str) -> bool {
        let norm_cow = normalize_fs_path(path);
        let norm_str = norm_cow.trim_end_matches('/');
        norm_str.is_empty()
            || self.entries.contains_key(norm_str)
            || self.children.contains_key(norm_str)
    }

    /// Returns a list of immediate child names for the given directory path.
    #[inline]
    pub fn children(&self, path: &str) -> Option<Vec<String>> {
        self.children_iter(path)
            .map(|names| names.map(str::to_string).collect())
    }

    /// Borrow immediate child names without allocating a vector or cloning strings.
    pub fn children_iter(&self, path: &str) -> Option<impl Iterator<Item = &str>> {
        let path = normalize_fs_path(path);
        self.is_dir(path).then(|| {
            self.children
                .get(path)
                .into_iter()
                .flat_map(|names| names.iter().map(String::as_str))
        })
    }

    /// Checks whether the given path is a directory (root, explicit directory entry, or implicit parent).
    #[inline]
    pub fn is_dir(&self, path: &str) -> bool {
        let norm_cow = normalize_fs_path(path);
        let norm_str = norm_cow.trim_end_matches('/');
        norm_str.is_empty() || self.children.contains_key(norm_str)
    }

    /// Number of entries stored in the index.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the index has no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears all entries and directory relationships.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.children.clear();
    }

    /// Iterates over all `(&path, &entry)` pairs in alphabetical order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &E)> {
        self.entries.iter()
    }

    /// Removes a file, symlink, or empty directory at `path`.
    ///
    /// Returns `None` if `path` does not exist, or `Err(())` if `path` is root or a non-empty directory.
    /// On success, returns `Ok(Some(entry))` if an explicit entry was stored, or `Ok(None)` if `path`
    /// existed only as an implicit empty directory.
    pub fn remove_entry(&mut self, path: &str) -> Result<Option<E>, &'static str> {
        let norm_cow = normalize_fs_path(path);
        let norm = norm_cow.trim_end_matches('/');
        if norm.is_empty() {
            return Err("cannot remove root directory");
        }
        if !self.contains_path(norm) {
            return Err("not found");
        }
        if let Some(kids) = self.children.get(norm)
            && !kids.is_empty()
        {
            return Err("directory not empty");
        }
        self.children.remove(norm);
        let removed = self.entries.remove(norm);
        let (parent, name) = match norm.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", norm),
        };
        if let Some(parent_kids) = self.children.get_mut(parent) {
            parent_kids.remove(name);
        }
        Ok(removed)
    }

    /// Renames or moves an entry (or an entire directory subtree) from `from` to `to`.
    ///
    /// Rejects root moves, missing sources, moving a directory into its own descendant,
    /// or colliding with an existing destination path.
    pub fn rename_subtree(&mut self, from: &str, to: &str) -> Result<(), &'static str> {
        let from_cow = normalize_fs_path(from);
        let from_norm = from_cow.trim_end_matches('/');
        let to_cow = normalize_fs_path(to);
        let to_norm = to_cow.trim_end_matches('/');

        if from_norm.is_empty() || to_norm.is_empty() {
            return Err("cannot rename root directory");
        }
        if from_norm == to_norm {
            return Ok(());
        }
        if !self.contains_path(from_norm) {
            return Err("not found");
        }
        if self.contains_path(to_norm) {
            return Err("destination already exists");
        }
        let prefix = alloc::format!("{from_norm}/");
        if to_norm.starts_with(&prefix) {
            return Err("cannot move directory into its own descendant");
        }

        // Verify destination parent exists (or is root) and is a directory
        let (dst_parent, dst_name) = match to_norm.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", to_norm),
        };
        if !dst_parent.is_empty() && !self.is_dir(dst_parent) {
            return Err("destination parent is not a directory");
        }

        // Collect all entry keys in the moved subtree.
        // Scan the exact source key separately from the contiguous `from_norm/` prefix range
        // because sibling keys like `foo-bar` sort between `foo` and `foo/file` (`'-' < '/'`).
        let mut moved_keys: Vec<String> = Vec::new();
        if self.entries.contains_key(from_norm) {
            moved_keys.push(from_norm.to_string());
        }
        moved_keys.extend(
            self.entries
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .map(|(k, _)| k.clone()),
        );

        // Collect all directory child-map keys in the moved subtree
        let mut moved_dir_keys: Vec<String> = Vec::new();
        if self.children.contains_key(from_norm) {
            moved_dir_keys.push(from_norm.to_string());
        }
        moved_dir_keys.extend(
            self.children
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .map(|(k, _)| k.clone()),
        );

        // Detach from old parent
        let (src_parent, src_name) = match from_norm.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", from_norm),
        };
        if let Some(parent_kids) = self.children.get_mut(src_parent) {
            parent_kids.remove(src_name);
        }

        // Re-insert entries under new prefix
        for old_key in moved_keys {
            if let Some(val) = self.entries.remove(&old_key) {
                let new_key = if old_key == from_norm {
                    to_norm.to_string()
                } else {
                    alloc::format!("{to_norm}{}", &old_key[from_norm.len()..])
                };
                self.entries.insert(new_key, val);
            }
        }

        // Re-insert directory child sets under new prefix
        for old_dir in moved_dir_keys {
            if let Some(kids) = self.children.remove(&old_dir) {
                let new_dir = if old_dir == from_norm {
                    to_norm.to_string()
                } else {
                    alloc::format!("{to_norm}{}", &old_dir[from_norm.len()..])
                };
                self.children.insert(new_dir, kids);
            }
        }

        // Attach to destination parent
        self.children
            .entry(dst_parent.to_string())
            .or_default()
            .insert(dst_name.to_string());

        Ok(())
    }

    /// Returns a reference to the internal entries map.
    #[inline]
    pub fn entries(&self) -> &BTreeMap<String, E> {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn explicit_empty_directories_and_borrowed_children() {
        let mut index = PathIndex::new();
        assert_eq!(index.children_iter("/").unwrap().count(), 0);
        index.insert_with_kind("empty", 1, true);
        assert!(index.is_dir("empty"));
        assert_eq!(index.children_iter("empty").unwrap().count(), 0);
        index.insert_with_kind("empty", 2, false);
        assert!(!index.is_dir("empty"));
        index.insert("another/", 3);
        assert!(index.is_dir("another"));
        assert_eq!(
            index.children_iter("").unwrap().collect::<Vec<_>>(),
            ["another", "empty"]
        );
        index.clear();
        assert!(!index.contains_path("empty"));
    }

    #[test]
    fn test_path_index_basic() {
        let mut index: PathIndex<u32> = PathIndex::new();
        index.insert("a/b/c.txt", 42);
        index.insert("/a/b/d.txt/", 100);
        index.insert("root.txt", 1);

        assert_eq!(index.len(), 3);
        assert_eq!(index.get("a/b/c.txt"), Some(&42));
        assert_eq!(index.get("/a/b/c.txt"), Some(&42));
        assert_eq!(index.get("a/b/d.txt"), Some(&100));
        assert_eq!(index.get("root.txt"), Some(&1));
        assert_eq!(index.get("missing.txt"), None);

        assert!(index.contains_path(""));
        assert!(index.contains_path("/"));
        assert!(index.contains_path("a"));
        assert!(index.contains_path("a/b"));
        assert!(index.contains_path("a/b/c.txt"));
        assert!(!index.contains_path("a/c"));

        let root_children = index.children("").unwrap();
        assert_eq!(root_children, vec!["a".to_string(), "root.txt".to_string()]);

        let a_children = index.children("a").unwrap();
        assert_eq!(a_children, vec!["b".to_string()]);

        let ab_children = index.children("a/b").unwrap();
        assert_eq!(ab_children, vec!["c.txt".to_string(), "d.txt".to_string()]);
    }

    #[test]
    fn test_path_index_remove_and_rename_subtree() {
        let mut index: PathIndex<u32> = PathIndex::new();
        index.insert_with_kind("dir", 1, true);
        index.insert_with_kind("dir/sub", 2, true);
        index.insert_with_kind("dir/sub/file.txt", 3, false);

        // Non-empty directory removal fails
        assert_eq!(index.remove_entry("dir"), Err("directory not empty"));
        assert_eq!(index.remove_entry("/"), Err("cannot remove root directory"));

        // Moving into own descendant fails
        assert!(index.rename_subtree("dir", "dir/sub/inside").is_err());

        // Rename entire subtree
        index.rename_subtree("dir", "moved").unwrap();
        assert!(!index.contains_path("dir"));
        assert!(index.is_dir("moved"));
        assert!(index.is_dir("moved/sub"));
        assert_eq!(index.get("moved/sub/file.txt"), Some(&3));
        assert_eq!(index.children("").unwrap(), vec!["moved".to_string()]);

        // Remove leaf then empty dirs
        assert_eq!(index.remove_entry("moved/sub/file.txt"), Ok(Some(3)));
        assert_eq!(index.remove_entry("moved/sub"), Ok(Some(2)));
        assert_eq!(index.remove_entry("moved"), Ok(Some(1)));
        assert!(index.is_empty());
    }

    #[test]
    fn test_path_index_rename_subtree_with_hyphen_sibling() {
        let mut index: PathIndex<u32> = PathIndex::new();
        index.insert_with_kind("foo", 1, true);
        index.insert_with_kind("foo-bar", 2, false);
        index.insert_with_kind("foo/file", 3, false);
        index.insert_with_kind("foo/nested", 4, true);
        index.insert_with_kind("foo/nested/item", 5, false);

        index.rename_subtree("foo", "renamed").unwrap();

        assert!(!index.contains_path("foo"));
        assert!(!index.contains_path("foo/file"));
        assert!(!index.contains_path("foo/nested/item"));
        assert_eq!(index.get("foo-bar"), Some(&2));
        assert_eq!(index.get("renamed"), Some(&1));
        assert_eq!(index.get("renamed/file"), Some(&3));
        assert_eq!(index.get("renamed/nested"), Some(&4));
        assert_eq!(index.get("renamed/nested/item"), Some(&5));
        assert_eq!(
            index.children("renamed").unwrap(),
            vec!["file".to_string(), "nested".to_string()]
        );
        assert_eq!(
            index.children("renamed/nested").unwrap(),
            vec!["item".to_string()]
        );
    }
}
