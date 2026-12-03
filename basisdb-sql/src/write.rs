//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Lowers each SQL statement to reads at one snapshot and, for a write, one
//! KV transaction.
//!
//! One rule makes every statement serializable: each read is validated at
//! commit. A read by key compares that key's version as seen, absent
//! included. A read of the whole table compares that nothing in it is newer
//! than the snapshot, which catches every change and every new row. A delete
//! hides from that range compare, so each written key also compares its own
//! version.
//!
//! A row a statement reads but leaves alone still counts. A concurrent write
//! can turn it into a row the filter keeps, so skipping the check lets two
//! updates each miss the other's change. A filter that pins the primary key
//! reads only those keys, so such statements conflict only on the keys they
//! name.
//!
//! A failed compare means another statement got there first, and the client
//! retries. Nothing here retries or waits.

use std::collections::BTreeSet;
use std::ops::Bound;

use basisdb_mvcc::{Compare, CompareResult, KeyRange, KeyValue, Op, Target, Txn, Value};

use crate::catalog::TableDesc;
use crate::kv::{Snapshot, keys};
use crate::logical::{CmpOp, LExpr, Literal};
use crate::rows::{RowError, eval, keeps, to_value};

/// The most rows one statement changes: each takes a compare and an op, and
/// a transaction holds at most 1,024 of each.
pub const MAX_STATEMENT_ROWS: usize = 1000;

/// Rows read from the store per page.
const ROW_PAGE: usize = 1000;

/// A statement's reads and writes, and the compares its reads imply.
pub(crate) struct Plan<'a> {
    /// The snapshot every read of the statement sees.
    pin: &'a dyn Snapshot,
    /// One version compare per key read or written.
    compares: Vec<Compare>,
    /// The keys `compares` already covers, so a key read then written
    /// compares once.
    compared: BTreeSet<Vec<u8>>,
    /// The writes, applied together when every compare holds.
    ops: Vec<Op>,
}

impl<'a> Plan<'a> {
    pub(crate) fn new(pin: &'a dyn Snapshot) -> Self {
        Self { pin, compares: Vec::new(), compared: BTreeSet::new(), ops: Vec::new() }
    }

    /// The key as the snapshot holds it. The commit requires it unchanged.
    pub(crate) async fn get(&mut self, key: Vec<u8>) -> Result<Option<KeyValue>, RowError> {
        let found = self.pin.get(&key).await?;
        self.compare(key, found.as_ref());
        Ok(found)
    }

    /// Every live key in `range`. The commit requires none changed or new.
    async fn scan(&mut self, range: KeyRange) -> Result<Vec<KeyValue>, RowError> {
        let newer = Target::Mod(self.pin.version() + 1);
        self.compares.push(Compare {
            keys: range.clone(),
            target: newer,
            result: CompareResult::Less,
        });

        let mut start = range.0.clone();
        let mut out = Vec::new();
        loop {
            let page = self.pin.scan(&(start.clone(), range.1.clone()), ROW_PAGE).await?;
            if let Some(last) = page.kvs.last() {
                start = Bound::Excluded(last.key.clone());
            }
            out.extend(page.kvs);
            if !page.more {
                return Ok(out);
            }
        }
    }

    /// Writes `value` at `key`, which the statement read as `seen`.
    pub(crate) fn put(&mut self, key: Vec<u8>, value: Value, seen: Option<&KeyValue>) {
        self.compare(key.clone(), seen);
        self.ops.push(Op::Put { key, value });
    }

    /// Deletes `seen.key`, which the statement read as `seen`.
    pub(crate) fn delete(&mut self, seen: &KeyValue) {
        self.compare(seen.key.clone(), Some(seen));
        self.ops.push(Op::DeleteRange { keys: keys::single(seen.key.clone()) });
    }

    /// Deletes every key in `range`.
    pub(crate) fn delete_range(&mut self, range: KeyRange) {
        self.ops.push(Op::DeleteRange { keys: range });
    }

    /// The transaction, or `None` when the statement writes nothing.
    pub(crate) fn into_txn(self) -> Option<Txn> {
        (!self.ops.is_empty()).then(|| Txn {
            compares: self.compares,
            success: self.ops,
            failure: Vec::new(),
        })
    }

