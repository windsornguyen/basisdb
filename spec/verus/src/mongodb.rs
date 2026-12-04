//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Formal semantics and lowering refinement proofs for MongoDB CRUD with
//! `$match` over flat documents (`insertOne`, `find`, `findOne`, `replaceOne`,
//! `updateOne`, `updateMany`, `deleteOne` and `deleteMany`) from specification 18.

use crate::completeness::{
    eval_read_reqs, identity_txn, lemma_class_create, lemma_class_point_read,
    lemma_class_range_read, lemma_class_read_dependent_write, lemma_empty_branch_valid,
    lemma_functor_identity, lemma_guarded_txn_refines, lemma_pinned_mod_version_preserves_record,
    schema_create, schema_read_dependent_write, unchanged_compares_for_reads, ReadReq, ReadVal,
    StoreOp,
};
use crate::embeddings::{
    bson_key_rank, bson_scalar_key_lt, bson_scalar_key_wf, embed_bson_key_tuple,
    lemma_mongodb_key_encoding_injective_and_ordered, BsonScalarKey,
};
use crate::indexes::{catalog_key, description_key, row_key};
use crate::keys::{
    encode_tuple_spec, lemma_encode_tuple_injective, lemma_encode_tuple_strictly_monotone,
    lemma_tuple_lt_1, lemma_tuple_lt_concat, lemma_tuple_lt_prepend, lemma_tuple_valid_concat,
    tuple_valid, KeyValueSpec,
};
use crate::txn::{
    apply_ops, apply_put_event, eval_compares, eval_single_compare, eval_txn, half_open_range,
    key_in_range, lemma_metadata_compare_never_refuses, lemma_scan_lookup_none_when_missing,
    lemma_visible_record_wf, scan_entries_lookup, scan_range, store_last_ts, store_wf,
    visible_record, visible_value, Compare, CompareTarget, ComparesEval, LiveRecord, Op, RawKey,
    Store, StoreEvent, Timestamp, Txn, TxnExecResult,
};
use crate::value::{
    bytes_lt, compare_at_path, float_is_nan, map_keys_sorted, CompareOp, CompareOutcome, FloatBits,
    PathSeg, Value, ValueKind, CANONICAL_NAN_BITS,
};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. Flat Document Model, Collection Keyspace and BSON Comparison Brackets
// ============================================================================

/// Flat BSON document represented as sorted `(field_name, BsonScalarKey)` pairs including `_id`.
pub type FlatDoc = Seq<(Seq<u8>, BsonScalarKey)>;

/// Field name `_id` (`[b'_', b'i', b'd']`).
pub open spec fn mongo_id_field() -> Seq<u8> {
    seq![b'_', b'i', b'd']
}

/// Collection descriptor in the shared catalog (`(<database>, "public", <collection>)`, `spec/18` line 46).
pub struct MongoCollection {
    pub tenant: i64,
    pub database: Seq<u8>,
    pub collection_name: Seq<u8>,
    pub dataset_id: i64,
}

/// Typed MongoDB error codes (`spec/18` Operations error table).
pub enum MongoError {
    BadValue,
    NamespaceNotFound,
    ImmutableField,
    CommandNotSupported,
    WriteConflict,
    SnapshotTooOld,
    DuplicateKey,
}

/// Extract `Ok` payload in spec/proof context without requiring `E: Debug`.
spec fn unwrap_ok<T, E>(r: Result<T, E>) -> T {
    match r {
        Ok(v) => v,
        Err(_) => arbitrary(),
    }
}

/// Lookup `field` in a `FlatDoc`.
pub open spec fn flat_doc_lookup(doc: FlatDoc, field: Seq<u8>) -> Option<BsonScalarKey>
    decreases doc.len(),
{
    if doc.len() == 0 {
        None
    } else if doc[0].0 == field {
        Some(doc[0].1)
    } else {
        flat_doc_lookup(doc.subrange(1, doc.len() as int), field)
    }
}

/// Insert or replace `field -> val` in a sorted `FlatDoc`.
pub open spec fn flat_doc_put(doc: FlatDoc, field: Seq<u8>, val: BsonScalarKey) -> FlatDoc
    decreases doc.len(),
{
    if doc.len() == 0 {
        seq![(field, val)]
    } else if doc[0].0 == field {
        seq![(field, val)] + doc.subrange(1, doc.len() as int)
    } else if bytes_lt(field, doc[0].0) {
        seq![(field, val)] + doc
    } else {
        seq![doc[0]] + flat_doc_put(doc.subrange(1, doc.len() as int), field, val)
    }
}

/// Remove `field` from a `FlatDoc` if present.
pub open spec fn flat_doc_remove(doc: FlatDoc, field: Seq<u8>) -> FlatDoc
    decreases doc.len(),
{
    if doc.len() == 0 {
        Seq::empty()
    } else if doc[0].0 == field {
        doc.subrange(1, doc.len() as int)
    } else {
        seq![doc[0]] + flat_doc_remove(doc.subrange(1, doc.len() as int), field)
    }
}

/// Well-formedness of a flat document: sorted unique field names, present `_id`, and valid scalar keys.
pub open spec fn flat_doc_wf(doc: FlatDoc) -> bool {
    map_keys_sorted(Seq::new(doc.len(), |i: int| (doc[i].0, Value::Null)))
        && flat_doc_lookup(doc, mongo_id_field()).is_some()
        && (forall|i: int| 0 <= i < doc.len() ==> #[trigger] bson_scalar_key_wf(doc[i].1))
}

/// Encoded row key `(tenant, 2, dataset_id, 0, bson_key_tuple(_id)...)` for a document's `_id`.
pub open spec fn mongo_doc_row_key(col: MongoCollection, id: BsonScalarKey) -> RawKey {
    row_key(col.tenant, col.dataset_id, embed_bson_key_tuple(id))
}

/// Half-open byte range `[(tenant, 2, id, 0), (tenant, 2, id, 1))` scanning every document in `col` (`spec/18` line 185).
#[verifier::opaque]
pub open spec fn mongo_collection_row_range(col: MongoCollection) -> crate::txn::KeyRange {
    let start = encode_tuple_spec(seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
        KeyValueSpec::Int(0),
    ]);
    let end = encode_tuple_spec(seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
        KeyValueSpec::Int(1),
    ]);
    half_open_range(start, end)
}

/// Every well-formed `_id`'s `mongo_doc_row_key` lies inside `mongo_collection_row_range(col)`.
pub proof fn lemma_mongo_doc_key_in_collection_range(col: MongoCollection, id: BsonScalarKey)
    requires
        bson_scalar_key_wf(id),
    ensures
        key_in_range(mongo_doc_row_key(col, id), mongo_collection_row_range(col)),
{
    reveal(crate::indexes::row_key);
    reveal(mongo_collection_row_range);
    lemma_mongodb_key_encoding_injective_and_ordered(id, id);
    let base_prefix = seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
    ];
    let kt = embed_bson_key_tuple(id);
    let t_lo = base_prefix + seq![KeyValueSpec::Int(0)];
    let t_hi = base_prefix + seq![KeyValueSpec::Int(1)];
    let t_doc = crate::indexes::row_tuple(col.tenant, col.dataset_id, kt);
    assert(t_lo =~= seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
        KeyValueSpec::Int(0),
    ]);
    assert(t_hi =~= seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
        KeyValueSpec::Int(1),
    ]);
    assert(t_doc =~= t_lo + kt);
    assert(t_doc =~= base_prefix + (seq![KeyValueSpec::Int(0)] + kt));
    assert(tuple_valid(kt) && tuple_valid(t_lo) && tuple_valid(t_hi));
    lemma_tuple_valid_concat(t_lo, kt);
    lemma_tuple_lt_prepend(t_lo, kt, kt);
    lemma_tuple_lt_1(KeyValueSpec::Int(0), KeyValueSpec::Int(1));
    lemma_tuple_lt_concat(
        seq![KeyValueSpec::Int(0)],
        kt,
        seq![KeyValueSpec::Int(1)],
        Seq::empty(),
    );
    assert(seq![KeyValueSpec::Int(1)] + Seq::<KeyValueSpec>::empty() =~= seq![KeyValueSpec::Int(1)]);
    lemma_tuple_lt_prepend(base_prefix, seq![KeyValueSpec::Int(0)] + kt, seq![KeyValueSpec::Int(1)]);
    lemma_encode_tuple_strictly_monotone(t_lo, t_doc);
    lemma_encode_tuple_strictly_monotone(t_doc, t_hi);
}

