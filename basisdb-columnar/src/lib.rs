//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Columnar storage and execution for schemaless JSON.
//!
//! Documents arrive with no declared schema. A [`plan::Plan`] reads them by
//! path, and [`reference::execute`] defines what every plan means.
//! [`segment::Segment`] shreds documents into typed Arrow columns, and
//! [`store`] keeps them in segment files with bit-packed integers and zstd strings.

#[cfg(test)]
mod codec_bench;
#[cfg(test)]
mod decode_bench;
mod document;
pub mod exec;
mod ipc;
pub mod jsonbench;
mod output;
mod packing;
pub mod plan;
pub mod reference;
mod scalar;
pub mod segment;
pub mod store;
