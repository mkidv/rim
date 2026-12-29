// SPDX-License-Identifier: MIT

//! Modular filesystem driver trait and dynamic registry (no global `FsKind` enum).

#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::{boxed::Box, vec::Vec};

#[cfg(feature = "std")]
use std::{boxed::Box, vec::Vec};

use rimio::{RimIO, RimRead};

use crate::checker::VerifyReport;
use crate::vfs::errors::{FsVfsError, FsVfsResult};
use crate::vfs::types::ProbeMatch;
use crate::vfs::{FsVfs, FsVfsMut};

/// Dynamic, self-contained filesystem driver registered in [`FsRegistry`].
///
/// Keeps read-only (`RimRead + 'a`) and read-write (`RimIO + 'a`) openings strictly
/// separated with explicit lifetimes so borrowed and read-only backends (`SliceRimIO`,
/// `MemRimIO<'a>`, `BoundedRimIO<'a>`) work without `'static` requirements.
pub trait FsDriver: Send + Sync {
    /// Static identifier for this driver (e.g. `"FAT"`, `"EXT"`, `"NTFS"`).
    fn identifier(&self) -> &'static str;

    /// Strictly read-only signature probe. Must never mutate the underlying storage.
    fn probe(&self, io: &mut dyn RimRead, hint: Option<&str>) -> FsVfsResult<ProbeMatch>;

    /// Opens a volume in read-only mode on any `RimRead + 'a` backend.
    fn open_read<'a>(
        &self,
        io: Box<dyn RimRead + 'a>,
        hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>>;

    /// Opens a volume in read-write mode on any `RimIO + 'a` backend.
    fn open_mut<'a>(
        &self,
        io: Box<dyn RimIO + 'a>,
        hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>>;

    /// Runs a read-only integrity check (no repair) and returns a [`VerifyReport`].
    fn check(&self, io: &mut dyn RimRead, hint: Option<&str>) -> FsVfsResult<VerifyReport>;
}

/// Dynamic, extensible registry of [`FsDriver`] implementations.
///
/// Drivers are probed in registration order. The first driver returning
/// [`ProbeMatch::Matched`] is selected. If a driver returns [`ProbeMatch::Corrupted`]
/// or an I/O error, probing stops immediately rather than silently falling back
/// to another driver.
#[derive(Default)]
pub struct FsRegistry {
    drivers: Vec<Box<dyn FsDriver>>,
}

impl FsRegistry {
    pub fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    /// Registers a driver at the end of the probe order.
    pub fn register<D: FsDriver + 'static>(&mut self, driver: D) -> &mut Self {
        self.drivers.push(Box::new(driver));
        self
    }

    /// Returns the registered drivers in probe order.
    pub fn drivers(&self) -> &[Box<dyn FsDriver>] {
        &self.drivers
    }

    /// Finds the matching driver for `io` without taking ownership of `io`.
    pub fn probe<'s>(
        &'s self,
        io: &mut dyn RimRead,
        hint: Option<&str>,
    ) -> FsVfsResult<&'s dyn FsDriver> {
        for driver in &self.drivers {
            match driver.probe(io, hint)? {
                ProbeMatch::Matched => return Ok(driver.as_ref()),
                ProbeMatch::Corrupted(reason) => return Err(FsVfsError::Corrupted(reason)),
                ProbeMatch::NoMatch => continue,
            }
        }
        Err(FsVfsError::UnrecognizedFormat)
    }

    /// Probes and opens `io` in read-only mode.
    ///
    /// Probing happens before transferring ownership of `io` to the matched driver.
    pub fn open_read<'a>(
        &self,
        mut io: Box<dyn RimRead + 'a>,
        hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfs + 'a>> {
        let driver = self.probe(io.as_mut(), hint)?;
        driver.open_read(io, hint)
    }

    /// Probes and opens `io` in read-write mode.
    ///
    /// Probing happens before transferring ownership of `io` to the matched driver.
    pub fn open_mut<'a>(
        &self,
        mut io: Box<dyn RimIO + 'a>,
        hint: Option<&str>,
    ) -> FsVfsResult<Box<dyn FsVfsMut + 'a>> {
        let driver = self.probe(io.as_mut(), hint)?;
        driver.open_mut(io, hint)
    }

    /// Probes and runs a read-only integrity check on `io`.
    pub fn check(&self, io: &mut dyn RimRead, hint: Option<&str>) -> FsVfsResult<VerifyReport> {
        let driver = self.probe(io, hint)?;
        driver.check(io, hint)
    }
}
