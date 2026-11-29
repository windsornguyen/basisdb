//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use crate::logical::LType;

/// A statement that does not parse or bind.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SqlError {
    #[error("The statement is not valid SQL: {0}")]
    Syntax(String),
    /// Valid SQL that BasisDB refuses rather than approximates.
    #[error("BasisDB does not support {construct}.")]
    Unsupported { construct: String },
    #[error("Relation {0} does not exist.")]
    UnknownTable(String),
    #[error("Column {0} does not exist.")]
    UnknownColumn(String),
    #[error("Operator {operator} does not exist for {operands}.")]
    Operator { operator: String, operands: String },
    #[error("Column {0} must appear in GROUP BY or be used in an aggregate function.")]
    Ungrouped(String),
    #[error("Aggregate functions are not allowed in {0}.")]
    AggregateNotAllowed(&'static str),
    #[error("The argument of {clause} must be boolean, not {ty}.")]
    NotBoolean { clause: &'static str, ty: LType },
}

impl SqlError {
    /// The Postgres error code a client sees.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Syntax(_) => "42601",
            Self::Unsupported { .. } => "0A000",
            Self::UnknownTable(_) => "42P01",
            Self::UnknownColumn(_) => "42703",
            Self::Operator { .. } => "42883",
            Self::Ungrouped(_) | Self::AggregateNotAllowed(_) => "42803",
            Self::NotBoolean { .. } => "42804",
        }
    }
}

pub(crate) fn unsupported(construct: impl Into<String>) -> SqlError {
    SqlError::Unsupported { construct: construct.into() }
}