/// `mongo_doc_row_key` is injective on well-formed BSON `_id` scalars within any collection.
proof fn lemma_mongo_doc_row_key_injective(col: MongoCollection, a: BsonScalarKey, b: BsonScalarKey)
    requires
        bson_scalar_key_wf(a),
        bson_scalar_key_wf(b),
    ensures
        (mongo_doc_row_key(col, a) == mongo_doc_row_key(col, b)) <==> (a == b),
{
    reveal(crate::indexes::row_key);
    let pref = seq![
        KeyValueSpec::Int(col.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(col.dataset_id),
        KeyValueSpec::Int(0),
    ];
    let ka = embed_bson_key_tuple(a);
    let kb = embed_bson_key_tuple(b);
    let ra = crate::indexes::row_tuple(col.tenant, col.dataset_id, ka);
    let rb = crate::indexes::row_tuple(col.tenant, col.dataset_id, kb);
    assert(ra =~= pref + ka && rb =~= pref + kb);
    assert(tuple_valid(pref) && tuple_valid(ka) && tuple_valid(kb));
    lemma_tuple_valid_concat(pref, ka);
    lemma_tuple_valid_concat(pref, kb);
    lemma_mongodb_key_encoding_injective_and_ordered(a, b);
    lemma_encode_tuple_injective(ra, rb);
    assert(ra.subrange(4, ra.len() as int) =~= ka);
    assert(rb.subrange(4, rb.len() as int) =~= kb);
}

/// Every scalar returned by `flat_doc_lookup` on a document with well-formed scalar values is well-formed.
proof fn lemma_flat_doc_lookup_wf(doc: FlatDoc, field: Seq<u8>)
    requires
        forall|i: int| 0 <= i < doc.len() ==> #[trigger] bson_scalar_key_wf(doc[i].1),
        flat_doc_lookup(doc, field).is_some(),
    ensures
        bson_scalar_key_wf(flat_doc_lookup(doc, field).unwrap()),
    decreases doc.len(),
{
    if doc[0].0 == field {
        assert(bson_scalar_key_wf(doc[0].1));
    } else {
        let rest = doc.subrange(1, doc.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies #[trigger] bson_scalar_key_wf(rest[i].1) by {
            assert(rest[i] == doc[i + 1]);
        }
        lemma_flat_doc_lookup_wf(rest, field);
    }
}

// ============================================================================
// 2. `$match` Predicate Language Over Flat Documents (`spec/18` lines 138-140 & 176-178)
// ============================================================================

/// BSON type bracket for MongoDB ordering operators (`$gt`, `$gte`, `$lt`, `$lte`).
pub open spec fn bson_type_bracket(k: BsonScalarKey) -> i64 {
    match k {
        // Numbers (`NaN`, `-Inf`, `FiniteNum`, `+Inf`) share the numeric bracket (`2`), with `NaN < -Inf < Finite < +Inf` in BSON order!
        BsonScalarKey::NaN
        | BsonScalarKey::NegInf
        | BsonScalarKey::FiniteNum(_)
        | BsonScalarKey::PosInf => 2,
        other => bson_key_rank(other),
    }
}

/// `$match` expression AST over flat documents.
pub enum MongoMatch {
    Eq { field: Seq<u8>, target: BsonScalarKey },
    Ne { field: Seq<u8>, target: BsonScalarKey },
    Lt { field: Seq<u8>, target: BsonScalarKey },
    Le { field: Seq<u8>, target: BsonScalarKey },
    Gt { field: Seq<u8>, target: BsonScalarKey },
    Ge { field: Seq<u8>, target: BsonScalarKey },
    In { field: Seq<u8>, targets: Seq<BsonScalarKey> },
    Nin { field: Seq<u8>, targets: Seq<BsonScalarKey> },
    Exists { field: Seq<u8>, should_exist: bool },
    TypeRank { field: Seq<u8>, expected_rank: i64 },
    And(Box<MongoMatch>, Box<MongoMatch>),
    Or(Box<MongoMatch>, Box<MongoMatch>),
    Not(Box<MongoMatch>),
    Nor(Seq<MongoMatch>),
}

/// Evaluate MongoDB field equality (`{ field: target }`), where `Null` matches both explicit `Null` and an absent field.
pub open spec fn eval_mongo_eq_field(
    doc: FlatDoc,
    field: Seq<u8>,
    target: BsonScalarKey,
) -> bool {
    match flat_doc_lookup(doc, field) {
        Some(v) => v == target,
        None => target == BsonScalarKey::Null,
    }
}

/// Evaluate a `$match` predicate against `doc` using MongoDB's BSON type-bracketing and null/absent rules.
pub open spec fn eval_mongo_match(pred: MongoMatch, doc: FlatDoc) -> bool
    decreases pred,
{
    match pred {
        MongoMatch::Eq { field, target } => eval_mongo_eq_field(doc, field, target),
        MongoMatch::Ne { field, target } => !eval_mongo_eq_field(doc, field, target),
        MongoMatch::Lt { field, target } => match flat_doc_lookup(doc, field) {
            Some(v) => match (v, target) {
                (BsonScalarKey::NaN, _) | (_, BsonScalarKey::NaN) => false,
                (BsonScalarKey::MaxKey, BsonScalarKey::MaxKey) => false,
                (_, BsonScalarKey::MaxKey) => true,
                _ => bson_type_bracket(v) == bson_type_bracket(target) && bson_scalar_key_lt(v, target),
            },
            None => target == BsonScalarKey::MaxKey,
        },
        MongoMatch::Le { field, target } => match flat_doc_lookup(doc, field) {
            Some(v) => match (v, target) {
                (BsonScalarKey::NaN, BsonScalarKey::NaN) => true,
                (BsonScalarKey::NaN, _) | (_, BsonScalarKey::NaN) => false,
                (_, BsonScalarKey::MaxKey) => true,
                _ => bson_type_bracket(v) == bson_type_bracket(target)
                    && (v == target || bson_scalar_key_lt(v, target)),
            },
            None => target == BsonScalarKey::Null || target == BsonScalarKey::MaxKey,
        },
        MongoMatch::Gt { field, target } => match flat_doc_lookup(doc, field) {
            Some(v) => match (v, target) {
                (BsonScalarKey::NaN, _) | (_, BsonScalarKey::NaN) => false,
                (BsonScalarKey::MinKey, BsonScalarKey::MinKey) => false,
                (_, BsonScalarKey::MinKey) => true,
                _ => bson_type_bracket(v) == bson_type_bracket(target) && bson_scalar_key_lt(target, v),
            },
            None => target == BsonScalarKey::MinKey,
        },
        MongoMatch::Ge { field, target } => match flat_doc_lookup(doc, field) {
            Some(v) => match (v, target) {
                (BsonScalarKey::NaN, BsonScalarKey::NaN) => true,
                (BsonScalarKey::NaN, _) | (_, BsonScalarKey::NaN) => false,
                (_, BsonScalarKey::MinKey) => true,
                _ => bson_type_bracket(v) == bson_type_bracket(target)
                    && (v == target || bson_scalar_key_lt(target, v)),
            },
            None => target == BsonScalarKey::Null || target == BsonScalarKey::MinKey,
        },
        MongoMatch::In { field, targets } => exists|i: int|
            0 <= i < targets.len()
                && eval_mongo_eq_field(doc, field, #[trigger] targets[i]),
        MongoMatch::Nin { field, targets } => !(exists|i: int|
            0 <= i < targets.len()
                && eval_mongo_eq_field(doc, field, #[trigger] targets[i])),
        MongoMatch::Exists { field, should_exist } => {
            flat_doc_lookup(doc, field).is_some() == should_exist
        }
        MongoMatch::TypeRank { field, expected_rank } => match flat_doc_lookup(doc, field) {
            Some(v) => bson_key_rank(v) == expected_rank,
            None => false,
        },
        MongoMatch::And(a, b) => eval_mongo_match(*a, doc) && eval_mongo_match(*b, doc),
        MongoMatch::Or(a, b) => eval_mongo_match(*a, doc) || eval_mongo_match(*b, doc),
        MongoMatch::Not(inner) => !eval_mongo_match(*inner, doc),
        MongoMatch::Nor(list) => eval_mongo_nor(list, doc),
    }
}

/// Helper evaluating `$nor` across `list` with structural termination.
pub open spec fn eval_mongo_nor(list: Seq<MongoMatch>, doc: FlatDoc) -> bool
    decreases list,
{
    if list.len() == 0 {
        true
    } else {
        !eval_mongo_match(list[0], doc) && eval_mongo_nor(list.subrange(1, list.len() as int), doc)
    }
}

/// Counterexample: specification 07 lines 170-174 lowers MongoDB `updateOne({_id: 7, qty: {$gte: 5}}, ...)` directly to core `Compare(field(k, .qty) >= 5)`, which disagrees with MongoDB on both `NaN` (`True` vs `false`) and `Str` (`Refused` error vs clean `false` non-match), vindicating specification 18 line 177!
pub proof fn lemma_spec07_mongodb_field_compare_mismatch_counterexample()
    ensures
        // 1. On `qty = Double(NaN)`, core `compare_at_path(..., GreaterEqual, Int(5))` is `True` (NaN > +Inf > 5), whereas MongoDB `$gte: 5` is `false` because ordering predicates against non-`NaN` return `false` on `NaN`.
        ({
            let qty_field: Seq<u8> = seq![b'q', b't', b'y'];
            let core_nan_doc = Value::Map(seq![(
                qty_field,
                Value::Float(FloatBits { bits: CANONICAL_NAN_BITS }),
            )]);
            let mongo_nan_doc: FlatDoc = seq![
                (mongo_id_field(), BsonScalarKey::FiniteNum(crate::keys::KeyDecimalSpec::NonZero { neg: false, exp: 0, digits: seq![7u8] })),
                (qty_field, BsonScalarKey::NaN),
            ];
            let target_five = BsonScalarKey::FiniteNum(crate::keys::KeyDecimalSpec::NonZero {
                neg: false,
                exp: 0,
                digits: seq![5u8],
            });
            compare_at_path(
                core_nan_doc,
                seq![PathSeg::Key(qty_field)],
                CompareOp::GreaterEqual,
                Value::Int(5),
            ) == CompareOutcome::True
                && !eval_mongo_match(
                    MongoMatch::Ge { field: qty_field, target: target_five },
                    mongo_nan_doc,
                )
        }),
        // 2. On `qty = String("abc")`, core `compare_at_path(..., GreaterEqual, Int(5))` refuses with `UnorderedCompare { Str, Int }`, whereas MongoDB `$gte: 5` evaluates cleanly to `false` (matched 0)!
        ({
            let qty_field: Seq<u8> = seq![b'q', b't', b'y'];
            let core_str_doc = Value::Map(seq![(qty_field, Value::Str(seq![b'a']))]);
            let mongo_str_doc: FlatDoc = seq![
                (mongo_id_field(), BsonScalarKey::FiniteNum(crate::keys::KeyDecimalSpec::NonZero { neg: false, exp: 0, digits: seq![7u8] })),
                (qty_field, BsonScalarKey::String(seq![b'a'])),
            ];
            let target_five = BsonScalarKey::FiniteNum(crate::keys::KeyDecimalSpec::NonZero {
                neg: false,
                exp: 0,
                digits: seq![5u8],
            });
            compare_at_path(
                core_str_doc,
                seq![PathSeg::Key(qty_field)],
                CompareOp::GreaterEqual,
                Value::Int(5),
            ) == (CompareOutcome::Refused { left: ValueKind::Str, right: ValueKind::Int })
                && !eval_mongo_match(
                    MongoMatch::Ge { field: qty_field, target: target_five },
                    mongo_str_doc,
                )
        }),
{
    let qty_field: Seq<u8> = seq![b'q', b't', b'y'];
    let path = seq![PathSeg::Key(qty_field)];
    reveal_with_fuel(crate::value::resolve_path, 2);
    reveal_with_fuel(crate::value::map_lookup, 2);
    assert(path.subrange(1, 1) =~= Seq::<PathSeg>::empty());

    assert((CANONICAL_NAN_BITS >> 52u64) & 0x7ffu64 == 0x7ffu64) by (bit_vector);
    assert((CANONICAL_NAN_BITS & 0x000f_ffff_ffff_ffffu64) != 0u64) by (bit_vector);
    assert(float_is_nan(CANONICAL_NAN_BITS));
    crate::value::lemma_nan_greater_than_finite(CANONICAL_NAN_BITS, Value::Int(5));

    let id_pair = (
        mongo_id_field(),
        BsonScalarKey::FiniteNum(crate::keys::KeyDecimalSpec::NonZero {
            neg: false,
            exp: 0,
            digits: seq![7u8],
        }),
    );
    let mongo_nan_doc: FlatDoc = seq![id_pair, (qty_field, BsonScalarKey::NaN)];
    let mongo_str_doc: FlatDoc = seq![id_pair, (qty_field, BsonScalarKey::String(seq![b'a']))];
    reveal_with_fuel(flat_doc_lookup, 3);
    assert(mongo_id_field()[0] != qty_field[0]);
    assert(mongo_nan_doc.subrange(1, 2) =~= seq![(qty_field, BsonScalarKey::NaN)]);
    assert(mongo_str_doc.subrange(1, 2) =~= seq![(qty_field, BsonScalarKey::String(seq![b'a']))]);
}

// ============================================================================
// 3. Flat Document Update Operators and CRUD Reference Semantics
// ============================================================================

/// Update operator over flat documents (`$set` and `$unset`, refusing `_id` edits with error 66 `ImmutableField`).
pub enum MongoUpdateOp {
    Set { field: Seq<u8>, val: BsonScalarKey },
    Unset { field: Seq<u8> },
}

/// Apply a list of `MongoUpdateOp`s to `doc`, validating scalar well-formedness and refusing `_id` changes with `ImmutableField` (allowing `$set` of `_id` to its existing value as a no-op).
pub open spec fn apply_mongo_updates(
    doc: FlatDoc,
    updates: Seq<MongoUpdateOp>,
) -> Result<FlatDoc, MongoError>
    decreases updates.len(),
{
    if updates.len() == 0 {
        Ok(doc)
    } else {
        let step = match updates[0] {
            MongoUpdateOp::Set { field, val } => {
                if !bson_scalar_key_wf(val) {
                    Err(MongoError::BadValue)
                } else if field == mongo_id_field() {
                    if flat_doc_lookup(doc, mongo_id_field()) == Some(val) {
                        Ok(doc)
                    } else {
                        Err(MongoError::ImmutableField)
                    }
                } else {
                    Ok(flat_doc_put(doc, field, val))
                }
            }
            MongoUpdateOp::Unset { field } => {
                if field == mongo_id_field() {
                    Err(MongoError::ImmutableField)
                } else {
                    Ok(flat_doc_remove(doc, field))
                }
            }
        };
        match step {
            Err(e) => Err(e),
            Ok(mid) => apply_mongo_updates(mid, updates.subrange(1, updates.len() as int)),
        }
    }
}

/// Well-formedness of a `replaceOne` replacement document (sorted unique keys and well-formed scalar values, `_id` optional).
pub open spec fn flat_replacement_wf(doc: FlatDoc) -> bool {
    map_keys_sorted(Seq::new(doc.len(), |i: int| (doc[i].0, Value::Null)))
        && (forall|i: int| 0 <= i < doc.len() ==> #[trigger] bson_scalar_key_wf(doc[i].1))
}

/// Read-only absence-check transaction for a missing collection: commits no writes iff the missing catalog or description key remains absent at `commit_ts`.
pub open spec fn missing_collection_txn(
    store_s: Store,
    col: MongoCollection,
    snapshot: Timestamp,
) -> Txn {
    let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
    let ck = catalog_key(col.tenant, col.database, pub_schema, col.collection_name);
    let dk = description_key(col.tenant, col.dataset_id);
    let absent_key = if visible_record(store_s, ck, snapshot).is_none() { ck } else { dk };
    Txn {
        compares: seq![Compare::Point {
            key: absent_key,
            target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
        }],
        success: Seq::empty(),
        failure: Seq::empty(),
    }
}

/// Read catalog + description versions for a MongoDB collection (`(<database>, "public", <collection>)`).
pub open spec fn read_mongo_collection_versions(
    store: Store,
    col: MongoCollection,
    ts: Timestamp,
) -> Option<(Timestamp, Timestamp)> {
    let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
    let ck = catalog_key(col.tenant, col.database, pub_schema, col.collection_name);
    let dk = description_key(col.tenant, col.dataset_id);
    match (visible_record(store, ck, ts), visible_record(store, dk, ts)) {
        (Some(cr), Some(dr)) => Some((cr.mod_ts, dr.mod_ts)),
        _ => None,
    }
}

/// Filter scanned `(RawKey, LiveRecord)` entries down to decoded `FlatDoc`s matching `pred`.
pub open spec fn filter_matching_docs(
    entries: Seq<(RawKey, LiveRecord)>,
    pred: MongoMatch,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
) -> Seq<(RawKey, FlatDoc, Timestamp)>
    decreases entries.len(),
{
    if entries.len() == 0 {
        Seq::empty()
    } else {
        let rest = filter_matching_docs(
            entries.subrange(1, entries.len() as int),
            pred,
            decode_doc,
        );
        match decode_doc(entries[0].1.value) {
            Some(doc) => {
                if eval_mongo_match(pred, doc) {
                    seq![(entries[0].0, doc, entries[0].1.mod_ts)] + rest
                } else {
                    rest
                }
            }
            None => rest,
        }
    }
}

/// Abstract `find(pred)` semantics at `ts`: returns all matching documents in `_id` key order.
pub open spec fn mongo_find_spec(
    store: Store,
    col: MongoCollection,
    pred: MongoMatch,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    ts: Timestamp,
) -> Result<Seq<FlatDoc>, MongoError> {
    if ts < store.watermark {
        Err(MongoError::SnapshotTooOld)
    } else if read_mongo_collection_versions(store, col, ts).is_none() {
        // Reading a non-existent collection in MongoDB `find` returns an empty result set.
        Ok(Seq::empty())
    } else {
        let scanned = scan_range(store, mongo_collection_row_range(col), ts);
        let matched = filter_matching_docs(scanned, pred, decode_doc);
        Ok(Seq::new(matched.len(), |i: int| matched[i].1))
    }
}

/// Abstract `findOne({_id: target_id})` point-seek plan (Planner Rule 1, `spec/18` line 185).
pub open spec fn lower_mongo_find_by_id(
    store_s: Store,
    col: MongoCollection,
    target_id: BsonScalarKey,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
) -> Result<Option<FlatDoc>, MongoError> {
    if snapshot < store_s.watermark {
        Err(MongoError::SnapshotTooOld)
    } else if read_mongo_collection_versions(store_s, col, snapshot).is_none() {
        Ok(None)
    } else {
        match visible_value(store_s, mongo_doc_row_key(col, target_id), snapshot) {
            None => Ok(None),
            Some(v) => Ok(decode_doc(v)),
        }
    }
}

/// Planner Rule 1 soundness: when every stored row at `mongo_doc_row_key(col, id)` decodes to a document with `_id == id`, `lower_mongo_find_by_id` agrees with `mongo_find_spec` on `Eq { field: "_id", target: target_id }`!
pub proof fn lemma_mongo_find_by_id_matches_collection_scan(
    store_s: Store,
    col: MongoCollection,
    target_id: BsonScalarKey,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
)
    requires
        bson_scalar_key_wf(target_id),
        // Collection key-integrity invariant: every live row in `mongo_collection_row_range(col)` at `rk` decodes to a `doc` whose `_id` encodes to `rk`.
        forall|rk: RawKey|
            key_in_range(rk, mongo_collection_row_range(col)) ==> match #[trigger] visible_value(
                store_s,
                rk,
                snapshot,
            ) {
                Some(v) => match decode_doc(v) {
                    Some(doc) => match flat_doc_lookup(doc, mongo_id_field()) {
                        Some(doc_id) => bson_scalar_key_wf(doc_id) && rk == mongo_doc_row_key(col, doc_id),
                        None => false,
                    },
                    None => false,
                },
                None => true,
            },
    ensures
        match (
            lower_mongo_find_by_id(store_s, col, target_id, decode_doc, snapshot),
            mongo_find_spec(
                store_s,
                col,
                MongoMatch::Eq { field: mongo_id_field(), target: target_id },
                decode_doc,
                snapshot,
            ),
        ) {
            (Err(e1), Err(e2)) => e1 == e2,
            (Ok(None), Ok(docs)) => docs.len() == 0,
            (Ok(Some(doc)), Ok(docs)) => docs == seq![doc],
            _ => false,
        },
{
    let trk = mongo_doc_row_key(col, target_id);
    lemma_mongodb_key_encoding_injective_and_ordered(target_id, target_id);
    lemma_class_point_read(store_s, trk, snapshot);
    if snapshot >= store_s.watermark && read_mongo_collection_versions(store_s, col, snapshot).is_some() {
        reveal(mongo_collection_row_range);
        let start = encode_tuple_spec(seq![
            KeyValueSpec::Int(col.tenant),
            KeyValueSpec::Int(2),
            KeyValueSpec::Int(col.dataset_id),
            KeyValueSpec::Int(0),
        ]);
        let end = encode_tuple_spec(seq![
            KeyValueSpec::Int(col.tenant),
            KeyValueSpec::Int(2),
            KeyValueSpec::Int(col.dataset_id),
            KeyValueSpec::Int(1),
        ]);
        let scanned = scan_range(store_s, mongo_collection_row_range(col), snapshot);
        lemma_mongo_doc_key_in_collection_range(col, target_id);
        lemma_class_range_read(store_s, start, end, snapshot, trk);
        lemma_filter_unique_id_match(
            store_s,
            col,
            target_id,
            trk,
            scanned,
            decode_doc,
            snapshot,
        );
    }
}

/// Inductive helper showing `filter_matching_docs` over `scanned` finds `trk` and nothing else when matching `_id == target_id`.
proof fn lemma_filter_unique_id_match(
    store_s: Store,
    col: MongoCollection,
    target_id: BsonScalarKey,
    trk: RawKey,
    entries: Seq<(RawKey, LiveRecord)>,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
)
    requires
        bson_scalar_key_wf(target_id),
        trk == mongo_doc_row_key(col, target_id),
        crate::txn::scan_entries_sorted(entries),
        forall|i: int|
            0 <= i < entries.len() ==> {
                let rk = (#[trigger] entries[i]).0;
                key_in_range(rk, mongo_collection_row_range(col))
                    && visible_record(store_s, rk, snapshot) == Some(entries[i].1)
            },
        forall|rk: RawKey|
            key_in_range(rk, mongo_collection_row_range(col)) ==> match #[trigger] visible_value(
                store_s,
                rk,
                snapshot,
            ) {
                Some(v) => match decode_doc(v) {
                    Some(doc) => match flat_doc_lookup(doc, mongo_id_field()) {
                        Some(doc_id) => bson_scalar_key_wf(doc_id) && rk == mongo_doc_row_key(col, doc_id),
                        None => false,
                    },
                    None => false,
                },
                None => true,
            },
    ensures
        ({
            let pred = MongoMatch::Eq { field: mongo_id_field(), target: target_id };
            let matched = filter_matching_docs(entries, pred, decode_doc);
            let out_docs = Seq::new(matched.len(), |i: int| matched[i].1);
            match scan_entries_lookup(entries, trk) {
                None => out_docs.len() == 0,
                Some(rec) => out_docs == seq![decode_doc(rec.value).unwrap()],
            }
        }),
    decreases entries.len(),
{
    let pred = MongoMatch::Eq { field: mongo_id_field(), target: target_id };
    if entries.len() == 0 {
    } else {
        let head = entries[0];
        let rest = entries.subrange(1, entries.len() as int);
        assert(crate::txn::scan_entries_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i].0,
                #[trigger] rest[j].0,
            ) by {
                assert(rest[i] == entries[i + 1]);
                assert(rest[j] == entries[j + 1]);
            }
        }
        assert forall|i: int| 0 <= i < rest.len() implies {
            let rk = (#[trigger] rest[i]).0;
            key_in_range(rk, mongo_collection_row_range(col))
                && visible_record(store_s, rk, snapshot) == Some(rest[i].1)
        } by {
            assert(rest[i] == entries[i + 1]);
        }
        lemma_filter_unique_id_match(store_s, col, target_id, trk, rest, decode_doc, snapshot);

        assert(key_in_range(head.0, mongo_collection_row_range(col)));
        assert(visible_value(store_s, head.0, snapshot) == Some(head.1.value));
        let doc = decode_doc(head.1.value).unwrap();
        let doc_id = flat_doc_lookup(doc, mongo_id_field()).unwrap();
        assert(head.0 == mongo_doc_row_key(col, doc_id));

        lemma_mongo_doc_row_key_injective(col, doc_id, target_id);
        if head.0 == trk {
            assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).0 != trk by {
                assert(rest[i] == entries[i + 1]);
                assert(bytes_lt(entries[0].0, entries[i + 1].0));
                if entries[i + 1].0 == trk {
                    crate::value::lemma_bytes_lt_irreflexive(trk);
                }
            }
            lemma_scan_lookup_none_when_missing(rest, trk);
            assert(eval_mongo_match(pred, doc));
        } else {
            assert(doc_id != target_id);
        }
    }
}

/// Abstract atomic `insertOne` semantics on `store` at `commit_ts` (`spec/18` lines 119 & 126-129).
pub open spec fn mongo_insert_one_spec(
    store: Store,
    col: MongoCollection,
    doc: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
    commit_ts: Timestamp,
) -> Result<Store, (Store, MongoError)> {
    if read_mongo_collection_versions(store, col, commit_ts).is_none() {
        Err((store, MongoError::NamespaceNotFound))
    } else if !flat_doc_wf(doc) {
        Err((store, MongoError::BadValue))
    } else {
        let id = flat_doc_lookup(doc, mongo_id_field()).unwrap();
        let rk = mongo_doc_row_key(col, id);
        if visible_record(store, rk, commit_ts).is_some() {
            Err((store, MongoError::DuplicateKey))
        } else {
            Ok(apply_put_event(store, rk, encode_doc(doc), commit_ts))
        }
    }
}

/// Lower `insertOne`: checks `_id` at `snapshot` (`11000 DuplicateKey` if already present, `spec/18` line 127) and lowers to `Create` (`CreateVersion(rk) == 0`, returning `112 WriteConflict` if taken concurrently after `snapshot`).
pub open spec fn lower_mongo_insert_one(
    store_s: Store,
    col: MongoCollection,
    doc: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
    snapshot: Timestamp,
) -> Result<Txn, MongoError> {
    if snapshot < store_s.watermark {
        Err(MongoError::SnapshotTooOld)
    } else {
        match read_mongo_collection_versions(store_s, col, snapshot) {
            None => Err(MongoError::NamespaceNotFound),
            Some((c_mod, d_mod)) => {
                if !flat_doc_wf(doc) {
                    Err(MongoError::BadValue)
                } else {
                    let id = flat_doc_lookup(doc, mongo_id_field()).unwrap();
                    let rk = mongo_doc_row_key(col, id);
                    if visible_record(store_s, rk, snapshot).is_some() {
                        Err(MongoError::DuplicateKey)
                    } else {
                        let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
                        Ok(Txn {
                            compares: seq![
                                Compare::Point {
                                    key: catalog_key(
                                        col.tenant,
                                        col.database,
                                        pub_schema,
                                        col.collection_name,
                                    ),
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: c_mod,
                                    },
                                },
                                Compare::Point {
                                    key: description_key(col.tenant, col.dataset_id),
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: d_mod,
                                    },
                                },
                                Compare::Point {
                                    key: rk,
                                    target: CompareTarget::CreateVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: 0,
                                    },
                                },
                            ],
                            success: seq![Op::Put { key: rk, value: encode_doc(doc) }],
                            failure: Seq::empty(),
                        })
                    }
                }
            }
        }
    }
}

