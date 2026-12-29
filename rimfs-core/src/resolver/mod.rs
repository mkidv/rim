// SPDX-License-Identifier: MIT

//! Filesystem node, attribute, walker, and path-index building blocks.

pub mod attr;
pub mod node;
pub mod walker;

#[cfg(any(feature = "alloc", feature = "std"))]
pub mod path_index;
#[cfg(any(feature = "alloc", feature = "std"))]
pub use path_index::PathIndex;

pub use attr::NodeKind;
pub use node::*;

pub use crate::errors::{FsResolverError, FsResolverResult};
