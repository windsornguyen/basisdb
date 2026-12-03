//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Derived secondary indexes, unique-index duplicate refusal, commutation with
//! apply and dataset description-binding (invariant 6) from specification 07.

use crate::completeness::{lemma_empty_branch_valid, lemma_pinned_mod_version_preserves_record};
use crate::keys::{
    bytes_prefix, encode_tuple_spec, key_value_canonical, key_value_to_value, key_value_valid,
    lemma_encode_tuple_injective, lemma_encode_tuple_prefix_iff, tuple_canonical, tuple_prefix_equiv,
    tuple_valid, KeyValueSpec,
};
use crate::txn::{
    apply_ops, apply_put_event, apply_single_op, check_atomic_targets, check_unique_branch_writes,
    empty_store, eval_compares, eval_single_compare, eval_txn, key_in_range,
    lemma_visible_record_wf, op_point_write_key, store_last_ts, store_wf, visible_record,
    visible_value, Compare, CompareTarget, ComparesEval, LiveRecord, Op, RawKey, Store, StoreEvent,
    Timestamp, Txn, TxnExecResult,
};
use crate::value::{canonical_float_bits, float_is_canonical, map_lookup, CompareOp, Value};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. Catalog, Description, Row and Index Tuple Keys
// ============================================================================

/// Tuple key `(tenant, 0)` holding a tenant's next dataset id counter.
pub open spec fn tenant_next_id_tuple(tenant: i64) -> Seq<KeyValueSpec> {
    seq![KeyValueSpec::Int(tenant), KeyValueSpec::Int(0)]
}

/// Tuple key `(tenant, 1, database, schema, name)` for a catalog entry.
pub open spec fn catalog_entry_tuple(
    tenant: i64,
    database: Seq<u8>,
    schema: Seq<u8>,
    name: Seq<u8>,
) -> Seq<KeyValueSpec> {
    seq![
        KeyValueSpec::Int(tenant),
        KeyValueSpec::Int(1),
        KeyValueSpec::Str(database),
        KeyValueSpec::Str(schema),
        KeyValueSpec::Str(name),
    ]
}

/// Tuple key `(tenant, 2, dataset_id)` for a dataset's description.
pub open spec fn description_tuple(tenant: i64, dataset_id: i64) -> Seq<KeyValueSpec> {
    seq![KeyValueSpec::Int(tenant), KeyValueSpec::Int(2), KeyValueSpec::Int(dataset_id)]
}

/// Tuple key `(tenant, 2, dataset_id, 0, pk...)` for a dataset row or document.
pub open spec fn row_tuple(
    tenant: i64,
    dataset_id: i64,
    pk: Seq<KeyValueSpec>,
) -> Seq<KeyValueSpec> {
    seq![
        KeyValueSpec::Int(tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(dataset_id),
        KeyValueSpec::Int(0),
    ] + pk
}

/// Tuple key `(tenant, 2, dataset_id, index_id, suffix...)` for an index entry (`index_id >= 1`).
pub open spec fn index_tuple(
    tenant: i64,
    dataset_id: i64,
    index_id: i64,
    suffix: Seq<KeyValueSpec>,
) -> Seq<KeyValueSpec> {
    seq![
        KeyValueSpec::Int(tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(dataset_id),
        KeyValueSpec::Int(index_id),
    ] + suffix
}

/// Encoded store key for a catalog entry.
#[verifier::opaque]
pub open spec fn catalog_key(
    tenant: i64,
    database: Seq<u8>,
    schema: Seq<u8>,
    name: Seq<u8>,
) -> RawKey {
    encode_tuple_spec(catalog_entry_tuple(tenant, database, schema, name))
}

/// Encoded store key for a dataset description.
#[verifier::opaque]
pub open spec fn description_key(tenant: i64, dataset_id: i64) -> RawKey {
    encode_tuple_spec(description_tuple(tenant, dataset_id))
}

/// Encoded store key for a dataset row.
#[verifier::opaque]
pub open spec fn row_key(tenant: i64, dataset_id: i64, pk: Seq<KeyValueSpec>) -> RawKey {
    encode_tuple_spec(row_tuple(tenant, dataset_id, pk))
}

/// Encoded store key for an index entry.
#[verifier::opaque]
pub open spec fn index_key(
    tenant: i64,
    dataset_id: i64,
    index_id: i64,
    suffix: Seq<KeyValueSpec>,
) -> RawKey {
    encode_tuple_spec(index_tuple(tenant, dataset_id, index_id, suffix))
}

/// Helper proving `tuple_canonical` implies `tuple_valid`.
pub proof fn lemma_canonical_implies_valid(t: Seq<KeyValueSpec>)
    requires
        tuple_canonical(t),
    ensures
        tuple_valid(t),
{
    assert forall|i: int| 0 <= i < t.len() implies #[trigger] key_value_valid(t[i]) by {
        assert(key_value_canonical(t[i]));
    }
}

/// Helper proving concatenation of two canonical tuples is canonical and valid.
pub proof fn lemma_concat_canonical(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_canonical(a),
        tuple_canonical(b),
    ensures
        tuple_canonical(a + b),
        tuple_valid(a + b),
{
    let ab = a + b;
    assert forall|i: int| 0 <= i < ab.len() implies #[trigger] key_value_canonical(ab[i]) by {
        if i < a.len() {
            assert(ab[i] == a[i]);
        } else {
            assert(ab[i] == b[i - a.len()]);
        }
    }
    lemma_canonical_implies_valid(ab);
}

/// Encoded catalog, description, row and index keys live in pairwise disjoint keyspaces and preserve canonical tuple injectivity.
pub proof fn lemma_dataset_key_disjointness(
    tenant: i64,
    dataset_id: i64,
    index_id: i64,
    db: Seq<u8>,
    schema: Seq<u8>,
    name: Seq<u8>,
    pk1: Seq<KeyValueSpec>,
    pk2: Seq<KeyValueSpec>,
    suf1: Seq<KeyValueSpec>,
    suf2: Seq<KeyValueSpec>,
)
    requires
        index_id >= 1,
        tuple_canonical(pk1),
        tuple_canonical(pk2),
        tuple_canonical(suf1),
        tuple_canonical(suf2),
    ensures
        (row_key(tenant, dataset_id, pk1) == row_key(tenant, dataset_id, pk2)) <==> (pk1 == pk2),
        (index_key(tenant, dataset_id, index_id, suf1)
            == index_key(tenant, dataset_id, index_id, suf2)) <==> (suf1 == suf2),
        row_key(tenant, dataset_id, pk1) != index_key(tenant, dataset_id, index_id, suf1),
        row_key(tenant, dataset_id, pk1) != index_key(tenant, dataset_id, index_id, suf2),
        row_key(tenant, dataset_id, pk2) != index_key(tenant, dataset_id, index_id, suf1),
        row_key(tenant, dataset_id, pk2) != index_key(tenant, dataset_id, index_id, suf2),
        row_key(tenant, dataset_id, pk1) != description_key(tenant, dataset_id),
        row_key(tenant, dataset_id, pk2) != description_key(tenant, dataset_id),
        row_key(tenant, dataset_id, pk1) != catalog_key(tenant, db, schema, name),
        row_key(tenant, dataset_id, pk2) != catalog_key(tenant, db, schema, name),
        index_key(tenant, dataset_id, index_id, suf1) != description_key(tenant, dataset_id),
        index_key(tenant, dataset_id, index_id, suf2) != description_key(tenant, dataset_id),
        index_key(tenant, dataset_id, index_id, suf1) != catalog_key(tenant, db, schema, name),
        index_key(tenant, dataset_id, index_id, suf2) != catalog_key(tenant, db, schema, name),
        description_key(tenant, dataset_id) != catalog_key(tenant, db, schema, name),
{
    reveal(catalog_key);
    reveal(description_key);
    reveal(row_key);
    reveal(index_key);
    let r_pref = seq![
        KeyValueSpec::Int(tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(dataset_id),
        KeyValueSpec::Int(0),
    ];
    let i_pref = seq![
        KeyValueSpec::Int(tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(dataset_id),
        KeyValueSpec::Int(index_id),
    ];
    let d_tup = description_tuple(tenant, dataset_id);
    let c_tup = catalog_entry_tuple(tenant, db, schema, name);

    assert(tuple_canonical(r_pref));
    assert(tuple_canonical(i_pref));
    assert(tuple_canonical(d_tup));
    assert(tuple_canonical(c_tup));
    lemma_canonical_implies_valid(d_tup);
    lemma_canonical_implies_valid(c_tup);
    lemma_concat_canonical(r_pref, pk1);
    lemma_concat_canonical(r_pref, pk2);
    lemma_concat_canonical(i_pref, suf1);
    lemma_concat_canonical(i_pref, suf2);

    let rt1 = row_tuple(tenant, dataset_id, pk1);
    let rt2 = row_tuple(tenant, dataset_id, pk2);
    let it1 = index_tuple(tenant, dataset_id, index_id, suf1);
    let it2 = index_tuple(tenant, dataset_id, index_id, suf2);

    if row_key(tenant, dataset_id, pk1) == row_key(tenant, dataset_id, pk2) {
        lemma_encode_tuple_injective(rt1, rt2);
        assert(rt1 == rt2);
        assert(rt1.subrange(4, rt1.len() as int) =~= pk1);
        assert(rt2.subrange(4, rt2.len() as int) =~= pk2);
    }
    if index_key(tenant, dataset_id, index_id, suf1)
        == index_key(tenant, dataset_id, index_id, suf2)
    {
        lemma_encode_tuple_injective(it1, it2);
        assert(it1 == it2);
        assert(it1.subrange(4, it1.len() as int) =~= suf1);
        assert(it2.subrange(4, it2.len() as int) =~= suf2);
    }
    if row_key(tenant, dataset_id, pk1) == index_key(tenant, dataset_id, index_id, suf1) {
        lemma_encode_tuple_injective(rt1, it1);
        assert(rt1[3] == KeyValueSpec::Int(0) && it1[3] == KeyValueSpec::Int(index_id));
    }
    if row_key(tenant, dataset_id, pk1) == index_key(tenant, dataset_id, index_id, suf2) {
        lemma_encode_tuple_injective(rt1, it2);
        assert(rt1[3] == KeyValueSpec::Int(0) && it2[3] == KeyValueSpec::Int(index_id));
    }
    if row_key(tenant, dataset_id, pk2) == index_key(tenant, dataset_id, index_id, suf1) {
        lemma_encode_tuple_injective(rt2, it1);
        assert(rt2[3] == KeyValueSpec::Int(0) && it1[3] == KeyValueSpec::Int(index_id));
    }
    if row_key(tenant, dataset_id, pk2) == index_key(tenant, dataset_id, index_id, suf2) {
        lemma_encode_tuple_injective(rt2, it2);
        assert(rt2[3] == KeyValueSpec::Int(0) && it2[3] == KeyValueSpec::Int(index_id));
    }
    if row_key(tenant, dataset_id, pk1) == description_key(tenant, dataset_id) {
        lemma_encode_tuple_injective(rt1, d_tup);
        assert(rt1.len() >= 4 && d_tup.len() == 3);
    }
    if row_key(tenant, dataset_id, pk2) == description_key(tenant, dataset_id) {
        lemma_encode_tuple_injective(rt2, d_tup);
        assert(rt2.len() >= 4 && d_tup.len() == 3);
    }
    if row_key(tenant, dataset_id, pk1) == catalog_key(tenant, db, schema, name) {
        lemma_encode_tuple_injective(rt1, c_tup);
        assert(rt1[1] == KeyValueSpec::Int(2) && c_tup[1] == KeyValueSpec::Int(1));
    }
    if row_key(tenant, dataset_id, pk2) == catalog_key(tenant, db, schema, name) {
        lemma_encode_tuple_injective(rt2, c_tup);
        assert(rt2[1] == KeyValueSpec::Int(2) && c_tup[1] == KeyValueSpec::Int(1));
    }
    if index_key(tenant, dataset_id, index_id, suf1) == description_key(tenant, dataset_id) {
        lemma_encode_tuple_injective(it1, d_tup);
        assert(it1.len() >= 4 && d_tup.len() == 3);
    }
    if index_key(tenant, dataset_id, index_id, suf2) == description_key(tenant, dataset_id) {
        lemma_encode_tuple_injective(it2, d_tup);
        assert(it2.len() >= 4 && d_tup.len() == 3);
    }
    if index_key(tenant, dataset_id, index_id, suf1) == catalog_key(tenant, db, schema, name) {
        lemma_encode_tuple_injective(it1, c_tup);
        assert(it1[1] == KeyValueSpec::Int(2) && c_tup[1] == KeyValueSpec::Int(1));
    }
    if index_key(tenant, dataset_id, index_id, suf2) == catalog_key(tenant, db, schema, name) {
        lemma_encode_tuple_injective(it2, c_tup);
        assert(it2[1] == KeyValueSpec::Int(2) && c_tup[1] == KeyValueSpec::Int(1));
    }
    if description_key(tenant, dataset_id) == catalog_key(tenant, db, schema, name) {
        lemma_encode_tuple_injective(d_tup, c_tup);
        assert(d_tup[1] == KeyValueSpec::Int(2) && c_tup[1] == KeyValueSpec::Int(1));
    }
}

// ============================================================================
// 2. Row Column Extraction and Derived Index Views
// ============================================================================

/// Positive integer `mag >= 1` converted to big-endian base-10 digits `0..=9` with no leading zero.
pub open spec fn pos_int_to_digits(mag: nat) -> Seq<u8>
    decreases mag,
{
    if mag < 10 {
        seq![mag as u8]
    } else {
        pos_int_to_digits(mag / 10) + seq![(mag % 10) as u8]
    }
}

/// Strip trailing base-10 zeros from `mag >= 1`, returning `(stripped_mag, zeros_removed)`.
pub open spec fn strip_trailing_zeros(mag: nat) -> (nat, int)
    decreases mag,
{
    if mag == 0 || mag % 10 != 0 {
        (mag, 0int)
    } else {
        let (m, k) = strip_trailing_zeros(mag / 10);
        (m, k + 1)
    }
}

/// Canonicalize a core `Decimal` into `KeyDecimalSpec` (`-0` -> `0`, trailing zeros dropped), returning `None` if the normalized scientific exponent overflows `i64`.
pub open spec fn canonicalize_decimal_for_key(
    d: crate::value::Decimal,
) -> Option<crate::keys::KeyDecimalSpec> {
    if d.coeff == 0 {
        Some(crate::keys::KeyDecimalSpec::Zero)
    } else {
        let neg = d.coeff < 0;
        let abs_mag: nat = (if neg { -d.coeff } else { d.coeff }) as nat;
        let (stripped, tz) = strip_trailing_zeros(abs_mag);
        let digits = pos_int_to_digits(stripped);
        let sci_exp: int = d.exp + tz + (digits.len() as int - 1);
        if i64::MIN as int <= sci_exp && sci_exp <= i64::MAX as int {
            Some(crate::keys::KeyDecimalSpec::NonZero { neg, exp: sci_exp as i64, digits })
        } else {
            None
        }
    }
}

/// Convert an optional column value (omitted field means SQL NULL) to a canonical key component.
pub open spec fn column_to_key_component(val: Option<Value>) -> Option<KeyValueSpec> {
    match val {
        None | Some(Value::Null) => Some(KeyValueSpec::Null),
        Some(Value::Int(n)) => Some(KeyValueSpec::Int(n)),
        Some(Value::Str(s)) => Some(KeyValueSpec::Str(s)),
        Some(Value::Bool(b)) => Some(KeyValueSpec::Bool(b)),
        Some(Value::Bytes(b)) => Some(KeyValueSpec::Bytes(b)),
        Some(Value::Float(f)) => Some(KeyValueSpec::Float(canonical_float_bits(f.bits))),
        Some(Value::Decimal(d)) => match canonicalize_decimal_for_key(d) {
            Some(kd) => Some(KeyValueSpec::Decimal(kd)),
            None => None,
        },
        _ => None,
    }
}

/// Extract the key-component tuple for `col_fields` from a `Value::Map` row.
pub open spec fn extract_index_cols(
    row: Value,
    col_fields: Seq<Seq<u8>>,
) -> Option<Seq<KeyValueSpec>>
    decreases col_fields.len(),
{
    match row {
        Value::Map(entries) => {
            if col_fields.len() == 0 {
                Some(Seq::empty())
            } else {
                match column_to_key_component(map_lookup(entries, col_fields[0])) {
                    Some(head) => match extract_index_cols(
                        Value::Map(entries),
                        col_fields.subrange(1, col_fields.len() as int),
                    ) {
                        Some(tail) => Some(seq![head] + tail),
                        None => None,
                    },
                    None => None,
                }
            }
        }
        _ => None,
    }
}

/// Whether any component of a key tuple is SQL `Null`.
pub open spec fn tuple_has_null(t: Seq<KeyValueSpec>) -> bool
    decreases t.len(),
{
    if t.len() == 0 {
        false
    } else {
        (t[0] == KeyValueSpec::Null) || tuple_has_null(t.subrange(1, t.len() as int))
    }
}

/// Store representation of a primary-key tuple inside a unique-index entry's value.
#[verifier::opaque]
pub open spec fn pk_to_value(pk: Seq<KeyValueSpec>) -> Value {
    Value::List(Seq::new(pk.len(), |i: int| key_value_to_value(pk[i])))
}

/// Canonical float bits are idempotent (`float_is_canonical(canonical_float_bits(b))`).
proof fn lemma_canonical_float_idempotent(bits: u64)
    ensures
        float_is_canonical(canonical_float_bits(bits)),
{
    let c = canonical_float_bits(bits);
    if crate::value::float_is_nan(bits) {
        assert(c == crate::value::CANONICAL_NAN_BITS);
        assert((c >> 52u64) & 0x7ffu64 == 0x7ffu64) by (bit_vector)
            requires
                c == 0x7ff8_0000_0000_0000u64,
        ;
        assert((c & 0x000f_ffff_ffff_ffffu64) != 0u64) by (bit_vector)
            requires
                c == 0x7ff8_0000_0000_0000u64,
        ;
    } else if crate::value::float_is_zero(bits) {
        assert(c == crate::value::POS_ZERO_BITS);
        assert((c >> 52u64) & 0x7ffu64 == 0u64) by (bit_vector)
            requires
                c == 0u64,
        ;
        assert((c & 0x000f_ffff_ffff_ffffu64) == 0u64) by (bit_vector)
            requires
                c == 0u64,
        ;
    }
}

/// Helper: `strip_trailing_zeros` on a positive integer produces a positive integer not divisible by 10.
proof fn lemma_strip_trailing_zeros_nonzero(mag: nat)
    requires
        mag >= 1,
    ensures
        strip_trailing_zeros(mag).0 >= 1,
        strip_trailing_zeros(mag).0 % 10 != 0,
    decreases mag,
{
    if mag % 10 == 0 {
        lemma_strip_trailing_zeros_nonzero(mag / 10);
    }
}

/// Helper: `pos_int_to_digits` on a positive integer produces valid base-10 digits with nonzero leading digit and last digit `mag % 10`.
proof fn lemma_pos_int_to_digits_props(mag: nat)
    requires
        mag >= 1,
    ensures
        pos_int_to_digits(mag).len() >= 1,
        forall|i: int| 0 <= i < pos_int_to_digits(mag).len() ==> pos_int_to_digits(mag)[i] <= 9u8,
        pos_int_to_digits(mag)[0] >= 1u8,
        pos_int_to_digits(mag)[pos_int_to_digits(mag).len() - 1] == (mag % 10) as u8,
    decreases mag,
{
    let ds = pos_int_to_digits(mag);
    if mag >= 10 {
        lemma_pos_int_to_digits_props(mag / 10);
        let pref = pos_int_to_digits(mag / 10);
        assert(ds == pref + seq![(mag % 10) as u8]);
        assert(ds[0] == pref[0]);
        assert(ds[ds.len() - 1] == (mag % 10) as u8);
        assert forall|i: int| 0 <= i < ds.len() implies ds[i] <= 9u8 by {
            if i < pref.len() {
                assert(ds[i] == pref[i]);
            }
        }
    }
}

/// Helper: every `KeyDecimalSpec` produced by `canonicalize_decimal_for_key` is canonical.
proof fn lemma_canonicalize_decimal_for_key_canonical(d: crate::value::Decimal)
    ensures
        match canonicalize_decimal_for_key(d) {
            Some(kd) => crate::keys::decimal_is_canonical(kd),
            None => true,
        },
{
    if d.coeff != 0 {
        let neg = d.coeff < 0;
        let abs_mag: nat = (if neg { -d.coeff } else { d.coeff }) as nat;
        lemma_strip_trailing_zeros_nonzero(abs_mag);
        let (stripped, _) = strip_trailing_zeros(abs_mag);
        lemma_pos_int_to_digits_props(stripped);
    }
}

/// Extracted index tuples always have canonical components and exact length `col_fields.len()`.
pub proof fn lemma_extract_index_cols_canonical(row: Value, col_fields: Seq<Seq<u8>>)
    ensures
        match extract_index_cols(row, col_fields) {
            Some(t) => tuple_canonical(t) && t.len() == col_fields.len(),
            None => true,
        },
    decreases col_fields.len(),
{
    if let Value::Map(entries) = row {
        if col_fields.len() > 0 {
            if let Some(head) = column_to_key_component(map_lookup(entries, col_fields[0])) {
                if let KeyValueSpec::Float(b) = head {
                    if let Some(Value::Float(f)) = map_lookup(entries, col_fields[0]) {
                        lemma_canonical_float_idempotent(f.bits);
                    }
                }
                if let KeyValueSpec::Decimal(_) = head {
                    if let Some(Value::Decimal(d)) = map_lookup(entries, col_fields[0]) {
                        lemma_canonicalize_decimal_for_key_canonical(d);
                    }
                }
                assert(key_value_canonical(head));
                let rest = col_fields.subrange(1, col_fields.len() as int);
                lemma_extract_index_cols_canonical(Value::Map(entries), rest);
                if let Some(tail) = extract_index_cols(Value::Map(entries), rest) {
                    let out = seq![head] + tail;
                    assert forall|i: int| 0 <= i < out.len() implies #[trigger] key_value_canonical(out[i]) by {
                        if i == 0 {
                            assert(out[0] == head);
                        } else {
                            assert(out[i] == tail[i - 1]);
                        }
                    }
                }
            }
        }
    }
}

/// `pk_to_value` is injective on canonical primary-key tuples without `Decimal` non-canonicality.
pub proof fn lemma_pk_to_value_injective(pk1: Seq<KeyValueSpec>, pk2: Seq<KeyValueSpec>)
    requires
        tuple_canonical(pk1),
        tuple_canonical(pk2),
        pk_to_value(pk1) == pk_to_value(pk2),
    ensures
        pk1 == pk2,
{
    reveal(pk_to_value);
    let l1 = match pk_to_value(pk1) { Value::List(l) => l, _ => Seq::empty() };
    let l2 = match pk_to_value(pk2) { Value::List(l) => l, _ => Seq::empty() };
    assert(l1 == l2);
    assert(pk1.len() == l1.len() && pk2.len() == l2.len());
    assert forall|i: int| 0 <= i < pk1.len() implies pk1[i] == pk2[i] by {
        assert(l1[i] == l2[i]);
        assert(key_value_canonical(pk1[i]) && key_value_canonical(pk2[i]));
        if let (KeyValueSpec::Decimal(d1), KeyValueSpec::Decimal(d2)) = (pk1[i], pk2[i]) {
            if d1 != d2 {
                crate::keys::lemma_canonical_decimal_unique_rational(d1, d2);
            }
        }
    }
    assert(pk1 =~= pk2);
}

/// Descriptor for a secondary index on a table dataset.
pub struct IndexSpec {
    pub index_id: i64,
    pub col_fields: Seq<Seq<u8>>,
}

/// Derived-view invariant for a non-unique index (`Index(σ) == { (idx(r), pk) -> {} : (pk, r) in rows(σ) }`).
#[verifier::opaque]
pub open spec fn non_unique_index_matches_rows(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    forall|idx_vals: Seq<KeyValueSpec>, pk: Seq<KeyValueSpec>|
        (tuple_canonical(idx_vals) && idx_vals.len() == idx.col_fields.len()
            && tuple_canonical(pk) && pk.len() == pk_arity) ==> (
            (#[trigger] visible_value(
                store,
                index_key(tenant, dataset_id, idx.index_id, idx_vals + pk),
                ts,
            ))
            .is_some()
                <==> match visible_value(store, row_key(tenant, dataset_id, pk), ts) {
                    Some(r) => extract_index_cols(r, idx.col_fields) == Some(idx_vals),
                    None => false,
                }
        )
}

/// Uniqueness invariant on live table rows for a unique index (non-null index tuples have unique PKs).
#[verifier::opaque]
pub open spec fn rows_satisfy_unique_index(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    forall|pk1: Seq<KeyValueSpec>, pk2: Seq<KeyValueSpec>|
        (tuple_canonical(pk1) && pk1.len() == pk_arity && tuple_canonical(pk2) && pk2.len() == pk_arity)
            ==> match (
                #[trigger] visible_value(store, row_key(tenant, dataset_id, pk1), ts),
                #[trigger] visible_value(store, row_key(tenant, dataset_id, pk2), ts),
            ) {
                (Some(r1), Some(r2)) => match (
                    extract_index_cols(r1, idx.col_fields),
                    extract_index_cols(r2, idx.col_fields),
                ) {
                    (Some(iv1), Some(iv2)) => {
                        (!tuple_has_null(iv1) && iv1 == iv2) ==> pk1 == pk2
                    }
                    _ => true,
                },
                _ => true,
            }
}

/// Forward non-null clause of `unique_index_matches_rows`.
#[verifier::opaque]
pub open spec fn unique_index_forward_clause(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    forall|pk: Seq<KeyValueSpec>|
        (tuple_canonical(pk) && pk.len() == pk_arity) ==> match #[trigger] visible_value(
            store,
            row_key(tenant, dataset_id, pk),
            ts,
        ) {
            Some(r) => match extract_index_cols(r, idx.col_fields) {
                Some(iv) => !tuple_has_null(iv) ==> visible_value(
                    store,
                    index_key(tenant, dataset_id, idx.index_id, iv),
                    ts,
                ) == Some(pk_to_value(pk)),
                None => true,
            },
            None => true,
        }
}