/// Build catalog + description `ModVersion` guards for a MongoDB collection.
spec fn mongo_collection_version_compares(
    col: MongoCollection,
    c_mod: Timestamp,
    d_mod: Timestamp,
) -> Seq<Compare> {
    let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
    seq![
        Compare::Point {
            key: catalog_key(col.tenant, col.database, pub_schema, col.collection_name),
            target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: c_mod },
        },
        Compare::Point {
            key: description_key(col.tenant, col.dataset_id),
            target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: d_mod },
        },
    ]
}

/// Collection-metadata `ModVersion` guards never refuse, and when both hold at `commit_ts`, `col` still exists with `(c_mod, d_mod)` at `commit_ts`.
proof fn lemma_mongo_collection_guards_hold(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    col: MongoCollection,
    c_mod: Timestamp,
    d_mod: Timestamp,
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
        read_mongo_collection_versions(store_s, col, snapshot) == Some((c_mod, d_mod)),
    ensures
        ({
            let guards = mongo_collection_version_compares(col, c_mod, d_mod);
            (forall|i: int|
                0 <= i < guards.len()
                    ==> !(eval_single_compare(#[trigger] guards[i], store_tau, commit_ts)
                        matches ComparesEval::Refused(_)))
                && (eval_compares(guards, store_tau, commit_ts) == ComparesEval::AllTrue
                    ==> read_mongo_collection_versions(store_tau, col, commit_ts)
                        == Some((c_mod, d_mod)))
        }),
{
    let guards = mongo_collection_version_compares(col, c_mod, d_mod);
    assert forall|i: int| 0 <= i < guards.len() implies !(eval_single_compare(
        #[trigger] guards[i],
        store_tau,
        commit_ts,
    ) matches ComparesEval::Refused(_)) by {
        lemma_metadata_compare_never_refuses(guards[i], store_tau, commit_ts);
    }
    crate::txn::lemma_eval_compares_all_true_iff(guards, store_tau, commit_ts);
    if eval_compares(guards, store_tau, commit_ts) == ComparesEval::AllTrue {
        let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
        let ck = catalog_key(col.tenant, col.database, pub_schema, col.collection_name);
        let dk = description_key(col.tenant, col.dataset_id);
        assert(eval_single_compare(guards[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        assert(eval_single_compare(guards[1], store_tau, commit_ts) == ComparesEval::AllTrue);
        lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, ck, snapshot, commit_ts);
        lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
    }
}

/// Refinement theorem for `insertOne`: pre-existing `_id` returns `DuplicateKey`, and committed writes refine `mongo_insert_one_spec` at `commit_ts` (while racing inserts leave `store_tau` unchanged for `WriteConflict`).
pub proof fn lemma_mongo_insert_one_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    col: MongoCollection,
    doc: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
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
        match lower_mongo_insert_one(store_s, col, doc, encode_doc, snapshot) {
            Err(MongoError::SnapshotTooOld) => snapshot < store_s.watermark,
            Err(e) => {
                mongo_insert_one_spec(store_s, col, doc, encode_doc, snapshot)
                    == Err((store_s, e))
            }
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    mongo_insert_one_spec(store_tau, col, doc, encode_doc, commit_ts) == Ok(after)
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            },
        },
{
    if let Ok(txn) = lower_mongo_insert_one(store_s, col, doc, encode_doc, snapshot) {
        let (c_mod, d_mod) = read_mongo_collection_versions(store_s, col, snapshot).unwrap();
        let id = flat_doc_lookup(doc, mongo_id_field()).unwrap();
        lemma_flat_doc_lookup_wf(doc, mongo_id_field());
        lemma_mongodb_key_encoding_injective_and_ordered(id, id);
        lemma_mongo_doc_key_in_collection_range(col, id);
        let rk = mongo_doc_row_key(col, id);
        let guards = mongo_collection_version_compares(col, c_mod, d_mod);
        let base = schema_create(rk, encode_doc(doc));
        assert(txn.compares =~= guards + base.compares);
        lemma_mongo_collection_guards_hold(
            store_s, later, store_tau, col, c_mod, d_mod, snapshot, commit_ts,
        );
        lemma_empty_branch_valid(store_tau, commit_ts);
        lemma_guarded_txn_refines(guards, base, txn, store_tau, commit_ts);
        lemma_class_create(store_tau, rk, encode_doc(doc), commit_ts, rk);
    }
}

/// Build update operations across matched `(rk, doc, _)` entries (`limit_one == true` for `updateOne`, `false` for `updateMany`).
pub open spec fn build_mongo_update_ops(
    matched: Seq<(RawKey, FlatDoc, Timestamp)>,
    updates: Seq<MongoUpdateOp>,
    encode_doc: spec_fn(FlatDoc) -> Value,
    limit_one: bool,
) -> Result<(Seq<Op>, nat), MongoError>
    decreases matched.len(),
{
    if matched.len() == 0 {
        Ok((Seq::empty(), 0nat))
    } else if limit_one {
        match apply_mongo_updates(matched[0].1, updates) {
            Err(e) => Err(e),
            Ok(new_doc) => Ok((
                seq![Op::Put { key: matched[0].0, value: encode_doc(new_doc) }],
                1nat,
            )),
        }
    } else {
        match apply_mongo_updates(matched[0].1, updates) {
            Err(e) => Err(e),
            Ok(new_doc) => match build_mongo_update_ops(
                matched.subrange(1, matched.len() as int),
                updates,
                encode_doc,
                false,
            ) {
                Err(e) => Err(e),
                Ok((rest_ops, rest_cnt)) => Ok((
                    seq![Op::Put { key: matched[0].0, value: encode_doc(new_doc) }] + rest_ops,
                    1nat + rest_cnt,
                )),
            },
        }
    }
}

/// Build delete operations across matched `(rk, doc, _)` entries (`limit_one == true` for `deleteOne`, `false` for `deleteMany`).
pub open spec fn build_mongo_delete_ops(
    matched: Seq<(RawKey, FlatDoc, Timestamp)>,
    limit_one: bool,
) -> (Seq<Op>, nat)
    decreases matched.len(),
{
    if matched.len() == 0 {
        (Seq::empty(), 0nat)
    } else if limit_one {
        (seq![Op::DeleteKey { key: matched[0].0 }], 1nat)
    } else {
        let (rest_ops, rest_cnt) =
            build_mongo_delete_ops(matched.subrange(1, matched.len() as int), false);
        (seq![Op::DeleteKey { key: matched[0].0 }] + rest_ops, 1nat + rest_cnt)
    }
}

/// Abstract atomic scan-based `updateOne` / `updateMany` semantics at `commit_ts` (returning `0` on a missing collection).
pub open spec fn mongo_update_spec(
    store: Store,
    col: MongoCollection,
    pred: MongoMatch,
    updates: Seq<MongoUpdateOp>,
    limit_one: bool,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    commit_ts: Timestamp,
) -> Result<(Store, nat), (Store, MongoError)> {
    if read_mongo_collection_versions(store, col, commit_ts).is_none() {
        Ok((store, 0nat))
    } else {
        let scanned = scan_range(store, mongo_collection_row_range(col), commit_ts);
        let matched = filter_matching_docs(scanned, pred, decode_doc);
        match build_mongo_update_ops(matched, updates, encode_doc, limit_one) {
            Err(e) => Err((store, e)),
            Ok((ops, count)) => Ok((apply_ops(ops, store, commit_ts).0, count)),
        }
    }
}

/// Lower scan-based `updateOne` / `updateMany` with `UnchangedSince` on the collection range (`spec/18` line 121).
pub open spec fn lower_mongo_update(
    store_s: Store,
    col: MongoCollection,
    pred: MongoMatch,
    updates: Seq<MongoUpdateOp>,
    limit_one: bool,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
) -> Result<(Txn, nat), MongoError> {
    if snapshot < store_s.watermark {
        Err(MongoError::SnapshotTooOld)
    } else {
        match read_mongo_collection_versions(store_s, col, snapshot) {
            None => Ok((missing_collection_txn(store_s, col, snapshot), 0nat)),
            Some((c_mod, d_mod)) => {
                let scanned = scan_range(store_s, mongo_collection_row_range(col), snapshot);
                let matched = filter_matching_docs(scanned, pred, decode_doc);
                match build_mongo_update_ops(matched, updates, encode_doc, limit_one) {
                    Err(e) => Err(e),
                    Ok((ops, count)) => {
                        let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
                        let cmps = seq![
                            Compare::Point {
                                key: catalog_key(
                                    col.tenant,
                                    col.database,
                                    pub_schema,
                                    col.collection_name,
                                ),
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: c_mod,
                                },
                            },
                            Compare::Point {
                                key: description_key(col.tenant, col.dataset_id),
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: d_mod,
                                },
                            },
                            Compare::UnchangedSince {
                                range: mongo_collection_row_range(col),
                                snapshot,
                            },
                        ];
                        Ok((Txn { compares: cmps, success: ops, failure: Seq::empty() }, count))
                    }
                }
            }
        }
    }
}

/// Abstract atomic scan-based `deleteOne` / `deleteMany` semantics at `commit_ts` (returning `0` on a missing collection).
pub open spec fn mongo_delete_spec(
    store: Store,
    col: MongoCollection,
    pred: MongoMatch,
    limit_one: bool,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    commit_ts: Timestamp,
) -> Result<(Store, nat), (Store, MongoError)> {
    if read_mongo_collection_versions(store, col, commit_ts).is_none() {
        Ok((store, 0nat))
    } else {
        let scanned = scan_range(store, mongo_collection_row_range(col), commit_ts);
        let matched = filter_matching_docs(scanned, pred, decode_doc);
        let (ops, count) = build_mongo_delete_ops(matched, limit_one);
        Ok((apply_ops(ops, store, commit_ts).0, count))
    }
}

/// Lower scan-based `deleteOne` / `deleteMany` with `UnchangedSince` on the collection range (`spec/18` line 121).
pub open spec fn lower_mongo_delete(
    store_s: Store,
    col: MongoCollection,
    pred: MongoMatch,
    limit_one: bool,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
) -> Result<(Txn, nat), MongoError> {
    if snapshot < store_s.watermark {
        Err(MongoError::SnapshotTooOld)
    } else {
        match read_mongo_collection_versions(store_s, col, snapshot) {
            None => Ok((missing_collection_txn(store_s, col, snapshot), 0nat)),
            Some((c_mod, d_mod)) => {
                let scanned = scan_range(store_s, mongo_collection_row_range(col), snapshot);
                let matched = filter_matching_docs(scanned, pred, decode_doc);
                let (ops, count) = build_mongo_delete_ops(matched, limit_one);
                let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
                let cmps = seq![
                    Compare::Point {
                        key: catalog_key(
                            col.tenant,
                            col.database,
                            pub_schema,
                            col.collection_name,
                        ),
                        target: CompareTarget::ModVersion {
                            op: CompareOp::Equal,
                            expected_ts: c_mod,
                        },
                    },
                    Compare::Point {
                        key: description_key(col.tenant, col.dataset_id),
                        target: CompareTarget::ModVersion {
                            op: CompareOp::Equal,
                            expected_ts: d_mod,
                        },
                    },
                    Compare::UnchangedSince {
                        range: mongo_collection_row_range(col),
                        snapshot,
                    },
                ];
                Ok((Txn { compares: cmps, success: ops, failure: Seq::empty() }, count))
            }
        }
    }
}

/// Abstract atomic `replaceOne` semantics at `commit_ts` (preserving `_id` when omitted, refusing `_id` changes with error 66 `ImmutableField` and returning `0` on a missing collection).
pub open spec fn mongo_replace_one_spec(
    store: Store,
    col: MongoCollection,
    pred: MongoMatch,
    replacement: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    commit_ts: Timestamp,
) -> Result<(Store, nat), (Store, MongoError)> {
    if !flat_replacement_wf(replacement) {
        Err((store, MongoError::BadValue))
    } else if read_mongo_collection_versions(store, col, commit_ts).is_none() {
        Ok((store, 0nat))
    } else {
        let scanned = scan_range(store, mongo_collection_row_range(col), commit_ts);
        let matched = filter_matching_docs(scanned, pred, decode_doc);
        if matched.len() == 0 {
            Ok((store, 0nat))
        } else {
            let old_id_opt = flat_doc_lookup(matched[0].1, mongo_id_field());
            let new_id_opt = flat_doc_lookup(replacement, mongo_id_field());
            match (old_id_opt, new_id_opt) {
                (Some(old_id), None) => {
                    let final_doc = flat_doc_put(replacement, mongo_id_field(), old_id);
                    Ok((
                        apply_ops(
                            seq![Op::Put { key: matched[0].0, value: encode_doc(final_doc) }],
                            store,
                            commit_ts,
                        )
                        .0,
                        1nat,
                    ))
                }
                (Some(old_id), Some(new_id)) => {
                    if old_id != new_id {
                        Err((store, MongoError::ImmutableField))
                    } else {
                        Ok((
                            apply_ops(
                                seq![Op::Put {
                                    key: matched[0].0,
                                    value: encode_doc(replacement),
                                }],
                                store,
                                commit_ts,
                            )
                            .0,
                            1nat,
                        ))
                    }
                }
                _ => Err((store, MongoError::BadValue)),
            }
        }
    }
}

/// Lower `replaceOne` at `snapshot`.
pub open spec fn lower_mongo_replace_one(
    store_s: Store,
    col: MongoCollection,
    pred: MongoMatch,
    replacement: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
) -> Result<(Txn, nat), MongoError> {
    if snapshot < store_s.watermark {
        Err(MongoError::SnapshotTooOld)
    } else if !flat_replacement_wf(replacement) {
        Err(MongoError::BadValue)
    } else {
        match read_mongo_collection_versions(store_s, col, snapshot) {
            None => Ok((missing_collection_txn(store_s, col, snapshot), 0nat)),
            Some((c_mod, d_mod)) => {
                let scanned = scan_range(store_s, mongo_collection_row_range(col), snapshot);
                let matched = filter_matching_docs(scanned, pred, decode_doc);
                let res_ops: Result<(Seq<Op>, nat), MongoError> = if matched.len() == 0 {
                    Ok((Seq::empty(), 0nat))
                } else {
                    let old_id_opt = flat_doc_lookup(matched[0].1, mongo_id_field());
                    let new_id_opt = flat_doc_lookup(replacement, mongo_id_field());
                    match (old_id_opt, new_id_opt) {
                        (Some(old_id), None) => {
                            let final_doc = flat_doc_put(replacement, mongo_id_field(), old_id);
                            Ok((
                                seq![Op::Put { key: matched[0].0, value: encode_doc(final_doc) }],
                                1nat,
                            ))
                        }
                        (Some(old_id), Some(new_id)) => {
                            if old_id != new_id {
                                Err(MongoError::ImmutableField)
                            } else {
                                Ok((
                                    seq![Op::Put {
                                        key: matched[0].0,
                                        value: encode_doc(replacement),
                                    }],
                                    1nat,
                                ))
                            }
                        }
                        _ => Err(MongoError::BadValue),
                    }
                };
                match res_ops {
                    Err(e) => Err(e),
                    Ok((ops, count)) => {
                        let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
                        let cmps = seq![
                            Compare::Point {
                                key: catalog_key(
                                    col.tenant,
                                    col.database,
                                    pub_schema,
                                    col.collection_name,
                                ),
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: c_mod,
                                },
                            },
                            Compare::Point {
                                key: description_key(col.tenant, col.dataset_id),
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: d_mod,
                                },
                            },
                            Compare::UnchangedSince {
                                range: mongo_collection_row_range(col),
                                snapshot,
                            },
                        ];
                        Ok((
                            Txn { compares: cmps, success: ops, failure: Seq::empty() },
                            count,
                        ))
                    }
                }
            }
        }
    }
}

