//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Encrypted object storage with bounded range reads.

mod read;
mod store;

pub use store::EncryptedStore;
mod upload;

pub use upload::EncryptedUpload;

pub use read::EncryptedObject;

fn error(source: basisdb_crypto::Error) -> object_store::Error {
    object_store::Error::Generic { store: "encrypted", source: Box::new(source) }
}