/// Backward non-null clause of `unique_index_matches_rows`.
#[verifier::opaque]
pub open spec fn unique_index_backward_clause(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    forall|iv: Seq<KeyValueSpec>|
        (tuple_canonical(iv) && iv.len() == idx.col_fields.len() && !tuple_has_null(iv))
            ==> match #[trigger] visible_value(
                store,
                index_key(tenant, dataset_id, idx.index_id, iv),
                ts,
            ) {
                Some(v) => exists|pk: Seq<KeyValueSpec>|
                    tuple_canonical(pk) && pk.len() == pk_arity && v == pk_to_value(pk)
                        && match #[trigger] visible_value(
                            store,
                            row_key(tenant, dataset_id, pk),
                            ts,
                        ) {
                            Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                            None => false,
                        },
                None => true,
            }
}

/// NULL-entry clause of `unique_index_matches_rows` (`spec/07` line 331).
#[verifier::opaque]
pub open spec fn unique_index_null_clause(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    forall|iv: Seq<KeyValueSpec>, pk: Seq<KeyValueSpec>|
        (tuple_canonical(iv) && iv.len() == idx.col_fields.len() && tuple_has_null(iv)
            && tuple_canonical(pk) && pk.len() == pk_arity) ==> (
            (#[trigger] visible_value(
                store,
                index_key(tenant, dataset_id, idx.index_id, iv + pk),
                ts,
            ))
            .is_some()
                <==> match visible_value(store, row_key(tenant, dataset_id, pk), ts) {
                    Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                    None => false,
                }
        )
}

/// Derived-view invariant for a unique index (`Index(σ) == { idx(r) -> pk : (pk, r) in rows(σ) }` on non-null tuples, and `(idx(r), pk)` when containing NULL per `spec/07` lines 330-333).
#[verifier::opaque]
pub open spec fn unique_index_matches_rows(
    store: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    ts: Timestamp,
) -> bool {
    rows_satisfy_unique_index(store, tenant, dataset_id, pk_arity, idx, ts)
        && unique_index_forward_clause(store, tenant, dataset_id, pk_arity, idx, ts)
        && unique_index_backward_clause(store, tenant, dataset_id, pk_arity, idx, ts)
        && unique_index_null_clause(store, tenant, dataset_id, pk_arity, idx, ts)
}

// ============================================================================
// 3. Table-Write Lowering and Index Maintenance Proofs
// ============================================================================

/// Compute the encoded index entry `(key, value)` of `(pk, row)` for a non-unique index.
pub open spec fn non_unique_entry_for_row(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    pk: Seq<KeyValueSpec>,
    row: Value,
) -> Option<(RawKey, Value)> {
    match extract_index_cols(row, idx.col_fields) {
        Some(iv) => Some((
            index_key(tenant, dataset_id, idx.index_id, iv + pk),
            Value::Map(Seq::empty()),
        )),
        None => None,
    }
}

/// Compute the encoded index entry `(key, value, needs_absent_check)` of `(pk, row)` for a unique index.
pub open spec fn unique_entry_for_row(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    pk: Seq<KeyValueSpec>,
    row: Value,
) -> Option<(RawKey, Value, bool)> {
    match extract_index_cols(row, idx.col_fields) {
        Some(iv) => {
            if tuple_has_null(iv) {
                Some((
                    index_key(tenant, dataset_id, idx.index_id, iv + pk),
                    Value::Map(Seq::empty()),
                    false,
                ))
            } else {
                Some((index_key(tenant, dataset_id, idx.index_id, iv), pk_to_value(pk), true))
            }
        }
        None => None,
    }
}

