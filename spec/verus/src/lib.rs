//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Machine-checked proofs that BasisDB's core values, compare-and-branch
//! transactions, ordered tuple keys, derived indexes and dialect lowerings
//! satisfy the core and dialect specifications.

pub mod completeness;
pub mod dynamodb;
pub mod embeddings;
pub mod indexes;
pub mod keys;
pub mod mongodb;
pub mod s3;
pub mod statements;
pub mod txn;
pub mod value;