/// `missing_collection_txn` reduces to `identity_txn()` guarded by `CreateVersion == 0`, leaving `store_tau` unchanged and confirming `col` remains absent when `succeeded == true`.
proof fn lemma_missing_collection_txn_refines(
    store_s: Store,
    col: MongoCollection,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        read_mongo_collection_versions(store_s, col, snapshot).is_none(),
    ensures
        match eval_txn(missing_collection_txn(store_s, col, snapshot), store_tau, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                after == store_tau
                    && read_mongo_collection_versions(store_tau, col, commit_ts).is_none()
            }
            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                after == store_tau
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let txn = missing_collection_txn(store_s, col, snapshot);
    let base = identity_txn();
    assert(txn.compares =~= txn.compares + base.compares);
    lemma_metadata_compare_never_refuses(txn.compares[0], store_tau, commit_ts);
    lemma_empty_branch_valid(store_tau, commit_ts);
    lemma_guarded_txn_refines(txn.compares, base, txn, store_tau, commit_ts);
    lemma_functor_identity(store_tau, commit_ts);
    if let TxnExecResult::Committed { succeeded: true, .. } =
        eval_txn(txn, store_tau, commit_ts)
    {
        assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        let pub_schema: Seq<u8> = seq![b'p', b'u', b'b', b'l', b'i', b'c'];
        let ck = catalog_key(col.tenant, col.database, pub_schema, col.collection_name);
        let dk = description_key(col.tenant, col.dataset_id);
        let absent_key = if visible_record(store_s, ck, snapshot).is_none() { ck } else { dk };
        if visible_record(store_tau, absent_key, commit_ts).is_some() {
            lemma_visible_record_wf(store_tau.events, absent_key, commit_ts);
        }
    }
}

