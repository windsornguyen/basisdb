//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Formal semantics and lowering refinement proofs for DynamoDB core item
//! operations (`GetItem`, `PutItem`, `UpdateItem`, `DeleteItem` and
//! `TransactWriteItems`) from specification 21.

use crate::completeness::{lemma_empty_branch_valid, lemma_pinned_mod_version_preserves_record};
use crate::embeddings::{ddb_wf, embed_ddb_spec07, DdbValue};
use crate::indexes::{
    catalog_key, description_key, lemma_concat_canonical, lemma_dataset_key_disjointness, row_key,
};
use crate::keys::{
    bytes_prefix, decimal_is_canonical, key_decimal_to_decimal, key_value_canonical,
    tuple_canonical, KeyDecimalSpec, KeyValueSpec,
};
use crate::txn::{
    apply_ops, apply_put_event, apply_single_op, check_atomic_targets, check_unique_branch_writes,
    empty_store, eval_compares, eval_single_compare, eval_txn, key_in_range,
    lemma_visible_record_wf, op_point_write_key, read_key_at_snapshot, store_last_ts, store_wf,
    visible_record, visible_value, Compare, CompareTarget, ComparesEval, Op, RawKey, Store,
    StoreEvent, Timestamp, Txn, TxnExecResult,
};
use crate::value::{
    bytes_lt, decimal_to_rational, lemma_bytes_lt_asymmetric, lemma_bytes_lt_irreflexive,
    lemma_bytes_lt_transitive, lemma_bytes_lt_trichotomy, map_keys_sorted, rat_cmp, CmpOrder,
    CompareOp, Value,
};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. DynamoDB Item Domain, Key Schema and Lossless Core Value Embedding
// ============================================================================

/// Sorted attribute map representing a DynamoDB item.
pub type DdbItem = Seq<(Seq<u8>, DdbValue)>;

/// Allowed scalar types for a DynamoDB partition or sort key (`spec/21` Types table).
pub enum DdbKeyType {
    S,
    N,
    B,
}

/// Ten DynamoDB attribute type tags tested by `attribute_type(path, type)`.
pub enum DdbTypeTag {
    S,
    N,
    B,
    Bool,
    Null,
    L,
    M,
    SS,
    NS,
    BS,
}

/// Table descriptor bound through the shared tenant catalog and dataset description.
pub struct DdbTable {
    pub tenant: i64,
    pub database: Seq<u8>,
    pub schema: Seq<u8>,
    pub table_name: Seq<u8>,
    pub dataset_id: i64,
    pub pk_attr: Seq<u8>,
    pub pk_type: DdbKeyType,
    pub sk_attr: Option<(Seq<u8>, DdbKeyType)>,
}

/// `ReturnValues` mode for single-item writes.
pub enum DdbReturnValues {
    None,
    AllOld,
    AllNew,
}

/// `ReturnValuesOnConditionCheckFailure` mode for conditional writes.
pub enum DdbReturnOnCondFailure {
    None,
    AllOld,
}

/// Per-action cancellation code inside `TransactionCanceledException`.
pub enum DdbCancelCode {
    None,
    ConditionalCheckFailed { old_item: Option<DdbItem> },
}

/// Typed DynamoDB error model (`spec/21` Operations error table).
pub enum DdbError {
    ValidationException,
    ResourceNotFoundException,
    ConditionalCheckFailed { old_item: Option<DdbItem> },
    TransactionCanceled { reasons: Seq<DdbCancelCode> },
    TransactionConflictException,
    InternalServerErrorCompacted,
}

/// Extract the `Ok` payload of a `Result` in spec/proof context without requiring `E: Debug`.
spec fn unwrap_ok<T, E>(r: Result<T, E>) -> T {
    match r {
        Ok(v) => v,
        Err(_) => arbitrary(),
    }
}

/// Lookup an attribute by name in a sorted `DdbItem`.
pub open spec fn ddb_item_lookup(item: DdbItem, attr: Seq<u8>) -> Option<DdbValue>
    decreases item.len(),
{
    if item.len() == 0 {
        None
    } else if item[0].0 == attr {
        Some(item[0].1)
    } else {
        ddb_item_lookup(item.subrange(1, item.len() as int), attr)
    }
}

/// Insert or replace `attr -> val` in a strictly sorted `DdbItem`.
pub open spec fn ddb_item_put(item: DdbItem, attr: Seq<u8>, val: DdbValue) -> DdbItem
    decreases item.len(),
{
    if item.len() == 0 {
        seq![(attr, val)]
    } else if item[0].0 == attr {
        seq![(attr, val)] + item.subrange(1, item.len() as int)
    } else if bytes_lt(attr, item[0].0) {
        seq![(attr, val)] + item
    } else {
        seq![item[0]] + ddb_item_put(item.subrange(1, item.len() as int), attr, val)
    }
}

/// Remove `attr` from a `DdbItem` if present.
pub open spec fn ddb_item_remove(item: DdbItem, attr: Seq<u8>) -> DdbItem
    decreases item.len(),
{
    if item.len() == 0 {
        Seq::empty()
    } else if item[0].0 == attr {
        item.subrange(1, item.len() as int)
    } else {
        seq![item[0]] + ddb_item_remove(item.subrange(1, item.len() as int), attr)
    }
}

/// Whether `v` uses only the seven non-set DynamoDB variants (`S`, `N`, `B`, `BOOL`, `NULL`, `L`, `M`).
pub open spec fn ddb_non_set_wf(v: DdbValue) -> bool
    decreases v,
{
    match v {
        DdbValue::N(d) => decimal_is_canonical(d),
        DdbValue::L(xs) => forall|i: int| #![auto] 0 <= i < xs.len() ==> ddb_non_set_wf(xs[i]),
        DdbValue::M(entries) => map_keys_sorted(
            Seq::new(entries.len(), |i: int| (entries[i].0, Value::Null)),
        ) && forall|i: int| #![auto] 0 <= i < entries.len() ==> ddb_non_set_wf(entries[i].1),
        DdbValue::SS(_) | DdbValue::NS(_) | DdbValue::BS(_) => false,
        _ => true,
    }
}

/// Well-formedness of a non-set DynamoDB item stored in 9-variant core `Value`.
pub open spec fn ddb_item_non_set_wf(item: DdbItem) -> bool {
    map_keys_sorted(Seq::new(item.len(), |i: int| (item[i].0, Value::Null)))
        && forall|i: int| 0 <= i < item.len() ==> #[trigger] ddb_non_set_wf(item[i].1)
}

/// Embed a DynamoDB item as a core `Value::Map` using specification 07's embedding.
pub open spec fn embed_ddb_item(item: DdbItem) -> Value {
    Value::Map(Seq::new(item.len(), |i: int| (item[i].0, embed_ddb_spec07(item[i].1))))
}

/// Specification 07's embedding is strictly injective on all non-set DynamoDB values.
pub proof fn lemma_ddb_non_set_embed_injective(a: DdbValue, b: DdbValue)
    requires
        ddb_non_set_wf(a),
        ddb_non_set_wf(b),
        embed_ddb_spec07(a) == embed_ddb_spec07(b),
    ensures
        a == b,
    decreases a, b,
{
    match (a, b) {
        (DdbValue::N(da), DdbValue::N(db)) => {
            if da != db {
                crate::keys::lemma_canonical_decimal_unique_rational(da, db);
            }
        }
        (DdbValue::L(xs), DdbValue::L(ys)) => {
            let lx = match embed_ddb_spec07(DdbValue::L(xs)) {
                Value::List(l) => l,
                _ => Seq::empty(),
            };
            let ly = match embed_ddb_spec07(DdbValue::L(ys)) {
                Value::List(l) => l,
                _ => Seq::empty(),
            };
            assert(lx == ly);
            assert(xs.len() == lx.len() && ys.len() == ly.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(lx[i] == embed_ddb_spec07(xs[i]));
                assert(ly[i] == embed_ddb_spec07(ys[i]));
                assert(ddb_non_set_wf(xs[i]) && ddb_non_set_wf(ys[i]));
                lemma_ddb_non_set_embed_injective(xs[i], ys[i]);
            }
            assert(xs =~= ys);
        }
        (DdbValue::M(xs), DdbValue::M(ys)) => {
            let mx = match embed_ddb_spec07(DdbValue::M(xs)) {
                Value::Map(m) => m,
                _ => Seq::empty(),
            };
            let my = match embed_ddb_spec07(DdbValue::M(ys)) {
                Value::Map(m) => m,
                _ => Seq::empty(),
            };
            assert(mx == my);
            assert(xs.len() == mx.len() && ys.len() == my.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(mx[i] == (xs[i].0, embed_ddb_spec07(xs[i].1)));
                assert(my[i] == (ys[i].0, embed_ddb_spec07(ys[i].1)));
                assert(ddb_non_set_wf(xs[i].1) && ddb_non_set_wf(ys[i].1));
                lemma_ddb_non_set_embed_injective(xs[i].1, ys[i].1);
            }
            assert(xs =~= ys);
        }
        _ => {}
    }
}

/// Item embedding `embed_ddb_item` is injective on well-formed non-set items.
pub proof fn lemma_embed_ddb_item_injective(a: DdbItem, b: DdbItem)
    requires
        ddb_item_non_set_wf(a),
        ddb_item_non_set_wf(b),
        embed_ddb_item(a) == embed_ddb_item(b),
    ensures
        a == b,
{
    let ma = match embed_ddb_item(a) { Value::Map(m) => m, _ => Seq::empty() };
    let mb = match embed_ddb_item(b) { Value::Map(m) => m, _ => Seq::empty() };
    assert(ma == mb);
    assert(a.len() == ma.len() && b.len() == mb.len());
    assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
        assert(ma[i] == (a[i].0, embed_ddb_spec07(a[i].1)));
        assert(mb[i] == (b[i].0, embed_ddb_spec07(b[i].1)));
        assert(ddb_non_set_wf(a[i].1));
        assert(ddb_non_set_wf(b[i].1));
        lemma_ddb_non_set_embed_injective(a[i].1, b[i].1);
    }
    assert(a =~= b);
}

