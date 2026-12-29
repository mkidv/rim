// SPDX-License-Identifier: MIT

//! FAT12, FAT16, FAT32, and RimFAT volume formatter.

pub use crate::core::formatter::*;

use rimio::prelude::*;

use crate::allocator::FatAllocator;
use crate::core::feature::{FsSystemFeature, execute_feature_pipeline};
use crate::features::{FatBootFeature, FatFsInfoFeature, FatRootDirFeature, FatTableFeature};
use crate::meta::FatMeta;

/// FatFormatter:
/// - Modular, valid formatter for FAT filesystems using `FsSystemFeature`.
/// - Prepares VBR, FSINFO, FAT initial entries, and Root Directory.
/// - Does not pre-allocate full FAT chains (injector is responsible for filling remaining data).
/// - Suitable for image generators (rimgen), bootable FS, and validated FAT structures.
pub struct FatFormatter<'a, IO: RimIO + ?Sized> {
    io: &'a mut IO,
    meta: &'a FatMeta,
}

impl<'a, IO: RimIO + ?Sized> FsFormatter for FatFormatter<'a, IO> {
    fn format(&mut self, full_format: bool) -> FsFormatterResult {
        if full_format {
            zero_cluster_heap(self.io, self.meta)?;
        }

        let mut boot = FatBootFeature::new();
        let mut fsinfo = FatFsInfoFeature::new();
        let mut table = FatTableFeature::new();
        let mut root = FatRootDirFeature::new();

        let mut features: [&mut dyn FsSystemFeature<FatMeta, FatAllocator<'a>, IO>; 4] =
            [&mut boot, &mut fsinfo, &mut table, &mut root];

        let mut allocator = FatAllocator::new(self.meta);
        execute_feature_pipeline(&mut features, self.meta, &mut allocator, self.io)?;

        self.io.flush()?;
        Ok(())
    }
}

impl<'a, IO: RimIO + ?Sized> FatFormatter<'a, IO> {
    pub fn new(io: &'a mut IO, meta: &'a FatMeta) -> Self {
        Self { io, meta }
    }
}

#[cfg(test)]
#[path = "tests/formatter.rs"]
mod tests;