/// Build the Class 7 `StoreOp<nat>` for a collection-scan write over `mongo_collection_row_range(col)`.
spec fn mongo_scan_store_op(
    col: MongoCollection,
    from_scan: spec_fn(Seq<(RawKey, LiveRecord)>) -> (Seq<Op>, nat),
) -> StoreOp<nat> {
    StoreOp {
        reads: seq![ReadReq::Range(mongo_collection_row_range(col))],
        compute: |vals: Seq<ReadVal>|
            match vals[0] {
                ReadVal::Range(entries) => from_scan(entries),
                _ => (Seq::empty(), 0nat),
            },
    }
}

/// Unfold the single-range `StoreOp<nat>` read request and `UnchangedSince` compare without fuel or subrange boilerplate in callers.
proof fn lemma_mongo_scan_store_op_unfold(
    col: MongoCollection,
    from_scan: spec_fn(Seq<(RawKey, LiveRecord)>) -> (Seq<Op>, nat),
    store_s: Store,
    snapshot: Timestamp,
    store_tau: Store,
    commit_ts: Timestamp,
)
    ensures
        ({
            let range = mongo_collection_row_range(col);
            let op = mongo_scan_store_op(col, from_scan);
            let (base, out) = schema_read_dependent_write(op, store_s, snapshot);
            base.compares == seq![Compare::UnchangedSince { range, snapshot }]
                && (base.success, out) == from_scan(scan_range(store_s, range, snapshot))
                && base.failure == Seq::<Op>::empty()
                && eval_read_reqs(op.reads, store_s, snapshot)
                    == seq![ReadVal::Range(scan_range(store_s, range, snapshot))]
                && eval_read_reqs(op.reads, store_tau, commit_ts)
                    == seq![ReadVal::Range(scan_range(store_tau, range, commit_ts))]
        }),
{
    let range = mongo_collection_row_range(col);
    let op = mongo_scan_store_op(col, from_scan);
    let empty_reqs = Seq::<ReadReq>::empty();
    assert(op.reads.subrange(1, 1) =~= empty_reqs);
    assert(unchanged_compares_for_reads(empty_reqs, snapshot) == Seq::<Compare>::empty());
    assert(eval_read_reqs(empty_reqs, store_s, snapshot) == Seq::<ReadVal>::empty());
    assert(eval_read_reqs(empty_reqs, store_tau, commit_ts) == Seq::<ReadVal>::empty());
    assert(unchanged_compares_for_reads(op.reads, snapshot)
        =~= seq![Compare::UnchangedSince { range, snapshot }]);
    assert(eval_read_reqs(op.reads, store_s, snapshot)
        =~= seq![ReadVal::Range(scan_range(store_s, range, snapshot))]);
    assert(eval_read_reqs(op.reads, store_tau, commit_ts)
        =~= seq![ReadVal::Range(scan_range(store_tau, range, commit_ts))]);
}