/// Validate a single DynamoDB key attribute value against its declared `DdbKeyType` (`spec/21` forbids empty `S`/`B` keys).
pub open spec fn validate_ddb_key_attr(
    val: Option<DdbValue>,
    expected_type: DdbKeyType,
) -> Result<KeyValueSpec, DdbError> {
    match (val, expected_type) {
        (Some(DdbValue::S(s)), DdbKeyType::S) => {
            if s.len() >= 1 {
                Ok(KeyValueSpec::Str(s))
            } else {
                Err(DdbError::ValidationException)
            }
        }
        (Some(DdbValue::N(d)), DdbKeyType::N) => {
            if decimal_is_canonical(d) {
                Ok(KeyValueSpec::Decimal(d))
            } else {
                Err(DdbError::ValidationException)
            }
        }
        (Some(DdbValue::B(b)), DdbKeyType::B) => {
            if b.len() >= 1 {
                Ok(KeyValueSpec::Bytes(b))
            } else {
                Err(DdbError::ValidationException)
            }
        }
        _ => Err(DdbError::ValidationException),
    }
}

/// Extract and validate the canonical primary-key tuple of an item or key map against `table`.
pub open spec fn extract_ddb_key_tuple(
    item: DdbItem,
    table: DdbTable,
) -> Result<Seq<KeyValueSpec>, DdbError> {
    match validate_ddb_key_attr(ddb_item_lookup(item, table.pk_attr), table.pk_type) {
        Err(e) => Err(e),
        Ok(pk_kv) => match table.sk_attr {
            None => Ok(seq![pk_kv]),
            Some((sk_name, sk_type)) => {
                match validate_ddb_key_attr(ddb_item_lookup(item, sk_name), sk_type) {
                    Err(e) => Err(e),
                    Ok(sk_kv) => Ok(seq![pk_kv, sk_kv]),
                }
            }
        },
    }
}

/// Validate an exact DynamoDB `Key` map (sorted unique keys, no non-key attributes and valid key types).
pub open spec fn validate_ddb_key_map(
    key_attrs: DdbItem,
    table: DdbTable,
) -> Result<Seq<KeyValueSpec>, DdbError> {
    let expected_len: nat = if table.sk_attr.is_some() { 2 } else { 1 };
    if !map_keys_sorted(Seq::new(key_attrs.len(), |i: int| (key_attrs[i].0, Value::Null)))
        || key_attrs.len() != expected_len
    {
        Err(DdbError::ValidationException)
    } else {
        extract_ddb_key_tuple(key_attrs, table)
    }
}

/// Every validated DynamoDB key tuple is canonical (`tuple_canonical`).
pub proof fn lemma_validated_ddb_key_canonical(item: DdbItem, table: DdbTable)
    ensures
        match extract_ddb_key_tuple(item, table) {
            Ok(kt) => tuple_canonical(kt) && (kt.len() == 1 || kt.len() == 2),
            Err(_) => true,
        },
{
    if let Ok(kt) = extract_ddb_key_tuple(item, table) {
        assert forall|i: int| 0 <= i < kt.len() implies #[trigger] key_value_canonical(kt[i]) by {}
    }
}

// ============================================================================
// 2. DynamoDB ConditionExpression and UpdateExpression Semantics
// ============================================================================

/// Relational operator inside a DynamoDB `ConditionExpression`.
pub enum DdbCmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// DynamoDB `ConditionExpression` AST (`spec/21` Plans section).
pub enum DdbCondExpr {
    Compare { attr: Seq<u8>, op: DdbCmpOp, target: DdbValue },
    Between { attr: Seq<u8>, low: DdbValue, high: DdbValue },
    In { attr: Seq<u8>, candidates: Seq<DdbValue> },
    AttributeExists { attr: Seq<u8> },
    AttributeNotExists { attr: Seq<u8> },
    AttributeType { attr: Seq<u8>, tag: DdbTypeTag },
    BeginsWith { attr: Seq<u8>, prefix: Seq<u8> },
    Contains { attr: Seq<u8>, operand: DdbValue },
    Size { attr: Seq<u8>, op: DdbCmpOp, expected_size: nat },
    And(Box<DdbCondExpr>, Box<DdbCondExpr>),
    Or(Box<DdbCondExpr>, Box<DdbCondExpr>),
    Not(Box<DdbCondExpr>),
}

/// Type tag of a `DdbValue`.
pub open spec fn ddb_type_tag(v: DdbValue) -> DdbTypeTag {
    match v {
        DdbValue::S(_) => DdbTypeTag::S,
        DdbValue::N(_) => DdbTypeTag::N,
        DdbValue::B(_) => DdbTypeTag::B,
        DdbValue::Bool(_) => DdbTypeTag::Bool,
        DdbValue::Null => DdbTypeTag::Null,
        DdbValue::L(_) => DdbTypeTag::L,
        DdbValue::M(_) => DdbTypeTag::M,
        DdbValue::SS(_) => DdbTypeTag::SS,
        DdbValue::NS(_) => DdbTypeTag::NS,
        DdbValue::BS(_) => DdbTypeTag::BS,
    }
}

/// DynamoDB `size(attr)` function across strings, binary, lists, maps and sets.
pub open spec fn ddb_value_size(v: DdbValue) -> Option<nat> {
    match v {
        DdbValue::S(s) => Some(s.len()),
        DdbValue::B(b) => Some(b.len()),
        DdbValue::L(xs) => Some(xs.len()),
        DdbValue::M(m) => Some(m.len()),
        DdbValue::SS(xs) => Some(xs.len()),
        DdbValue::NS(xs) => Some(xs.len()),
        DdbValue::BS(xs) => Some(xs.len()),
        _ => None,
    }
}

/// Whether `sub` is a contiguous byte subsequence of `haystack` (for `contains` on `S`).
pub open spec fn bytes_contains_subseq(haystack: Seq<u8>, sub: Seq<u8>) -> bool {
    exists|pos: int|
        0 <= pos && pos + sub.len() <= haystack.len()
            && #[trigger] haystack.subrange(pos, pos + sub.len() as int) == sub
}

/// Strict per-type relational comparison in DynamoDB (`spec/21` line 164).
pub open spec fn eval_ddb_value_cmp(a: DdbValue, op: DdbCmpOp, b: DdbValue) -> bool {
    match op {
        DdbCmpOp::Eq => a == b,
        DdbCmpOp::Ne => a != b,
        DdbCmpOp::Lt => match (a, b) {
            (DdbValue::S(x), DdbValue::S(y)) => bytes_lt(x, y),
            (DdbValue::B(x), DdbValue::B(y)) => bytes_lt(x, y),
            (DdbValue::N(x), DdbValue::N(y)) => {
                rat_cmp(
                    decimal_to_rational(key_decimal_to_decimal(x)),
                    decimal_to_rational(key_decimal_to_decimal(y)),
                ) == CmpOrder::Less
            }
            _ => false,
        },
        DdbCmpOp::Le => match (a, b) {
            (DdbValue::S(x), DdbValue::S(y)) => x == y || bytes_lt(x, y),
            (DdbValue::B(x), DdbValue::B(y)) => x == y || bytes_lt(x, y),
            (DdbValue::N(x), DdbValue::N(y)) => {
                let c = rat_cmp(
                    decimal_to_rational(key_decimal_to_decimal(x)),
                    decimal_to_rational(key_decimal_to_decimal(y)),
                );
                c == CmpOrder::Less || c == CmpOrder::Equal
            }
            _ => false,
        },
        DdbCmpOp::Gt => match (a, b) {
            (DdbValue::S(x), DdbValue::S(y)) => bytes_lt(y, x),
            (DdbValue::B(x), DdbValue::B(y)) => bytes_lt(y, x),
            (DdbValue::N(x), DdbValue::N(y)) => {
                rat_cmp(
                    decimal_to_rational(key_decimal_to_decimal(x)),
                    decimal_to_rational(key_decimal_to_decimal(y)),
                ) == CmpOrder::Greater
            }
            _ => false,
        },
        DdbCmpOp::Ge => match (a, b) {
            (DdbValue::S(x), DdbValue::S(y)) => x == y || bytes_lt(y, x),
            (DdbValue::B(x), DdbValue::B(y)) => x == y || bytes_lt(y, x),
            (DdbValue::N(x), DdbValue::N(y)) => {
                let c = rat_cmp(
                    decimal_to_rational(key_decimal_to_decimal(x)),
                    decimal_to_rational(key_decimal_to_decimal(y)),
                );
                c == CmpOrder::Greater || c == CmpOrder::Equal
            }
            _ => false,
        },
    }
}