    fn compare(&mut self, key: Vec<u8>, seen: Option<&KeyValue>) {
        if self.compared.insert(key.clone()) {
            let target = Target::Mod(seen.map_or(0, |kv| kv.mod_revision));
            self.compares.push(Compare {
                keys: keys::single(key),
                target,
                result: CompareResult::Equal,
            });
        }
    }

    /// The table `name`, or `None` when it does not exist.
    pub(crate) async fn describe(&mut self, name: &str) -> Result<Option<TableDesc>, RowError> {
        self.get(keys::descriptor(name))
            .await?
            .map(|kv| keys::decode_descriptor(&kv.record.value))
            .transpose()
    }

    /// The table `name`, which must exist.
    pub(crate) async fn require_table(&mut self, name: &str) -> Result<TableDesc, RowError> {
        self.describe(name).await?.ok_or_else(|| RowError::UndefinedTable(name.to_owned()))
    }

    /// The rows that can pass `filter`: those at the primary keys it pins,
    /// or else the whole table. The caller still applies the filter.
    pub(crate) async fn read(
        &mut self,
        desc: &TableDesc,
        filter: Option<&LExpr>,
    ) -> Result<Vec<(KeyValue, Vec<Value>)>, RowError> {
        let found = match filter.map(|pred| pin_keys(desc, pred)).transpose()?.flatten() {
            Some(keys) => {
                if keys.len() > MAX_STATEMENT_ROWS {
                    return Err(RowError::TooManyRows {
                        rows: keys.len(),
                        limit: MAX_STATEMENT_ROWS,
                    });
                }
                let mut found = Vec::new();
                for key in keys {
                    if let Some(kv) = self.get(key).await? {
                        found.push(kv);
                    }
                }
                found
            }
            None => self.scan(keys::rows(&desc.name)).await?,
        };

        let mut rows = Vec::with_capacity(found.len());
        for kv in found {
            let row = keys::decode_row(desc, &kv.record.value)?;
            rows.push((kv, row));
        }
        Ok(rows)
    }

    /// The rows `filter` keeps, at most [`MAX_STATEMENT_ROWS`] of them.
    async fn select_matching(
        &mut self,
        desc: &TableDesc,
        filter: Option<&LExpr>,
    ) -> Result<Vec<(KeyValue, Vec<Value>)>, RowError> {
        let mut kept = Vec::new();
        for (kv, row) in self.read(desc, filter).await? {
            if filter.map_or(Ok(true), |pred| keeps(pred, &row))? {
                kept.push((kv, row));
            }
        }

        if kept.len() > MAX_STATEMENT_ROWS {
            return Err(RowError::TooManyRows { rows: kept.len(), limit: MAX_STATEMENT_ROWS });
        }
        Ok(kept)
    }
}

pub(crate) async fn create(
    plan: &mut Plan<'_>,
    desc: &TableDesc,
    documents: &BTreeSet<String>,
) -> Result<(), RowError> {
    if documents.contains(&desc.name) || plan.describe(&desc.name).await?.is_some() {
        return Err(RowError::DuplicateTable(desc.name.clone()));
    }
    plan.put(keys::descriptor(&desc.name), keys::encode_descriptor(desc)?, None);
    Ok(())
}

pub(crate) async fn drop(plan: &mut Plan<'_>, name: &str) -> Result<(), RowError> {
    let seen = plan
        .get(keys::descriptor(name))
        .await?
        .ok_or_else(|| RowError::UndefinedTable(name.to_owned()))?;
    plan.delete_range(keys::rows(name));
    plan.delete(&seen);
    Ok(())
}