/// Compute `replaceOne` write operations and modified count from matched documents.
spec fn build_mongo_replace_one_ops(
    matched: Seq<(RawKey, FlatDoc, Timestamp)>,
    replacement: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
) -> Result<(Seq<Op>, nat), MongoError> {
    if matched.len() == 0 {
        Ok((Seq::empty(), 0nat))
    } else {
        let old_id_opt = flat_doc_lookup(matched[0].1, mongo_id_field());
        let new_id_opt = flat_doc_lookup(replacement, mongo_id_field());
        match (old_id_opt, new_id_opt) {
            (Some(old_id), None) => {
                let final_doc = flat_doc_put(replacement, mongo_id_field(), old_id);
                Ok((seq![Op::Put { key: matched[0].0, value: encode_doc(final_doc) }], 1nat))
            }
            (Some(old_id), Some(new_id)) => {
                if old_id != new_id {
                    Err(MongoError::ImmutableField)
                } else {
                    Ok((seq![Op::Put { key: matched[0].0, value: encode_doc(replacement) }], 1nat))
                }
            }
            _ => Err(MongoError::BadValue),
        }
    }
}

/// Refinement theorem for `updateOne` and `updateMany` with `$match` over flat documents.
pub proof fn lemma_mongo_update_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    col: MongoCollection,
    pred: MongoMatch,
    updates: Seq<MongoUpdateOp>,
    limit_one: bool,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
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
            let res = lower_mongo_update(
                store_s,
                col,
                pred,
                updates,
                limit_one,
                encode_doc,
                decode_doc,
                snapshot,
            );
            if snapshot < store_s.watermark {
                res == Err::<(Txn, nat), MongoError>(MongoError::SnapshotTooOld)
            } else {
                match res {
                    Err(e) => {
                        mongo_update_spec(
                            store_s,
                            col,
                            pred,
                            updates,
                            limit_one,
                            encode_doc,
                            decode_doc,
                            snapshot,
                        ) == Err((store_s, e))
                    }
                    Ok((txn, count)) => match eval_txn(txn, store_tau, commit_ts) {
                        TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                            mongo_update_spec(
                                store_tau,
                                col,
                                pred,
                                updates,
                                limit_one,
                                encode_doc,
                                decode_doc,
                                commit_ts,
                            ) == Ok((after, count))
                        }
                        TxnExecResult::Committed { store: after, succeeded: false, .. }
                        | TxnExecResult::Refused { store: after, .. } => after == store_tau,
                    },
                }
            }
        }),
{
    lemma_mongodb_key_encoding_injective_and_ordered(BsonScalarKey::MinKey, BsonScalarKey::MaxKey);
    if let Ok((txn, _count)) = lower_mongo_update(
        store_s,
        col,
        pred,
        updates,
        limit_one,
        encode_doc,
        decode_doc,
        snapshot,
    ) {
        if read_mongo_collection_versions(store_s, col, snapshot).is_none() {
            lemma_missing_collection_txn_refines(store_s, col, store_tau, snapshot, commit_ts);
        } else {
            let (c_mod, d_mod) = read_mongo_collection_versions(store_s, col, snapshot).unwrap();
            let from_scan = |scanned: Seq<(RawKey, LiveRecord)>|
                unwrap_ok(build_mongo_update_ops(
                    filter_matching_docs(scanned, pred, decode_doc),
                    updates,
                    encode_doc,
                    limit_one,
                ));
            let op = mongo_scan_store_op(col, from_scan);
            let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
            let guards = mongo_collection_version_compares(col, c_mod, d_mod);
            lemma_mongo_scan_store_op_unfold(col, from_scan, store_s, snapshot, store_tau, commit_ts);
            assert(txn.compares =~= guards + base.compares);
            lemma_mongo_collection_guards_hold(
                store_s, later, store_tau, col, c_mod, d_mod, snapshot, commit_ts,
            );
            lemma_empty_branch_valid(store_tau, commit_ts);
            lemma_guarded_txn_refines(guards, base, txn, store_tau, commit_ts);
            lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
            if let TxnExecResult::Committed { succeeded: true, .. } =
                eval_txn(txn, store_tau, commit_ts)
            {
                assert(eval_read_reqs(op.reads, store_tau, commit_ts)[0]
                    == eval_read_reqs(op.reads, store_s, snapshot)[0]);
            }
        }
    }
}