/// Evaluate a `DdbCondExpr` against an optional existing `DdbItem` (`None` when the key is absent).
pub open spec fn eval_ddb_cond(cond: DdbCondExpr, current: Option<DdbItem>) -> bool
    decreases cond,
{
    let item = match current {
        Some(it) => it,
        None => Seq::empty(),
    };
    match cond {
        DdbCondExpr::Compare { attr, op, target } => match ddb_item_lookup(item, attr) {
            Some(v) => eval_ddb_value_cmp(v, op, target),
            None => op == DdbCmpOp::Ne,
        },
        DdbCondExpr::Between { attr, low, high } => match ddb_item_lookup(item, attr) {
            Some(v) => {
                eval_ddb_value_cmp(v, DdbCmpOp::Ge, low)
                    && eval_ddb_value_cmp(v, DdbCmpOp::Le, high)
            }
            None => false,
        },
        DdbCondExpr::In { attr, candidates } => match ddb_item_lookup(item, attr) {
            Some(v) => candidates.contains(v),
            None => false,
        },
        DdbCondExpr::AttributeExists { attr } => ddb_item_lookup(item, attr).is_some(),
        DdbCondExpr::AttributeNotExists { attr } => ddb_item_lookup(item, attr).is_none(),
        DdbCondExpr::AttributeType { attr, tag } => match ddb_item_lookup(item, attr) {
            Some(v) => ddb_type_tag(v) == tag,
            None => false,
        },
        DdbCondExpr::BeginsWith { attr, prefix } => match ddb_item_lookup(item, attr) {
            Some(DdbValue::S(s)) => bytes_prefix(prefix, s),
            Some(DdbValue::B(b)) => bytes_prefix(prefix, b),
            _ => false,
        },
        DdbCondExpr::Contains { attr, operand } => match (ddb_item_lookup(item, attr), operand) {
            (Some(DdbValue::S(s)), DdbValue::S(sub)) => bytes_contains_subseq(s, sub),
            (Some(DdbValue::L(xs)), elem) => xs.contains(elem),
            (Some(DdbValue::SS(xs)), DdbValue::S(elem)) => xs.contains(elem),
            (Some(DdbValue::NS(xs)), DdbValue::N(elem)) => xs.contains(elem),
            (Some(DdbValue::BS(xs)), DdbValue::B(elem)) => xs.contains(elem),
            _ => false,
        },
        DdbCondExpr::Size { attr, op, expected_size } => match ddb_item_lookup(item, attr) {
            Some(v) => match ddb_value_size(v) {
                Some(sz) => match op {
                    DdbCmpOp::Eq => sz == expected_size,
                    DdbCmpOp::Ne => sz != expected_size,
                    DdbCmpOp::Lt => sz < expected_size,
                    DdbCmpOp::Le => sz <= expected_size,
                    DdbCmpOp::Gt => sz > expected_size,
                    DdbCmpOp::Ge => sz >= expected_size,
                },
                None => false,
            },
            None => false,
        },
        DdbCondExpr::And(l, r) => eval_ddb_cond(*l, current) && eval_ddb_cond(*r, current),
        DdbCondExpr::Or(l, r) => eval_ddb_cond(*l, current) || eval_ddb_cond(*r, current),
        DdbCondExpr::Not(inner) => !eval_ddb_cond(*inner, current),
    }
}

/// Right-hand side of a `SET` clause in `UpdateExpression`.
pub enum DdbSetValue {
    Direct(DdbValue),
    IfNotExists { attr: Seq<u8>, default_val: DdbValue },
    ListAppend { attr: Seq<u8>, suffix: Seq<DdbValue> },
}

/// One clause of a DynamoDB `UpdateExpression` (`SET`, `REMOVE`, `ADD`, `DELETE`).
pub enum DdbUpdateClause {
    Set { attr: Seq<u8>, rhs: DdbSetValue },
    Remove { attr: Seq<u8> },
    AddStringSet { attr: Seq<u8>, add_elems: Seq<Seq<u8>> },
    DeleteStringSet { attr: Seq<u8>, del_elems: Seq<Seq<u8>> },
}

/// Remove elements in `del_elems` from `xs` while preserving order.
pub open spec fn filter_out_strings(xs: Seq<Seq<u8>>, del_elems: Seq<Seq<u8>>) -> Seq<Seq<u8>>
    decreases xs.len(),
{
    if xs.len() == 0 {
        Seq::empty()
    } else {
        let rest = filter_out_strings(xs.subrange(1, xs.len() as int), del_elems);
        if del_elems.contains(xs[0]) {
            rest
        } else {
            seq![xs[0]] + rest
        }
    }
}

/// Union `add_elems` into a sorted deduplicated string set `xs`.
pub open spec fn union_sorted_strings(xs: Seq<Seq<u8>>, add_elems: Seq<Seq<u8>>) -> Seq<Seq<u8>>
    decreases add_elems.len(),
{
    if add_elems.len() == 0 {
        xs
    } else {
        let mid = crate::txn::insert_sorted_unique_key(xs, add_elems[0]);
        union_sorted_strings(mid, add_elems.subrange(1, add_elems.len() as int))
    }
}

/// Whether `attr` is one of `table`'s immutable primary key attributes.
pub open spec fn is_ddb_key_attr(attr: Seq<u8>, table: DdbTable) -> bool {
    attr == table.pk_attr || match table.sk_attr {
        Some((sk_name, _)) => attr == sk_name,
        None => false,
    }
}

/// Target attribute name written by `c`.
pub open spec fn clause_target_attr(c: DdbUpdateClause) -> Seq<u8> {
    match c {
        DdbUpdateClause::Set { attr, .. }
        | DdbUpdateClause::Remove { attr }
        | DdbUpdateClause::AddStringSet { attr, .. }
        | DdbUpdateClause::DeleteStringSet { attr, .. } => attr,
    }
}

