//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What a table is: a typed row contract stored in the KV store, or a
//! schemaless document table fed by ingest.

use serde::{Deserialize, Serialize};

use crate::logical::LType;

/// A table whose rows live in the KV store, keyed by their primary key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableDesc {
    pub name: String,
    pub columns: Vec<ColumnDesc>,
    /// The index of the primary key column.
    pub primary_key: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDesc {
    pub name: String,
    pub ty: LType,
    pub not_null: bool,
}

/// How the binder sees a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableSchema {
    /// One `data` column holding each ingested JSON document.
    Documents,
    Rows(TableDesc),
}

const DOCUMENT_COLUMNS: &[(&str, LType)] = &[("data", LType::Json)];

impl TableSchema {
    /// Each column's name and type, in table order.
    pub fn columns(&self) -> Vec<(String, LType)> {
        match self {
            Self::Documents => {
                DOCUMENT_COLUMNS.iter().map(|(name, ty)| ((*name).to_owned(), *ty)).collect()
            }
            Self::Rows(desc) => desc.columns.iter().map(|c| (c.name.clone(), c.ty)).collect(),
        }
    }
}
