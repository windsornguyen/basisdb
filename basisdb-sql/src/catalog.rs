//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What a table is: a typed row contract stored in the KV store, or a
//! schemaless document table fed by ingest.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::kv::Kv;
use crate::logical::LType;
use crate::serve::{Catalog, ServeError};
use crate::write::Plan;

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

/// A queryable table and its SQL columns.
#[derive(Debug, Deserialize, Serialize)]
pub struct CatalogTable {
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<CatalogColumn>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TableKind {
    Rows,
    Documents,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CatalogColumn {
    pub name: String,
    pub data_type: String,
}

impl TableKind {
    /// The name used in the HTTP catalog.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rows => "rows",
            Self::Documents => "documents",
        }
    }
}

/// Rows returned by a table read, as ordered Postgres text cells.
#[derive(Debug, Deserialize, Serialize)]
pub struct TableRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// Number of rows returned by a read without an explicit limit.
pub const DEFAULT_ROW_LIMIT: u32 = 20;
/// Largest number of rows the HTTP table read can return.
pub const MAX_ROW_LIMIT: u32 = 200;

/// Row and document table names fit in a single URL segment.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    first
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The tables SELECT can resolve. As in SELECT, a document table shadows a
/// row table of the same name.
pub async fn list<D: Catalog + Kv>(db: &D) -> Result<Vec<CatalogTable>, ServeError> {
    let (documents, pin) =
        tokio::try_join!(async { db.tables().await.map_err(ServeError::from) }, async {
            Ok::<_, ServeError>(db.snapshot().await?)
        },)?;
    let mut schemas: BTreeMap<_, _> = Plan::new(&pin)
        .describe_all()?
        .into_iter()
        .map(|desc| (desc.name.clone(), TableSchema::Rows(desc)))
        .collect();
    schemas.extend(documents.into_iter().map(|name| (name, TableSchema::Documents)));
    Ok(schemas
        .into_iter()
        .map(|(name, schema)| CatalogTable {
            name,
            kind: match &schema {
                TableSchema::Rows(_) => TableKind::Rows,
                TableSchema::Documents => TableKind::Documents,
            },
            columns: schema
                .columns()
                .into_iter()
                .map(|(name, ty)| CatalogColumn { name, data_type: ty.to_string() })
                .collect(),
        })
        .collect())
}