/// Whether two clauses in `clauses` target the same attribute name.
pub open spec fn has_duplicate_update_targets(clauses: Seq<DdbUpdateClause>) -> bool {
    exists|i: int, j: int|
        0 <= i < j < clauses.len()
            && clause_target_attr(#[trigger] clauses[i]) == clause_target_attr(#[trigger] clauses[j])
}

/// Helper checking per-clause static validity (no primary-key mutations, non-empty set operands).
pub open spec fn validate_ddb_update_clauses_static_items(
    clauses: Seq<DdbUpdateClause>,
    table: DdbTable,
) -> Result<(), DdbError>
    decreases clauses.len(),
{
    if clauses.len() == 0 {
        Ok(())
    } else {
        let ok = match clauses[0] {
            DdbUpdateClause::Set { attr, .. } | DdbUpdateClause::Remove { attr } => {
                !is_ddb_key_attr(attr, table)
            }
            DdbUpdateClause::AddStringSet { attr, add_elems } => {
                !is_ddb_key_attr(attr, table) && add_elems.len() > 0
            }
            DdbUpdateClause::DeleteStringSet { attr, del_elems } => {
                !is_ddb_key_attr(attr, table) && del_elems.len() > 0
            }
        };
        if !ok {
            Err(DdbError::ValidationException)
        } else {
            validate_ddb_update_clauses_static_items(
                clauses.subrange(1, clauses.len() as int),
                table,
            )
        }
    }
}

/// Static `UpdateExpression` validation (runs before `ConditionExpression`): non-empty clauses, no duplicate targets, no key mutations and non-empty set operands.
pub open spec fn validate_ddb_update_clauses_static(
    clauses: Seq<DdbUpdateClause>,
    table: DdbTable,
) -> Result<(), DdbError> {
    if clauses.len() == 0 || has_duplicate_update_targets(clauses) {
        Err(DdbError::ValidationException)
    } else {
        validate_ddb_update_clauses_static_items(clauses, table)
    }
}

/// Apply one `DdbUpdateClause` to `cur_item` while reading right-hand operands from the pre-update `orig_item`.
pub open spec fn apply_ddb_update_clause(
    orig_item: DdbItem,
    cur_item: DdbItem,
    clause: DdbUpdateClause,
    table: DdbTable,
) -> Result<DdbItem, DdbError> {
    match clause {
        DdbUpdateClause::Set { attr, rhs } => {
            if is_ddb_key_attr(attr, table) {
                Err(DdbError::ValidationException)
            } else {
                match rhs {
                    DdbSetValue::Direct(v) => Ok(ddb_item_put(cur_item, attr, v)),
                    DdbSetValue::IfNotExists { attr: src, default_val } => {
                        let chosen = match ddb_item_lookup(orig_item, src) {
                            Some(existing) => existing,
                            None => default_val,
                        };
                        Ok(ddb_item_put(cur_item, attr, chosen))
                    }
                    DdbSetValue::ListAppend { attr: src, suffix } => {
                        match ddb_item_lookup(orig_item, src) {
                            Some(DdbValue::L(existing)) => {
                                Ok(ddb_item_put(cur_item, attr, DdbValue::L(existing + suffix)))
                            }
                            _ => Err(DdbError::ValidationException),
                        }
                    }
                }
            }
        }
        DdbUpdateClause::Remove { attr } => {
            if is_ddb_key_attr(attr, table) {
                Err(DdbError::ValidationException)
            } else {
                Ok(ddb_item_remove(cur_item, attr))
            }
        }
        DdbUpdateClause::AddStringSet { attr, add_elems } => {
            if is_ddb_key_attr(attr, table) || add_elems.len() == 0 {
                Err(DdbError::ValidationException)
            } else {
                match ddb_item_lookup(orig_item, attr) {
                    None => {
                        let merged = union_sorted_strings(Seq::empty(), add_elems);
                        Ok(ddb_item_put(cur_item, attr, DdbValue::SS(merged)))
                    }
                    Some(DdbValue::SS(existing)) => {
                        let merged = union_sorted_strings(existing, add_elems);
                        Ok(ddb_item_put(cur_item, attr, DdbValue::SS(merged)))
                    }
                    _ => Err(DdbError::ValidationException),
                }
            }
        }
        DdbUpdateClause::DeleteStringSet { attr, del_elems } => {
            if is_ddb_key_attr(attr, table) || del_elems.len() == 0 {
                Err(DdbError::ValidationException)
            } else {
                match ddb_item_lookup(orig_item, attr) {
                    None => Ok(cur_item),
                    Some(DdbValue::SS(existing)) => {
                        let remaining = filter_out_strings(existing, del_elems);
                        // Specification 21 line 62: a DELETE update removing the last element deletes the attribute.
                        if remaining.len() == 0 {
                            Ok(ddb_item_remove(cur_item, attr))
                        } else {
                            Ok(ddb_item_put(cur_item, attr, DdbValue::SS(remaining)))
                        }
                    }
                    _ => Err(DdbError::ValidationException),
                }
            }
        }
    }
}

/// Apply `clauses` to `cur_item` while evaluating every right-hand operand against the pre-update `orig_item`.
pub open spec fn apply_ddb_update_clauses_from(
    orig_item: DdbItem,
    cur_item: DdbItem,
    clauses: Seq<DdbUpdateClause>,
    table: DdbTable,
) -> Result<DdbItem, DdbError>
    decreases clauses.len(),
{
    if clauses.len() == 0 {
        Ok(cur_item)
    } else {
        match apply_ddb_update_clause(orig_item, cur_item, clauses[0], table) {
            Err(e) => Err(e),
            Ok(mid) => apply_ddb_update_clauses_from(
                orig_item,
                mid,
                clauses.subrange(1, clauses.len() as int),
                table,
            ),
        }
    }
}

/// Validate static rules and apply a sequence of `DdbUpdateClause`s with pre-update operand reads.
pub open spec fn apply_ddb_update_clauses(
    item: DdbItem,
    clauses: Seq<DdbUpdateClause>,
    table: DdbTable,
) -> Result<DdbItem, DdbError> {
    match validate_ddb_update_clauses_static(clauses, table) {
        Err(e) => Err(e),
        Ok(()) => apply_ddb_update_clauses_from(item, item, clauses, table),
    }
}

// ============================================================================
// 3. Abstract Reference Semantics of Core DynamoDB Operations
// ============================================================================

/// Abstract state of a DynamoDB table mapping encoded primary-key tuples to items, plus table existence.
pub open spec fn read_ddb_table_versions(
    store: Store,
    table: DdbTable,
    ts: Timestamp,
) -> Option<(Timestamp, Timestamp)> {
    let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
    let dk = description_key(table.tenant, table.dataset_id);
    match (visible_record(store, ck, ts), visible_record(store, dk, ts)) {
        (Some(cr), Some(dr)) => Some((cr.mod_ts, dr.mod_ts)),
        _ => None,
    }
}

/// Abstract `GetItem` semantics at timestamp `ts`, parameterized by an item decoder `decode_item` from core `Value`.
pub open spec fn ddb_get_item_spec(
    store: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    ts: Timestamp,
) -> Result<Option<DdbItem>, DdbError> {
    if ts < store.watermark {
        Err(DdbError::InternalServerErrorCompacted)
    } else if read_ddb_table_versions(store, table, ts).is_none() {
        Err(DdbError::ResourceNotFoundException)
    } else {
        match validate_ddb_key_map(key_attrs, table) {
            Err(e) => Err(e),
            Ok(kt) => match visible_value(store, row_key(table.tenant, table.dataset_id, kt), ts) {
                None => Ok(None),
                Some(v) => Ok(decode_item(v)),
            },
        }
    }
}

/// Abstract atomic `PutItem` semantics on `store` at `commit_ts`.
pub open spec fn ddb_put_item_spec(
    store: Store,
    table: DdbTable,
    item: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    commit_ts: Timestamp,
) -> Result<(Store, Option<DdbItem>), (Store, DdbError)> {
    if read_ddb_table_versions(store, table, commit_ts).is_none() {
        Err((store, DdbError::ResourceNotFoundException))
    } else if ret_vals == DdbReturnValues::AllNew {
        Err((store, DdbError::ValidationException))
    } else {
        match extract_ddb_key_tuple(item, table) {
            Err(e) => Err((store, e)),
            Ok(kt) => {
                let rk = row_key(table.tenant, table.dataset_id, kt);
                let old_item = match visible_value(store, rk, commit_ts) {
                    Some(v) => decode_item(v),
                    None => None,
                };
                let cond_ok = match cond {
                    Some(c) => eval_ddb_cond(c, old_item),
                    None => true,
                };
                if !cond_ok {
                    let carried = match ret_on_fail {
                        DdbReturnOnCondFailure::AllOld => old_item,
                        DdbReturnOnCondFailure::None => None,
                    };
                    Err((store, DdbError::ConditionalCheckFailed { old_item: carried }))
                } else {
                    let next_store = apply_put_event(store, rk, encode_item(item), commit_ts);
                    let ret = match ret_vals {
                        DdbReturnValues::AllOld => old_item,
                        _ => None,
                    };
                    Ok((next_store, ret))
                }
            }
        }
    }
}

/// Abstract atomic `UpdateItem` semantics on `store` at `commit_ts`.
pub open spec fn ddb_update_item_spec(
    store: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    clauses: Seq<DdbUpdateClause>,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    commit_ts: Timestamp,
) -> Result<(Store, Option<DdbItem>), (Store, DdbError)> {
    if read_ddb_table_versions(store, table, commit_ts).is_none() {
        Err((store, DdbError::ResourceNotFoundException))
    } else {
        match validate_ddb_key_map(key_attrs, table) {
            Err(e) => Err((store, e)),
            Ok(kt) => match validate_ddb_update_clauses_static(clauses, table) {
                Err(e) => Err((store, e)),
                Ok(()) => {
                    let rk = row_key(table.tenant, table.dataset_id, kt);
                    let old_item = match visible_value(store, rk, commit_ts) {
                        Some(v) => decode_item(v),
                        None => None,
                    };
                    let cond_ok = match cond {
                        Some(c) => eval_ddb_cond(c, old_item),
                        None => true,
                    };
                    if !cond_ok {
                        let carried = match ret_on_fail {
                            DdbReturnOnCondFailure::AllOld => old_item,
                            DdbReturnOnCondFailure::None => None,
                        };
                        Err((store, DdbError::ConditionalCheckFailed { old_item: carried }))
                    } else {
                        let base_item = match old_item {
                            Some(existing) => existing,
                            None => key_attrs,
                        };
                        match apply_ddb_update_clauses(base_item, clauses, table) {
                            Err(e) => Err((store, e)),
                            Ok(new_item) => {
                                let next_store =
                                    apply_put_event(store, rk, encode_item(new_item), commit_ts);
                                let ret = match ret_vals {
                                    DdbReturnValues::None => None,
                                    DdbReturnValues::AllOld => old_item,
                                    DdbReturnValues::AllNew => Some(new_item),
                                };
                                Ok((next_store, ret))
                            }
                        }
                    }
                }
            },
        }
    }
}

/// Abstract atomic `DeleteItem` semantics on `store` at `commit_ts`.
pub open spec fn ddb_delete_item_spec(
    store: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    commit_ts: Timestamp,
) -> Result<(Store, Option<DdbItem>), (Store, DdbError)> {
    if read_ddb_table_versions(store, table, commit_ts).is_none() {
        Err((store, DdbError::ResourceNotFoundException))
    } else if ret_vals == DdbReturnValues::AllNew {
        Err((store, DdbError::ValidationException))
    } else {
        match validate_ddb_key_map(key_attrs, table) {
            Err(e) => Err((store, e)),
            Ok(kt) => {
                let rk = row_key(table.tenant, table.dataset_id, kt);
                let old_item = match visible_value(store, rk, commit_ts) {
                    Some(v) => decode_item(v),
                    None => None,
                };
                let cond_ok = match cond {
                    Some(c) => eval_ddb_cond(c, old_item),
                    None => true,
                };
                if !cond_ok {
                    let carried = match ret_on_fail {
                        DdbReturnOnCondFailure::AllOld => old_item,
                        DdbReturnOnCondFailure::None => None,
                    };
                    Err((store, DdbError::ConditionalCheckFailed { old_item: carried }))
                } else {
                    let next_store = apply_single_op(Op::DeleteKey { key: rk }, store, commit_ts).0;
                    let ret = match ret_vals {
                        DdbReturnValues::AllOld => old_item,
                        _ => None,
                    };
                    Ok((next_store, ret))
                }
            }
        }
    }
}

// ============================================================================
// 4. Lowering to Core Transactions and Refinement Proofs
// ============================================================================

/// Build catalog + description version compares for `table`.
pub open spec fn ddb_table_version_compares(
    table: DdbTable,
    cat_mod: Timestamp,
    desc_mod: Timestamp,
) -> Seq<Compare> {
    seq![
        Compare::Point {
            key: catalog_key(table.tenant, table.database, table.schema, table.table_name),
            target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: cat_mod },
        },
        Compare::Point {
            key: description_key(table.tenant, table.dataset_id),
            target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: desc_mod },
        },
    ]
}

/// Lowered `GetItem` reading catalog, description and row at `snapshot`.
pub open spec fn lower_ddb_get_item(
    store_s: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
) -> Result<Option<DdbItem>, DdbError> {
    let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
    let dk = description_key(table.tenant, table.dataset_id);
    match read_key_at_snapshot(store_s, ck, snapshot) {
        Err(_) => Err(DdbError::InternalServerErrorCompacted),
        Ok(None) => Err(DdbError::ResourceNotFoundException),
        Ok(Some(_)) => match read_key_at_snapshot(store_s, dk, snapshot) {
            Err(_) => Err(DdbError::InternalServerErrorCompacted),
            Ok(None) => Err(DdbError::ResourceNotFoundException),
            Ok(Some(_)) => match validate_ddb_key_map(key_attrs, table) {
                Err(e) => Err(e),
                Ok(kt) => {
                    let rk = row_key(table.tenant, table.dataset_id, kt);
                    match read_key_at_snapshot(store_s, rk, snapshot) {
                        Err(_) => Err(DdbError::InternalServerErrorCompacted),
                        Ok(None) => Ok(None),
                        Ok(Some(rec)) => Ok(decode_item(rec.value)),
                    }
                }
            },
        },
    }
}

/// Refinement theorem for `GetItem`: `lower_ddb_get_item` equals `ddb_get_item_spec` on all inputs.
pub proof fn lemma_ddb_get_item_refines(
    store_s: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
)
    ensures
        lower_ddb_get_item(store_s, table, key_attrs, decode_item, snapshot)
            == ddb_get_item_spec(store_s, table, key_attrs, decode_item, snapshot),
{
}

/// Blind `PutItem` lowering (`spec/21` line 125: omits row-key compare when `cond == None`, `ret_vals == None` and unindexed).
pub open spec fn lower_ddb_put_item_blind(
    store_s: Store,
    table: DdbTable,
    item: DdbItem,
    encode_item: spec_fn(DdbItem) -> Value,
    snapshot: Timestamp,
) -> Result<Txn, DdbError> {
    if snapshot < store_s.watermark {
        Err(DdbError::InternalServerErrorCompacted)
    } else {
        match read_ddb_table_versions(store_s, table, snapshot) {
            None => Err(DdbError::ResourceNotFoundException),
            Some((c_mod, d_mod)) => match extract_ddb_key_tuple(item, table) {
                Err(e) => Err(e),
                Ok(kt) => {
                    let rk = row_key(table.tenant, table.dataset_id, kt);
                    Ok(Txn {
                        compares: ddb_table_version_compares(table, c_mod, d_mod),
                        success: seq![Op::Put { key: rk, value: encode_item(item) }],
                        failure: Seq::empty(),
                    })
                }
            },
        }
    }
}

