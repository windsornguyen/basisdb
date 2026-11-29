#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

//! Versioned document values for BasisDB.
//!
//! The crate is pure and deterministic: it does no I/O and reads no clock.

pub mod value;

pub use value::{JsonError, OrderedF64, PathError, PathSeg, Value};