/// Refinement theorem for `deleteOne` and `deleteMany` with `$match` over flat documents.
pub proof fn lemma_mongo_delete_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    col: MongoCollection,
    pred: MongoMatch,
    limit_one: bool,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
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
        match lower_mongo_delete(store_s, col, pred, limit_one, decode_doc, snapshot) {
            Err(MongoError::SnapshotTooOld) => snapshot < store_s.watermark,
            Err(e) => {
                mongo_delete_spec(store_s, col, pred, limit_one, decode_doc, snapshot)
                    == Err((store_s, e))
            }
            Ok((txn, count)) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    mongo_delete_spec(store_tau, col, pred, limit_one, decode_doc, commit_ts)
                        == Ok((after, count))
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            },
        },
{
    lemma_mongodb_key_encoding_injective_and_ordered(BsonScalarKey::MinKey, BsonScalarKey::MaxKey);
    if let Ok((txn, _count)) =
        lower_mongo_delete(store_s, col, pred, limit_one, decode_doc, snapshot)
    {
        if read_mongo_collection_versions(store_s, col, snapshot).is_none() {
            lemma_missing_collection_txn_refines(store_s, col, store_tau, snapshot, commit_ts);
        } else {
            let (c_mod, d_mod) = read_mongo_collection_versions(store_s, col, snapshot).unwrap();
            let from_scan = |scanned: Seq<(RawKey, LiveRecord)>|
                build_mongo_delete_ops(filter_matching_docs(scanned, pred, decode_doc), limit_one);
            let op = mongo_scan_store_op(col, from_scan);
            let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
            let guards = mongo_collection_version_compares(col, c_mod, d_mod);
            lemma_mongo_scan_store_op_unfold(col, from_scan, store_s, snapshot, store_tau, commit_ts);
            assert(txn.compares =~= guards + base.compares);
            lemma_mongo_collection_guards_hold(
                store_s, later, store_tau, col, c_mod, d_mod, snapshot, commit_ts,
            );
            lemma_empty_branch_valid(store_tau, commit_ts);
            lemma_guarded_txn_refines(guards, base, txn, store_tau, commit_ts);
            lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
            if let TxnExecResult::Committed { succeeded: true, .. } =
                eval_txn(txn, store_tau, commit_ts)
            {
                assert(eval_read_reqs(op.reads, store_tau, commit_ts)[0]
                    == eval_read_reqs(op.reads, store_s, snapshot)[0]);
            }
        }
    }
}