/// Refinement theorem for blind `PutItem`: omitting the row-key compare when `cond == None` and `ret_vals == None` still refines atomic `ddb_put_item_spec` at `commit_ts`!
pub proof fn lemma_ddb_put_item_blind_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    table: DdbTable,
    item: DdbItem,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_ddb_put_item_blind(store_s, table, item, encode_item, snapshot) {
            Err(DdbError::InternalServerErrorCompacted) => snapshot < store_s.watermark,
            Err(e) => {
                ddb_put_item_spec(
                    store_s,
                    table,
                    item,
                    None,
                    DdbReturnValues::None,
                    DdbReturnOnCondFailure::None,
                    encode_item,
                    decode_item,
                    snapshot,
                ) == Err((store_s, e))
            }
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    ddb_put_item_spec(
                        store_tau,
                        table,
                        item,
                        None,
                        DdbReturnValues::None,
                        DdbReturnOnCondFailure::None,
                        encode_item,
                        decode_item,
                        commit_ts,
                    ) == Ok((after, None))
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            },
        },
{
    if let Ok(txn) = lower_ddb_put_item_blind(store_s, table, item, encode_item, snapshot) {
        let kt = unwrap_ok(extract_ddb_key_tuple(item, table));
        let rk = row_key(table.tenant, table.dataset_id, kt);
        crate::completeness::lemma_single_op_branch_unique(Op::Put {
            key: rk,
            value: encode_item(item),
        });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 3);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
        assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
            let dk = description_key(table.tenant, table.dataset_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(
                store_s,
                later,
                store_tau,
                ck,
                snapshot,
                commit_ts,
            );
            lemma_pinned_mod_version_preserves_record(
                store_s,
                later,
                store_tau,
                dk,
                snapshot,
                commit_ts,
            );
        }
    }
}

/// Lowered outcome of a conditional/returning single-item DynamoDB write.
pub enum DdbLoweredWritePlan {
    ImmediateError(DdbError),
    CommitTxn { txn: Txn, return_item: Option<DdbItem> },
}

/// Full `PutItem` lowering with `ConditionExpression`, `ReturnValues` and `ReturnValuesOnConditionCheckFailure`.
pub open spec fn lower_ddb_put_item(
    store_s: Store,
    table: DdbTable,
    item: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
) -> DdbLoweredWritePlan {
    if snapshot < store_s.watermark {
        DdbLoweredWritePlan::ImmediateError(DdbError::InternalServerErrorCompacted)
    } else {
        match read_ddb_table_versions(store_s, table, snapshot) {
            None => DdbLoweredWritePlan::ImmediateError(DdbError::ResourceNotFoundException),
            Some((c_mod, d_mod)) => {
                if ret_vals == DdbReturnValues::AllNew {
                    DdbLoweredWritePlan::ImmediateError(DdbError::ValidationException)
                } else {
                    match extract_ddb_key_tuple(item, table) {
                        Err(e) => DdbLoweredWritePlan::ImmediateError(e),
                        Ok(kt) => {
                            let rk = row_key(table.tenant, table.dataset_id, kt);
                            let old_rec = visible_record(store_s, rk, snapshot);
                            let old_mod: Timestamp = match old_rec {
                                Some(r) => r.mod_ts,
                                None => 0,
                            };
                            let old_item = match old_rec {
                                Some(r) => decode_item(r.value),
                                None => None,
                            };
                            let cond_ok = match cond {
                                Some(c) => eval_ddb_cond(c, old_item),
                                None => true,
                            };
                            if !cond_ok {
                                let carried = match ret_on_fail {
                                    DdbReturnOnCondFailure::AllOld => old_item,
                                    DdbReturnOnCondFailure::None => None,
                                };
                                DdbLoweredWritePlan::ImmediateError(
                                    DdbError::ConditionalCheckFailed { old_item: carried },
                                )
                            } else {
                                let row_cmp = Compare::Point {
                                    key: rk,
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: old_mod,
                                    },
                                };
                                let ret = match ret_vals {
                                    DdbReturnValues::AllOld => old_item,
                                    _ => None,
                                };
                                DdbLoweredWritePlan::CommitTxn {
                                    txn: Txn {
                                        compares: ddb_table_version_compares(table, c_mod, d_mod)
                                            .push(row_cmp),
                                        success: seq![Op::Put {
                                            key: rk,
                                            value: encode_item(item),
                                        }],
                                        failure: Seq::empty(),
                                    },
                                    return_item: ret,
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Refinement theorem for `PutItem`: immediate errors serialize at `snapshot` with `store_s` unchanged, and committed transactions refine atomic `ddb_put_item_spec` at `commit_ts` (while conflicts leave `store_tau` unchanged).
pub proof fn lemma_ddb_put_item_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    table: DdbTable,
    item: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_ddb_put_item(
            store_s,
            table,
            item,
            cond,
            ret_vals,
            ret_on_fail,
            encode_item,
            decode_item,
            snapshot,
        ) {
            DdbLoweredWritePlan::ImmediateError(DdbError::InternalServerErrorCompacted) => {
                snapshot < store_s.watermark
            }
            DdbLoweredWritePlan::ImmediateError(e) => {
                ddb_put_item_spec(
                    store_s,
                    table,
                    item,
                    cond,
                    ret_vals,
                    ret_on_fail,
                    encode_item,
                    decode_item,
                    snapshot,
                ) == Err((store_s, e))
            }
            DdbLoweredWritePlan::CommitTxn { txn, return_item } => {
                match eval_txn(txn, store_tau, commit_ts) {
                    TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                        ddb_put_item_spec(
                            store_tau,
                            table,
                            item,
                            cond,
                            ret_vals,
                            ret_on_fail,
                            encode_item,
                            decode_item,
                            commit_ts,
                        ) == Ok((after, return_item))
                    }
                    TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                        after == store_tau
                    }
                    TxnExecResult::Refused { .. } => false,
                }
            }
        },
{
    if let DdbLoweredWritePlan::CommitTxn { txn, .. } = lower_ddb_put_item(
        store_s,
        table,
        item,
        cond,
        ret_vals,
        ret_on_fail,
        encode_item,
        decode_item,
        snapshot,
    ) {
        let kt = unwrap_ok(extract_ddb_key_tuple(item, table));
        let rk = row_key(table.tenant, table.dataset_id, kt);
        crate::completeness::lemma_single_op_branch_unique(Op::Put {
            key: rk,
            value: encode_item(item),
        });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 4);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 3) =~= seq![txn.compares[1], txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2) =~= seq![txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
            let dk = description_key(table.tenant, table.dataset_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[2], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, ck, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, rk, snapshot, commit_ts);
        }
    }
}

/// Full `UpdateItem` lowering evaluating `ConditionExpression` and `UpdateExpression` in the dialect's logical level at `snapshot` (`spec/21` line 162).
pub open spec fn lower_ddb_update_item(
    store_s: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    clauses: Seq<DdbUpdateClause>,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
) -> DdbLoweredWritePlan {
    if snapshot < store_s.watermark {
        DdbLoweredWritePlan::ImmediateError(DdbError::InternalServerErrorCompacted)
    } else {
        match read_ddb_table_versions(store_s, table, snapshot) {
            None => DdbLoweredWritePlan::ImmediateError(DdbError::ResourceNotFoundException),
            Some((c_mod, d_mod)) => match validate_ddb_key_map(key_attrs, table) {
                Err(e) => DdbLoweredWritePlan::ImmediateError(e),
                Ok(kt) => match validate_ddb_update_clauses_static(clauses, table) {
                    Err(e) => DdbLoweredWritePlan::ImmediateError(e),
                    Ok(()) => {
                        let rk = row_key(table.tenant, table.dataset_id, kt);
                        let old_rec = visible_record(store_s, rk, snapshot);
                        let old_mod: Timestamp = match old_rec {
                            Some(r) => r.mod_ts,
                            None => 0,
                        };
                        let old_item = match old_rec {
                            Some(r) => decode_item(r.value),
                            None => None,
                        };
                        let cond_ok = match cond {
                            Some(c) => eval_ddb_cond(c, old_item),
                            None => true,
                        };
                        if !cond_ok {
                            let carried = match ret_on_fail {
                                DdbReturnOnCondFailure::AllOld => old_item,
                                DdbReturnOnCondFailure::None => None,
                            };
                            DdbLoweredWritePlan::ImmediateError(DdbError::ConditionalCheckFailed {
                                old_item: carried,
                            })
                        } else {
                            let base_item = match old_item {
                                Some(existing) => existing,
                                None => key_attrs,
                            };
                            match apply_ddb_update_clauses(base_item, clauses, table) {
                                Err(e) => DdbLoweredWritePlan::ImmediateError(e),
                                Ok(new_item) => {
                                    let row_cmp = Compare::Point {
                                        key: rk,
                                        target: CompareTarget::ModVersion {
                                            op: CompareOp::Equal,
                                            expected_ts: old_mod,
                                        },
                                    };
                                    let ret = match ret_vals {
                                        DdbReturnValues::None => None,
                                        DdbReturnValues::AllOld => old_item,
                                        DdbReturnValues::AllNew => Some(new_item),
                                    };
                                    DdbLoweredWritePlan::CommitTxn {
                                        txn: Txn {
                                            compares: ddb_table_version_compares(table, c_mod, d_mod)
                                                .push(row_cmp),
                                            success: seq![Op::Put {
                                                key: rk,
                                                value: encode_item(new_item),
                                            }],
                                            failure: Seq::empty(),
                                        },
                                        return_item: ret,
                                    }
                                }
                            }
                        }
                    }
                },
            },
        }
    }
}

/// Refinement theorem for `UpdateItem`: `lower_ddb_update_item` refines atomic `ddb_update_item_spec`.
pub proof fn lemma_ddb_update_item_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    clauses: Seq<DdbUpdateClause>,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        ({
            let plan = lower_ddb_update_item(
                store_s,
                table,
                key_attrs,
                clauses,
                cond,
                ret_vals,
                ret_on_fail,
                encode_item,
                decode_item,
                snapshot,
            );
            if snapshot < store_s.watermark {
                plan == (DdbLoweredWritePlan::ImmediateError(
                    DdbError::InternalServerErrorCompacted,
                ))
            } else {
                match plan {
                    DdbLoweredWritePlan::ImmediateError(e) => {
                        ddb_update_item_spec(
                            store_s,
                            table,
                            key_attrs,
                            clauses,
                            cond,
                            ret_vals,
                            ret_on_fail,
                            encode_item,
                            decode_item,
                            snapshot,
                        ) == Err((store_s, e))
                    }
                    DdbLoweredWritePlan::CommitTxn { txn, return_item } => {
                        match eval_txn(txn, store_tau, commit_ts) {
                            TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                                ddb_update_item_spec(
                                    store_tau,
                                    table,
                                    key_attrs,
                                    clauses,
                                    cond,
                                    ret_vals,
                                    ret_on_fail,
                                    encode_item,
                                    decode_item,
                                    commit_ts,
                                ) == Ok((after, return_item))
                            }
                            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                                after == store_tau
                            }
                            TxnExecResult::Refused { .. } => false,
                        }
                    }
                }
            }
        }),
{
    if let DdbLoweredWritePlan::CommitTxn { txn, .. } = lower_ddb_update_item(
        store_s,
        table,
        key_attrs,
        clauses,
        cond,
        ret_vals,
        ret_on_fail,
        encode_item,
        decode_item,
        snapshot,
    ) {
        let kt = unwrap_ok(validate_ddb_key_map(key_attrs, table));
        let rk = row_key(table.tenant, table.dataset_id, kt);
        let old_item = match visible_record(store_s, rk, snapshot) {
            Some(r) => decode_item(r.value),
            None => None,
        };
        let base_item = match old_item {
            Some(existing) => existing,
            None => key_attrs,
        };
        let new_item = unwrap_ok(apply_ddb_update_clauses(base_item, clauses, table));
        crate::completeness::lemma_single_op_branch_unique(Op::Put {
            key: rk,
            value: encode_item(new_item),
        });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 4);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 3) =~= seq![txn.compares[1], txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2) =~= seq![txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
            let dk = description_key(table.tenant, table.dataset_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[2], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, ck, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, rk, snapshot, commit_ts);
        }
    }
}

