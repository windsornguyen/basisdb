#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

#![deny(clippy::unwrap_used, clippy::expect_used)]

//! Versioned document values for BasisDB.
//!
//! The crate is pure and deterministic: it does no I/O and reads no clock.
//! The caller chooses every version, which on one Raft range is the index of
//! the committing log entry.

pub mod store;
pub mod value;

pub use store::{Condition, Conflict, Mutation, Store, Version};
pub use value::{JsonError, OrderedF64, PathError, PathSeg, Value};
