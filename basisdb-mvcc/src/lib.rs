#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![deny(clippy::unwrap_used, clippy::expect_used)]

//! Versioned values for BasisDB.
//!
//! The crate is deterministic: it does no I/O and reads no clock. The caller
//! chooses every version, which on one Raft range is the index of the
//! applying log entry. One applier writes a `Store` while any number of
//! threads read it.

pub mod export;
pub mod json_update;
pub mod mutation;
pub mod pin;
pub mod store;
mod sweep;
pub mod txn;
pub mod value;

pub use export::{Exported, ImportError};
pub use mutation::{MAX_VALUE_BYTES, Mutation};
pub use pin::{Pin, SharedPin};
pub use store::{
    Event, Events, KeyValue, MAX_RESULT_BYTES, Page, Record, Store, Version, VersionError,
};
pub use txn::{
    Compare, CompareResult, Conflict, KeyRange, KeyRef, Op, Response, Target, Txn, TxnOutcome,
};
pub use value::{JsonError, OrderedF64, PathError, PathSeg, Value};