/// Non-unique index maintenance ops for changing `(old_pk_row)` to `(new_pk_row)`.
pub open spec fn non_unique_index_ops(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> Seq<Op> {
    let old_e = match old_row {
        Some((pk, r)) => non_unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    let new_e = match new_row {
        Some((pk, r)) => non_unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    match (old_e, new_e) {
        (None, None) => Seq::empty(),
        (Some((ok, _)), None) => seq![Op::DeleteKey { key: ok }],
        (None, Some((nk, nv))) => seq![Op::Put { key: nk, value: nv }],
        (Some((ok, _)), Some((nk, nv))) => {
            if ok == nk {
                Seq::empty()
            } else {
                seq![Op::DeleteKey { key: ok }, Op::Put { key: nk, value: nv }]
            }
        }
    }
}

/// Specification 07's literal `idx(r') - idx(r)` unique-index lowering (sound when `pk` does not change).
pub open spec fn spec07_unique_index_diff(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> (Seq<Compare>, Seq<Op>) {
    let old_e = match old_row {
        Some((pk, r)) => unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    let new_e = match new_row {
        Some((pk, r)) => unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    match (old_e, new_e) {
        (None, None) => (Seq::empty(), Seq::empty()),
        (Some((ok, _, _)), None) => (Seq::empty(), seq![Op::DeleteKey { key: ok }]),
        (None, Some((nk, nv, check_abs))) => {
            let cmps = if check_abs {
                seq![Compare::Point {
                    key: nk,
                    target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
                }]
            } else {
                Seq::empty()
            };
            (cmps, seq![Op::Put { key: nk, value: nv }])
        }
        (Some((ok, _, _)), Some((nk, nv, check_abs))) => {
            if ok == nk {
                (Seq::empty(), Seq::empty())
            } else {
                let cmps = if check_abs {
                    seq![Compare::Point {
                        key: nk,
                        target: CompareTarget::CreateVersion {
                            op: CompareOp::Equal,
                            expected_ts: 0,
                        },
                    }]
                } else {
                    Seq::empty()
                };
                (cmps, seq![Op::DeleteKey { key: ok }, Op::Put { key: nk, value: nv }])
            }
        }
    }
}

/// General `(e, pk)`-aware unique-index lowering that also updates `nk -> nv` when `ok == nk` and `nv != ov` (PK change).
pub open spec fn general_unique_index_diff(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> (Seq<Compare>, Seq<Op>) {
    let old_e = match old_row {
        Some((pk, r)) => unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    let new_e = match new_row {
        Some((pk, r)) => unique_entry_for_row(tenant, dataset_id, idx, pk, r),
        None => None,
    };
    match (old_e, new_e) {
        (None, None) => (Seq::empty(), Seq::empty()),
        (Some((ok, _, _)), None) => (Seq::empty(), seq![Op::DeleteKey { key: ok }]),
        (None, Some((nk, nv, check_abs))) => {
            let cmps = if check_abs {
                seq![Compare::Point {
                    key: nk,
                    target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
                }]
            } else {
                Seq::empty()
            };
            (cmps, seq![Op::Put { key: nk, value: nv }])
        }
        (Some((ok, ov, _)), Some((nk, nv, check_abs))) => {
            if ok == nk {
                if ov == nv {
                    (Seq::empty(), Seq::empty())
                } else {
                    // Same unique index key owned by the vacated old PK: update stored PK value without requiring absent(nk).
                    (Seq::empty(), seq![Op::Put { key: nk, value: nv }])
                }
            } else {
                let cmps = if check_abs {
                    seq![Compare::Point {
                        key: nk,
                        target: CompareTarget::CreateVersion {
                            op: CompareOp::Equal,
                            expected_ts: 0,
                        },
                    }]
                } else {
                    Seq::empty()
                };
                (cmps, seq![Op::DeleteKey { key: ok }, Op::Put { key: nk, value: nv }])
            }
        }
    }
}

/// Base row compares and operations for a single-row insert, delete or update (including PK change).
pub open spec fn row_change_compares_and_ops(
    tenant: i64,
    dataset_id: i64,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> (Seq<Compare>, Seq<Op>) {
    match (old_row, new_row) {
        (None, None) => (Seq::empty(), Seq::empty()),
        // Insert at new `pk`.
        (None, Some((npk, nr))) => {
            let nk = row_key(tenant, dataset_id, npk);
            (
                seq![Compare::Point {
                    key: nk,
                    target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
                }],
                seq![Op::Put { key: nk, value: nr }],
            )
        }
        // Delete existing `opk` pinned at `old_mod_ts`.
        (Some((opk, _, old_mod_ts)), None) => {
            let ok = row_key(tenant, dataset_id, opk);
            (
                seq![Compare::Point {
                    key: ok,
                    target: CompareTarget::ModVersion {
                        op: CompareOp::Equal,
                        expected_ts: old_mod_ts,
                    },
                }],
                seq![Op::DeleteKey { key: ok }],
            )
        }
        // Update `opk -> npk`.
        (Some((opk, _, old_mod_ts)), Some((npk, nr))) => {
            let ok = row_key(tenant, dataset_id, opk);
            let nk = row_key(tenant, dataset_id, npk);
            if ok == nk {
                (
                    seq![Compare::Point {
                        key: ok,
                        target: CompareTarget::ModVersion {
                            op: CompareOp::Equal,
                            expected_ts: old_mod_ts,
                        },
                    }],
                    seq![Op::Put { key: nk, value: nr }],
                )
            } else {
                (
                    seq![
                        Compare::Point {
                            key: ok,
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: old_mod_ts,
                            },
                        },
                        Compare::Point {
                            key: nk,
                            target: CompareTarget::CreateVersion {
                                op: CompareOp::Equal,
                                expected_ts: 0,
                            },
                        },
                    ],
                    seq![Op::DeleteKey { key: ok }, Op::Put { key: nk, value: nr }],
                )
            }
        }
    }
}

/// Complete lowered transaction for a single-row write maintaining a non-unique index.
pub open spec fn lower_write_with_non_unique_index(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> Txn {
    let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);
    Txn { compares: r_cmps, success: r_ops + i_ops, failure: Seq::empty() }
}

/// Complete lowered transaction for a single-row write maintaining a unique index (`general_unique_index_diff`).
#[verifier::opaque]
pub open spec fn lower_write_with_unique_index(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> Txn {
    let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let (i_cmps, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    Txn { compares: r_cmps + i_cmps, success: r_ops + i_ops, failure: Seq::empty() }
}

/// Helper proving `Put`/`DeleteKey`-only sequences never refuse `check_atomic_targets`.
proof fn lemma_put_delete_ops_no_atomic_targets(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
    ensures
        check_atomic_targets(ops, store, commit_ts).is_none(),
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(match ops[0] { Op::Put { .. } | Op::DeleteKey { .. } => true, _ => false });
        let rest = ops.subrange(1, ops.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        lemma_put_delete_ops_no_atomic_targets(rest, store, commit_ts);
    }
}

/// Helper proving `point_ops_lookup` depends on `store` only through `visible_value(store, probe, commit_ts)`.
proof fn lemma_point_ops_lookup_congruent(
    ops: Seq<Op>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        visible_value(s1, probe, commit_ts) == visible_value(s2, probe, commit_ts),
    ensures
        point_ops_lookup(ops, s1, commit_ts, probe) == point_ops_lookup(ops, s2, commit_ts, probe),
    decreases ops.len(),
{
    if ops.len() > 0 {
        let rest = ops.subrange(1, ops.len() as int);
        lemma_point_ops_lookup_congruent(rest, s1, s2, commit_ts, probe);
    }
}

/// Helper characterizing `apply_ops` of pairwise-distinct `Put`/`DeleteKey` ops on `visible_value`.
proof fn lemma_apply_point_ops_effect(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len()
                ==> op_point_write_key(#[trigger] ops[i]) != op_point_write_key(#[trigger] ops[j]),
    ensures
        check_unique_branch_writes(ops).is_none(),
        check_atomic_targets(ops, store, commit_ts).is_none(),
        visible_value(apply_ops(ops, store, commit_ts).0, probe, commit_ts)
            == point_ops_lookup(ops, store, commit_ts, probe),
    decreases ops.len(),
{
    lemma_put_delete_ops_no_atomic_targets(ops, store, commit_ts);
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
    if ops.len() == 0 {
    } else {
        let head = ops[0];
        let rest = ops.subrange(1, ops.len() as int);
        assert(match head { Op::Put { .. } | Op::DeleteKey { .. } => true, _ => false });
        let mid = apply_single_op(head, store, commit_ts).0;
        assert(mid.events.drop_last() =~= store.events);

        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        assert forall|i: int, j: int|
            0 <= i < j < rest.len() implies op_point_write_key(#[trigger] rest[i])
            != op_point_write_key(#[trigger] rest[j]) by {
            assert(rest[i] == ops[i + 1]);
            assert(rest[j] == ops[j + 1]);
        }
        lemma_apply_point_ops_effect(rest, mid, commit_ts, probe);
        if op_point_write_key(head) == Some(probe) {
            assert forall|i: int| 0 <= i < rest.len() implies op_point_write_key(#[trigger] rest[i])
                != Some(probe) by {
                assert(rest[i] == ops[i + 1]);
                assert(op_point_write_key(ops[0]) != op_point_write_key(ops[i + 1]));
            }
            lemma_point_ops_untouched(rest, mid, commit_ts, probe);
        } else {
            assert(visible_value(mid, probe, commit_ts) == visible_value(store, probe, commit_ts));
            lemma_point_ops_lookup_congruent(rest, mid, store, commit_ts, probe);
        }
    }
}

/// Functional characterization of the value at `probe` after a unique-key sequence of `Put`/`DeleteKey` operations.
pub open spec fn point_ops_lookup(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
    probe: RawKey,
) -> Option<Value>
    decreases ops.len(),
{
    if ops.len() == 0 {
        visible_value(store, probe, commit_ts)
    } else {
        let rest = ops.subrange(1, ops.len() as int);
        match ops[0] {
            Op::Put { key, value } => {
                if key == probe {
                    Some(value)
                } else {
                    point_ops_lookup(rest, store, commit_ts, probe)
                }
            }
            Op::DeleteKey { key } => {
                if key == probe {
                    None
                } else {
                    point_ops_lookup(rest, store, commit_ts, probe)
                }
            }
            _ => point_ops_lookup(rest, store, commit_ts, probe),
        }
    }
}

/// If no operation in `ops` targets `probe`, `point_ops_lookup(ops, store, commit_ts, probe)` equals `visible_value(store, probe, commit_ts)`.
proof fn lemma_point_ops_untouched(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int| 0 <= i < ops.len() ==> op_point_write_key(#[trigger] ops[i]) != Some(probe),
    ensures
        point_ops_lookup(ops, store, commit_ts, probe) == visible_value(store, probe, commit_ts),
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(match ops[0] { Op::Put { .. } | Op::DeleteKey { .. } => true, _ => false });
        assert(op_point_write_key(ops[0]) != Some(probe));
        let rest = ops.subrange(1, ops.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        assert forall|i: int| 0 <= i < rest.len() implies op_point_write_key(#[trigger] rest[i])
            != Some(probe) by {
            assert(rest[i] == ops[i + 1]);
        }
        lemma_point_ops_untouched(rest, store, commit_ts, probe);
    }
}

/// Equal-prefix split on concatenated tuples: if `a1.len() == a2.len()` and `a1 + b1 == a2 + b2`, then `a1 == a2` and `b1 == b2`.
proof fn lemma_seq_split_equal_prefix(
    a1: Seq<KeyValueSpec>,
    b1: Seq<KeyValueSpec>,
    a2: Seq<KeyValueSpec>,
    b2: Seq<KeyValueSpec>,
)
    requires
        a1.len() == a2.len(),
        a1 + b1 == a2 + b2,
    ensures
        a1 == a2,
        b1 == b2,
{
    let n = a1.len() as int;
    assert((a1 + b1).subrange(0, n) =~= a1);
    assert((a2 + b2).subrange(0, n) =~= a2);
    assert((a1 + b1).subrange(n, (a1 + b1).len() as int) =~= b1);
    assert((a2 + b2).subrange(n, (a2 + b2).len() as int) =~= b2);
}

/// Evaluating `eval_compares(a + b, store, ts)` equals `AllTrue` iff both `a` and `b` evaluate to `AllTrue`.
proof fn lemma_eval_compares_concat_all_true(
    a: Seq<Compare>,
    b: Seq<Compare>,
    store: Store,
    ts: Timestamp,
)
    requires
        !(eval_compares(a, store, ts) matches ComparesEval::Refused(_)),
        !(eval_compares(b, store, ts) matches ComparesEval::Refused(_)),
    ensures
        !(eval_compares(a + b, store, ts) matches ComparesEval::Refused(_)),
        (eval_compares(a + b, store, ts) == ComparesEval::AllTrue) <==> (
            eval_compares(a, store, ts) == ComparesEval::AllTrue
                && eval_compares(b, store, ts) == ComparesEval::AllTrue
        ),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
    } else {
        let a_tail = a.subrange(1, a.len() as int);
        assert((a + b)[0] == a[0]);
        assert((a + b).subrange(1, (a + b).len() as int) =~= a_tail + b);
        lemma_eval_compares_concat_all_true(a_tail, b, store, ts);
    }
}

/// Isolated helper characterizing `eval_txn` when `txn.failure` is empty and `txn.success` passes branch checks.
proof fn lemma_eval_index_txn(txn: Txn, store_tau: Store, commit_ts: Timestamp)
    requires
        txn.failure == Seq::<Op>::empty(),
        !(eval_compares(txn.compares, store_tau, commit_ts) matches ComparesEval::Refused(_)),
        check_unique_branch_writes(txn.success).is_none(),
        check_atomic_targets(txn.success, store_tau, commit_ts).is_none(),
    ensures
        match eval_txn(txn, store_tau, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                eval_compares(txn.compares, store_tau, commit_ts) == ComparesEval::AllTrue
                    && after == apply_ops(txn.success, store_tau, commit_ts).0
            }
            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                eval_compares(txn.compares, store_tau, commit_ts) == ComparesEval::SomeFalse
                    && after == store_tau
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_empty_branch_valid(store_tau, commit_ts);
}

/// Non-unique index preservation theorem: any committed table insert, delete or update (including PK change) keeps `non_unique_index_matches_rows` true.
pub proof fn lemma_non_unique_index_view_preserved(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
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
        idx.index_id >= 1,
        pk_arity >= 1,
        non_unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, omod)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && match visible_record(store_s, row_key(tenant, dataset_id, opk), snapshot) {
                        Some(rec) => rec.value == orow && rec.mod_ts == omod,
                        None => false,
                    }
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
    ensures
        ({
            let txn = lower_write_with_non_unique_index(tenant, dataset_id, idx, old_row, new_row);
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    non_unique_index_matches_rows(after, tenant, dataset_id, pk_arity, idx, commit_ts)
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            }
        }),
{
    let txn = lower_write_with_non_unique_index(tenant, dataset_id, idx, old_row, new_row);
    let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);
    let all_ops = r_ops + i_ops;

    lemma_row_and_non_unique_ops_disjoint(tenant, dataset_id, idx, old_row, new_row, all_ops);
    lemma_apply_point_ops_effect(all_ops, store_tau, commit_ts, Seq::empty());

    assert(!(eval_compares(r_cmps, store_tau, commit_ts) matches ComparesEval::Refused(_))) by {
        reveal_with_fuel(eval_compares, 3);
        if r_cmps.len() == 1 {
            assert(r_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
        } else if r_cmps.len() == 2 {
            assert(r_cmps.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        }
    }
    lemma_eval_index_txn(txn, store_tau, commit_ts);

    if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
        eval_txn(txn, store_tau, commit_ts)
    {
        reveal_with_fuel(eval_compares, 3);
        if let Some((opk, orow, _omod)) = old_row {
            let ok = row_key(tenant, dataset_id, opk);
            assert(eval_single_compare(r_cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(
                store_s,
                later,
                store_tau,
                ok,
                snapshot,
                commit_ts,
            );
            assert(visible_value(store_tau, ok, commit_ts) == Some(orow));
        }
        if let (None, Some((npk, _))) = (old_row, new_row) {
            let nk = row_key(tenant, dataset_id, npk);
            assert(r_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
            assert(eval_single_compare(r_cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            if let Some(rec) = visible_record(store_tau, nk, commit_ts) {
                lemma_visible_record_wf(store_tau.events, nk, commit_ts);
                assert(rec.create_ts > 0);
            }
            assert(visible_value(store_tau, nk, commit_ts).is_none());
        }
        if let (Some((opk, _, _)), Some((npk, _))) = (old_row, new_row) {
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                npk,
                Seq::empty(),
                Seq::empty(),
            );
            let ok = row_key(tenant, dataset_id, opk);
            let nk = row_key(tenant, dataset_id, npk);
            if ok != nk {
                assert(r_cmps.subrange(1, 2)[0] == r_cmps[1]);
                assert(r_cmps.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
                assert(eval_single_compare(r_cmps[1], store_tau, commit_ts) == ComparesEval::AllTrue);
                if let Some(rec) = visible_record(store_tau, nk, commit_ts) {
                    lemma_visible_record_wf(store_tau.events, nk, commit_ts);
                    assert(rec.create_ts > 0);
                }
                assert(visible_value(store_tau, nk, commit_ts).is_none());
            }
        }

        assert(non_unique_index_matches_rows(after, tenant, dataset_id, pk_arity, idx, commit_ts)) by {
            reveal(non_unique_index_matches_rows);
            assert forall|idx_vals: Seq<KeyValueSpec>, pk: Seq<KeyValueSpec>|
                (tuple_canonical(idx_vals) && idx_vals.len() == idx.col_fields.len()
                    && tuple_canonical(pk) && pk.len() == pk_arity) implies (
                    (#[trigger] visible_value(
                        after,
                        index_key(tenant, dataset_id, idx.index_id, idx_vals + pk),
                        commit_ts,
                    ))
                    .is_some()
                        <==> match visible_value(after, row_key(tenant, dataset_id, pk), commit_ts) {
                            Some(r) => extract_index_cols(r, idx.col_fields) == Some(idx_vals),
                            None => false,
                        }
                ) by {
                let ik = index_key(tenant, dataset_id, idx.index_id, idx_vals + pk);
                let rk = row_key(tenant, dataset_id, pk);
                lemma_concat_canonical(idx_vals, pk);
                lemma_apply_point_ops_effect(all_ops, store_tau, commit_ts, ik);
                lemma_apply_point_ops_effect(all_ops, store_tau, commit_ts, rk);
                lemma_non_unique_post_key_equivalence(
                    store_tau,
                    tenant,
                    dataset_id,
                    pk_arity,
                    idx,
                    old_row,
                    new_row,
                    commit_ts,
                    idx_vals,
                    pk,
                );
            }
        }
    }
}

/// Helper proving `r_ops + i_ops` has pairwise distinct `Put`/`DeleteKey` keys for non-unique index writes.
proof fn lemma_row_and_non_unique_ops_disjoint(
    tenant: i64,
    dataset_id: i64,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    ops: Seq<Op>,
)
    requires
        idx.index_id >= 1,
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row {
                Some((pk, r, _)) => Some((pk, r)),
                None => None,
            };
            let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops
        }),
    ensures
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> op_point_write_key(#[trigger] ops[i])
                != op_point_write_key(#[trigger] ops[j]),
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        lemma_concat_canonical(oiv, opk);
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            opk,
            opk,
            oiv + opk,
            oiv + opk,
        );
        if let Some((npk, nrow)) = new_row {
            lemma_extract_index_cols_canonical(nrow, idx.col_fields);
            let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
            lemma_concat_canonical(niv, npk);
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                npk,
                oiv + opk,
                niv + npk,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                npk,
                opk,
                oiv + opk,
                niv + npk,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                npk,
                niv + npk,
                oiv + opk,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                npk,
                opk,
                niv + npk,
                oiv + opk,
            );
        }
    } else if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        lemma_concat_canonical(niv, npk);
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            npk,
            npk,
            niv + npk,
            niv + npk,
        );
    }

    assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
        Op::Put { .. } | Op::DeleteKey { .. } => true,
        _ => false,
    } by {
        if i < r_ops.len() {
            assert(ops[i] == r_ops[i]);
        } else {
            assert(ops[i] == i_ops[i - r_ops.len()]);
        }
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies op_point_write_key(#[trigger] ops[i])
        != op_point_write_key(#[trigger] ops[j]) by {
        if i < r_ops.len() && j < r_ops.len() {
            assert(ops[i] == r_ops[i] && ops[j] == r_ops[j]);
        } else if i >= r_ops.len() && j >= r_ops.len() {
            assert(ops[i] == i_ops[i - r_ops.len()] && ops[j] == i_ops[j - r_ops.len()]);
        } else {
            assert(ops[i] == r_ops[i] && ops[j] == i_ops[j - r_ops.len()]);
        }
    }
}

/// Per-key post-state equivalence helper for `lemma_non_unique_index_view_preserved`.
proof fn lemma_non_unique_post_key_equivalence(
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
    idx_vals: Seq<KeyValueSpec>,
    pk: Seq<KeyValueSpec>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        tuple_canonical(idx_vals),
        idx_vals.len() == idx.col_fields.len(),
        tuple_canonical(pk),
        pk.len() == pk_arity,
        non_unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts)
                        == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
                    && ((match old_row { Some((opk, _, _)) => opk != npk, None => true })
                        ==> visible_value(store_tau, row_key(tenant, dataset_id, npk), commit_ts).is_none())
            }
            None => true,
        },
    ensures
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row {
                Some((p, r, _)) => Some((p, r)),
                None => None,
            };
            let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);
            let ops = r_ops + i_ops;
            let ik = index_key(tenant, dataset_id, idx.index_id, idx_vals + pk);
            let rk = row_key(tenant, dataset_id, pk);
            point_ops_lookup(ops, store_tau, commit_ts, ik).is_some()
                <==> match point_ops_lookup(ops, store_tau, commit_ts, rk) {
                    Some(r) => extract_index_cols(r, idx.col_fields) == Some(idx_vals),
                    None => false,
                }
        }),
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((p, r, _)) => Some((p, r)),
        None => None,
    };
    let i_ops = non_unique_index_ops(tenant, dataset_id, idx, old_pair, new_row);
    let ops = r_ops + i_ops;
    let ik = index_key(tenant, dataset_id, idx.index_id, idx_vals + pk);
    let rk = row_key(tenant, dataset_id, pk);

    lemma_concat_canonical(idx_vals, pk);
    reveal(non_unique_index_matches_rows);
    reveal_with_fuel(point_ops_lookup, 5);

    // Trigger pre-state invariant on `(idx_vals, pk)`.
    assert(visible_value(store_tau, ik, commit_ts).is_some()
        <==> match visible_value(store_tau, rk, commit_ts) {
            Some(r) => extract_index_cols(r, idx.col_fields) == Some(idx_vals),
            None => false,
        });

    lemma_dataset_key_disjointness(
        tenant,
        dataset_id,
        idx.index_id,
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
        pk,
        pk,
        idx_vals + pk,
        idx_vals + pk,
    );

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        lemma_concat_canonical(oiv, opk);
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            opk,
            pk,
            oiv + opk,
            idx_vals + pk,
        );
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            pk,
            opk,
            oiv + opk,
            idx_vals + pk,
        );
        if index_key(tenant, dataset_id, idx.index_id, oiv + opk) == ik {
            assert(oiv + opk == idx_vals + pk);
            lemma_seq_split_equal_prefix(oiv, opk, idx_vals, pk);
        }
    }
    if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        lemma_concat_canonical(niv, npk);
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            npk,
            pk,
            niv + npk,
            idx_vals + pk,
        );
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            pk,
            npk,
            niv + npk,
            idx_vals + pk,
        );
        if index_key(tenant, dataset_id, idx.index_id, niv + npk) == ik {
            assert(niv + npk == idx_vals + pk);
            lemma_seq_split_equal_prefix(niv, npk, idx_vals, pk);
        }
    }
    if let (Some((opk, orow, _)), Some((npk, nrow))) = (old_row, new_row) {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        lemma_concat_canonical(oiv, opk);
        lemma_concat_canonical(niv, npk);
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            opk,
            npk,
            oiv + opk,
            niv + npk,
        );
        if index_key(tenant, dataset_id, idx.index_id, oiv + opk)
            == index_key(tenant, dataset_id, idx.index_id, niv + npk)
        {
            lemma_seq_split_equal_prefix(oiv, opk, niv, npk);
        }
    }

    lemma_expose_ops_shape(r_ops, i_ops);
}