/// Full `DeleteItem` lowering with `ConditionExpression`, `ReturnValues` and `ReturnValuesOnConditionCheckFailure`.
pub open spec fn lower_ddb_delete_item(
    store_s: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
) -> DdbLoweredWritePlan {
    if snapshot < store_s.watermark {
        DdbLoweredWritePlan::ImmediateError(DdbError::InternalServerErrorCompacted)
    } else {
        match read_ddb_table_versions(store_s, table, snapshot) {
            None => DdbLoweredWritePlan::ImmediateError(DdbError::ResourceNotFoundException),
            Some((c_mod, d_mod)) => {
                if ret_vals == DdbReturnValues::AllNew {
                    DdbLoweredWritePlan::ImmediateError(DdbError::ValidationException)
                } else {
                    match validate_ddb_key_map(key_attrs, table) {
                        Err(e) => DdbLoweredWritePlan::ImmediateError(e),
                        Ok(kt) => {
                            let rk = row_key(table.tenant, table.dataset_id, kt);
                            let old_rec = visible_record(store_s, rk, snapshot);
                            let old_mod: Timestamp = match old_rec {
                                Some(r) => r.mod_ts,
                                None => 0,
                            };
                            let old_item = match old_rec {
                                Some(r) => decode_item(r.value),
                                None => None,
                            };
                            let cond_ok = match cond {
                                Some(c) => eval_ddb_cond(c, old_item),
                                None => true,
                            };
                            if !cond_ok {
                                let carried = match ret_on_fail {
                                    DdbReturnOnCondFailure::AllOld => old_item,
                                    DdbReturnOnCondFailure::None => None,
                                };
                                DdbLoweredWritePlan::ImmediateError(
                                    DdbError::ConditionalCheckFailed { old_item: carried },
                                )
                            } else {
                                let row_cmp = Compare::Point {
                                    key: rk,
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: old_mod,
                                    },
                                };
                                let ret = match ret_vals {
                                    DdbReturnValues::AllOld => old_item,
                                    _ => None,
                                };
                                DdbLoweredWritePlan::CommitTxn {
                                    txn: Txn {
                                        compares: ddb_table_version_compares(table, c_mod, d_mod)
                                            .push(row_cmp),
                                        success: seq![Op::DeleteKey { key: rk }],
                                        failure: Seq::empty(),
                                    },
                                    return_item: ret,
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Refinement theorem for `DeleteItem`: `lower_ddb_delete_item` refines atomic `ddb_delete_item_spec`.
pub proof fn lemma_ddb_delete_item_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    table: DdbTable,
    key_attrs: DdbItem,
    cond: Option<DdbCondExpr>,
    ret_vals: DdbReturnValues,
    ret_on_fail: DdbReturnOnCondFailure,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_ddb_delete_item(
            store_s,
            table,
            key_attrs,
            cond,
            ret_vals,
            ret_on_fail,
            decode_item,
            snapshot,
        ) {
            DdbLoweredWritePlan::ImmediateError(DdbError::InternalServerErrorCompacted) => {
                snapshot < store_s.watermark
            }
            DdbLoweredWritePlan::ImmediateError(e) => {
                ddb_delete_item_spec(
                    store_s,
                    table,
                    key_attrs,
                    cond,
                    ret_vals,
                    ret_on_fail,
                    decode_item,
                    snapshot,
                ) == Err((store_s, e))
            }
            DdbLoweredWritePlan::CommitTxn { txn, return_item } => {
                match eval_txn(txn, store_tau, commit_ts) {
                    TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                        ddb_delete_item_spec(
                            store_tau,
                            table,
                            key_attrs,
                            cond,
                            ret_vals,
                            ret_on_fail,
                            decode_item,
                            commit_ts,
                        ) == Ok((after, return_item))
                    }
                    TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                        after == store_tau
                    }
                    TxnExecResult::Refused { .. } => false,
                }
            }
        },
{
    if let DdbLoweredWritePlan::CommitTxn { txn, .. } = lower_ddb_delete_item(
        store_s,
        table,
        key_attrs,
        cond,
        ret_vals,
        ret_on_fail,
        decode_item,
        snapshot,
    ) {
        let kt = unwrap_ok(validate_ddb_key_map(key_attrs, table));
        let rk = row_key(table.tenant, table.dataset_id, kt);
        crate::completeness::lemma_single_op_branch_unique(Op::DeleteKey { key: rk });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 4);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 3) =~= seq![txn.compares[1], txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2) =~= seq![txn.compares[2]]);
        assert(txn.compares.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
            let dk = description_key(table.tenant, table.dataset_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[2], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, ck, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, rk, snapshot, commit_ts);
        }
    }
}

// ============================================================================
// 5. TransactWriteItems Formal Semantics and Atomic Lowering Refinement
// ============================================================================

/// One action inside `TransactWriteItems` (`ConditionCheck`, `Put`, `Update` or `Delete`).
pub enum DdbTransactAction {
    ConditionCheck {
        table: DdbTable,
        key_attrs: DdbItem,
        check_cond: DdbCondExpr,
        ret_on_fail: DdbReturnOnCondFailure,
    },
    Put {
        table: DdbTable,
        item: DdbItem,
        cond: Option<DdbCondExpr>,
        ret_on_fail: DdbReturnOnCondFailure,
    },
    Update {
        table: DdbTable,
        key_attrs: DdbItem,
        clauses: Seq<DdbUpdateClause>,
        cond: Option<DdbCondExpr>,
        ret_on_fail: DdbReturnOnCondFailure,
    },
    Delete {
        table: DdbTable,
        key_attrs: DdbItem,
        cond: Option<DdbCondExpr>,
        ret_on_fail: DdbReturnOnCondFailure,
    },
}

/// Extract the target encoded row key of a `DdbTransactAction`, validating table existence and key attributes (exact `Key` map for `ConditionCheck`/`Update`/`Delete`, full item for `Put`).
pub open spec fn validate_transact_action_target(
    store: Store,
    action: DdbTransactAction,
    ts: Timestamp,
) -> Result<(RawKey, Timestamp, Timestamp), DdbError> {
    let table = match action {
        DdbTransactAction::ConditionCheck { table, .. }
        | DdbTransactAction::Put { table, .. }
        | DdbTransactAction::Update { table, .. }
        | DdbTransactAction::Delete { table, .. } => table,
    };
    match read_ddb_table_versions(store, table, ts) {
        None => Err(DdbError::ResourceNotFoundException),
        Some((c_mod, d_mod)) => {
            let kt_res = match action {
                DdbTransactAction::Put { item, .. } => extract_ddb_key_tuple(item, table),
                DdbTransactAction::ConditionCheck { key_attrs, .. }
                | DdbTransactAction::Update { key_attrs, .. }
                | DdbTransactAction::Delete { key_attrs, .. } => validate_ddb_key_map(key_attrs, table),
            };
            match kt_res {
                Err(e) => Err(e),
                Ok(kt) => Ok((row_key(table.tenant, table.dataset_id, kt), c_mod, d_mod)),
            }
        }
    }
}

/// Evaluate one validated `DdbTransactAction` against `store` at `ts`, returning its cancel reason or `(row_compare_list, optional_write_op)`.
#[verifier::opaque]
pub open spec fn eval_transact_action_step(
    store: Store,
    action: DdbTransactAction,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    ts: Timestamp,
) -> Result<(RawKey, DdbCancelCode, Seq<Compare>, Seq<Op>), DdbError> {
    match validate_transact_action_target(store, action, ts) {
        Err(e) => Err(e),
        Ok((rk, c_mod, d_mod)) => {
            let table = match action {
                DdbTransactAction::ConditionCheck { table, .. }
                | DdbTransactAction::Put { table, .. }
                | DdbTransactAction::Update { table, .. }
                | DdbTransactAction::Delete { table, .. } => table,
            };
            let old_rec = visible_record(store, rk, ts);
            let old_mod: Timestamp = match old_rec {
                Some(r) => r.mod_ts,
                None => 0,
            };
            let old_item = match old_rec {
                Some(r) => decode_item(r.value),
                None => None,
            };
            let cmps = ddb_table_version_compares(table, c_mod, d_mod).push(Compare::Point {
                key: rk,
                target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: old_mod },
            });
            match action {
                DdbTransactAction::ConditionCheck { check_cond, ret_on_fail, .. } => {
                    if !eval_ddb_cond(check_cond, old_item) {
                        let carried = match ret_on_fail {
                            DdbReturnOnCondFailure::AllOld => old_item,
                            DdbReturnOnCondFailure::None => None,
                        };
                        Ok((
                            rk,
                            DdbCancelCode::ConditionalCheckFailed { old_item: carried },
                            cmps,
                            Seq::empty(),
                        ))
                    } else {
                        Ok((rk, DdbCancelCode::None, cmps, Seq::empty()))
                    }
                }
                DdbTransactAction::Put { item, cond, ret_on_fail, .. } => {
                    let cond_ok = match cond {
                        Some(c) => eval_ddb_cond(c, old_item),
                        None => true,
                    };
                    if !cond_ok {
                        let carried = match ret_on_fail {
                            DdbReturnOnCondFailure::AllOld => old_item,
                            DdbReturnOnCondFailure::None => None,
                        };
                        Ok((
                            rk,
                            DdbCancelCode::ConditionalCheckFailed { old_item: carried },
                            cmps,
                            Seq::empty(),
                        ))
                    } else {
                        Ok((
                            rk,
                            DdbCancelCode::None,
                            cmps,
                            seq![Op::Put { key: rk, value: encode_item(item) }],
                        ))
                    }
                }
                DdbTransactAction::Update { key_attrs, clauses, cond, ret_on_fail, .. } => {
                    // Static expression validation runs before ConditionExpression, while runtime operand checks run only after ConditionExpression holds.
                    match validate_ddb_update_clauses_static(clauses, table) {
                        Err(e) => Err(e),
                        Ok(()) => {
                            let cond_ok = match cond {
                                Some(c) => eval_ddb_cond(c, old_item),
                                None => true,
                            };
                            if !cond_ok {
                                let carried = match ret_on_fail {
                                    DdbReturnOnCondFailure::AllOld => old_item,
                                    DdbReturnOnCondFailure::None => None,
                                };
                                Ok((
                                    rk,
                                    DdbCancelCode::ConditionalCheckFailed { old_item: carried },
                                    cmps,
                                    Seq::empty(),
                                ))
                            } else {
                                let base_item = match old_item {
                                    Some(existing) => existing,
                                    None => key_attrs,
                                };
                                match apply_ddb_update_clauses(base_item, clauses, table) {
                                    Err(e) => Err(e),
                                    Ok(new_item) => Ok((
                                        rk,
                                        DdbCancelCode::None,
                                        cmps,
                                        seq![Op::Put { key: rk, value: encode_item(new_item) }],
                                    )),
                                }
                            }
                        }
                    }
                }
                DdbTransactAction::Delete { cond, ret_on_fail, .. } => {
                    let cond_ok = match cond {
                        Some(c) => eval_ddb_cond(c, old_item),
                        None => true,
                    };
                    if !cond_ok {
                        let carried = match ret_on_fail {
                            DdbReturnOnCondFailure::AllOld => old_item,
                            DdbReturnOnCondFailure::None => None,
                        };
                        Ok((
                            rk,
                            DdbCancelCode::ConditionalCheckFailed { old_item: carried },
                            cmps,
                            Seq::empty(),
                        ))
                    } else {
                        Ok((rk, DdbCancelCode::None, cmps, seq![Op::DeleteKey { key: rk }]))
                    }
                }
            }
        }
    }
}

/// Collect target keys, cancel reasons, compares and write operations across `actions`.
pub open spec fn collect_transact_actions(
    store: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    ts: Timestamp,
) -> Result<(Seq<RawKey>, Seq<DdbCancelCode>, Seq<Compare>, Seq<Op>), DdbError>
    decreases actions.len(),
{
    if actions.len() == 0 {
        Ok((Seq::empty(), Seq::empty(), Seq::empty(), Seq::empty()))
    } else {
        match eval_transact_action_step(store, actions[0], encode_item, decode_item, ts) {
            Err(e) => Err(e),
            Ok((rk, code, cmps, ops)) => {
                match collect_transact_actions(
                    store,
                    actions.subrange(1, actions.len() as int),
                    encode_item,
                    decode_item,
                    ts,
                ) {
                    Err(e) => Err(e),
                    Ok((rks, codes, rest_cmps, rest_ops)) => {
                        if rks.contains(rk) {
                            // DynamoDB forbids targeting the same item twice in one TransactWriteItems (`ValidationException`).
                            Err(DdbError::ValidationException)
                        } else {
                            Ok((seq![rk] + rks, seq![code] + codes, cmps + rest_cmps, ops + rest_ops))
                        }
                    }
                }
            }
        }
    }
}

/// Whether any action recorded a `ConditionalCheckFailed` cancellation code.
pub open spec fn any_cancel_code(codes: Seq<DdbCancelCode>) -> bool
    decreases codes.len(),
{
    if codes.len() == 0 {
        false
    } else {
        (codes[0] != DdbCancelCode::None)
            || any_cancel_code(codes.subrange(1, codes.len() as int))
    }
}

/// Abstract atomic `TransactWriteItems` semantics on `store` at `commit_ts`.
pub open spec fn ddb_transact_write_items_spec(
    store: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    commit_ts: Timestamp,
) -> Result<Store, (Store, DdbError)> {
    match collect_transact_actions(store, actions, encode_item, decode_item, commit_ts) {
        Err(e) => Err((store, e)),
        Ok((_, codes, _, ops)) => {
            if any_cancel_code(codes) {
                Err((store, DdbError::TransactionCanceled { reasons: codes }))
            } else {
                Ok(apply_ops(ops, store, commit_ts).0)
            }
        }
    }
}

/// Lowered plan for `TransactWriteItems` at `snapshot`.
pub open spec fn lower_ddb_transact_write_items(
    store_s: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
) -> Result<Txn, DdbError> {
    if snapshot < store_s.watermark {
        Err(DdbError::InternalServerErrorCompacted)
    } else {
        match collect_transact_actions(store_s, actions, encode_item, decode_item, snapshot) {
            Err(e) => Err(e),
            Ok((_, codes, cmps, ops)) => {
                if any_cancel_code(codes) {
                    Err(DdbError::TransactionCanceled { reasons: codes })
                } else {
                    Ok(Txn { compares: cmps, success: ops, failure: Seq::empty() })
                }
            }
        }
    }
}

/// Structural shape of a single `eval_transact_action_step` output.
proof fn lemma_eval_transact_action_step_shape(
    store: Store,
    action: DdbTransactAction,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    ts: Timestamp,
    eval_store: Store,
    eval_ts: Timestamp,
)
    requires
        eval_transact_action_step(store, action, encode_item, decode_item, ts).is_ok(),
    ensures
        ({
            let (rk, _, cmps, ops) =
                unwrap_ok(eval_transact_action_step(store, action, encode_item, decode_item, ts));
            cmps.len() == 3
                && !(eval_single_compare(cmps[0], eval_store, eval_ts) matches ComparesEval::Refused(_))
                && !(eval_single_compare(cmps[1], eval_store, eval_ts) matches ComparesEval::Refused(_))
                && !(eval_single_compare(cmps[2], eval_store, eval_ts) matches ComparesEval::Refused(_))
                && ops.len() <= 1
                && (ops.len() == 1 ==> match ops[0] {
                    Op::Put { key, .. } | Op::DeleteKey { key } => key == rk,
                    _ => false,
                })
        }),
{
    reveal(eval_transact_action_step);
}

/// Replay invariance of a single `eval_transact_action_step` when its three `ModVersion` compares hold at `commit_ts`.
proof fn lemma_eval_transact_action_step_replay(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    action: DdbTransactAction,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        eval_transact_action_step(store_s, action, encode_item, decode_item, snapshot).is_ok(),
        ({
            let (_, _, cmps0, _) = unwrap_ok(eval_transact_action_step(
                store_s,
                action,
                encode_item,
                decode_item,
                snapshot,
            ));
            cmps0.len() == 3
                && eval_single_compare(cmps0[0], store_tau, commit_ts) == ComparesEval::AllTrue
                && eval_single_compare(cmps0[1], store_tau, commit_ts) == ComparesEval::AllTrue
                && eval_single_compare(cmps0[2], store_tau, commit_ts) == ComparesEval::AllTrue
        }),
    ensures
        eval_transact_action_step(store_tau, action, encode_item, decode_item, commit_ts)
            == eval_transact_action_step(store_s, action, encode_item, decode_item, snapshot),
{
    reveal(eval_transact_action_step);
    let (rk, _, _, _) =
        unwrap_ok(eval_transact_action_step(store_s, action, encode_item, decode_item, snapshot));
    let table = match action {
        DdbTransactAction::ConditionCheck { table, .. }
        | DdbTransactAction::Put { table, .. }
        | DdbTransactAction::Update { table, .. }
        | DdbTransactAction::Delete { table, .. } => table,
    };
    let ck = catalog_key(table.tenant, table.database, table.schema, table.table_name);
    let dk = description_key(table.tenant, table.dataset_id);
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, ck, snapshot, commit_ts);
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, rk, snapshot, commit_ts);
}

/// Helper proving `collect_transact_actions` agrees between `(store_s, snapshot)` and `(store_tau, commit_ts)` once all collected compares evaluate to `AllTrue`.
proof fn lemma_collect_transact_actions_replay(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        collect_transact_actions(store_s, actions, encode_item, decode_item, snapshot).is_ok(),
        eval_compares(
            unwrap_ok(collect_transact_actions(
                store_s,
                actions,
                encode_item,
                decode_item,
                snapshot,
            ))
            .2,
            store_tau,
            commit_ts,
        ) == ComparesEval::AllTrue,
    ensures
        collect_transact_actions(store_tau, actions, encode_item, decode_item, commit_ts)
            == collect_transact_actions(store_s, actions, encode_item, decode_item, snapshot),
    decreases actions.len(),
{
    if actions.len() > 0 {
        lemma_eval_transact_action_step_shape(
            store_s,
            actions[0],
            encode_item,
            decode_item,
            snapshot,
            store_tau,
            commit_ts,
        );
        let (_rk, _code, cmps0, _ops0) = unwrap_ok(eval_transact_action_step(
            store_s,
            actions[0],
            encode_item,
            decode_item,
            snapshot,
        ));
        let rest_actions = actions.subrange(1, actions.len() as int);
        let (_rks, _codes, rest_cmps, _rest_ops) = unwrap_ok(collect_transact_actions(
            store_s,
            rest_actions,
            encode_item,
            decode_item,
            snapshot,
        ));
        let all_cmps = cmps0 + rest_cmps;

        lemma_collect_transact_actions_well_formed(
            store_s,
            rest_actions,
            encode_item,
            decode_item,
            snapshot,
            store_tau,
            commit_ts,
        );

        reveal_with_fuel(eval_compares, 4);
        assert(all_cmps[0] == cmps0[0]);
        assert(all_cmps.subrange(1, all_cmps.len() as int)[0] == cmps0[1]);
        assert(all_cmps.subrange(1, all_cmps.len() as int).subrange(1, (all_cmps.len() - 1) as int)[0]
            == cmps0[2]);
        assert(all_cmps
            .subrange(1, all_cmps.len() as int)
            .subrange(1, (all_cmps.len() - 1) as int)
            .subrange(1, (all_cmps.len() - 2) as int)
            =~= rest_cmps);
        assert(eval_single_compare(cmps0[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        assert(eval_single_compare(cmps0[1], store_tau, commit_ts) == ComparesEval::AllTrue);
        assert(eval_single_compare(cmps0[2], store_tau, commit_ts) == ComparesEval::AllTrue);
        assert(eval_compares(rest_cmps, store_tau, commit_ts) == ComparesEval::AllTrue);

        lemma_eval_transact_action_step_replay(
            store_s,
            later,
            store_tau,
            actions[0],
            encode_item,
            decode_item,
            snapshot,
            commit_ts,
        );
        lemma_collect_transact_actions_replay(
            store_s,
            later,
            store_tau,
            rest_actions,
            encode_item,
            decode_item,
            snapshot,
            commit_ts,
        );
    }
}

/// Helper: a branch of pairwise-distinct `Put` and `DeleteKey` operations passes `check_unique_branch_writes`.
proof fn lemma_ddb_point_ops_unique_branch_writes(ops: Seq<Op>)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> op_point_write_key(#[trigger] ops[i])
                != op_point_write_key(#[trigger] ops[j]),
    ensures
        check_unique_branch_writes(ops).is_none(),
{
    assert forall|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len() && op_point_write_key(#[trigger] ops[i]).is_some()
        implies !match #[trigger] ops[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
            _ => false,
        } by {
        assert(match ops[j] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        });
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !match (#[trigger] ops[i], #[trigger] ops[j]) {
            (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                crate::txn::ranges_overlap(r1, r2)
            }
            _ => false,
        } by {
        assert(match ops[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        });
    }
}

/// Helper proving `collect_transact_actions` emits only `ModVersion` compares and pairwise-distinct `Put`/`DeleteKey` ops whose keys are a subset of `rks`.
#[verifier::rlimit(40)]
proof fn lemma_collect_transact_actions_well_formed(
    store: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    ts: Timestamp,
    eval_store: Store,
    eval_ts: Timestamp,
)
    requires
        collect_transact_actions(store, actions, encode_item, decode_item, ts).is_ok(),
    ensures
        ({
            let (rks, _, cmps, ops) =
                unwrap_ok(collect_transact_actions(store, actions, encode_item, decode_item, ts));
            !(eval_compares(cmps, eval_store, eval_ts) matches ComparesEval::Refused(_))
                && (forall|i: int|
                    0 <= i < ops.len() ==> match #[trigger] ops[i] {
                        Op::Put { .. } | Op::DeleteKey { .. } => {
                            rks.contains(op_point_write_key(ops[i]).unwrap())
                        }
                        _ => false,
                    })
                && (forall|i: int, j: int|
                    0 <= i < j < ops.len() ==> op_point_write_key(#[trigger] ops[i])
                        != op_point_write_key(#[trigger] ops[j]))
                && check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, eval_store, eval_ts).is_none()
        }),
    decreases actions.len(),
{
    let (rks, _, cmps, ops) =
        unwrap_ok(collect_transact_actions(store, actions, encode_item, decode_item, ts));
    if actions.len() == 0 {
        lemma_empty_branch_valid(eval_store, eval_ts);
    } else {
        lemma_eval_transact_action_step_shape(
            store,
            actions[0],
            encode_item,
            decode_item,
            ts,
            eval_store,
            eval_ts,
        );
        let (rk0, _, cmps0, ops0) =
            unwrap_ok(eval_transact_action_step(store, actions[0], encode_item, decode_item, ts));
        let rest_actions = actions.subrange(1, actions.len() as int);
        lemma_collect_transact_actions_well_formed(
            store,
            rest_actions,
            encode_item,
            decode_item,
            ts,
            eval_store,
            eval_ts,
        );
        let (rest_rks, _, rest_cmps, rest_ops) = unwrap_ok(collect_transact_actions(
            store,
            rest_actions,
            encode_item,
            decode_item,
            ts,
        ));
        assert(!rest_rks.contains(rk0));

        // Prove `!(eval_compares(cmps0 + rest_cmps, eval_store, eval_ts) matches Refused)`.
        reveal_with_fuel(eval_compares, 4);
        assert(cmps[0] == cmps0[0]);
        assert(cmps.subrange(1, cmps.len() as int)[0] == cmps0[1]);
        assert(cmps.subrange(1, cmps.len() as int).subrange(1, (cmps.len() - 1) as int)[0]
            == cmps0[2]);
        assert(cmps
            .subrange(1, cmps.len() as int)
            .subrange(1, (cmps.len() - 1) as int)
            .subrange(1, (cmps.len() - 2) as int)
            =~= rest_cmps);

        assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => {
                rks.contains(op_point_write_key(ops[i]).unwrap())
            }
            _ => false,
        } by {
            if i < ops0.len() {
                assert(ops[i] == ops0[i]);
                assert(op_point_write_key(ops0[i]) == Some(rk0));
                assert(rks[0] == rk0);
            } else {
                let rop = rest_ops[i - ops0.len()];
                assert(ops[i] == rop);
                assert(match rop {
                    Op::Put { .. } | Op::DeleteKey { .. } => {
                        rest_rks.contains(op_point_write_key(rop).unwrap())
                    }
                    _ => false,
                });
                let k = op_point_write_key(rop).unwrap();
                let idx = choose|idx: int| 0 <= idx < rest_rks.len() && rest_rks[idx] == k;
                assert(rks[idx + 1] == k);
            }
        }

        assert forall|i: int, j: int|
            0 <= i < j < ops.len() implies op_point_write_key(#[trigger] ops[i])
            != op_point_write_key(#[trigger] ops[j]) by {
            if i < ops0.len() && j < ops0.len() {
                assert(ops0.len() <= 1);
            } else if i >= ops0.len() && j >= ops0.len() {
                assert(ops[i] == rest_ops[i - ops0.len()]);
                assert(ops[j] == rest_ops[j - ops0.len()]);
            } else {
                assert(ops[i] == ops0[i]);
                assert(op_point_write_key(ops0[i]) == Some(rk0));
                let rop = rest_ops[j - ops0.len()];
                assert(ops[j] == rop);
                assert(match rop {
                    Op::Put { .. } | Op::DeleteKey { .. } => {
                        rest_rks.contains(op_point_write_key(rop).unwrap())
                    }
                    _ => false,
                });
            }
        }

        lemma_ddb_point_ops_unique_branch_writes(ops);

        if ops0.len() == 0 {
            assert(ops =~= rest_ops);
        } else {
            assert(ops0.len() == 1);
            assert(ops[0] == ops0[0]);
            assert(ops.subrange(1, ops.len() as int) =~= rest_ops);
            reveal_with_fuel(check_atomic_targets, 2);
        }
    }
}

/// Refinement theorem for `TransactWriteItems`: duplicate keys return `ValidationException`, condition failures return `TransactionCanceledException` with exact cancellation reasons, and committed transactions refine atomic `ddb_transact_write_items_spec` at `commit_ts` (while conflicts leave `store_tau` unchanged).
pub proof fn lemma_ddb_transact_write_items_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    actions: Seq<DdbTransactAction>,
    encode_item: spec_fn(DdbItem) -> Value,
    decode_item: spec_fn(Value) -> Option<DdbItem>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        ({
            let res =
                lower_ddb_transact_write_items(store_s, actions, encode_item, decode_item, snapshot);
            if snapshot < store_s.watermark {
                res == Err::<Txn, DdbError>(DdbError::InternalServerErrorCompacted)
            } else {
                match res {
                    Err(e) => {
                        ddb_transact_write_items_spec(
                            store_s,
                            actions,
                            encode_item,
                            decode_item,
                            snapshot,
                        ) == Err((store_s, e))
                    }
                    Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                        TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                            ddb_transact_write_items_spec(
                                store_tau,
                                actions,
                                encode_item,
                                decode_item,
                                commit_ts,
                            ) == Ok(after)
                        }
                        TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                            after == store_tau
                        }
                        TxnExecResult::Refused { .. } => false,
                    },
                }
            }
        }),
{
    if let Ok(txn) =
        lower_ddb_transact_write_items(store_s, actions, encode_item, decode_item, snapshot)
    {
        lemma_collect_transact_actions_well_formed(
            store_s,
            actions,
            encode_item,
            decode_item,
            snapshot,
            store_tau,
            commit_ts,
        );
        lemma_empty_branch_valid(store_tau, commit_ts);

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            lemma_collect_transact_actions_replay(
                store_s,
                later,
                store_tau,
                actions,
                encode_item,
                decode_item,
                snapshot,
                commit_ts,
            );
        }
    }
}

} // verus!
