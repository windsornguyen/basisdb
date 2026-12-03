//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Machine-checked proofs that BasisDB's core values, ordered tuple keys and
//! dialect type embeddings satisfy specification 07.

pub mod completeness;
pub mod dynamodb;
pub mod embeddings;
pub mod indexes;
pub mod keys;
pub mod s3;
pub mod txn;
pub mod value;