/// Unique-index duplicate refusal theorem: if another live row `other_pk != npk` already owns the non-null unique index tuple of `nrow`, `lower_write_with_unique_index` fails its compare (`succeeded == false`) and leaves the store completely unchanged.
pub proof fn lemma_unique_index_refuses_duplicate(
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    npk: Seq<KeyValueSpec>,
    nrow: Value,
    other_pk: Seq<KeyValueSpec>,
    other_row: Value,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        idx.index_id >= 1,
        pk_arity >= 1,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        tuple_canonical(npk),
        npk.len() == pk_arity,
        tuple_canonical(other_pk),
        other_pk.len() == pk_arity,
        visible_value(store_tau, row_key(tenant, dataset_id, other_pk), commit_ts)
            == Some(other_row),
        extract_index_cols(nrow, idx.col_fields).is_some(),
        !tuple_has_null(extract_index_cols(nrow, idx.col_fields).unwrap()),
        extract_index_cols(other_row, idx.col_fields) == extract_index_cols(nrow, idx.col_fields),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && other_pk != opk
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts)
                        == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => other_pk != npk,
        },
    ensures
        ({
            let txn = lower_write_with_unique_index(
                tenant,
                dataset_id,
                idx,
                old_row,
                Some((npk, nrow)),
            );
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded, .. } => {
                    !succeeded && after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            }
        }),
{
    let new_row = Some((npk, nrow));
    let txn = lower_write_with_unique_index(tenant, dataset_id, idx, old_row, new_row);
    let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let (i_cmps, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
    lemma_extract_index_cols_canonical(nrow, idx.col_fields);

    // By unique_index_matches_rows, other_pk owns `index_key(..., niv)` in `store_tau`.
    let nk = index_key(tenant, dataset_id, idx.index_id, niv);
    assert(visible_value(store_tau, nk, commit_ts) == Some(pk_to_value(other_pk))) by {
        reveal(unique_index_matches_rows);
        reveal(unique_index_forward_clause);
    }
    let nrec = visible_record(store_tau, nk, commit_ts).unwrap();
    lemma_visible_record_wf(store_tau.events, nk, commit_ts);
    assert(nrec.create_ts > 0);

    // If old_row is Some((opk, orow, _)), since `rows_satisfy_unique_index` holds and `other_pk != opk`, `orow` cannot have `oiv == niv`.
    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        assert(oiv != niv) by {
            reveal(unique_index_matches_rows);
            reveal(rows_satisfy_unique_index);
        }
        if tuple_has_null(oiv) {
            lemma_concat_canonical(oiv, opk);
            if index_key(tenant, dataset_id, idx.index_id, oiv + opk) == nk {
                lemma_dataset_key_disjointness(
                    tenant,
                    dataset_id,
                    idx.index_id,
                    Seq::empty(),
                    Seq::empty(),
                    Seq::empty(),
                    opk,
                    opk,
                    oiv + opk,
                    niv,
                );
                assert((oiv + opk).len() == niv.len());
            }
        } else {
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                opk,
                oiv,
                niv,
            );
        }
    }

    assert(i_cmps =~= seq![Compare::Point {
        key: nk,
        target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
    }]);
    assert(eval_compares(i_cmps, store_tau, commit_ts) == ComparesEval::SomeFalse) by {
        reveal_with_fuel(eval_compares, 2);
        assert(i_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
    }
    lemma_lower_write_with_unique_index_exec(
        tenant,
        dataset_id,
        pk_arity,
        idx,
        old_row,
        new_row,
        store_tau,
        commit_ts,
    );
}