pub(crate) async fn insert(
    plan: &mut Plan<'_>,
    table: &str,
    rows: &[Vec<LExpr>],
) -> Result<u64, RowError> {
    let desc = plan.require_table(table).await?;
    if rows.len() > MAX_STATEMENT_ROWS {
        return Err(RowError::TooManyRows { rows: rows.len(), limit: MAX_STATEMENT_ROWS });
    }

    // A key taken at the snapshot or earlier in this statement refuses the whole statement.
    let mut inserted = BTreeSet::new();
    for exprs in rows {
        let row = exprs.iter().map(|e| eval(e, &[])).collect::<Result<Vec<_>, _>>()?;
        refuse_null(&desc, &row)?;

        let pk = &row[desc.primary_key];
        let key = keys::row(&desc.name, pk)?;
        if plan.get(key.clone()).await?.is_some() || !inserted.insert(key.clone()) {
            return Err(RowError::Unique { table: desc.name.clone(), key: render(pk) });
        }
        plan.put(key, keys::encode_row(&desc, &row), None);
    }
    Ok(rows.len() as u64)
}

pub(crate) async fn update(
    plan: &mut Plan<'_>,
    table: &str,
    sets: &[(usize, LExpr)],
    filter: Option<&LExpr>,
) -> Result<u64, RowError> {
    let desc = plan.require_table(table).await?;
    let matched = plan.select_matching(&desc, filter).await?;
    for (seen, old) in &matched {
        let mut new = old.clone();
        for (index, expr) in sets {
            new[*index] = eval(expr, old)?;
        }
        refuse_null(&desc, &new)?;
        plan.put(seen.key.clone(), keys::encode_row(&desc, &new), Some(seen));
    }
    Ok(matched.len() as u64)
}

pub(crate) async fn delete(
    plan: &mut Plan<'_>,
    table: &str,
    filter: Option<&LExpr>,
) -> Result<u64, RowError> {
    let desc = plan.require_table(table).await?;
    let matched = plan.select_matching(&desc, filter).await?;
    for (seen, _) in &matched {
        plan.delete(seen);
    }
    Ok(matched.len() as u64)
}

/// The primary keys `pred` allows, when it allows only finitely many. The
/// filter still runs on every row read, so the keys only need to cover the
/// rows it keeps.
fn pin_keys(desc: &TableDesc, pred: &LExpr) -> Result<Option<BTreeSet<Vec<u8>>>, RowError> {
    let is_pk = |e: &LExpr| matches!(e, LExpr::Column { index, .. } if *index == desc.primary_key);
    // A NULL literal matches no key.
    let row_key = |lit: &Literal| match to_value(lit) {
        Value::Null => Ok(None),
        value => keys::row(&desc.name, &value).map(Some),
    };

    Ok(match pred {
        LExpr::Cmp { op: CmpOp::Eq, left, right } => match (&**left, &**right) {
            (pk, LExpr::Lit(lit)) | (LExpr::Lit(lit), pk) if is_pk(pk) => {
                Some(row_key(lit)?.into_iter().collect())
            }
            _ => None,
        },
        LExpr::In(e, list) if is_pk(e) => {
            let mut keys = BTreeSet::new();
            for lit in list {
                keys.extend(row_key(lit)?);
            }
            Some(keys)
        }
        // A conjunction keeps no more than its most selective pinned item.
        LExpr::And(items) => {
            let mut best: Option<BTreeSet<Vec<u8>>> = None;
            for item in items {
                if let Some(keys) = pin_keys(desc, item)?
                    && best.as_ref().is_none_or(|b| keys.len() < b.len())
                {
                    best = Some(keys);
                }
            }
            best
        }
        // A disjunction is pinned only when every branch is.
        LExpr::Or(items) => {
            let mut all = BTreeSet::new();
            for item in items {
                match pin_keys(desc, item)? {
                    Some(keys) => all.extend(keys),
                    None => return Ok(None),
                }
            }
            Some(all)
        }
        _ => None,
    })
}

/// Refuses a row that holds NULL in a NOT NULL column.
fn refuse_null(desc: &TableDesc, row: &[Value]) -> Result<(), RowError> {
    let null = desc.columns.iter().zip(row).find(|(c, v)| c.not_null && **v == Value::Null);
    match null {
        Some((column, _)) => {
            Err(RowError::NotNull { table: desc.name.clone(), column: column.name.clone() })
        }
        None => Ok(()),
    }
}

/// A key value as SQL writes it, for error messages.
fn render(value: &Value) -> String {
    match value {
        Value::Int(n) => n.to_string(),
        Value::Str(s) => format!("'{s}'"),
        other => format!("{other:?}"),
    }
}
