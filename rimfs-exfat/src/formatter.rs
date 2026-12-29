// SPDX-License-Identifier: MIT

//! exFAT volume formatter and boot sector generator.

pub use crate::core::formatter::*;

use rimio::prelude::*;

use crate::allocator::ExFatAllocator;
use crate::core::feature::{FsSystemFeature, execute_feature_pipeline};
use crate::features::{
    ExFatBitmapFeature, ExFatBootFeature, ExFatFatFeature, ExFatRootDirFeature, ExFatUpcaseFeature,
};
use crate::meta::ExFatMeta;

/// ExFatFormatter:
/// - Modular, valid formatter for ExFAT using `FsSystemFeature`.
/// - Prepares VBR, FAT region, Allocation Bitmap, Root Dir.
/// - No pre-allocation of FAT chains â†’ injector does that.
pub struct ExFatFormatter<'a, IO: RimIO + ?Sized> {
    io: &'a mut IO,
    meta: &'a ExFatMeta,
}

impl<'a, IO: RimIO + ?Sized> FsFormatter for ExFatFormatter<'a, IO> {
    fn format(&mut self, full_format: bool) -> FsFormatterResult {
        if full_format {
            zero_cluster_heap(self.io, self.meta)?;
        }

        let mut boot = ExFatBootFeature::new();
        let mut fat = ExFatFatFeature::new();
        let mut bitmap = ExFatBitmapFeature::new();
        let mut upcase = ExFatUpcaseFeature::new();
        let mut root = ExFatRootDirFeature::new();

        let mut features: [&mut dyn FsSystemFeature<ExFatMeta, ExFatAllocator<'a>, IO>; 5] =
            [&mut boot, &mut fat, &mut bitmap, &mut upcase, &mut root];

        let mut allocator = ExFatAllocator::new(self.meta);
        execute_feature_pipeline(&mut features, self.meta, &mut allocator, self.io)?;

        self.io.flush()?;
        Ok(())
    }
}

impl<'a, IO: RimIO + ?Sized> ExFatFormatter<'a, IO> {
    pub fn new(io: &'a mut IO, meta: &'a ExFatMeta) -> Self {
        Self { io, meta }
    }
}

#[cfg(test)]
#[path = "tests/formatter.rs"]
mod tests;