/// Execution characterization of `lower_write_with_unique_index` isolated from store-history and index-view invariants.
proof fn lemma_lower_write_with_unique_index_exec(
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
    ensures
        ({
            let txn = lower_write_with_unique_index(tenant, dataset_id, idx, old_row, new_row);
            let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row {
                Some((pk, r, _)) => Some((pk, r)),
                None => None,
            };
            let (i_cmps, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    eval_compares(r_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
                        && eval_compares(i_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
                        && after == apply_ops(r_ops + i_ops, store_tau, commit_ts).0
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    !(eval_compares(r_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
                        && eval_compares(i_cmps, store_tau, commit_ts) == ComparesEval::AllTrue)
                        && after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            }
        }),
{
    reveal(lower_write_with_unique_index);
    let txn = lower_write_with_unique_index(tenant, dataset_id, idx, old_row, new_row);
    let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let (i_cmps, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    let all_ops = r_ops + i_ops;

    lemma_row_and_unique_ops_disjoint(tenant, dataset_id, pk_arity, idx, old_row, new_row, all_ops);
    lemma_apply_point_ops_effect(all_ops, store_tau, commit_ts, Seq::empty());
    assert(!(eval_compares(r_cmps, store_tau, commit_ts) matches ComparesEval::Refused(_))
        && !(eval_compares(i_cmps, store_tau, commit_ts) matches ComparesEval::Refused(_))) by {
        reveal_with_fuel(eval_compares, 3);
        if r_cmps.len() == 1 {
            assert(r_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
        } else if r_cmps.len() == 2 {
            assert(r_cmps.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        }
        if i_cmps.len() == 1 {
            assert(i_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
        }
    }
    lemma_eval_compares_concat_all_true(r_cmps, i_cmps, store_tau, commit_ts);
    lemma_eval_index_txn(txn, store_tau, commit_ts);
}

/// Helper proving `r_ops + i_ops` has pairwise distinct `Put`/`DeleteKey` keys for `general_unique_index_diff`.
proof fn lemma_row_and_unique_ops_disjoint(
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    ops: Seq<Op>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row {
                Some((pk, r, _)) => Some((pk, r)),
                None => None,
            };
            let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops
        }),
    ensures
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> op_point_write_key(#[trigger] ops[i])
                != op_point_write_key(#[trigger] ops[j]),
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        if tuple_has_null(oiv) {
            lemma_concat_canonical(oiv, opk);
        }
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            opk,
            opk,
            osuf,
            osuf,
        );
        if let Some((npk, nrow)) = new_row {
            lemma_extract_index_cols_canonical(nrow, idx.col_fields);
            let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
            let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
            if tuple_has_null(niv) {
                lemma_concat_canonical(niv, npk);
            }
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                npk,
                osuf,
                nsuf,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                npk,
                opk,
                osuf,
                nsuf,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                opk,
                npk,
                nsuf,
                osuf,
            );
            lemma_dataset_key_disjointness(
                tenant,
                dataset_id,
                idx.index_id,
                Seq::empty(),
                Seq::empty(),
                Seq::empty(),
                npk,
                opk,
                nsuf,
                osuf,
            );
        }
    } else if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        if tuple_has_null(niv) {
            lemma_concat_canonical(niv, npk);
        }
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            idx.index_id,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            npk,
            npk,
            nsuf,
            nsuf,
        );
    }

    assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
        Op::Put { .. } | Op::DeleteKey { .. } => true,
        _ => false,
    } by {
        if i < r_ops.len() {
            assert(ops[i] == r_ops[i]);
        } else {
            assert(ops[i] == i_ops[i - r_ops.len()]);
        }
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies op_point_write_key(#[trigger] ops[i])
        != op_point_write_key(#[trigger] ops[j]) by {
        if i < r_ops.len() && j < r_ops.len() {
            assert(ops[i] == r_ops[i] && ops[j] == r_ops[j]);
        } else if i >= r_ops.len() && j >= r_ops.len() {
            assert(ops[i] == i_ops[i - r_ops.len()] && ops[j] == i_ops[j - r_ops.len()]);
        } else {
            assert(ops[i] == r_ops[i] && ops[j] == i_ops[j - r_ops.len()]);
        }
    }
}

/// Helper proving `general_unique_index_diff` equals `spec07_unique_index_diff` whenever `opk == npk`.
proof fn lemma_general_unique_diff_matches_spec07_on_same_pk(
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_pair: Option<(Seq<KeyValueSpec>, Value)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        match old_pair {
            Some((opk, orow)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
    ensures
        (match (old_pair, new_row) {
            (Some((opk, _)), Some((npk, _))) => opk == npk,
            _ => true,
        }) ==> general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row)
            == spec07_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row),
{
    if let (Some((opk, orow)), Some((npk, nrow))) = (old_pair, new_row) {
        if opk == npk {
            if let (Some((ok, _ov, _)), Some((nk, _nv, _))) = (
                unique_entry_for_row(tenant, dataset_id, idx, opk, orow),
                unique_entry_for_row(tenant, dataset_id, idx, npk, nrow),
            ) {
                if ok == nk {
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                    lemma_extract_index_cols_canonical(orow, idx.col_fields);
                    lemma_extract_index_cols_canonical(nrow, idx.col_fields);
                    if tuple_has_null(oiv) != tuple_has_null(niv) {
                        if tuple_has_null(oiv) {
                            lemma_concat_canonical(oiv, opk);
                            assert((oiv + opk).len() != niv.len());
                            lemma_dataset_key_disjointness(
                                tenant,
                                dataset_id,
                                idx.index_id,
                                Seq::empty(),
                                Seq::empty(),
                                Seq::empty(),
                                opk,
                                opk,
                                oiv + opk,
                                niv,
                            );
                        } else {
                            lemma_concat_canonical(niv, npk);
                            assert(oiv.len() != (niv + npk).len());
                            lemma_dataset_key_disjointness(
                                tenant,
                                dataset_id,
                                idx.index_id,
                                Seq::empty(),
                                Seq::empty(),
                                Seq::empty(),
                                opk,
                                opk,
                                oiv,
                                niv + npk,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Unique-index view preservation theorem: any committed insert, delete, same-PK update or PK-changing update under `lower_write_with_unique_index` preserves `unique_index_matches_rows` (and agrees with `spec07_unique_index_diff` whenever `opk == npk`).
pub proof fn lemma_unique_index_view_preserved(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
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
        idx.index_id >= 1,
        pk_arity >= 1,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, omod)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && match visible_record(store_s, row_key(tenant, dataset_id, opk), snapshot) {
                        Some(rec) => rec.value == orow && rec.mod_ts == omod,
                        None => false,
                    }
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
    ensures
        ({
            let old_pair = match old_row {
                Some((pk, r, _)) => Some((pk, r)),
                None => None,
            };
            let same_pk = match (old_pair, new_row) {
                (Some((opk, _)), Some((npk, _))) => opk == npk,
                _ => true,
            };
            let txn = lower_write_with_unique_index(tenant, dataset_id, idx, old_row, new_row);
            (same_pk ==> general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row)
                == spec07_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row))
                && match eval_txn(txn, store_tau, commit_ts) {
                    TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                        unique_index_matches_rows(after, tenant, dataset_id, pk_arity, idx, commit_ts)
                    }
                    TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                        after == store_tau
                    }
                    TxnExecResult::Refused { .. } => false,
                }
        }),
{
    let old_pair = match old_row {
        Some((pk, r, _)) => Some((pk, r)),
        None => None,
    };
    lemma_general_unique_diff_matches_spec07_on_same_pk(
        tenant,
        dataset_id,
        pk_arity,
        idx,
        old_pair,
        new_row,
    );

    let txn = lower_write_with_unique_index(tenant, dataset_id, idx, old_row, new_row);
    lemma_lower_write_with_unique_index_exec(
        tenant,
        dataset_id,
        pk_arity,
        idx,
        old_row,
        new_row,
        store_tau,
        commit_ts,
    );

    if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
        eval_txn(txn, store_tau, commit_ts)
    {
        lemma_unique_index_post_state(
            store_s,
            later,
            store_tau,
            after,
            tenant,
            dataset_id,
            pk_arity,
            idx,
            old_row,
            new_row,
            snapshot,
            commit_ts,
        );
    }
}

/// Extract the `store_tau` row pre-state facts established by `eval_compares(r_cmps)`.
proof fn lemma_row_compares_establish_prestate(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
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
        pk_arity >= 1,
        match old_row {
            Some((opk, orow, omod)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && match visible_record(store_s, row_key(tenant, dataset_id, opk), snapshot) {
                        Some(rec) => rec.value == orow && rec.mod_ts == omod,
                        None => false,
                    }
            }
            None => true,
        },
        match new_row {
            Some((npk, _)) => tuple_canonical(npk) && npk.len() == pk_arity,
            None => true,
        },
        eval_compares(
            row_change_compares_and_ops(tenant, dataset_id, old_row, new_row).0,
            store_tau,
            commit_ts,
        ) == ComparesEval::AllTrue,
    ensures
        match old_row {
            Some((opk, orow, _)) => {
                visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow)
            }
            None => true,
        },
        match new_row {
            Some((npk, _)) => {
                (match old_row { Some((opk, _, _)) => opk != npk, None => true })
                    ==> visible_value(store_tau, row_key(tenant, dataset_id, npk), commit_ts).is_none()
            }
            None => true,
        },
{
    let (r_cmps, _) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    reveal_with_fuel(eval_compares, 3);

    if let Some((opk, orow, _)) = old_row {
        let ok = row_key(tenant, dataset_id, opk);
        assert(eval_single_compare(r_cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        lemma_pinned_mod_version_preserves_record(
            store_s,
            later,
            store_tau,
            ok,
            snapshot,
            commit_ts,
        );
        assert(visible_value(store_tau, ok, commit_ts) == Some(orow));
    }
    if let (None, Some((npk, _))) = (old_row, new_row) {
        let nk = row_key(tenant, dataset_id, npk);
        assert(r_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(eval_single_compare(r_cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        if let Some(rec) = visible_record(store_tau, nk, commit_ts) {
            lemma_visible_record_wf(store_tau.events, nk, commit_ts);
            assert(rec.create_ts > 0);
        }
        assert(visible_value(store_tau, nk, commit_ts).is_none());
    }
    if let (Some((opk, _, _)), Some((npk, _))) = (old_row, new_row) {
        lemma_dataset_key_disjointness(
            tenant,
            dataset_id,
            1,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            opk,
            npk,
            Seq::empty(),
            Seq::empty(),
        );
        let ok = row_key(tenant, dataset_id, opk);
        let nk = row_key(tenant, dataset_id, npk);
        if ok != nk {
            assert(r_cmps.subrange(1, 2)[0] == r_cmps[1]);
            assert(r_cmps.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
            assert(eval_single_compare(r_cmps[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            if let Some(rec) = visible_record(store_tau, nk, commit_ts) {
                lemma_visible_record_wf(store_tau.events, nk, commit_ts);
                assert(rec.create_ts > 0);
            }
            assert(visible_value(store_tau, nk, commit_ts).is_none());
        }
    }
}

/// Extract the `store_tau` index-key absence fact established by `eval_compares(i_cmps)`.
proof fn lemma_unique_index_cmps_establish_absent(
    store_tau: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        idx.index_id >= 1,
        pk_arity >= 1,
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
        ({
            let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
            let (i_cmps, _) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            eval_compares(i_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
        }),
    ensures
        match new_row {
            Some((_, nrow)) => {
                let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                !tuple_has_null(niv) ==> (
                    match old_row {
                        Some((_, orow, _)) => {
                            let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                            (!tuple_has_null(oiv) && oiv == niv)
                                || visible_value(
                                    store_tau,
                                    index_key(tenant, dataset_id, idx.index_id, niv),
                                    commit_ts,
                                )
                                .is_none()
                        }
                        None => visible_value(
                            store_tau,
                            index_key(tenant, dataset_id, idx.index_id, niv),
                            commit_ts,
                        )
                        .is_none(),
                    }
                )
            }
            None => true,
        },
{
    let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
    let (i_cmps, _) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    reveal_with_fuel(eval_compares, 2);

    if let Some((_npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        if !tuple_has_null(niv) {
            let nk_idx = index_key(tenant, dataset_id, idx.index_id, niv);
            let same_idx_key = match old_row {
                Some((_, orow, _)) => {
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    !tuple_has_null(oiv) && oiv == niv
                }
                None => false,
            };
            if !same_idx_key {
                if let Some((opk, orow, _)) = old_row {
                    lemma_extract_index_cols_canonical(orow, idx.col_fields);
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    if tuple_has_null(oiv) {
                        lemma_concat_canonical(oiv, opk);
                        assert((oiv + opk).len() != niv.len());
                        lemma_dataset_key_disjointness(
                            tenant,
                            dataset_id,
                            idx.index_id,
                            Seq::empty(),
                            Seq::empty(),
                            Seq::empty(),
                            opk,
                            opk,
                            oiv + opk,
                            niv,
                        );
                    } else {
                        lemma_dataset_key_disjointness(
                            tenant,
                            dataset_id,
                            idx.index_id,
                            Seq::empty(),
                            Seq::empty(),
                            Seq::empty(),
                            opk,
                            opk,
                            oiv,
                            niv,
                        );
                    }
                }
                assert(i_cmps.len() == 1);
                assert(i_cmps.subrange(1, 1) =~= Seq::<Compare>::empty());
                assert(eval_single_compare(i_cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
                if let Some(rec) = visible_record(store_tau, nk_idx, commit_ts) {
                    lemma_visible_record_wf(store_tau.events, nk_idx, commit_ts);
                    assert(rec.create_ts > 0);
                }
                assert(visible_value(store_tau, nk_idx, commit_ts).is_none());
            }
        }
    }
}

/// Post-state verification helper establishing all four clauses of `unique_index_matches_rows` on `after`.
proof fn lemma_unique_index_post_state(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    after: Store,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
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
        idx.index_id >= 1,
        pk_arity >= 1,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, omod)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && match visible_record(store_s, row_key(tenant, dataset_id, opk), snapshot) {
                        Some(rec) => rec.value == orow && rec.mod_ts == omod,
                        None => false,
                    }
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
            }
            None => true,
        },
        ({
            let (r_cmps, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
            let (i_cmps, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            eval_compares(r_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
                && eval_compares(i_cmps, store_tau, commit_ts) == ComparesEval::AllTrue
                && after == apply_ops(r_ops + i_ops, store_tau, commit_ts).0
        }),
    ensures
        unique_index_matches_rows(after, tenant, dataset_id, pk_arity, idx, commit_ts),
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    let ops = r_ops + i_ops;

    lemma_row_compares_establish_prestate(
        store_s,
        later,
        store_tau,
        tenant,
        dataset_id,
        pk_arity,
        old_row,
        new_row,
        snapshot,
        commit_ts,
    );
    lemma_unique_index_cmps_establish_absent(
        store_tau,
        tenant,
        dataset_id,
        pk_arity,
        idx,
        old_row,
        new_row,
        commit_ts,
    );

    assert(rows_satisfy_unique_index(after, tenant, dataset_id, pk_arity, idx, commit_ts)) by {
        reveal(rows_satisfy_unique_index);
        assert forall|pk1: Seq<KeyValueSpec>, pk2: Seq<KeyValueSpec>|
            (tuple_canonical(pk1) && pk1.len() == pk_arity && tuple_canonical(pk2) && pk2.len() == pk_arity)
            implies match (
                #[trigger] visible_value(after, row_key(tenant, dataset_id, pk1), commit_ts),
                #[trigger] visible_value(after, row_key(tenant, dataset_id, pk2), commit_ts),
            ) {
                (Some(r1), Some(r2)) => match (
                    extract_index_cols(r1, idx.col_fields),
                    extract_index_cols(r2, idx.col_fields),
                ) {
                    (Some(iv1), Some(iv2)) => {
                        (!tuple_has_null(iv1) && iv1 == iv2) ==> pk1 == pk2
                    }
                    _ => true,
                },
                _ => true,
            } by {
            lemma_unique_row_pair_check(
                store_tau,
                after,
                ops,
                tenant,
                dataset_id,
                pk_arity,
                idx,
                old_row,
                new_row,
                commit_ts,
                pk1,
                pk2,
            );
        }
    }

    assert(unique_index_forward_clause(after, tenant, dataset_id, pk_arity, idx, commit_ts)) by {
        reveal(unique_index_forward_clause);
        assert forall|pk: Seq<KeyValueSpec>|
            (tuple_canonical(pk) && pk.len() == pk_arity) implies match #[trigger] visible_value(
                after,
                row_key(tenant, dataset_id, pk),
                commit_ts,
            ) {
                Some(r) => match extract_index_cols(r, idx.col_fields) {
                    Some(iv) => !tuple_has_null(iv) ==> visible_value(
                        after,
                        index_key(tenant, dataset_id, idx.index_id, iv),
                        commit_ts,
                    ) == Some(pk_to_value(pk)),
                    None => true,
                },
                None => true,
            } by {
            lemma_unique_forward_check(
                store_tau,
                after,
                ops,
                tenant,
                dataset_id,
                pk_arity,
                idx,
                old_row,
                new_row,
                commit_ts,
                pk,
            );
        }
    }

    assert(unique_index_backward_clause(after, tenant, dataset_id, pk_arity, idx, commit_ts)) by {
        reveal(unique_index_backward_clause);
        assert forall|iv: Seq<KeyValueSpec>|
            (tuple_canonical(iv) && iv.len() == idx.col_fields.len() && !tuple_has_null(iv))
            implies match #[trigger] visible_value(
                after,
                index_key(tenant, dataset_id, idx.index_id, iv),
                commit_ts,
            ) {
                Some(v) => exists|pk: Seq<KeyValueSpec>|
                    tuple_canonical(pk) && pk.len() == pk_arity && v == pk_to_value(pk)
                        && match #[trigger] visible_value(
                            after,
                            row_key(tenant, dataset_id, pk),
                            commit_ts,
                        ) {
                            Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                            None => false,
                        },
                None => true,
            } by {
            lemma_unique_backward_check(
                store_tau,
                after,
                ops,
                tenant,
                dataset_id,
                pk_arity,
                idx,
                old_row,
                new_row,
                commit_ts,
                iv,
            );
        }
    }

    assert(unique_index_null_clause(after, tenant, dataset_id, pk_arity, idx, commit_ts)) by {
        reveal(unique_index_null_clause);
        assert forall|iv: Seq<KeyValueSpec>, pk: Seq<KeyValueSpec>|
            (tuple_canonical(iv) && iv.len() == idx.col_fields.len() && tuple_has_null(iv)
                && tuple_canonical(pk) && pk.len() == pk_arity) implies (
                (#[trigger] visible_value(
                    after,
                    index_key(tenant, dataset_id, idx.index_id, iv + pk),
                    commit_ts,
                ))
                .is_some()
                    <==> match visible_value(after, row_key(tenant, dataset_id, pk), commit_ts) {
                        Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                        None => false,
                    }
            ) by {
            lemma_unique_null_entry_check(
                store_tau,
                after,
                ops,
                tenant,
                dataset_id,
                pk_arity,
                idx,
                old_row,
                new_row,
                commit_ts,
                iv,
                pk,
            );
        }
    }

    reveal(unique_index_matches_rows);
}

/// Expose `ops` subranges of `r_ops + i_ops` for `point_ops_lookup` unfolding.
proof fn lemma_expose_ops_shape(r_ops: Seq<Op>, i_ops: Seq<Op>)
    requires
        r_ops.len() <= 2,
        i_ops.len() <= 2,
    ensures
        ({
            let ops = r_ops + i_ops;
            (r_ops.len() == 0 && i_ops.len() == 0 ==> ops == Seq::<Op>::empty())
                && (ops.len() == 1 ==> ops.subrange(1, 1) == Seq::<Op>::empty())
                && (ops.len() == 2 ==> (
                    ops.subrange(1, 2) == seq![ops[1]]
                        && ops.subrange(1, 2).subrange(1, 1) == Seq::<Op>::empty()
                ))
                && (ops.len() == 3 ==> (
                    ops.subrange(1, 3) == seq![ops[1], ops[2]]
                        && ops.subrange(1, 3).subrange(1, 2) == seq![ops[2]]
                        && ops.subrange(1, 3).subrange(1, 2).subrange(1, 1) == Seq::<Op>::empty()
                ))
                && (ops.len() == 4 ==> (
                    ops.subrange(1, 4) == seq![ops[1], ops[2], ops[3]]
                        && ops.subrange(1, 4).subrange(1, 3) == seq![ops[2], ops[3]]
                        && ops.subrange(1, 4).subrange(1, 3).subrange(1, 2) == seq![ops[3]]
                        && ops.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
                            == Seq::<Op>::empty()
                ))
        }),
{
    let ops = r_ops + i_ops;
    if ops.len() == 0 {
        assert(ops =~= Seq::<Op>::empty());
    } else if ops.len() == 1 {
        assert(ops.subrange(1, 1) =~= Seq::<Op>::empty());
    } else if ops.len() == 2 {
        assert(ops.subrange(1, 2) =~= seq![ops[1]]);
        assert(ops.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    } else if ops.len() == 3 {
        assert(ops.subrange(1, 3) =~= seq![ops[1], ops[2]]);
        assert(ops.subrange(1, 3).subrange(1, 2) =~= seq![ops[2]]);
        assert(ops.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    } else if ops.len() == 4 {
        assert(ops.subrange(1, 4) =~= seq![ops[1], ops[2], ops[3]]);
        assert(ops.subrange(1, 4).subrange(1, 3) =~= seq![ops[2], ops[3]]);
        assert(ops.subrange(1, 4).subrange(1, 3).subrange(1, 2) =~= seq![ops[3]]);
        assert(ops.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    }
}

/// Clause 1 helper: `rows_satisfy_unique_index` for a specific pair `(pk1, pk2)` on `after`.
proof fn lemma_unique_row_pair_check(
    store_tau: Store,
    after: Store,
    ops: Seq<Op>,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
    pk1: Seq<KeyValueSpec>,
    pk2: Seq<KeyValueSpec>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        tuple_canonical(pk1) && pk1.len() == pk_arity,
        tuple_canonical(pk2) && pk2.len() == pk_arity,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
                    && ({
                        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                        !tuple_has_null(niv) ==> (
                            match old_row {
                                Some((_, orow, _)) => {
                                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                                    (!tuple_has_null(oiv) && oiv == niv)
                                        || visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, niv), commit_ts).is_none()
                                }
                                None => visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, niv), commit_ts).is_none(),
                            }
                        )
                    })
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
            let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops && after == apply_ops(ops, store_tau, commit_ts).0
        }),
    ensures
        match (
            visible_value(after, row_key(tenant, dataset_id, pk1), commit_ts),
            visible_value(after, row_key(tenant, dataset_id, pk2), commit_ts),
        ) {
            (Some(r1), Some(r2)) => match (
                extract_index_cols(r1, idx.col_fields),
                extract_index_cols(r2, idx.col_fields),
            ) {
                (Some(iv1), Some(iv2)) => (!tuple_has_null(iv1) && iv1 == iv2) ==> pk1 == pk2,
                _ => true,
            },
            _ => true,
        },
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row { Some((pk, r, _)) => Some((pk, r)), None => None };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    reveal(unique_index_matches_rows);
    reveal(rows_satisfy_unique_index);
    reveal(unique_index_forward_clause);
    lemma_row_and_unique_ops_disjoint(tenant, dataset_id, pk_arity, idx, old_row, new_row, ops);
    lemma_expose_ops_shape(r_ops, i_ops);
    reveal_with_fuel(point_ops_lookup, 5);

    let rk1 = row_key(tenant, dataset_id, pk1);
    let rk2 = row_key(tenant, dataset_id, pk2);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, rk1);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, rk2);

    // Row keys are disjoint from index keys, so `i_ops` never affects `rk1` or `rk2`.
    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        if tuple_has_null(oiv) { lemma_concat_canonical(oiv, opk); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, pk1, osuf, osuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, pk2, osuf, osuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk1, opk, osuf, osuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk2, opk, osuf, osuf);
    }
    if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        if tuple_has_null(niv) { lemma_concat_canonical(niv, npk); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, pk1, nsuf, nsuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, pk2, nsuf, nsuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk1, npk, nsuf, nsuf);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk2, npk, nsuf, nsuf);
    }

    if let (Some(r1), Some(r2)) = (
        visible_value(after, rk1, commit_ts),
        visible_value(after, rk2, commit_ts),
    ) {
        if let (Some(iv1), Some(iv2)) = (
            extract_index_cols(r1, idx.col_fields),
            extract_index_cols(r2, idx.col_fields),
        ) {
            if !tuple_has_null(iv1) && iv1 == iv2 {
                // Trigger pre-state forward index view on any surviving row in `store_tau`.
                if visible_value(store_tau, rk1, commit_ts) == Some(r1) {
                    assert(visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, iv1), commit_ts) == Some(pk_to_value(pk1)));
                }
                if visible_value(store_tau, rk2, commit_ts) == Some(r2) {
                    assert(visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, iv2), commit_ts) == Some(pk_to_value(pk2)));
                }
            }
        }
    }
}

/// Clause 2 helper: forward non-null unique index entry for `pk` on `after`.
proof fn lemma_unique_forward_check(
    store_tau: Store,
    after: Store,
    ops: Seq<Op>,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
    pk: Seq<KeyValueSpec>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        tuple_canonical(pk) && pk.len() == pk_arity,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
                    && ((match old_row { Some((opk, _, _)) => opk != npk, None => true })
                        ==> visible_value(store_tau, row_key(tenant, dataset_id, npk), commit_ts).is_none())
                    && ({
                        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                        !tuple_has_null(niv) ==> (
                            match old_row {
                                Some((_, orow, _)) => {
                                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                                    (!tuple_has_null(oiv) && oiv == niv)
                                        || visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, niv), commit_ts).is_none()
                                }
                                None => visible_value(store_tau, index_key(tenant, dataset_id, idx.index_id, niv), commit_ts).is_none(),
                            }
                        )
                    })
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
            let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops && after == apply_ops(ops, store_tau, commit_ts).0
        }),
    ensures
        match visible_value(after, row_key(tenant, dataset_id, pk), commit_ts) {
            Some(r) => match extract_index_cols(r, idx.col_fields) {
                Some(iv) => !tuple_has_null(iv) ==> visible_value(
                    after,
                    index_key(tenant, dataset_id, idx.index_id, iv),
                    commit_ts,
                ) == Some(pk_to_value(pk)),
                None => true,
            },
            None => true,
        },
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    reveal(unique_index_matches_rows);
    reveal(rows_satisfy_unique_index);
    reveal(unique_index_forward_clause);
    lemma_row_and_unique_ops_disjoint(tenant, dataset_id, pk_arity, idx, old_row, new_row, ops);
    lemma_expose_ops_shape(r_ops, i_ops);
    reveal_with_fuel(point_ops_lookup, 5);

    let rk = row_key(tenant, dataset_id, pk);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, rk);

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        if tuple_has_null(oiv) { lemma_concat_canonical(oiv, opk); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, opk, osuf, osuf);
    }
    if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        if tuple_has_null(niv) { lemma_concat_canonical(niv, npk); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, npk, nsuf, nsuf);
    }

    if let Some(r) = visible_value(after, rk, commit_ts) {
        lemma_extract_index_cols_canonical(r, idx.col_fields);
        if let Some(iv) = extract_index_cols(r, idx.col_fields) {
            if !tuple_has_null(iv) {
                let ik = index_key(tenant, dataset_id, idx.index_id, iv);
                lemma_apply_point_ops_effect(ops, store_tau, commit_ts, ik);
                lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, pk, iv, iv);
                if visible_value(store_tau, rk, commit_ts) == Some(r) {
                    assert(visible_value(store_tau, ik, commit_ts) == Some(pk_to_value(pk)));
                }
                if let Some((opk, orow, _)) = old_row {
                    lemma_extract_index_cols_canonical(orow, idx.col_fields);
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
                    if tuple_has_null(oiv) {
                        lemma_concat_canonical(oiv, opk);
                        assert(osuf.len() != iv.len());
                    }
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, pk, osuf, iv);
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, opk, osuf, iv);
                    if visible_value(store_tau, rk, commit_ts) == Some(r) && !tuple_has_null(oiv) && oiv == iv {
                        // Trigger rows_satisfy_unique_index on (pk, opk) in store_tau.
                        assert(visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow));
                        assert(pk == opk);
                    }
                }
                if let Some((npk, nrow)) = new_row {
                    lemma_extract_index_cols_canonical(nrow, idx.col_fields);
                    let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                    let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
                    if tuple_has_null(niv) {
                        lemma_concat_canonical(niv, npk);
                        assert(nsuf.len() != iv.len());
                    }
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, pk, nsuf, iv);
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, npk, nsuf, iv);
                }
                if let (Some((opk, orow, _)), Some((npk, nrow))) = (old_row, new_row) {
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
                    let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
                    let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, npk, osuf, nsuf);
                    if tuple_has_null(oiv) != tuple_has_null(niv) {
                        assert(osuf.len() != nsuf.len());
                    }
                }
            }
        }
    }
}

