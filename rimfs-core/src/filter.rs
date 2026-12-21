// SPDX-License-Identifier: MIT

//! Generic filesystem entry filter (`FsFilter`) for resolvers, walkers, and archiving pipelines.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::resolver::attr::FileAttributes;

/// Generic, `no_std + alloc` filter for filesystem paths, timestamps, and sizes.
///
/// Usable with `FsTreeResolver`, archive transfer pipelines, and format-specific filters
/// (such as `PstFilter` in `rimfs-pst`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsFilter {
    /// Only include entries with timestamp `>= after_unix` (seconds UTC).
    pub after_unix: Option<i64>,
    /// Only include entries with timestamp `<= before_unix` (seconds UTC).
    pub before_unix: Option<i64>,
    /// If non-empty, only include paths matching one of these prefixes (case-insensitive).
    pub include_paths: Vec<String>,
    /// Exclude paths matching any of these prefixes (case-insensitive).
    pub exclude_paths: Vec<String>,
    /// Minimum entry size in bytes (inclusive).
    pub min_size: Option<u64>,
    /// Maximum entry size in bytes (inclusive).
    pub max_size: Option<u64>,
}

impl FsFilter {
    /// Creates an empty filter matching all paths, timestamps, and sizes.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Only include entries with timestamp `>= unix_secs` (Unix seconds UTC).
    #[inline]
    pub fn after_unix(mut self, unix_secs: i64) -> Self {
        self.after_unix = Some(unix_secs);
        self
    }

    /// Only include entries with timestamp `<= unix_secs` (Unix seconds UTC).
    #[inline]
    pub fn before_unix(mut self, unix_secs: i64) -> Self {
        self.before_unix = Some(unix_secs);
        self
    }

    /// Only include entries at or after `dt`.
    #[inline]
    pub fn after(mut self, dt: time::OffsetDateTime) -> Self {
        self.after_unix = Some(dt.unix_timestamp());
        self
    }

    /// Only include entries at or before `dt`.
    #[inline]
    pub fn before(mut self, dt: time::OffsetDateTime) -> Self {
        self.before_unix = Some(dt.unix_timestamp());
        self
    }

    /// Only include entries on or after `year-month-day 00:00:00 UTC`.
    pub fn after_date(mut self, year: i32, month: u8, day: u8) -> Self {
        if let Ok(m) = time::Month::try_from(month)
            && let Ok(d) = time::Date::from_calendar_date(year, m, day)
        {
            self.after_unix = Some(d.midnight().assume_utc().unix_timestamp());
        }
        self
    }

    /// Only include entries on or before `year-month-day 23:59:59 UTC` (inclusive).
    pub fn before_date(mut self, year: i32, month: u8, day: u8) -> Self {
        if let Ok(m) = time::Month::try_from(month)
            && let Ok(d) = time::Date::from_calendar_date(year, m, day)
            && let Ok(t) = time::Time::from_hms(23, 59, 59)
        {
            self.before_unix = Some(d.with_time(t).assume_utc().unix_timestamp());
        }
        self
    }

    /// Only include entries within the inclusive calendar date range `start..=end`.
    pub fn date_range(self, start: (i32, u8, u8), end: (i32, u8, u8)) -> Self {
        self.after_date(start.0, start.1, start.2)
            .before_date(end.0, end.1, end.2)
    }

    /// Only include entries from the given calendar year (`YYYY-01-01` ..= `YYYY-12-31` UTC).
    pub fn year(self, year: i32) -> Self {
        self.date_range((year, 1, 1), (year, 12, 31))
    }

    /// Restrict matching to a path or directory subtree; may be called multiple times.
    pub fn include_path(mut self, path: impl Into<String>) -> Self {
        self.include_paths.push(path.into());
        self
    }

    /// Restrict matching to multiple paths or directory subtrees.
    pub fn include_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.include_paths.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Exclude a path or directory subtree; may be called multiple times.
    pub fn exclude_path(mut self, path: impl Into<String>) -> Self {
        self.exclude_paths.push(path.into());
        self
    }

    /// Exclude multiple paths or directory subtrees.
    pub fn exclude_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude_paths.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Set minimum entry size in bytes (inclusive).
    #[inline]
    pub fn min_size(mut self, bytes: u64) -> Self {
        self.min_size = Some(bytes);
        self
    }

    /// Set maximum entry size in bytes (inclusive).
    #[inline]
    pub fn max_size(mut self, bytes: u64) -> Self {
        self.max_size = Some(bytes);
        self
    }

    /// Returns `true` if `path` passes the include/exclude rules.
    pub fn matches_path(&self, path: &str) -> bool {
        let lower = path.trim_matches(['/', '\\']).to_ascii_lowercase();
        for ex in &self.exclude_paths {
            let ex_l = ex.trim_matches(['/', '\\']).to_ascii_lowercase();
            if lower == ex_l || lower.starts_with(&format!("{ex_l}/")) {
                return false;
            }
        }
        if self.include_paths.is_empty() {
            return true;
        }
        self.include_paths.iter().any(|inc| {
            let inc_l = inc.trim_matches(['/', '\\']).to_ascii_lowercase();
            lower == inc_l || lower.starts_with(&format!("{inc_l}/"))
        })
    }

    /// Returns `true` if `unix_secs` passes the `after_unix` / `before_unix` date bounds.
    pub fn matches_timestamp(&self, unix_secs: Option<i64>) -> bool {
        if self.after_unix.is_none() && self.before_unix.is_none() {
            return true;
        }
        let Some(ts) = unix_secs else {
            return false;
        };
        if let Some(after) = self.after_unix
            && ts < after
        {
            return false;
        }
        if let Some(before) = self.before_unix
            && ts > before
        {
            return false;
        }
        true
    }

    /// Returns `true` if `size` passes the `min_size` / `max_size` bounds.
    pub fn matches_size(&self, size: u64) -> bool {
        if let Some(min) = self.min_size
            && size < min
        {
            return false;
        }
        if let Some(max) = self.max_size
            && size > max
        {
            return false;
        }
        true
    }

    /// Checks a resolved entry `(path, attr, optional size)` against all active filter rules.
    pub fn matches_attributes(&self, path: &str, attr: &FileAttributes, size: Option<u64>) -> bool {
        if !self.matches_path(path) {
            return false;
        }
        let ts = attr.modified.or(attr.created).map(|dt| dt.unix_timestamp());
        if !self.matches_timestamp(ts) {
            return false;
        }
        if let Some(sz) = size
            && !self.matches_size(sz)
        {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fs_filter_year_and_paths() {
        let f = FsFilter::new()
            .year(2024)
            .include_path("Inbox")
            .exclude_path("Inbox/Spam")
            .max_size(1024);

        assert!(f.matches_path("Inbox"));
        assert!(f.matches_path("/Inbox/2024"));
        assert!(!f.matches_path("Inbox/Spam/msg.eml"));
        assert!(!f.matches_path("Sent Items"));

        // 2024-06-15 UTC
        assert!(f.matches_timestamp(Some(1_718_409_600)));
        // 2023-06-15 UTC
        assert!(!f.matches_timestamp(Some(1_686_787_200)));
        assert!(f.matches_size(512));
        assert!(!f.matches_size(2048));
    }
}
