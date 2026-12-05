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
#[derive(Debug, Serialize)]
pub struct CatalogTable {
    name: String,
    kind: TableKind,
    columns: Vec<CatalogColumn>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum TableKind {
    Rows,
    Documents,
}

#[derive(Debug, Serialize)]
struct CatalogColumn {
    name: String,
    data_type: String,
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