/// Clause 3 helper: backward non-null unique index entry for `iv` on `after`.
proof fn lemma_unique_backward_check(
    store_tau: Store,
    after: Store,
    ops: Seq<Op>,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
    iv: Seq<KeyValueSpec>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        tuple_canonical(iv) && iv.len() == idx.col_fields.len() && !tuple_has_null(iv),
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
                    && ((match old_row { Some((opk, _, _)) => opk != npk, None => true })
                        ==> visible_value(store_tau, row_key(tenant, dataset_id, npk), commit_ts).is_none())
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
            let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops && after == apply_ops(ops, store_tau, commit_ts).0
        }),
    ensures
        match visible_value(after, index_key(tenant, dataset_id, idx.index_id, iv), commit_ts) {
            Some(v) => exists|pk: Seq<KeyValueSpec>|
                tuple_canonical(pk) && pk.len() == pk_arity && v == pk_to_value(pk)
                    && match #[trigger] visible_value(
                        after,
                        row_key(tenant, dataset_id, pk),
                        commit_ts,
                    ) {
                        Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                        None => false,
                    },
            None => true,
        },
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    reveal(unique_index_matches_rows);
    reveal(unique_index_backward_clause);
    lemma_row_and_unique_ops_disjoint(tenant, dataset_id, pk_arity, idx, old_row, new_row, ops);
    lemma_expose_ops_shape(r_ops, i_ops);
    reveal_with_fuel(point_ops_lookup, 5);

    let ik = index_key(tenant, dataset_id, idx.index_id, iv);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, ik);

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        if tuple_has_null(oiv) {
            lemma_concat_canonical(oiv, opk);
            assert(osuf.len() != iv.len());
        }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, opk, osuf, iv);
    }
    if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        if tuple_has_null(niv) {
            lemma_concat_canonical(niv, npk);
            assert(nsuf.len() != iv.len());
        }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, npk, nsuf, iv);
    }
    if let (Some((opk, orow, _)), Some((npk, nrow))) = (old_row, new_row) {
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, npk, osuf, nsuf);
        if tuple_has_null(oiv) != tuple_has_null(niv) {
            assert(osuf.len() != nsuf.len());
        }
    }

    if let Some(v) = visible_value(after, ik, commit_ts) {
        if let Some((npk, nrow)) = new_row {
            let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
            if !tuple_has_null(niv) && niv == iv {
                let nrk = row_key(tenant, dataset_id, npk);
                lemma_apply_point_ops_effect(ops, store_tau, commit_ts, nrk);
                if let Some((opk, orow, _)) = old_row {
                    let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
                    let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
                    if tuple_has_null(oiv) { lemma_concat_canonical(oiv, opk); }
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, npk, osuf, iv);
                    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, opk, osuf, iv);
                    if !tuple_has_null(oiv) && oiv == iv {
                        assert(visible_value(store_tau, ik, commit_ts) == Some(pk_to_value(opk))) by {
                            reveal(unique_index_forward_clause);
                        }
                    }
                }
                assert(visible_value(after, nrk, commit_ts) == Some(nrow));
                assert(v == pk_to_value(npk));
                return;
            }
        }
        // Otherwise `ik` was untouched by `ops` and already held `Some(v)` in `store_tau`.
        assert(visible_value(store_tau, ik, commit_ts) == Some(v));
        let owner_pk = choose|pk: Seq<KeyValueSpec>|
            tuple_canonical(pk) && pk.len() == pk_arity && v == pk_to_value(pk)
                && match #[trigger] visible_value(
                    store_tau,
                    row_key(tenant, dataset_id, pk),
                    commit_ts,
                ) {
                    Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                    None => false,
                };
        let ork = row_key(tenant, dataset_id, owner_pk);
        lemma_apply_point_ops_effect(ops, store_tau, commit_ts, ork);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), owner_pk, owner_pk, iv, iv);
        if let Some((opk, orow, _)) = old_row {
            let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
            let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
            if tuple_has_null(oiv) { lemma_concat_canonical(oiv, opk); }
            lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), owner_pk, opk, osuf, iv);
            if owner_pk == opk {
                // Impossible because `oiv == iv` would either have deleted `ik` or matched `niv == iv` above.
                assert(oiv == iv);
            }
        }
        if let Some((npk, nrow)) = new_row {
            let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
            let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
            if tuple_has_null(niv) { lemma_concat_canonical(niv, npk); }
            lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), owner_pk, npk, nsuf, iv);
            assert(owner_pk != npk);
        }
        assert(visible_value(after, ork, commit_ts) == visible_value(store_tau, ork, commit_ts));
    }
}

/// Clause 4 helper: NULL-containing unique index entry check on `after`.
proof fn lemma_unique_null_entry_check(
    store_tau: Store,
    after: Store,
    ops: Seq<Op>,
    tenant: i64,
    dataset_id: i64,
    pk_arity: nat,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
    commit_ts: Timestamp,
    iv: Seq<KeyValueSpec>,
    pk: Seq<KeyValueSpec>,
)
    requires
        idx.index_id >= 1,
        pk_arity >= 1,
        tuple_canonical(iv) && iv.len() == idx.col_fields.len() && tuple_has_null(iv),
        tuple_canonical(pk) && pk.len() == pk_arity,
        unique_index_matches_rows(store_tau, tenant, dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, _)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && visible_value(store_tau, row_key(tenant, dataset_id, opk), commit_ts) == Some(orow)
                    && extract_index_cols(orow, idx.col_fields).is_some()
            }
            None => true,
        },
        match new_row {
            Some((npk, nrow)) => {
                tuple_canonical(npk) && npk.len() == pk_arity
                    && extract_index_cols(nrow, idx.col_fields).is_some()
                    && ((match old_row { Some((opk, _, _)) => opk != npk, None => true })
                        ==> visible_value(store_tau, row_key(tenant, dataset_id, npk), commit_ts).is_none())
            }
            None => true,
        },
        ({
            let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
            let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
            let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
            ops == r_ops + i_ops && after == apply_ops(ops, store_tau, commit_ts).0
        }),
    ensures
        visible_value(after, index_key(tenant, dataset_id, idx.index_id, iv + pk), commit_ts).is_some()
            <==> match visible_value(after, row_key(tenant, dataset_id, pk), commit_ts) {
                Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
                None => false,
            },
{
    let (_, r_ops) = row_change_compares_and_ops(tenant, dataset_id, old_row, new_row);
    let old_pair = match old_row { Some((p, r, _)) => Some((p, r)), None => None };
    let (_, i_ops) = general_unique_index_diff(tenant, dataset_id, idx, old_pair, new_row);
    reveal(unique_index_matches_rows);
    reveal(unique_index_null_clause);
    lemma_row_and_unique_ops_disjoint(tenant, dataset_id, pk_arity, idx, old_row, new_row, ops);
    lemma_expose_ops_shape(r_ops, i_ops);
    reveal_with_fuel(point_ops_lookup, 5);

    lemma_concat_canonical(iv, pk);
    let ik = index_key(tenant, dataset_id, idx.index_id, iv + pk);
    let rk = row_key(tenant, dataset_id, pk);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, ik);
    lemma_apply_point_ops_effect(ops, store_tau, commit_ts, rk);

    assert((visible_value(store_tau, ik, commit_ts)).is_some()
        <==> match visible_value(store_tau, rk, commit_ts) {
            Some(r) => extract_index_cols(r, idx.col_fields) == Some(iv),
            None => false,
        });

    lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, pk, iv + pk, iv + pk);

    if let Some((opk, orow, _)) = old_row {
        lemma_extract_index_cols_canonical(orow, idx.col_fields);
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        if tuple_has_null(oiv) { lemma_concat_canonical(oiv, opk); } else { assert(osuf.len() != (iv + pk).len()); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, pk, osuf, iv + pk);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, opk, osuf, iv + pk);
        if index_key(tenant, dataset_id, idx.index_id, osuf) == ik {
            assert(osuf == iv + pk);
            if tuple_has_null(oiv) {
                lemma_seq_split_equal_prefix(oiv, opk, iv, pk);
            }
        }
    }
    if let Some((npk, nrow)) = new_row {
        lemma_extract_index_cols_canonical(nrow, idx.col_fields);
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        if tuple_has_null(niv) { lemma_concat_canonical(niv, npk); } else { assert(nsuf.len() != (iv + pk).len()); }
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), npk, pk, nsuf, iv + pk);
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), pk, npk, nsuf, iv + pk);
        if index_key(tenant, dataset_id, idx.index_id, nsuf) == ik {
            assert(nsuf == iv + pk);
            if tuple_has_null(niv) {
                lemma_seq_split_equal_prefix(niv, npk, iv, pk);
            }
        }
    }
    if let (Some((opk, orow, _)), Some((npk, nrow))) = (old_row, new_row) {
        let oiv = extract_index_cols(orow, idx.col_fields).unwrap();
        let niv = extract_index_cols(nrow, idx.col_fields).unwrap();
        let osuf = if tuple_has_null(oiv) { oiv + opk } else { oiv };
        let nsuf = if tuple_has_null(niv) { niv + npk } else { niv };
        lemma_dataset_key_disjointness(tenant, dataset_id, idx.index_id, Seq::empty(), Seq::empty(), Seq::empty(), opk, npk, osuf, nsuf);
        if tuple_has_null(oiv) != tuple_has_null(niv) {
            assert(osuf.len() != nsuf.len());
        }
        if tuple_has_null(oiv) && tuple_has_null(niv) && osuf == nsuf {
            lemma_seq_split_equal_prefix(oiv, opk, niv, npk);
        }
    }
}