/// Refinement theorem for `replaceOne` with `$match` over flat documents (including `ImmutableField` rejection).
pub proof fn lemma_mongo_replace_one_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    col: MongoCollection,
    pred: MongoMatch,
    replacement: FlatDoc,
    encode_doc: spec_fn(FlatDoc) -> Value,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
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
        match lower_mongo_replace_one(
            store_s,
            col,
            pred,
            replacement,
            encode_doc,
            decode_doc,
            snapshot,
        ) {
            Err(MongoError::SnapshotTooOld) => snapshot < store_s.watermark,
            Err(e) => {
                mongo_replace_one_spec(
                    store_s,
                    col,
                    pred,
                    replacement,
                    encode_doc,
                    decode_doc,
                    snapshot,
                ) == Err((store_s, e))
            }
            Ok((txn, count)) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    mongo_replace_one_spec(
                        store_tau,
                        col,
                        pred,
                        replacement,
                        encode_doc,
                        decode_doc,
                        commit_ts,
                    ) == Ok((after, count))
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            },
        },
{
    lemma_mongodb_key_encoding_injective_and_ordered(BsonScalarKey::MinKey, BsonScalarKey::MaxKey);
    if let Ok((txn, _count)) = lower_mongo_replace_one(
        store_s,
        col,
        pred,
        replacement,
        encode_doc,
        decode_doc,
        snapshot,
    ) {
        if read_mongo_collection_versions(store_s, col, snapshot).is_none() {
            lemma_missing_collection_txn_refines(store_s, col, store_tau, snapshot, commit_ts);
        } else {
            let (c_mod, d_mod) = read_mongo_collection_versions(store_s, col, snapshot).unwrap();
            let from_scan = |scanned: Seq<(RawKey, LiveRecord)>|
                unwrap_ok(build_mongo_replace_one_ops(
                    filter_matching_docs(scanned, pred, decode_doc),
                    replacement,
                    encode_doc,
                ));
            let op = mongo_scan_store_op(col, from_scan);
            let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
            let guards = mongo_collection_version_compares(col, c_mod, d_mod);
            lemma_mongo_scan_store_op_unfold(col, from_scan, store_s, snapshot, store_tau, commit_ts);
            assert(txn.compares =~= guards + base.compares);
            lemma_mongo_collection_guards_hold(
                store_s, later, store_tau, col, c_mod, d_mod, snapshot, commit_ts,
            );
            lemma_empty_branch_valid(store_tau, commit_ts);
            lemma_guarded_txn_refines(guards, base, txn, store_tau, commit_ts);
            lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
            if let TxnExecResult::Committed { succeeded: true, .. } =
                eval_txn(txn, store_tau, commit_ts)
            {
                assert(eval_read_reqs(op.reads, store_tau, commit_ts)[0]
                    == eval_read_reqs(op.reads, store_s, snapshot)[0]);
                lemma_empty_branch_valid(store_tau, commit_ts);
            }
        }
    }
}

} // verus!