/// Witness predicate for Finding 8: a well-formed store satisfying `unique_index_matches_rows` where `spec07_unique_index_diff` commits a primary-key change whose post-state violates `unique_index_matches_rows`.
pub open spec fn spec07_pk_change_corrupts_unique_index(
    store: Store,
    idx: IndexSpec,
    pk1: Seq<KeyValueSpec>,
    pk2: Seq<KeyValueSpec>,
    row: Value,
    iv: Seq<KeyValueSpec>,
) -> bool {
    store_wf(store)
        && unique_index_matches_rows(store, 0, 1, 1, idx, 2)
        && pk1 != pk2
        && extract_index_cols(row, idx.col_fields) == Some(iv)
        && !tuple_has_null(iv)
        && ({
            let (r_cmps, r_ops) =
                row_change_compares_and_ops(0, 1, Some((pk1, row, 1)), Some((pk2, row)));
            let (i_cmps, i_ops) =
                spec07_unique_index_diff(0, 1, idx, Some((pk1, row)), Some((pk2, row)));
            let txn = Txn {
                compares: r_cmps + i_cmps,
                success: r_ops + i_ops,
                failure: Seq::empty(),
            };
            match eval_txn(txn, store, 3) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    visible_value(after, row_key(0, 1, pk1), 3).is_none()
                        && visible_value(after, row_key(0, 1, pk2), 3) == Some(row)
                        && visible_value(after, index_key(0, 1, idx.index_id, iv), 3)
                            == Some(pk_to_value(pk1))
                        && pk_to_value(pk1) != pk_to_value(pk2)
                        && !unique_index_matches_rows(after, 0, 1, 1, idx, 3)
                }
                _ => false,
            }
        })
}

/// Counterexample: on a primary-key update `pk1 -> pk2` where the unique-indexed column is unchanged (`idx(r) == idx(r')`), specification 07's literal `idx(r') - idx(r)` formula omits `put(e, pk2)` and commits a transaction whose resulting store violates `unique_index_matches_rows` by leaving `Index(after)[e] == pk1`.
pub proof fn lemma_spec07_unique_index_pk_change_counterexample()
    ensures
        exists|
            store: Store,
            idx: IndexSpec,
            pk1: Seq<KeyValueSpec>,
            pk2: Seq<KeyValueSpec>,
            row: Value,
            iv: Seq<KeyValueSpec>,
        |
            #[trigger] spec07_pk_change_corrupts_unique_index(store, idx, pk1, pk2, row, iv),
{
    let email_col: Seq<u8> = seq![b'e'];
    let idx = IndexSpec { index_id: 1, col_fields: seq![email_col] };
    let pk1 = seq![KeyValueSpec::Int(7)];
    let pk2 = seq![KeyValueSpec::Int(8)];
    let email_val = Value::Str(seq![b'a']);
    let row = Value::Map(seq![(email_col, email_val)]);
    let iv = seq![KeyValueSpec::Str(seq![b'a'])];

    let rk1 = row_key(0, 1, pk1);
    let rk2 = row_key(0, 1, pk2);
    let ik = index_key(0, 1, 1, iv);

    let s0 = empty_store();
    let s1 = apply_put_event(s0, rk1, row, 1);
    let store = apply_put_event(s1, ik, pk_to_value(pk1), 2);
    assert(s1.events.drop_last() =~= s0.events);
    assert(store.events.drop_last() =~= s1.events);
    assert(store_wf(store)) by {
        assert(store_wf(s0));
        assert(apply_ops(seq![Op::Put { key: rk1, value: row }], s0, 1).0 == s1) by {
            reveal_with_fuel(apply_ops, 2);
            assert(seq![Op::Put { key: rk1, value: row }].subrange(1, 1) =~= Seq::<Op>::empty());
        }
        crate::txn::lemma_apply_ops_wf_and_ts(seq![Op::Put { key: rk1, value: row }], s0, 1);
        assert(s1.events.len() == 1 && s1.events[0].ts == 1);
        assert(apply_ops(seq![Op::Put { key: ik, value: pk_to_value(pk1) }], s1, 2).0 == store) by {
            reveal_with_fuel(apply_ops, 2);
            assert(seq![Op::Put { key: ik, value: pk_to_value(pk1) }].subrange(1, 1) =~= Seq::<Op>::empty());
        }
        crate::txn::lemma_apply_ops_wf_and_ts(
            seq![Op::Put { key: ik, value: pk_to_value(pk1) }],
            s1,
            2,
        );
    }

    // Run PK update `pk1 -> pk2` using `spec07_unique_index_diff` (`idx(r') - idx(r) == ∅`).
    let (r_cmps, r_ops) = row_change_compares_and_ops(0, 1, Some((pk1, row, 1)), Some((pk2, row)));
    let (i_cmps_spec07, i_ops_spec07) =
        spec07_unique_index_diff(0, 1, idx, Some((pk1, row)), Some((pk2, row)));
    let txn = Txn {
        compares: r_cmps + i_cmps_spec07,
        success: r_ops + i_ops_spec07,
        failure: Seq::empty(),
    };
    let after = apply_ops(r_ops + i_ops_spec07, store, 3).0;

    reveal_with_fuel(extract_index_cols, 2);
    reveal_with_fuel(tuple_has_null, 2);
    assert(idx.col_fields.subrange(1, 1) =~= Seq::<Seq<u8>>::empty());
    assert(extract_index_cols(row, idx.col_fields) == Some(iv));
    assert(iv.subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(!tuple_has_null(iv));
    assert(i_cmps_spec07 =~= Seq::<Compare>::empty());
    assert(i_ops_spec07 =~= Seq::<Op>::empty());

    assert(pk1[0] != pk2[0]);
    lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), pk1, pk2, iv, iv);
    lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), pk2, pk1, iv, iv);
    assert(rk1 != rk2 && rk1 != ik && rk2 != ik);

    assert((r_cmps + i_cmps_spec07) =~= r_cmps);
    assert((r_ops + i_ops_spec07) =~= r_ops);
    assert(r_ops.subrange(1, 2) =~= seq![r_ops[1]]);
    assert(r_ops.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());

    assert(visible_record(store, rk1, 2).is_some()
        && visible_record(store, rk1, 2).unwrap().value == row
        && visible_record(store, rk1, 2).unwrap().mod_ts == 1
        && visible_record(store, rk1, 3) == visible_record(store, rk1, 2)
        && visible_record(store, rk2, 3).is_none()
        && visible_value(store, ik, 2) == Some(pk_to_value(pk1))) by {
        reveal_with_fuel(crate::txn::visible_at, 4);
    }

    // Verify `eval_txn(txn, store, 3)` commits with `succeeded == true` and `store == after`.
    assert(eval_txn(txn, store, 3) == TxnExecResult::Committed {
        store: after,
        succeeded: true,
        responses: apply_ops(txn.success, store, 3).1,
    }) by {
        assert(check_unique_branch_writes(txn.success).is_none());
        assert(check_unique_branch_writes(txn.failure).is_none());
        reveal_with_fuel(crate::txn::check_atomic_targets, 3);
        assert(check_atomic_targets(txn.success, store, 3).is_none());
        reveal_with_fuel(eval_compares, 3);
        assert(r_cmps.subrange(1, 2) =~= seq![r_cmps[1]]);
        assert(r_cmps.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(eval_compares(txn.compares, store, 3) == ComparesEval::AllTrue);
    }

    // Verify `unique_index_matches_rows(store, 0, 1, 1, idx, 2)`.
    assert(unique_index_matches_rows(store, 0, 1, 1, idx, 2)) by {
        reveal_with_fuel(crate::txn::visible_at, 4);
        reveal(unique_index_matches_rows);
        reveal(rows_satisfy_unique_index);
        reveal(unique_index_forward_clause);
        reveal(unique_index_backward_clause);
        reveal(unique_index_null_clause);
        assert(rows_satisfy_unique_index(store, 0, 1, 1, idx, 2)) by {
            assert forall|a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>|
                (tuple_canonical(a) && a.len() == 1 && tuple_canonical(b) && b.len() == 1)
                implies match (
                    #[trigger] visible_value(store, row_key(0, 1, a), 2),
                    #[trigger] visible_value(store, row_key(0, 1, b), 2),
                ) {
                    (Some(ra), Some(rb)) => match (
                        extract_index_cols(ra, idx.col_fields),
                        extract_index_cols(rb, idx.col_fields),
                    ) {
                        (Some(iva), Some(ivb)) => (!tuple_has_null(iva) && iva == ivb) ==> a == b,
                        _ => true,
                    },
                    _ => true,
                } by {
                lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), a, pk1, iv, iv);
                lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), b, pk1, iv, iv);
            }
        }
        assert forall|p: Seq<KeyValueSpec>|
            (tuple_canonical(p) && p.len() == 1) implies match #[trigger] visible_value(
                store,
                row_key(0, 1, p),
                2,
            ) {
                Some(r) => match extract_index_cols(r, idx.col_fields) {
                    Some(v_iv) => !tuple_has_null(v_iv) ==> visible_value(
                        store,
                        index_key(0, 1, idx.index_id, v_iv),
                        2,
                    ) == Some(pk_to_value(p)),
                    None => true,
                },
                None => true,
            } by {
            lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), p, pk1, iv, iv);
        }
        assert forall|v_iv: Seq<KeyValueSpec>|
            (tuple_canonical(v_iv) && v_iv.len() == idx.col_fields.len() && !tuple_has_null(v_iv))
            implies match #[trigger] visible_value(store, index_key(0, 1, idx.index_id, v_iv), 2) {
                Some(v) => exists|p: Seq<KeyValueSpec>|
                    tuple_canonical(p) && p.len() == 1 && v == pk_to_value(p)
                        && match #[trigger] visible_value(store, row_key(0, 1, p), 2) {
                            Some(r) => extract_index_cols(r, idx.col_fields) == Some(v_iv),
                            None => false,
                        },
                None => true,
            } by {
            lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), pk1, pk1, v_iv, iv);
            if v_iv == iv {
                assert(visible_value(store, row_key(0, 1, pk1), 2) == Some(row));
            }
        }
        assert forall|v_iv: Seq<KeyValueSpec>, p: Seq<KeyValueSpec>|
            (tuple_canonical(v_iv) && v_iv.len() == idx.col_fields.len() && tuple_has_null(v_iv)
                && tuple_canonical(p) && p.len() == 1) implies (
                (#[trigger] visible_value(store, index_key(0, 1, idx.index_id, v_iv + p), 2)).is_some()
                    <==> match visible_value(store, row_key(0, 1, p), 2) {
                        Some(r) => extract_index_cols(r, idx.col_fields) == Some(v_iv),
                        None => false,
                    }
            ) by {
            lemma_concat_canonical(v_iv, p);
            assert((v_iv + p).len() == 2 && iv.len() == 1);
            lemma_dataset_key_disjointness(0, 1, 1, Seq::empty(), Seq::empty(), Seq::empty(), p, pk1, v_iv + p, iv);
        }
    }

    assert(pk_to_value(pk1) != pk_to_value(pk2)) by {
        if pk_to_value(pk1) == pk_to_value(pk2) {
            lemma_pk_to_value_injective(pk1, pk2);
        }
    }
    assert(visible_value(after, rk1, 3).is_none()
        && visible_value(after, rk2, 3) == Some(row)
        && visible_value(after, ik, 3) == Some(pk_to_value(pk1))) by {
        reveal_with_fuel(apply_ops, 3);
        reveal_with_fuel(crate::txn::visible_at, 6);
        let r1 = apply_single_op(r_ops[0], store, 3).0;
        assert(r1.events.drop_last() =~= store.events);
        assert(after.events.drop_last() =~= r1.events);
    }
    assert(!unique_index_matches_rows(after, 0, 1, 1, idx, 3)) by {
        if unique_index_matches_rows(after, 0, 1, 1, idx, 3) {
            reveal(unique_index_matches_rows);
            reveal(unique_index_forward_clause);
            assert(tuple_canonical(pk2) && pk2.len() == 1);
            assert(visible_value(after, row_key(0, 1, pk2), 3) == Some(row));
            assert(visible_value(after, index_key(0, 1, idx.index_id, iv), 3)
                == Some(pk_to_value(pk2)));
        }
    }
    assert(spec07_pk_change_corrupts_unique_index(store, idx, pk1, pk2, row, iv));
}

// ============================================================================
// 4. Invariant 6: A Description Binds Every Writer (`docs/description-binds`)
// ============================================================================

/// Column descriptor from a dataset's description (`spec/07` lines 153-161).
pub struct ColumnDesc {
    pub field: Seq<u8>,
    pub expected_kind: crate::value::ValueKind,
    pub not_null: bool,
}

/// Table description schema governing every write from any dialect.
pub struct TableDescription {
    pub tenant: i64,
    pub database: Seq<u8>,
    pub schema: Seq<u8>,
    pub name: Seq<u8>,
    pub dataset_id: i64,
    pub pk_arity: nat,
    pub columns: Seq<ColumnDesc>,
    pub check_pred: spec_fn(Value) -> bool,
}

/// Whether `field` belongs to `columns`.
pub open spec fn is_declared_column(columns: Seq<ColumnDesc>, field: Seq<u8>) -> bool
    decreases columns.len(),
{
    if columns.len() == 0 {
        false
    } else {
        (columns[0].field == field)
            || is_declared_column(columns.subrange(1, columns.len() as int), field)
    }
}

/// Whether every column rule (sorted map keys, `expected_kind` and `not_null`), unknown-column ban and `CHECK` predicate hold on `row`.
pub open spec fn row_conforms_to_description(row: Value, desc: TableDescription) -> bool {
    match row {
        Value::Map(entries) => {
            // Unknown fields are refused, and SQL NULL is represented by omitting the field (`Value::Null` not stored).
            crate::value::map_keys_sorted(entries)
                && (forall|i: int|
                    0 <= i < entries.len() ==> is_declared_column(desc.columns, (#[trigger] entries[i]).0))
                && (forall|c: int|
                    0 <= c < desc.columns.len() ==> match map_lookup(
                        entries,
                        (#[trigger] desc.columns[c]).field,
                    ) {
                        None => !desc.columns[c].not_null,
                        Some(v) => crate::value::value_kind(v) == desc.columns[c].expected_kind,
                    })
                && (desc.check_pred)(row)
        }
        _ => false,
    }
}

/// Shared dataset-write path (`origin/docs/description-binds` invariant 6): validates row against `desc` and index keyability, and pins catalog + description versions alongside row/index ops.
pub open spec fn lower_bound_dataset_write(
    desc: TableDescription,
    cat_mod_ts: Timestamp,
    desc_mod_ts: Timestamp,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
) -> Result<Txn, ()> {
    let row_ok = match new_row {
        Some((_, nrow)) => {
            row_conforms_to_description(nrow, desc)
                && extract_index_cols(nrow, idx.col_fields).is_some()
        }
        None => true,
    };
    let old_ok = match old_row {
        Some((_, orow, _)) => extract_index_cols(orow, idx.col_fields).is_some(),
        None => true,
    };
    if !row_ok || !old_ok {
        Err(())
    } else {
        let base_txn = lower_write_with_unique_index(
            desc.tenant,
            desc.dataset_id,
            idx,
            old_row,
            new_row,
        );
        let schema_cmps = seq![
            Compare::Point {
                key: catalog_key(desc.tenant, desc.database, desc.schema, desc.name),
                target: CompareTarget::ModVersion {
                    op: CompareOp::Equal,
                    expected_ts: cat_mod_ts,
                },
            },
            Compare::Point {
                key: description_key(desc.tenant, desc.dataset_id),
                target: CompareTarget::ModVersion {
                    op: CompareOp::Equal,
                    expected_ts: desc_mod_ts,
                },
            },
        ];
        Ok(Txn {
            compares: schema_cmps + base_txn.compares,
            success: base_txn.success,
            failure: Seq::empty(),
        })
    }
}

/// Helper: splitting two prepended compares out of `eval_compares(...) == AllTrue`.
proof fn lemma_eval_compares_prepend_two(
    c0: Compare,
    c1: Compare,
    rest: Seq<Compare>,
    store: Store,
    ts: Timestamp,
)
    requires
        eval_compares(seq![c0, c1] + rest, store, ts) == ComparesEval::AllTrue,
    ensures
        eval_single_compare(c0, store, ts) == ComparesEval::AllTrue,
        eval_single_compare(c1, store, ts) == ComparesEval::AllTrue,
        eval_compares(rest, store, ts) == ComparesEval::AllTrue,
{
    let all = seq![c0, c1] + rest;
    let t1 = all.subrange(1, all.len() as int);
    assert(all[0] == c0);
    assert(t1[0] == c1);
    assert(t1.subrange(1, t1.len() as int) =~= rest);
    reveal_with_fuel(eval_compares, 3);
}

/// Invariant 6 theorem (part 1): every dialect write lowered through `lower_bound_dataset_write` either refuses schema or keyability violations up front or commits only when the catalog entry and description match their pinned versions, the written row satisfies all column, `NOT NULL` and `CHECK` rules, and `unique_index_matches_rows` is preserved.
pub proof fn lemma_description_binds_dataset_write(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    desc: TableDescription,
    pk_arity: nat,
    cat_mod_ts: Timestamp,
    desc_mod_ts: Timestamp,
    idx: IndexSpec,
    old_row: Option<(Seq<KeyValueSpec>, Value, Timestamp)>,
    new_row: Option<(Seq<KeyValueSpec>, Value)>,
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
        cat_mod_ts > 0,
        desc_mod_ts > 0,
        idx.index_id >= 1,
        pk_arity >= 1,
        unique_index_matches_rows(store_tau, desc.tenant, desc.dataset_id, pk_arity, idx, commit_ts),
        match old_row {
            Some((opk, orow, omod)) => {
                tuple_canonical(opk) && opk.len() == pk_arity
                    && match visible_record(store_s, row_key(desc.tenant, desc.dataset_id, opk), snapshot) {
                        Some(rec) => rec.value == orow && rec.mod_ts == omod,
                        None => false,
                    }
            }
            None => true,
        },
        match new_row {
            Some((npk, _)) => tuple_canonical(npk) && npk.len() == pk_arity,
            None => true,
        },
    ensures
        match lower_bound_dataset_write(desc, cat_mod_ts, desc_mod_ts, idx, old_row, new_row) {
            Err(()) => match new_row {
                Some((_, nrow)) => {
                    !row_conforms_to_description(nrow, desc)
                        || extract_index_cols(nrow, idx.col_fields).is_none()
                        || match old_row {
                            Some((_, orow, _)) => extract_index_cols(orow, idx.col_fields).is_none(),
                            None => false,
                        }
                }
                None => match old_row {
                    Some((_, orow, _)) => extract_index_cols(orow, idx.col_fields).is_none(),
                    None => false,
                },
            },
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    (match new_row {
                        Some((_, nrow)) => row_conforms_to_description(nrow, desc),
                        None => true,
                    })
                        && unique_index_matches_rows(
                            after,
                            desc.tenant,
                            desc.dataset_id,
                            pk_arity,
                            idx,
                            commit_ts,
                        )
                        && match visible_record(
                            store_tau,
                            catalog_key(desc.tenant, desc.database, desc.schema, desc.name),
                            commit_ts,
                        ) {
                            Some(r) => r.mod_ts == cat_mod_ts,
                            None => false,
                        }
                        && match visible_record(
                            store_tau,
                            description_key(desc.tenant, desc.dataset_id),
                            commit_ts,
                        ) {
                            Some(r) => r.mod_ts == desc_mod_ts,
                            None => false,
                        }
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            },
        },
{
    if let Ok(txn) = lower_bound_dataset_write(desc, cat_mod_ts, desc_mod_ts, idx, old_row, new_row)
    {
        lemma_empty_branch_valid(store_tau, commit_ts);
        if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let ck = catalog_key(desc.tenant, desc.database, desc.schema, desc.name);
            let dk = description_key(desc.tenant, desc.dataset_id);
            let c0 = Compare::Point {
                key: ck,
                target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: cat_mod_ts },
            };
            let c1 = Compare::Point {
                key: dk,
                target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: desc_mod_ts },
            };
            let base_txn = lower_write_with_unique_index(
                desc.tenant,
                desc.dataset_id,
                idx,
                old_row,
                new_row,
            );
            assert(txn.compares == seq![c0, c1] + base_txn.compares);
            assert(txn.success == base_txn.success);
            assert(base_txn.failure == Seq::<Op>::empty()) by {
                reveal(lower_write_with_unique_index);
            }
            assert(txn.failure == base_txn.failure);
            lemma_eval_compares_prepend_two(c0, c1, base_txn.compares, store_tau, commit_ts);
            assert(check_unique_branch_writes(base_txn.success).is_none());
            assert(check_unique_branch_writes(base_txn.failure).is_none());
            assert(check_atomic_targets(base_txn.success, store_tau, commit_ts).is_none());
            assert(eval_txn(base_txn, store_tau, commit_ts) == TxnExecResult::Committed {
                store: after,
                succeeded: true,
                responses: apply_ops(base_txn.success, store_tau, commit_ts).1,
            });
            lemma_unique_index_view_preserved(
                store_s,
                later,
                store_tau,
                desc.tenant,
                desc.dataset_id,
                pk_arity,
                idx,
                old_row,
                new_row,
                snapshot,
                commit_ts,
            );
        }
    }
}

/// Encoded two-element prefix `(tenant, kind)` for allocator, catalog and dataset namespaces.
pub open spec fn protected_prefix_key(tenant: i64, kind: i64) -> RawKey {
    encode_tuple_spec(seq![KeyValueSpec::Int(tenant), KeyValueSpec::Int(kind)])
}

/// Whether an arbitrary raw key overlaps any cluster key (`0xFF...`) or any tenant's allocator `(tenant, 0)`, catalog `(tenant, 1, ...)` or dataset `(tenant, 2, ...)` prefix.
pub open spec fn is_protected_system_or_dataset_key(raw_key: RawKey) -> bool {
    (raw_key.len() > 0 && raw_key[0] == 0xFFu8)
        || exists|tenant: i64, kind: i64|
            0 <= kind <= 2 && #[trigger] bytes_prefix(protected_prefix_key(tenant, kind), raw_key)
}

/// Whether every write in a raw key-value branch avoids protected cluster, catalog and dataset prefixes.
pub open spec fn raw_kv_ops_disjoint_from_protected(ops: Seq<Op>) -> bool {
    forall|i: int|
        0 <= i < ops.len() ==> match #[trigger] ops[i] {
            Op::Put { key, .. }
            | Op::DeleteKey { key }
            | Op::AtomicBytes { key, .. }
            | Op::MutateMap { key, .. } => !is_protected_system_or_dataset_key(key),
            Op::DeleteRange { range } => forall|k: RawKey|
                #[trigger] key_in_range(k, range) ==> !is_protected_system_or_dataset_key(k),
            Op::RangeRead { .. } => true,
        }
}

/// Invariant 6 theorem (part 2): every cluster key (`0xFF...`), catalog entry, dataset description, table row and index entry has a protected key prefix, so any raw KV transaction that passes `raw_kv_ops_disjoint_from_protected` leaves all cluster, catalog, description, row and index keys completely unchanged.
pub proof fn lemma_raw_kv_guard_protects_catalog_and_datasets(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
    tenant: i64,
    dataset_id: i64,
    index_id: i64,
    db: Seq<u8>,
    schema: Seq<u8>,
    name: Seq<u8>,
    pk: Seq<KeyValueSpec>,
    idx_suf: Seq<KeyValueSpec>,
    cluster_rest: Seq<u8>,
)
    requires
        index_id >= 1,
        tuple_valid(pk),
        tuple_valid(idx_suf),
        raw_kv_ops_disjoint_from_protected(txn.success),
        raw_kv_ops_disjoint_from_protected(txn.failure),
    ensures
        is_protected_system_or_dataset_key(seq![0xFFu8] + cluster_rest),
        is_protected_system_or_dataset_key(catalog_key(tenant, db, schema, name)),
        is_protected_system_or_dataset_key(description_key(tenant, dataset_id)),
        is_protected_system_or_dataset_key(row_key(tenant, dataset_id, pk)),
        is_protected_system_or_dataset_key(index_key(tenant, dataset_id, index_id, idx_suf)),
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, .. }
            | TxnExecResult::Refused { store: after, .. } => {
                visible_record(after, seq![0xFFu8] + cluster_rest, commit_ts)
                    == visible_record(store, seq![0xFFu8] + cluster_rest, commit_ts)
                    && visible_record(after, catalog_key(tenant, db, schema, name), commit_ts)
                        == visible_record(store, catalog_key(tenant, db, schema, name), commit_ts)
                    && visible_record(after, description_key(tenant, dataset_id), commit_ts)
                        == visible_record(store, description_key(tenant, dataset_id), commit_ts)
                    && visible_record(after, row_key(tenant, dataset_id, pk), commit_ts)
                        == visible_record(store, row_key(tenant, dataset_id, pk), commit_ts)
                    && visible_record(
                        after,
                        index_key(tenant, dataset_id, index_id, idx_suf),
                        commit_ts,
                    ) == visible_record(
                        store,
                        index_key(tenant, dataset_id, index_id, idx_suf),
                        commit_ts,
                    )
            }
        },
{
    reveal(catalog_key);
    reveal(description_key);
    reveal(row_key);
    reveal(index_key);
    let p_cat = seq![KeyValueSpec::Int(tenant), KeyValueSpec::Int(1)];
    let p_ds = seq![KeyValueSpec::Int(tenant), KeyValueSpec::Int(2)];
    let c_tup = catalog_entry_tuple(tenant, db, schema, name);
    let d_tup = description_tuple(tenant, dataset_id);
    let r_tup = row_tuple(tenant, dataset_id, pk);
    let i_tup = index_tuple(tenant, dataset_id, index_id, idx_suf);

    assert(tuple_valid(p_cat) && tuple_valid(p_ds) && tuple_valid(c_tup) && tuple_valid(d_tup));
    assert(tuple_valid(r_tup)) by {
        assert forall|j: int| 0 <= j < r_tup.len() implies #[trigger] key_value_valid(r_tup[j]) by {
            if j >= 4 {
                assert(r_tup[j] == pk[j - 4]);
            }
        }
    }
    assert(tuple_valid(i_tup)) by {
        assert forall|j: int| 0 <= j < i_tup.len() implies #[trigger] key_value_valid(i_tup[j]) by {
            if j >= 4 {
                assert(i_tup[j] == idx_suf[j - 4]);
            }
        }
    }

    assert(tuple_prefix_equiv(p_cat, c_tup));
    lemma_encode_tuple_prefix_iff(p_cat, c_tup);
    assert(encode_tuple_spec(p_cat) == protected_prefix_key(tenant, 1));
    assert(bytes_prefix(protected_prefix_key(tenant, 1), catalog_key(tenant, db, schema, name)));

    assert(tuple_prefix_equiv(p_ds, d_tup));
    lemma_encode_tuple_prefix_iff(p_ds, d_tup);
    assert(encode_tuple_spec(p_ds) == protected_prefix_key(tenant, 2));
    assert(bytes_prefix(protected_prefix_key(tenant, 2), description_key(tenant, dataset_id)));

    assert(tuple_prefix_equiv(p_ds, r_tup));
    lemma_encode_tuple_prefix_iff(p_ds, r_tup);
    assert(bytes_prefix(protected_prefix_key(tenant, 2), row_key(tenant, dataset_id, pk)));

    assert(tuple_prefix_equiv(p_ds, i_tup));
    lemma_encode_tuple_prefix_iff(p_ds, i_tup);
    assert(bytes_prefix(protected_prefix_key(tenant, 2), index_key(tenant, dataset_id, index_id, idx_suf)));

    let cluster_key = seq![0xFFu8] + cluster_rest;
    assert(cluster_key[0] == 0xFFu8);
    assert(is_protected_system_or_dataset_key(cluster_key));

    if let TxnExecResult::Committed { store: after, succeeded, .. } =
        eval_txn(txn, store, commit_ts)
    {
        let ops = if succeeded { txn.success } else { txn.failure };
        lemma_unprotected_ops_preserve_protected_key(ops, store, commit_ts, cluster_key);
        lemma_unprotected_ops_preserve_protected_key(
            ops,
            store,
            commit_ts,
            catalog_key(tenant, db, schema, name),
        );
        lemma_unprotected_ops_preserve_protected_key(
            ops,
            store,
            commit_ts,
            description_key(tenant, dataset_id),
        );
        lemma_unprotected_ops_preserve_protected_key(
            ops,
            store,
            commit_ts,
            row_key(tenant, dataset_id, pk),
        );
        lemma_unprotected_ops_preserve_protected_key(
            ops,
            store,
            commit_ts,
            index_key(tenant, dataset_id, index_id, idx_suf),
        );
    }
}

/// Helper proving `apply_ops` of unprotected operations leaves any protected `target_key` unchanged.
proof fn lemma_unprotected_ops_preserve_protected_key(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
    target_key: RawKey,
)
    requires
        raw_kv_ops_disjoint_from_protected(ops),
        is_protected_system_or_dataset_key(target_key),
    ensures
        visible_record(apply_ops(ops, store, commit_ts).0, target_key, commit_ts)
            == visible_record(store, target_key, commit_ts),
    decreases ops.len(),
{
    if ops.len() > 0 {
        let head = ops[0];
        let rest = ops.subrange(1, ops.len() as int);
        let mid = apply_single_op(head, store, commit_ts).0;
        assert(match ops[0] {
            Op::Put { key, .. }
            | Op::DeleteKey { key }
            | Op::AtomicBytes { key, .. }
            | Op::MutateMap { key, .. } => !is_protected_system_or_dataset_key(key),
            Op::DeleteRange { range } => forall|k: RawKey|
                #[trigger] key_in_range(k, range) ==> !is_protected_system_or_dataset_key(k),
            Op::RangeRead { .. } => true,
        });
        match head {
            Op::Put { key, .. }
            | Op::DeleteKey { key }
            | Op::AtomicBytes { key, .. } => {
                assert(key != target_key);
                assert(mid.events.drop_last() =~= store.events);
            }
            Op::MutateMap { key, map_mutation } => {
                assert(key != target_key);
                if apply_map_mutation_exists(store, key, map_mutation, commit_ts) {
                    assert(mid.events.drop_last() =~= store.events);
                }
            }
            Op::DeleteRange { range } => {
                assert(!key_in_range(target_key, range));
                assert(mid.events.drop_last() =~= store.events);
            }
            Op::RangeRead { .. } => {}
        }
        assert(raw_kv_ops_disjoint_from_protected(rest)) by {
            assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
                Op::Put { key, .. }
                | Op::DeleteKey { key }
                | Op::AtomicBytes { key, .. }
                | Op::MutateMap { key, .. } => !is_protected_system_or_dataset_key(key),
                Op::DeleteRange { range } => forall|k: RawKey|
                    #[trigger] key_in_range(k, range) ==> !is_protected_system_or_dataset_key(k),
                Op::RangeRead { .. } => true,
            } by {
                assert(rest[i] == ops[i + 1]);
            }
        }
        lemma_unprotected_ops_preserve_protected_key(rest, mid, commit_ts, target_key);
    }
}

/// Helper predicate naming whether `MutateMap` emits a `Put` event.
spec fn apply_map_mutation_exists(
    store: Store,
    key: RawKey,
    map_mutation: crate::txn::MapMutation,
    commit_ts: Timestamp,
) -> bool {
    crate::txn::apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).is_some()
}

} // verus!
