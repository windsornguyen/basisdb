//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Top-level theorem statements for specification 07 and the dialect
//! specifications, each proved by a single call into its proof module so a
//! reader can audit the proved claims in one file.

use crate::completeness::{
    apply_buffered_writes_to_store, eval_read_reqs, identity_txn,
    lemma_adaptive_optimistic_completeness,
    lemma_buffered_point_write_overlay_value_equivalence, lemma_class_create, lemma_class_delete,
    lemma_class_mutate, lemma_class_point_read, lemma_class_range_read,
    lemma_class_read_dependent_write, lemma_class_replace, lemma_delete_absent_key_not_a_change,
    lemma_functor_identity, lemma_optimistic_completeness, lemma_pinned_mod_version_preserves_record,
    lower_optimistic_op, merge_writes, read_with_buffer, reads_unchanged_since, run_adaptive_reads,
    run_op_atomically, schema_create, schema_delete, schema_mutate, schema_point_read,
    schema_range_read, schema_read_dependent_write, schema_replace, unchanged_compares_for_reads,
    AdaptiveNext, BufferedWrite, ReadVal, StoreOp,
};
use crate::dynamodb::{
    ddb_delete_item_spec, ddb_get_item_spec, ddb_item_non_set_wf, ddb_put_item_spec,
    ddb_transact_write_items_spec, ddb_update_item_spec, embed_ddb_item, extract_ddb_key_tuple,
    lemma_ddb_delete_item_refines, lemma_ddb_get_item_refines, lemma_ddb_put_item_blind_refines,
    lemma_ddb_put_item_refines, lemma_ddb_transact_write_items_refines,
    lemma_ddb_update_item_refines, lemma_embed_ddb_item_injective, lemma_validated_ddb_key_canonical,
    lower_ddb_delete_item, lower_ddb_get_item, lower_ddb_put_item, lower_ddb_put_item_blind,
    lower_ddb_transact_write_items, lower_ddb_update_item, DdbCondExpr, DdbError, DdbItem,
    DdbLoweredWritePlan, DdbReturnOnCondFailure, DdbReturnValues, DdbTable, DdbTransactAction,
    DdbUpdateClause,
};
use crate::embeddings::{
    bson_scalar_key_lt, bson_scalar_key_wf, bson_spec18_wf_unified_int, ddb_wf,
    embed_bson_key_tuple, embed_bson_spec18, embed_ddb_spec07, embed_ddb_spec21, embed_s3_metadata,
    embed_s3_object_version_key, embed_s3_part_key, embed_s3_upload_key, embed_sql_array,
    embed_sql_bigint, embed_sql_bool, embed_sql_bytea, embed_sql_date, embed_sql_double,
    embed_sql_integer, embed_sql_interval, embed_sql_numeric, embed_sql_smallint, embed_sql_text,
    embed_sql_time, embed_sql_timestamp, embed_sql_uuid_bytes, embed_sql_uuid_str,
    lemma_dynamodb_key_types_injective_and_ordered,
    lemma_mongodb_key_encoding_injective_and_ordered, lemma_s3_embeddings_injective_and_ordered,
    lemma_spec18_mongodb_embedding_injective_unified_int, lemma_spec21_dynamodb_embedding_injective,
    lemma_sql_array_embedding_injective, lemma_sql_interval_embedding_injective,
    lemma_sql_scalar_embeddings_injective_and_ordered,
    lemma_sql_uuid_embeddings_injective_and_ordered, uuid_to_hex36, BsonScalarKey, BsonValue,
    DdbValue, SqlInterval,
};
use crate::indexes::{
    catalog_key, description_key, extract_index_cols, general_unique_index_diff, index_key,
    is_protected_system_or_dataset_key, lemma_dataset_key_disjointness,
    lemma_description_binds_dataset_write, lemma_extract_index_cols_canonical,
    lemma_non_unique_index_view_preserved, lemma_pk_to_value_injective,
    lemma_raw_kv_guard_protects_catalog_and_datasets, lemma_unique_index_refuses_duplicate,
    lemma_unique_index_view_preserved, lower_bound_dataset_write, lower_write_with_non_unique_index,
    lower_write_with_unique_index, non_unique_index_matches_rows, pk_to_value,
    raw_kv_ops_disjoint_from_protected, row_conforms_to_description, row_key,
    spec07_unique_index_diff, tuple_has_null, unique_index_matches_rows, IndexSpec,
    TableDescription,
};
use crate::keys::{
    bytes_prefix, bytes_strictly_diverge_lt, decimal_is_canonical, encode_component_spec,
    encode_seq_with, encode_tuple_spec, encode_varint_spec, key_decimal_to_decimal,
    key_value_equiv, key_value_lt, key_value_valid, lemma_encode_component_strictly_monotone,
    lemma_encode_tuple_injective, lemma_encode_tuple_prefix_iff,
    lemma_encode_tuple_strictly_monotone, lemma_self_delimiting_tuple_codec,
    lemma_tenant_and_cluster_key_isolation, lemma_tenant_key_before_cluster_key,
    lemma_tuple_trichotomy, lemma_varint_length_bounds, self_delimiting_ord_codec, seq_all_valid,
    seq_component_equiv, seq_component_prefix, seq_lex_lt, tuple_canonical, tuple_equiv, tuple_lt,
    tuple_prefix_equiv, tuple_valid, KeyDecimalSpec, KeyValueSpec,
};
use crate::mongodb::{
    flat_doc_lookup, lemma_mongo_delete_refines, lemma_mongo_doc_key_in_collection_range,
    lemma_mongo_find_by_id_matches_collection_scan, lemma_mongo_insert_one_refines,
    lemma_mongo_replace_one_refines, lemma_mongo_update_refines, lower_mongo_delete,
    lower_mongo_find_by_id, lower_mongo_insert_one, lower_mongo_replace_one, lower_mongo_update,
    mongo_collection_row_range, mongo_delete_spec, mongo_doc_row_key, mongo_find_spec,
    mongo_id_field, mongo_insert_one_spec, mongo_replace_one_spec, mongo_update_spec, FlatDoc,
    MongoCollection, MongoError, MongoMatch, MongoUpdateOp,
};
use crate::s3::{
    interpret_s3_txn_outcome, lemma_s3_abort_and_complete_mutually_exclusive,
    lemma_s3_abort_multipart_refines_and_wipes_racing_parts, lemma_s3_complete_multipart_refines,
    lemma_s3_create_multipart_refines, lemma_s3_delete_object_refines, lemma_s3_get_object_refines,
    lemma_s3_get_part_refines, lemma_s3_part_in_parts_range_iff, lemma_s3_put_object_refines,
    lemma_s3_three_dataset_keys_disjoint, lemma_s3_upload_part_refines,
    lemma_validate_complete_manifest_rules, lower_s3_abort_multipart, lower_s3_complete_multipart,
    lower_s3_create_multipart, lower_s3_delete_object, lower_s3_get_object, lower_s3_get_part,
    lower_s3_put_object, lower_s3_upload_part, observe_multipart_lifecycle, read_s3_bucket_version,
    s3_bucket_wf, s3_complete_multipart_spec, s3_completed_upload_index, s3_delete_object_spec,
    s3_get_object_spec, s3_get_part_spec, s3_latest_key_index, s3_meta_in_i64_bounds,
    s3_object_row_key, s3_part_row_key, s3_parts_range, s3_put_object_spec, s3_upload_row_key,
    validate_complete_parts_manifest, S3Bucket, S3CompletePartSpec, S3DeleteCond, S3Error,
    S3LoweredPlan, S3MultipartLifecycle, S3MultipartStatus, S3ObjectMeta, S3PartRow, S3ReadConds,
    S3UploadRow, S3WriteCond, S3_MAX_PART_NUMBER, S3_MIN_MULTIPART_PART_BYTES,
};
use crate::txn::{
    apply_map_mutation, apply_ops, apply_put_event, apply_single_op, check_atomic_targets,
    check_unique_branch_writes, eval_compares, eval_single_compare, eval_txn,
    eval_txn_two_way_spec07, events_strictly_below, events_unchanged_since, events_up_to,
    half_open_range, key_in_range, lemma_apply_ops_deterministic,
    lemma_commit_preserves_wf_and_past_snapshots,
    lemma_compares_depend_only_on_state_at_or_below_commit_ts,
    lemma_compares_depend_only_on_state_below_commit_ts, lemma_eval_txn_deterministic,
    lemma_eval_txn_matches_spec07_when_unrefused, lemma_refused_txn_leaves_store_unchanged,
    lemma_scan_range_sound_and_complete, scan_entries_lookup, scan_entries_sorted, scan_range,
    scan_range_at, store_last_ts, store_wf, visible_at, visible_record, visible_value, Compare,
    CompareTarget, ComparesEval, KeyRange, LiveRecord, MapMutation, Op, RawKey, Store, StoreEvent,
    StoreEventKind, Timestamp, Txn, TxnExecResult,
};
use crate::value::{
    bytes_lt, canonical_float_bits, compare_at_path, compare_values, decimal_to_rational,
    ext_real_cmp, float_is_finite, float_is_nan, float_sort_key, float_to_extended_real,
    is_numeric, lemma_absent_distinct_from_null, lemma_absent_fails_every_compare,
    lemma_cross_type_non_numeric_unequal, lemma_decimal_scale_equivalence,
    lemma_every_nan_equals_every_nan, lemma_float_sort_key_matches_extended_real,
    lemma_large_int_not_rounded_through_float, lemma_nan_greater_than_finite,
    lemma_nan_greater_than_pos_inf, lemma_neg_zero_equals_pos_zero,
    lemma_not_equal_is_negation_of_equal, lemma_numeric_order_total_preorder,
    lemma_ordering_refused_on_incomparable, lemma_values_equal_reflexive,
    lemma_values_equal_symmetric, lemma_values_equal_transitive, map_keys_sorted, rat_cmp,
    resolve_path, value_kind, values_equal, values_order, CmpOrder, CompareOp, CompareOutcome,
    Decimal, FloatBits, PathSeg, Value, ValueKind, NEG_ZERO_BITS, POS_INF_BITS, POS_ZERO_BITS,
};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. Core Values, Paths and Compare Semantics (spec/07 "The Core Model")
// ============================================================================

/// Spec 07 Compare Semantics rule 1: numeric comparison across Int, Float and Decimal is a total preorder.
pub proof fn theorem_numeric_order_total_preorder(a: Value, b: Value, c: Value)
    requires
        is_numeric(a),
        is_numeric(b),
        is_numeric(c),
    ensures
        values_order(a, b).is_some(),
        values_order(a, a) == Some(CmpOrder::Equal),
        (values_order(a, b) == Some(CmpOrder::Less) && values_order(b, c) == Some(CmpOrder::Less))
            ==> values_order(a, c) == Some(CmpOrder::Less),
        values_order(a, b) == Some(CmpOrder::Less) <==> values_order(b, a) == Some(
            CmpOrder::Greater,
        ),
        values_order(a, b) == Some(CmpOrder::Equal) <==> values_equal(a, b),
{
    lemma_numeric_order_total_preorder(a, b, c);
}

/// Spec 07 Compare Semantics rule 1: negative zero compares equal to positive zero.
pub proof fn theorem_neg_zero_equals_pos_zero()
    ensures
        compare_values(
            Value::Float(FloatBits { bits: NEG_ZERO_BITS }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: POS_ZERO_BITS }),
        ) == CompareOutcome::True,
{
    lemma_neg_zero_equals_pos_zero();
}

/// Spec 07 Compare Semantics rule 1: every NaN payload compares equal to every other NaN payload.
pub proof fn theorem_every_nan_equals_every_nan(a: u64, b: u64)
    requires
        float_is_nan(a),
        float_is_nan(b),
    ensures
        compare_values(
            Value::Float(FloatBits { bits: a }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: b }),
        ) == CompareOutcome::True,
{
    lemma_every_nan_equals_every_nan(a, b);
}

/// Spec 07 Compare Semantics rule 1: every NaN orders strictly above positive infinity.
pub proof fn theorem_nan_orders_above_pos_infinity(a: u64)
    requires
        float_is_nan(a),
    ensures
        compare_values(
            Value::Float(FloatBits { bits: a }),
            CompareOp::Greater,
            Value::Float(FloatBits { bits: POS_INF_BITS }),
        ) == CompareOutcome::True,
{
    lemma_nan_greater_than_pos_inf(a);
}

/// Spec 07 Compare Semantics rule 1: every NaN orders strictly above every finite Int, Decimal or Float.
pub proof fn theorem_nan_orders_above_finite_numbers(nan_bits: u64, v: Value)
    requires
        float_is_nan(nan_bits),
        match v {
            Value::Int(_) | Value::Decimal(_) => true,
            Value::Float(f) => float_is_finite(f.bits),
            _ => false,
        },
    ensures
        compare_values(Value::Float(FloatBits { bits: nan_bits }), CompareOp::Greater, v)
            == CompareOutcome::True,
{
    lemma_nan_greater_than_finite(nan_bits, v);
}

/// Spec 07 Compare Semantics rule 1: an i64 above 2^53 is never rounded through f64 when compared against a float.
pub proof fn theorem_large_int_not_rounded_through_float()
    ensures
        compare_values(
            Value::Int(9007199254740993i64),
            CompareOp::Greater,
            Value::Float(FloatBits { bits: 0x4340_0000_0000_0000u64 }),
        ) == CompareOutcome::True,
{
    lemma_large_int_not_rounded_through_float();
}

/// Spec 07 Values and Compare Semantics rule 1: Decimal keeps its scale while comparing equal by exact value across numeric types.
pub proof fn theorem_decimal_scale_preserving_equality()
    ensures
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Decimal(Decimal { coeff: 1, exp: 0 }),
        ) == CompareOutcome::True,
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Int(1),
        ) == CompareOutcome::True,
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: 0x3ff0_0000_0000_0000u64 }),
        ) == CompareOutcome::True,
        (Decimal { coeff: 100, exp: -2 }).exp != (Decimal { coeff: 1, exp: 0 }).exp,
{
    lemma_decimal_scale_equivalence();
}

/// Spec 07 Compare Semantics rules 1 and 2: value equality is reflexive across all nine core value kinds.
pub proof fn theorem_values_equal_reflexive(a: Value)
    ensures
        values_equal(a, a),
{
    lemma_values_equal_reflexive(a);
}

/// Spec 07 Compare Semantics rules 1 and 2: value equality is symmetric across all nine core value kinds.
pub proof fn theorem_values_equal_symmetric(a: Value, b: Value)
    requires
        values_equal(a, b),
    ensures
        values_equal(b, a),
{
    lemma_values_equal_symmetric(a, b);
}

/// Spec 07 Compare Semantics rules 1 and 2: value equality is transitive across all nine core value kinds.
pub proof fn theorem_values_equal_transitive(a: Value, b: Value, c: Value)
    requires
        values_equal(a, b),
        values_equal(b, c),
    ensures
        values_equal(a, c),
{
    lemma_values_equal_transitive(a, b, c);
}

/// Spec 07 Compare Semantics rules 2 and 3: NotEqual never refuses and is the boolean negation of Equal.
pub proof fn theorem_not_equal_negates_equal(a: Value, b: Value)
    ensures
        compare_values(a, CompareOp::NotEqual, b) == if compare_values(a, CompareOp::Equal, b)
            == CompareOutcome::True
        {
            CompareOutcome::False
        } else {
            CompareOutcome::True
        },
{
    lemma_not_equal_is_negation_of_equal(a, b);
}

/// Spec 07 Compare Semantics rule 3: values of distinct variants that are not both numeric are unequal.
pub proof fn theorem_cross_type_non_numeric_unequal(a: Value, b: Value)
    requires
        value_kind(a) != value_kind(b),
        !(is_numeric(a) && is_numeric(b)),
    ensures
        compare_values(a, CompareOp::Equal, b) == CompareOutcome::False,
        compare_values(a, CompareOp::NotEqual, b) == CompareOutcome::True,
{
    lemma_cross_type_non_numeric_unequal(a, b);
}

/// Spec 07 Compare Semantics rule 4: ordering across non-numeric variants or on Null, List or Map refuses naming both types.
pub proof fn theorem_ordering_across_types_refused(a: Value, b: Value, op: CompareOp)
    requires
        op == CompareOp::Less || op == CompareOp::LessEqual || op == CompareOp::Greater
            || op == CompareOp::GreaterEqual,
        (value_kind(a) != value_kind(b) && !(is_numeric(a) && is_numeric(b)))
            || value_kind(a) == ValueKind::Null
            || value_kind(a) == ValueKind::List
            || value_kind(a) == ValueKind::Map
            || value_kind(b) == ValueKind::Null
            || value_kind(b) == ValueKind::List
            || value_kind(b) == ValueKind::Map,
    ensures
        compare_values(a, op, b) == (CompareOutcome::Refused {
            left: value_kind(a),
            right: value_kind(b),
        }),
{
    lemma_ordering_refused_on_incomparable(a, b, op);
}

/// Spec 07 Compare Semantics rule 5: a path that finds nothing evaluates every compare operator to False.
pub proof fn theorem_absent_path_fails_every_compare(
    stored: Value,
    path: Seq<PathSeg>,
    op: CompareOp,
    target: Value,
)
    requires
        resolve_path(stored, path).is_none(),
    ensures
        compare_at_path(stored, path, op, target) == CompareOutcome::False,
{
    lemma_absent_fails_every_compare(stored, path, op, target);
}

/// Spec 07 Paths: an absent path is distinct from a present field holding Null.
pub proof fn theorem_absent_path_distinct_from_null(key: Seq<u8>)
    ensures
        resolve_path(Value::Map(Seq::empty()), seq![PathSeg::Key(key)]).is_none(),
        compare_at_path(
            Value::Map(Seq::empty()),
            seq![PathSeg::Key(key)],
            CompareOp::Equal,
            Value::Null,
        ) == CompareOutcome::False,
        resolve_path(Value::Map(seq![(key, Value::Null)]), seq![PathSeg::Key(key)]) == Some(
            Value::Null,
        ),
        compare_at_path(
            Value::Map(seq![(key, Value::Null)]),
            seq![PathSeg::Key(key)],
            CompareOp::Equal,
            Value::Null,
        ) == CompareOutcome::True,
{
    lemma_absent_distinct_from_null(key);
}

// ============================================================================
// 2. Ordered Key Encoding and Tenant Isolation (spec/07 "The Catalog")
// ============================================================================

/// Spec 07 The Catalog: integer key varints use 1 byte for 0 through 109 and at most 9 bytes for any i64.
pub proof fn theorem_varint_key_length_bounds(n: i64)
    ensures
        1 <= encode_varint_spec(n).len() <= 9,
        (0 <= n <= 109) ==> encode_varint_spec(n).len() == 1,
{
    lemma_varint_length_bounds(n);
}

/// Spec 07 The Catalog: float key sort-key transformation matches exact extended-real order with NaN last.
pub proof fn theorem_float_key_order_matches_extended_real(a: u64, b: u64)
    ensures
        float_sort_key(a) < float_sort_key(b) <==> ext_real_cmp(
            float_to_extended_real(a),
            float_to_extended_real(b),
        ) == CmpOrder::Less,
        float_sort_key(a) == float_sort_key(b) <==> ext_real_cmp(
            float_to_extended_real(a),
            float_to_extended_real(b),
        ) == CmpOrder::Equal,
        float_sort_key(a) == float_sort_key(b) <==> canonical_float_bits(a) == canonical_float_bits(
            b,
        ),
{
    lemma_float_sort_key_matches_extended_real(a, b);
}

/// Spec 07 The Catalog: single-component key encoding is strictly monotone and injective up to value equivalence.
pub proof fn theorem_key_component_strictly_monotone(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_valid(a),
        key_value_valid(b),
    ensures
        key_value_lt(a, b) <==> bytes_lt(encode_component_spec(a), encode_component_spec(b)),
        (encode_component_spec(a) == encode_component_spec(b)) <==> key_value_equiv(a, b),
{
    lemma_encode_component_strictly_monotone(a, b);
}

/// Spec 07 The Catalog: concatenating any self-delimiting ordered component codec yields a trichotomous, monotone, injective and prefix-preserving tuple codec.
pub proof fn theorem_self_delimiting_tuple_codec<T>(
    valid: spec_fn(T) -> bool,
    equiv: spec_fn(T, T) -> bool,
    lt: spec_fn(T, T) -> bool,
    encode: spec_fn(T) -> Seq<u8>,
    a: Seq<T>,
    b: Seq<T>,
)
    requires
        self_delimiting_ord_codec(valid, equiv, lt, encode),
        seq_all_valid(a, valid),
        seq_all_valid(b, valid),
    ensures
        seq_lex_lt(a, b, equiv, lt) || seq_component_equiv(a, b, equiv)
            || seq_lex_lt(b, a, equiv, lt),
        seq_component_equiv(a, b, equiv) <==> (encode_seq_with(a, encode)
            == encode_seq_with(b, encode)),
        seq_lex_lt(a, b, equiv, lt) <==> bytes_lt(
            encode_seq_with(a, encode),
            encode_seq_with(b, encode),
        ),
        seq_lex_lt(b, a, equiv, lt) <==> bytes_lt(
            encode_seq_with(b, encode),
            encode_seq_with(a, encode),
        ),
        (a.len() == b.len() && seq_lex_lt(a, b, equiv, lt)) ==> bytes_strictly_diverge_lt(
            encode_seq_with(a, encode),
            encode_seq_with(b, encode),
        ),
        bytes_prefix(encode_seq_with(a, encode), encode_seq_with(b, encode))
            <==> seq_component_prefix(a, b, equiv),
{
    lemma_self_delimiting_tuple_codec(valid, equiv, lt, encode, a, b);
}

/// Spec 07 The Catalog: composite tuple order is trichotomous across valid tuples of mixed component tags.
pub proof fn theorem_key_tuple_trichotomy(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        tuple_lt(a, b) || tuple_equiv(a, b) || tuple_lt(b, a),
{
    lemma_tuple_trichotomy(a, b);
}

/// Spec 07 The Catalog: composite tuple encoding is strictly monotone in both directions across all seven keyable tags.
pub proof fn theorem_key_tuple_strictly_monotone(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        tuple_lt(a, b) <==> bytes_lt(encode_tuple_spec(a), encode_tuple_spec(b)),
{
    lemma_encode_tuple_strictly_monotone(a, b);
}

/// Spec 07 The Catalog: composite tuple encoding is injective up to component value equivalence and literally injective on canonical tuples.
pub proof fn theorem_key_tuple_injective(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        encode_tuple_spec(a) == encode_tuple_spec(b) <==> tuple_equiv(a, b),
        (tuple_canonical(a) && tuple_canonical(b)) ==> (encode_tuple_spec(a) == encode_tuple_spec(b)
            <==> a == b),
{
    lemma_encode_tuple_injective(a, b);
}

/// Spec 07 The Catalog: encoded byte prefixes correspond bijectively to tuple prefixes for range scans.
pub proof fn theorem_key_tuple_prefix_iff(p: Seq<KeyValueSpec>, t: Seq<KeyValueSpec>)
    requires
        tuple_valid(p),
        tuple_valid(t),
    ensures
        bytes_prefix(encode_tuple_spec(p), encode_tuple_spec(t)) <==> tuple_prefix_equiv(p, t),
{
    lemma_encode_tuple_prefix_iff(p, t);
}

/// Spec 07 The Catalog: every tenant key starting with Int tenant id sorts strictly before every 0xFF cluster key.
pub proof fn theorem_tenant_key_sorts_before_cluster_key(
    t: i64,
    rest: Seq<KeyValueSpec>,
    cluster_rest: Seq<u8>,
)
    requires
        tuple_valid(rest),
    ensures
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t)] + rest),
            seq![0xFFu8] + cluster_rest,
        ),
{
    lemma_tenant_key_before_cluster_key(t, rest, cluster_rest);
}

/// Spec 07 The Catalog: distinct tenants occupy non-overlapping ordered key spans strictly below all cluster keys.
pub proof fn theorem_tenant_and_cluster_key_isolation(
    t1: i64,
    t2: i64,
    rest1: Seq<KeyValueSpec>,
    rest2: Seq<KeyValueSpec>,
    cluster_rest: Seq<u8>,
)
    requires
        t1 < t2,
        tuple_valid(rest1),
        tuple_valid(rest2),
    ensures
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t1)] + rest1),
            encode_tuple_spec(seq![KeyValueSpec::Int(t2)] + rest2),
        ),
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t1)] + rest1),
            seq![0xFFu8] + cluster_rest,
        ),
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t2)] + rest2),
            seq![0xFFu8] + cluster_rest,
        ),
{
    lemma_tenant_and_cluster_key_isolation(t1, t2, rest1, rest2, cluster_rest);
}

// ============================================================================
// 3. Dialect Type Embeddings (spec/07 "Classification" and Dialect "Types")
// ============================================================================

/// Spec 07 Classification and Spec 16 Types: SQL scalar embeddings are injective and preserve SQL value and key order.
pub proof fn theorem_sql_scalar_embeddings_injective_and_ordered(
    i1: i64,
    i2: i64,
    j1: i32,
    j2: i32,
    s1: i16,
    s2: i16,
    b1: bool,
    b2: bool,
    t1: Seq<u8>,
    t2: Seq<u8>,
    f1: u64,
    f2: u64,
    d1: KeyDecimalSpec,
    d2: KeyDecimalSpec,
    dec1: Decimal,
    dec2: Decimal,
)
    requires
        decimal_is_canonical(d1),
        decimal_is_canonical(d2),
    ensures
        (embed_sql_bigint(i1) == embed_sql_bigint(i2)) <==> (i1 == i2),
        (i1 < i2) <==> (values_order(embed_sql_bigint(i1), embed_sql_bigint(i2)) == Some(
            CmpOrder::Less,
        )),
        (i1 < i2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Int(i1)),
            encode_component_spec(KeyValueSpec::Int(i2)),
        ),
        (embed_sql_timestamp(i1) == embed_sql_timestamp(i2)) <==> (i1 == i2),
        (i1 < i2) <==> (values_order(embed_sql_timestamp(i1), embed_sql_timestamp(i2)) == Some(
            CmpOrder::Less,
        )),
        (embed_sql_time(i1) == embed_sql_time(i2)) <==> (i1 == i2),
        (i1 < i2) <==> (values_order(embed_sql_time(i1), embed_sql_time(i2)) == Some(
            CmpOrder::Less,
        )),
        (embed_sql_integer(j1) == embed_sql_integer(j2)) <==> (j1 == j2),
        (j1 < j2) <==> (values_order(embed_sql_integer(j1), embed_sql_integer(j2)) == Some(
            CmpOrder::Less,
        )),
        (j1 < j2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Int(j1 as i64)),
            encode_component_spec(KeyValueSpec::Int(j2 as i64)),
        ),
        (embed_sql_date(j1) == embed_sql_date(j2)) <==> (j1 == j2),
        (j1 < j2) <==> (values_order(embed_sql_date(j1), embed_sql_date(j2)) == Some(
            CmpOrder::Less,
        )),
        (embed_sql_smallint(s1) == embed_sql_smallint(s2)) <==> (s1 == s2),
        (s1 < s2) <==> (values_order(embed_sql_smallint(s1), embed_sql_smallint(s2)) == Some(
            CmpOrder::Less,
        )),
        (s1 < s2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Int(s1 as i64)),
            encode_component_spec(KeyValueSpec::Int(s2 as i64)),
        ),
        (embed_sql_bool(b1) == embed_sql_bool(b2)) <==> (b1 == b2),
        (!b1 && b2) <==> (values_order(embed_sql_bool(b1), embed_sql_bool(b2)) == Some(
            CmpOrder::Less,
        )),
        (!b1 && b2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bool(b1)),
            encode_component_spec(KeyValueSpec::Bool(b2)),
        ),
        (embed_sql_text(t1) == embed_sql_text(t2)) <==> (t1 == t2),
        bytes_lt(t1, t2) <==> (values_order(embed_sql_text(t1), embed_sql_text(t2)) == Some(
            CmpOrder::Less,
        )),
        bytes_lt(t1, t2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Str(t1)),
            encode_component_spec(KeyValueSpec::Str(t2)),
        ),
        (embed_sql_bytea(t1) == embed_sql_bytea(t2)) <==> (t1 == t2),
        bytes_lt(t1, t2) <==> (values_order(embed_sql_bytea(t1), embed_sql_bytea(t2)) == Some(
            CmpOrder::Less,
        )),
        bytes_lt(t1, t2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bytes(t1)),
            encode_component_spec(KeyValueSpec::Bytes(t2)),
        ),
        (embed_sql_double(f1) == embed_sql_double(f2)) <==> (f1 == f2),
        (ext_real_cmp(float_to_extended_real(f1), float_to_extended_real(f2)) == CmpOrder::Less)
            <==> (values_order(embed_sql_double(f1), embed_sql_double(f2)) == Some(
            CmpOrder::Less,
        )),
        (ext_real_cmp(float_to_extended_real(f1), float_to_extended_real(f2)) == CmpOrder::Less)
            <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Float(f1)),
            encode_component_spec(KeyValueSpec::Float(f2)),
        ),
        (embed_sql_numeric(dec1) == embed_sql_numeric(dec2)) <==> (dec1 == dec2),
        (rat_cmp(decimal_to_rational(dec1), decimal_to_rational(dec2)) == CmpOrder::Less)
            <==> (values_order(embed_sql_numeric(dec1), embed_sql_numeric(dec2)) == Some(
            CmpOrder::Less,
        )),
        (embed_sql_numeric(key_decimal_to_decimal(d1)) == embed_sql_numeric(
            key_decimal_to_decimal(d2),
        )) ==> (d1 == d2),
        (rat_cmp(
            decimal_to_rational(key_decimal_to_decimal(d1)),
            decimal_to_rational(key_decimal_to_decimal(d2)),
        ) == CmpOrder::Less) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Decimal(d1)),
            encode_component_spec(KeyValueSpec::Decimal(d2)),
        ),
{
    lemma_sql_scalar_embeddings_injective_and_ordered(
        i1, i2, j1, j2, s1, s2, b1, b2, t1, t2, f1, f2, d1, d2, dec1, dec2,
    );
}

/// Spec 07 Classification and Spec 16 Types: both 16-byte Bytes and 36-char lowercase Str UUID embeddings are injective and order-preserving.
pub proof fn theorem_sql_uuid_embeddings_injective_and_ordered(u1: Seq<u8>, u2: Seq<u8>)
    requires
        u1.len() == 16,
        u2.len() == 16,
    ensures
        (embed_sql_uuid_bytes(u1) == embed_sql_uuid_bytes(u2)) <==> (u1 == u2),
        bytes_lt(u1, u2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bytes(u1)),
            encode_component_spec(KeyValueSpec::Bytes(u2)),
        ),
        (embed_sql_uuid_str(u1) == embed_sql_uuid_str(u2)) <==> (u1 == u2),
        bytes_lt(u1, u2) <==> bytes_lt(uuid_to_hex36(u1), uuid_to_hex36(u2)),
        bytes_lt(u1, u2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Str(uuid_to_hex36(u1))),
            encode_component_spec(KeyValueSpec::Str(uuid_to_hex36(u2))),
        ),
{
    lemma_sql_uuid_embeddings_injective_and_ordered(u1, u2);
}

/// Spec 07 Classification and Spec 16 Types: SQL INTERVAL embedding into a sorted core Map is injective.
pub proof fn theorem_sql_interval_embedding_injective(a: SqlInterval, b: SqlInterval)
    ensures
        (embed_sql_interval(a) == embed_sql_interval(b)) <==> (a == b),
        match embed_sql_interval(a) {
            Value::Map(entries) => map_keys_sorted(entries),
            _ => false,
        },
{
    lemma_sql_interval_embedding_injective(a, b);
}

/// Spec 07 Classification and Spec 16 Types: SQL one-dimensional array embedding into List is injective.
pub proof fn theorem_sql_array_embedding_injective(
    xs: Seq<Option<Value>>,
    ys: Seq<Option<Value>>,
)
    requires
        forall|i: int| 0 <= i < xs.len() ==> xs[i] != Some(Value::Null),
        forall|i: int| 0 <= i < ys.len() ==> ys[i] != Some(Value::Null),
    ensures
        (embed_sql_array(xs) == embed_sql_array(ys)) <==> (xs == ys),
{
    lemma_sql_array_embedding_injective(xs, ys);
}

/// Spec 21 Types: DynamoDB's ten-type attribute embedding with the Set variant is injective across all well-formed values.
pub proof fn theorem_dynamodb_value_embedding_injective(a: DdbValue, b: DdbValue)
    requires
        ddb_wf(a),
        ddb_wf(b),
        embed_ddb_spec21(a) == embed_ddb_spec21(b),
    ensures
        a == b,
{
    lemma_spec21_dynamodb_embedding_injective(a, b);
}

/// Spec 07 Classification and Spec 21 Types: DynamoDB non-set item embedding into a sorted core Map is injective.
pub proof fn theorem_dynamodb_item_embedding_injective(a: DdbItem, b: DdbItem)
    requires
        ddb_item_non_set_wf(a),
        ddb_item_non_set_wf(b),
        embed_ddb_item(a) == embed_ddb_item(b),
    ensures
        a == b,
{
    lemma_embed_ddb_item_injective(a, b);
}

/// Spec 07 Classification and Spec 21 Types: DynamoDB key types S, N and B embed injectively and preserve sort-key order.
pub proof fn theorem_dynamodb_key_embeddings_injective_and_ordered(
    s1: Seq<u8>,
    s2: Seq<u8>,
    n1: KeyDecimalSpec,
    n2: KeyDecimalSpec,
    b1: Seq<u8>,
    b2: Seq<u8>,
)
    requires
        s1.len() >= 1,
        s2.len() >= 1,
        decimal_is_canonical(n1),
        decimal_is_canonical(n2),
        b1.len() >= 1,
        b2.len() >= 1,
    ensures
        (embed_ddb_spec07(DdbValue::S(s1)) == embed_ddb_spec07(DdbValue::S(s2))) <==> (s1 == s2),
        bytes_lt(s1, s2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Str(s1)),
            encode_component_spec(KeyValueSpec::Str(s2)),
        ),
        (embed_ddb_spec07(DdbValue::N(n1)) == embed_ddb_spec07(DdbValue::N(n2))) <==> (n1 == n2),
        (rat_cmp(
            decimal_to_rational(key_decimal_to_decimal(n1)),
            decimal_to_rational(key_decimal_to_decimal(n2)),
        ) == CmpOrder::Less) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Decimal(n1)),
            encode_component_spec(KeyValueSpec::Decimal(n2)),
        ),
        (embed_ddb_spec07(DdbValue::B(b1)) == embed_ddb_spec07(DdbValue::B(b2))) <==> (b1 == b2),
        bytes_lt(b1, b2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bytes(b1)),
            encode_component_spec(KeyValueSpec::Bytes(b2)),
        ),
{
    lemma_dynamodb_key_types_injective_and_ordered(s1, s2, n1, n2, b1, b2);
}

/// Spec 07 Classification and Spec 19 Types: S3 metadata and composite version, part and upload key embeddings are injective and order-preserving.
pub proof fn theorem_s3_embeddings_injective_and_ordered(
    k1: Seq<u8>,
    k2: Seq<u8>,
    seq1: i64,
    seq2: i64,
    oid1: Seq<u8>,
    oid2: Seq<u8>,
    p1: i64,
    p2: i64,
    u1: Seq<u8>,
    u2: Seq<u8>,
    m1: Seq<(Seq<u8>, Seq<u8>)>,
    m2: Seq<(Seq<u8>, Seq<u8>)>,
)
    ensures
        (embed_s3_object_version_key(k1, seq1) == embed_s3_object_version_key(k2, seq2)) <==> (k1
            == k2 && seq1 == seq2),
        (bytes_lt(k1, k2) || (k1 == k2 && seq1 < seq2)) <==> bytes_lt(
            encode_tuple_spec(embed_s3_object_version_key(k1, seq1)),
            encode_tuple_spec(embed_s3_object_version_key(k2, seq2)),
        ),
        (embed_s3_part_key(oid1, p1) == embed_s3_part_key(oid2, p2)) <==> (oid1 == oid2
            && p1 == p2),
        (bytes_lt(oid1, oid2) || (oid1 == oid2 && p1 < p2)) <==> bytes_lt(
            encode_tuple_spec(embed_s3_part_key(oid1, p1)),
            encode_tuple_spec(embed_s3_part_key(oid2, p2)),
        ),
        (embed_s3_upload_key(k1, u1) == embed_s3_upload_key(k2, u2)) <==> (k1 == k2 && u1 == u2),
        (bytes_lt(k1, k2) || (k1 == k2 && bytes_lt(u1, u2))) <==> bytes_lt(
            encode_tuple_spec(embed_s3_upload_key(k1, u1)),
            encode_tuple_spec(embed_s3_upload_key(k2, u2)),
        ),
        (embed_s3_metadata(m1) == embed_s3_metadata(m2)) <==> (m1 == m2),
{
    lemma_s3_embeddings_injective_and_ordered(
        k1, k2, seq1, seq2, oid1, oid2, p1, p2, u1, u2, m1, m2,
    );
}

/// Spec 07 Classification and Spec 18 Types: MongoDB's BSON value embedding with reserved $-wrappers and unified integer width is injective.
pub proof fn theorem_mongodb_value_embedding_injective(a: BsonValue, b: BsonValue)
    requires
        bson_spec18_wf_unified_int(a),
        bson_spec18_wf_unified_int(b),
        embed_bson_spec18(a) == embed_bson_spec18(b),
    ensures
        a == b,
{
    lemma_spec18_mongodb_embedding_injective_unified_int(a, b);
}

/// Spec 07 Classification and Spec 18 Types: MongoDB's rank-tagged scalar key tuple encoding is injective and preserves BSON comparison order.
pub proof fn theorem_mongodb_key_encoding_injective_and_ordered(a: BsonScalarKey, b: BsonScalarKey)
    requires
        bson_scalar_key_wf(a),
        bson_scalar_key_wf(b),
    ensures
        (encode_tuple_spec(embed_bson_key_tuple(a)) == encode_tuple_spec(embed_bson_key_tuple(b)))
            <==> (a == b),
        bson_scalar_key_lt(a, b) <==> bytes_lt(
            encode_tuple_spec(embed_bson_key_tuple(a)),
            encode_tuple_spec(embed_bson_key_tuple(b)),
        ),
{
    lemma_mongodb_key_encoding_injective_and_ordered(a, b);
}

// ============================================================================
// 4. Meaning of a Transaction and Determinism (spec/07 "Meaning of a transaction")
// ============================================================================

/// Spec 07 Lowering Contract 5 and Meaning of a transaction: applying a branch is a deterministic pure function of visible state at commit_ts.
pub proof fn theorem_apply_ops_deterministic(
    ops: Seq<Op>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        forall|k: RawKey|
            #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
    ensures
        apply_ops(ops, s1, commit_ts).1 == apply_ops(ops, s2, commit_ts).1,
        forall|k: RawKey|
            #[trigger] visible_record(apply_ops(ops, s1, commit_ts).0, k, commit_ts)
                == visible_record(apply_ops(ops, s2, commit_ts).0, k, commit_ts),
{
    lemma_apply_ops_deterministic(ops, s1, s2, commit_ts);
}

/// Spec 07 Lowering Contract 5 and Meaning of a transaction: evaluating a transaction is extensionally deterministic across equivalent stores.
pub proof fn theorem_eval_txn_deterministic(
    txn: Txn,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        s1.watermark == s2.watermark,
        forall|k: RawKey|
            #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
        forall|r: KeyRange, snap: Timestamp|
            #[trigger] events_unchanged_since(s1.events, r, snap, commit_ts)
                == events_unchanged_since(s2.events, r, snap, commit_ts),
    ensures
        match (eval_txn(txn, s1, commit_ts), eval_txn(txn, s2, commit_ts)) {
            (
                TxnExecResult::Refused { reason: r1, .. },
                TxnExecResult::Refused { reason: r2, .. },
            ) => r1 == r2,
            (
                TxnExecResult::Committed { store: a1, succeeded: ok1, responses: res1 },
                TxnExecResult::Committed { store: a2, succeeded: ok2, responses: res2 },
            ) => ok1 == ok2 && res1 == res2 && forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts),
            _ => false,
        },
{
    lemma_eval_txn_deterministic(txn, s1, s2, commit_ts);
}

/// Spec 07 Lowering Contract 3 and Meaning of a transaction: a refused compare or branch writes nothing on either branch.
pub proof fn theorem_refused_txn_writes_nothing(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Refused { store: after, reason: _ } => after == store,
            TxnExecResult::Committed { .. } => true,
        },
{
    lemma_refused_txn_leaves_store_unchanged(txn, store, commit_ts);
}

/// Spec 07 Meaning of a transaction: when no compare or branch refuses, eval_txn applies S when every compare holds and F otherwise.
pub proof fn theorem_unrefused_txn_matches_two_branch_meaning(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        check_unique_branch_writes(txn.success).is_none(),
        check_unique_branch_writes(txn.failure).is_none(),
        !(eval_compares(txn.compares, store, commit_ts) matches ComparesEval::Refused(_)),
        check_atomic_targets(txn.success, store, commit_ts).is_none(),
        check_atomic_targets(txn.failure, store, commit_ts).is_none(),
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, responses: _ } => {
                (after, succeeded) == eval_txn_two_way_spec07(txn, store, commit_ts)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_eval_txn_matches_spec07_when_unrefused(txn, store, commit_ts);
}

/// Spec 07 Levels and Transactions: a snapshot range scan returns strictly sorted keys matching visible_at across the interval.
pub proof fn theorem_scan_range_sound_and_complete(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
    key: RawKey,
)
    ensures
        scan_entries_sorted(scan_range_at(events, range, snap)),
        scan_entries_lookup(scan_range_at(events, range, snap), key) == if key_in_range(key, range) {
            visible_at(events, key, snap)
        } else {
            None
        },
{
    lemma_scan_range_sound_and_complete(events, range, snap, key);
}

/// Spec 07 Meaning of a transaction: committing at commit_ts preserves store well-formedness and leaves all snapshots below commit_ts unchanged.
pub proof fn theorem_commit_preserves_wf_and_past_snapshots(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
    snap: Timestamp,
    key: RawKey,
    range: KeyRange,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
        snap < commit_ts,
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, .. }
            | TxnExecResult::Refused { store: after, .. } => {
                store_wf(after)
                    && visible_record(after, key, snap) == visible_record(store, key, snap)
                    && scan_range(after, range, snap) == scan_range(store, range, snap)
            }
        },
{
    lemma_commit_preserves_wf_and_past_snapshots(txn, store, commit_ts, snap, key, range);
}

/// Spec 07 Meaning of a transaction: evaluating compares at commit_ts depends only on committed events at or below commit_ts and the watermark.
pub proof fn theorem_compares_depend_only_on_state_at_or_below_commit_ts(
    compares: Seq<Compare>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(s1),
        store_wf(s2),
        s1.watermark == s2.watermark,
        events_up_to(s1.events, commit_ts) == events_up_to(s2.events, commit_ts),
    ensures
        eval_compares(compares, s1, commit_ts) == eval_compares(compares, s2, commit_ts),
{
    lemma_compares_depend_only_on_state_at_or_below_commit_ts(compares, s1, s2, commit_ts);
}

/// Spec 07 Meaning of a transaction and Spec 08 Invariant 5: compares at a fresh commit_ts depend only on events strictly below commit_ts.
pub proof fn theorem_compares_depend_only_on_state_below_commit_ts(
    compares: Seq<Compare>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(s1),
        store_wf(s2),
        s1.watermark == s2.watermark,
        forall|i: int| 0 <= i < s1.events.len() ==> (#[trigger] s1.events[i]).ts != commit_ts,
        forall|i: int| 0 <= i < s2.events.len() ==> (#[trigger] s2.events[i]).ts != commit_ts,
        events_strictly_below(s1.events, commit_ts) == events_strictly_below(s2.events, commit_ts),
    ensures
        eval_compares(compares, s1, commit_ts) == eval_compares(compares, s2, commit_ts),
{
    lemma_compares_depend_only_on_state_below_commit_ts(compares, s1, s2, commit_ts);
}

// ============================================================================
// 5. Completeness, the Seven Operation Classes and Functor Laws (spec/07)
// ============================================================================

/// Spec 07 Completeness and Lowering Contract 4: snapshot reads with UnchangedSince compares commit with the exact atomic effect at commit_ts.
pub proof fn theorem_optimistic_completeness<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
    ensures
        ({
            let (txn, out_s) = lower_optimistic_op(op, store_s, snapshot);
            let res = eval_txn(txn, store_tau, commit_ts);
            match res {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    (TxnExecResult::Committed { store: after, succeeded: true, responses }, out_s)
                        == run_op_atomically(op, store_tau, commit_ts)
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { store: after, .. } => {
                    after == store_tau
                }
            }
        }),
{
    lemma_optimistic_completeness(op, store_s, later, store_tau, snapshot, commit_ts);
}

/// Spec 07 Completeness and Spec 08 Interactive Transactions: multi-round adaptive reads guarded by UnchangedSince commit as atomic execution at commit_ts.
pub proof fn theorem_adaptive_optimistic_completeness<Out>(
    step_fn: spec_fn(Seq<ReadVal>) -> AdaptiveNext<Out>,
    history: Seq<ReadVal>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
    fuel: nat,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).is_some(),
    ensures
        ({
            let (reqs, writes_s, out_s) =
                run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).unwrap();
            let txn = Txn {
                compares: unchanged_compares_for_reads(reqs, snapshot),
                success: writes_s,
                failure: Seq::empty(),
            };
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    run_adaptive_reads(step_fn, history, store_tau, commit_ts, fuel)
                        == Some((reqs, writes_s, out_s))
                        && eval_txn(
                            Txn {
                                compares: Seq::empty(),
                                success: writes_s,
                                failure: Seq::empty(),
                            },
                            store_tau,
                            commit_ts,
                        ) == (TxnExecResult::Committed { store: after, succeeded: true, responses })
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            }
        }),
{
    lemma_adaptive_optimistic_completeness(
        step_fn, history, store_s, later, store_tau, snapshot, commit_ts, fuel,
    );
}

/// Spec 07 Transactions and Spec 08 Transaction Shapes: deleting an already absent key does not count as a change under UnchangedSince.
pub proof fn theorem_delete_absent_key_not_a_change(
    events: Seq<StoreEvent>,
    key: RawKey,
    del_ts: Timestamp,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        visible_at(events, key, del_ts).is_none(),
        events_unchanged_since(events, range, snapshot, commit_ts),
    ensures
        events_unchanged_since(
            events.push(StoreEvent { ts: del_ts, kind: StoreEventKind::Tombstone { key } }),
            range,
            snapshot,
            commit_ts,
        ),
{
    lemma_delete_absent_key_not_a_change(events, key, del_ts, range, snapshot, commit_ts);
}

/// Spec 07 Completeness and Classification: pinning ModVersion to 0 when absent or mod_ts when live preserves the exact visible record at commit_ts.
pub proof fn theorem_pinned_mod_version_preserves_record(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    key: RawKey,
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
        eval_single_compare(
            Compare::Point {
                key,
                target: CompareTarget::ModVersion {
                    op: CompareOp::Equal,
                    expected_ts: match visible_record(store_s, key, snapshot) {
                        Some(rec) => rec.mod_ts,
                        None => 0nat,
                    },
                },
            },
            store_tau,
            commit_ts,
        ) == ComparesEval::AllTrue,
    ensures
        visible_record(store_tau, key, commit_ts) == visible_record(store_s, key, snapshot),
{
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, key, snapshot, commit_ts);
}

/// Spec 07 Classification class 1 (Point read): point read returns the MVCC record at snapshot above watermark and refuses below it.
pub proof fn theorem_class_point_read(store: Store, key: RawKey, snapshot: Timestamp)
    ensures
        snapshot < store.watermark ==> schema_point_read(store, key, snapshot)
            == Err(store.watermark),
        snapshot >= store.watermark ==> schema_point_read(store, key, snapshot)
            == Ok(visible_record(store, key, snapshot)),
{
    lemma_class_point_read(store, key, snapshot);
}

/// Spec 07 Classification class 2 (Range read): range read returns all and only live records in [start, end) in strict key order above watermark.
pub proof fn theorem_class_range_read(
    store: Store,
    start: RawKey,
    end: RawKey,
    snapshot: Timestamp,
    probe: RawKey,
)
    ensures
        snapshot < store.watermark ==> schema_range_read(store, start, end, snapshot)
            == Err(store.watermark),
        snapshot >= store.watermark ==> match schema_range_read(store, start, end, snapshot) {
            Ok(entries) => {
                entries == scan_range(store, half_open_range(start, end), snapshot)
                    && scan_entries_sorted(entries)
                    && (forall|i: int|
                        0 <= i < entries.len() ==> {
                            let rk = (#[trigger] entries[i]).0;
                            key_in_range(rk, half_open_range(start, end))
                                && visible_record(store, rk, snapshot) == Some(entries[i].1)
                        })
                    && scan_entries_lookup(entries, probe)
                        == if key_in_range(probe, half_open_range(start, end)) {
                            visible_record(store, probe, snapshot)
                        } else {
                            None
                        }
            }
            Err(_) => false,
        },
{
    lemma_class_range_read(store, start, end, snapshot, probe);
}

/// Spec 07 Classification class 3 (Create): Create succeeds iff key is absent, inserting value with version_count 1 and preserving all other keys.
pub proof fn theorem_class_create(
    store: Store,
    key: RawKey,
    value: Value,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_create(key, value), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                (succeeded <==> visible_record(store, key, commit_ts).is_none())
                    && (succeeded ==> (
                        after == apply_put_event(store, key, value, commit_ts)
                        && visible_record(after, key, commit_ts) == Some(LiveRecord {
                            value,
                            create_ts: commit_ts,
                            mod_ts: commit_ts,
                            version_count: 1,
                        })
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_class_create(store, key, value, commit_ts, other);
}

/// Spec 07 Classification class 4 (Replace): Replace succeeds iff key's mod_ts matches expected_mod_ts, storing value and preserving all other keys.
pub proof fn theorem_class_replace(
    store: Store,
    key: RawKey,
    expected_mod_ts: Timestamp,
    value: Value,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_replace(key, expected_mod_ts, value), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                let cur_mod = match visible_record(store, key, commit_ts) {
                    Some(rec) => rec.mod_ts,
                    None => 0nat,
                };
                (succeeded <==> cur_mod == expected_mod_ts)
                    && (succeeded ==> (
                        after == apply_put_event(store, key, value, commit_ts)
                        && visible_value(after, key, commit_ts) == Some(value)
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_class_replace(store, key, expected_mod_ts, value, commit_ts, other);
}

/// Spec 07 Classification class 5 (Mutate): Mutate updates key atomically when field_compares hold and leaves store unchanged when false.
pub proof fn theorem_class_mutate(
    store: Store,
    key: RawKey,
    field_compares: Seq<Compare>,
    map_mutation: MapMutation,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
        !(eval_compares(field_compares, store, commit_ts) matches ComparesEval::Refused(_)),
        eval_compares(field_compares, store, commit_ts) == ComparesEval::AllTrue
            ==> apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).is_some(),
    ensures
        match eval_txn(schema_mutate(key, field_compares, map_mutation), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                (succeeded <==> eval_compares(field_compares, store, commit_ts)
                    == ComparesEval::AllTrue)
                    && (succeeded ==> (
                        after == apply_single_op(
                            Op::MutateMap { key, map_mutation },
                            store,
                            commit_ts,
                        ).0
                        && visible_value(after, key, commit_ts)
                            == apply_map_mutation(visible_value(store, key, commit_ts), map_mutation)
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_class_mutate(store, key, field_compares, map_mutation, commit_ts, other);
}

/// Spec 07 Classification class 6 (Delete): Delete succeeds iff key's mod_ts matches expected_mod_ts, removing key and preserving all other keys.
pub proof fn theorem_class_delete(
    store: Store,
    key: RawKey,
    expected_mod_ts: Timestamp,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_delete(key, expected_mod_ts), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                let cur_mod = match visible_record(store, key, commit_ts) {
                    Some(rec) => rec.mod_ts,
                    None => 0nat,
                };
                (succeeded <==> cur_mod == expected_mod_ts)
                    && (succeeded ==> (
                        after == apply_single_op(Op::DeleteKey { key }, store, commit_ts).0
                        && visible_record(after, key, commit_ts).is_none()
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    lemma_class_delete(store, key, expected_mod_ts, commit_ts, other);
}

/// Spec 07 Classification class 7 (Read-dependent write): read-dependent write refines atomic execution at commit_ts and commits whenever its read set is unchanged.
pub proof fn theorem_class_read_dependent_write<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
    ensures
        ({
            let (txn, out_s) = schema_read_dependent_write(op, store_s, snapshot);
            (match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    (TxnExecResult::Committed { store: after, succeeded: true, responses }, out_s)
                        == run_op_atomically(op, store_tau, commit_ts)
                        && eval_read_reqs(op.reads, store_tau, commit_ts)
                            == eval_read_reqs(op.reads, store_s, snapshot)
                        && after
                            == apply_ops(
                                (op.compute)(eval_read_reqs(op.reads, store_s, snapshot)).0,
                                store_tau,
                                commit_ts,
                            )
                            .0
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            })
                && ((snapshot >= store_tau.watermark
                    && reads_unchanged_since(store_tau, op.reads, snapshot, commit_ts)
                    && check_unique_branch_writes(txn.success).is_none()
                    && check_atomic_targets(txn.success, store_tau, commit_ts).is_none())
                    ==> eval_txn(txn, store_tau, commit_ts) matches TxnExecResult::Committed {
                        succeeded: true,
                        ..
                    })
        }),
{
    lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
}

/// Spec 07 Lowering as a functor: the identity lowering is the empty transaction, which commits with the store unchanged.
pub proof fn theorem_lowering_functor_identity(store: Store, commit_ts: Timestamp)
    ensures
        eval_txn(identity_txn(), store, commit_ts) == (TxnExecResult::Committed {
            store,
            succeeded: true,
            responses: Seq::empty(),
        }),
{
    lemma_functor_identity(store, commit_ts);
}

/// Spec 07 Lowering as a functor: coalescing interactive buffered point writes yields the same visible values on every key as sequential commits.
pub proof fn theorem_interactive_buffered_write_overlay_equivalence(
    store: Store,
    wf: Seq<BufferedWrite>,
    read_key_g: RawKey,
    compute_wg: spec_fn(Option<Value>) -> Seq<BufferedWrite>,
    t1: Timestamp,
    t2: Timestamp,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        store_wf(store),
        t1 > store_last_ts(store),
        t2 > t1,
        commit_ts > store_last_ts(store),
    ensures
        ({
            let buf_f = merge_writes(Seq::empty(), wf);
            let g_input_interactive = read_with_buffer(store, buf_f, read_key_g, commit_ts);
            let wg_interactive = compute_wg(g_input_interactive);
            let combined_buf = merge_writes(buf_f, wg_interactive);
            let interactive_store = apply_buffered_writes_to_store(combined_buf, store, commit_ts);

            let store_after_f = apply_buffered_writes_to_store(buf_f, store, t1);
            let g_input_seq = visible_value(store_after_f, read_key_g, t1);
            let buf_g_seq = merge_writes(Seq::empty(), compute_wg(g_input_seq));
            let sequential_store = apply_buffered_writes_to_store(buf_g_seq, store_after_f, t2);

            g_input_interactive == g_input_seq
                && visible_value(interactive_store, probe, commit_ts)
                    == visible_value(sequential_store, probe, t2)
        }),
{
    lemma_buffered_point_write_overlay_value_equivalence(
        store, wf, read_key_g, compute_wg, t1, t2, commit_ts, probe,
    );
}

// ============================================================================
// 6. Catalog Keyspaces, Derived Index Views and Invariant 6 (spec/07)
// ============================================================================

/// Spec 07 The Catalog: catalog entries, dataset descriptions, rows and secondary indexes occupy pairwise disjoint keyspaces.
pub proof fn theorem_dataset_keyspace_disjointness(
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
    lemma_dataset_key_disjointness(
        tenant, dataset_id, index_id, db, schema, name, pk1, pk2, suf1, suf2,
    );
}

/// Spec 07 Indexes are a derived view: extracting keyable columns from a row produces a canonical tuple of matching arity.
pub proof fn theorem_extracted_index_columns_canonical(row: Value, col_fields: Seq<Seq<u8>>)
    ensures
        match extract_index_cols(row, col_fields) {
            Some(t) => tuple_canonical(t) && t.len() == col_fields.len(),
            None => true,
        },
{
    lemma_extract_index_cols_canonical(row, col_fields);
}

/// Spec 07 Indexes are a derived view: storing a canonical primary key tuple as a unique-index entry value is injective.
pub proof fn theorem_unique_index_pk_value_injective(
    pk1: Seq<KeyValueSpec>,
    pk2: Seq<KeyValueSpec>,
)
    requires
        tuple_canonical(pk1),
        tuple_canonical(pk2),
        pk_to_value(pk1) == pk_to_value(pk2),
    ensures
        pk1 == pk2,
{
    lemma_pk_to_value_injective(pk1, pk2);
}

/// Spec 07 Indexes are a derived view: every committed insert, delete or update preserves the non-unique index view of the rows.
pub proof fn theorem_non_unique_index_view_preserved(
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
                    non_unique_index_matches_rows(
                        after, tenant, dataset_id, pk_arity, idx, commit_ts,
                    )
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            }
        }),
{
    lemma_non_unique_index_view_preserved(
        store_s, later, store_tau, tenant, dataset_id, pk_arity, idx, old_row, new_row, snapshot,
        commit_ts,
    );
}

/// Spec 07 Indexes are a derived view: a write claiming a non-NULL unique index key already held by another row fails its compare and writes nothing.
pub proof fn theorem_unique_index_refuses_duplicate(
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
    lemma_unique_index_refuses_duplicate(
        store_tau, tenant, dataset_id, pk_arity, idx, old_row, npk, nrow, other_pk, other_row,
        commit_ts,
    );
}

/// Spec 07 Indexes are a derived view: every committed insert, delete, same-PK update or PK-changing update preserves the unique index view.
pub proof fn theorem_unique_index_view_preserved(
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
                        unique_index_matches_rows(
                            after, tenant, dataset_id, pk_arity, idx, commit_ts,
                        )
                    }
                    TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                        after == store_tau
                    }
                    TxnExecResult::Refused { .. } => false,
                }
        }),
{
    lemma_unique_index_view_preserved(
        store_s, later, store_tau, tenant, dataset_id, pk_arity, idx, old_row, new_row, snapshot,
        commit_ts,
    );
}

/// Spec 07 Lowering Contract 6: the shared dataset-write path enforces schema, NOT NULL, CHECK, pinned catalog/description versions and unique indexes.
pub proof fn theorem_description_binds_dataset_write(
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
                    && match visible_record(
                        store_s,
                        row_key(desc.tenant, desc.dataset_id, opk),
                        snapshot,
                    ) {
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
    lemma_description_binds_dataset_write(
        store_s, later, store_tau, desc, pk_arity, cat_mod_ts, desc_mod_ts, idx, old_row, new_row,
        snapshot, commit_ts,
    );
}

/// Spec 07 Lowering Contract 6 and Classification: the raw key-value prefix guard protects all cluster, catalog, description, row and index keys.
pub proof fn theorem_raw_kv_guard_protects_catalog_and_datasets(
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
    lemma_raw_kv_guard_protects_catalog_and_datasets(
        txn, store, commit_ts, tenant, dataset_id, index_id, db, schema, name, pk, idx_suf,
        cluster_rest,
    );
}

// ============================================================================
// 7. Key-Value Dialect Refinements (spec/21-key-value.md)
// ============================================================================

/// Spec 21 Types: every validated DynamoDB partition and optional sort key forms a canonical 1- or 2-component tuple.
pub proof fn theorem_dynamodb_validated_key_canonical(item: DdbItem, table: DdbTable)
    ensures
        match extract_ddb_key_tuple(item, table) {
            Ok(kt) => tuple_canonical(kt) && (kt.len() == 1 || kt.len() == 2),
            Err(_) => true,
        },
{
    lemma_validated_ddb_key_canonical(item, table);
}

/// Spec 21 Operations (GetItem): lowered GetItem equals the DynamoDB GetItem reference semantics at snapshot.
pub proof fn theorem_dynamodb_get_item_refines(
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
    lemma_ddb_get_item_refines(store_s, table, key_attrs, decode_item, snapshot);
}

/// Spec 21 Operations (PutItem): blind unconditional PutItem without ReturnValues refines atomic PutItem at commit_ts.
pub proof fn theorem_dynamodb_put_item_blind_refines(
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
    lemma_ddb_put_item_blind_refines(
        store_s, later, store_tau, table, item, encode_item, decode_item, snapshot, commit_ts,
    );
}

/// Spec 21 Operations (PutItem): conditional PutItem with ReturnValues and ReturnValuesOnConditionCheckFailure refines atomic PutItem.
pub proof fn theorem_dynamodb_put_item_refines(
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
    lemma_ddb_put_item_refines(
        store_s, later, store_tau, table, item, cond, ret_vals, ret_on_fail, encode_item,
        decode_item, snapshot, commit_ts,
    );
}

/// Spec 21 Operations (UpdateItem): lowered UpdateItem with ConditionExpression and UpdateExpression refines atomic UpdateItem.
pub proof fn theorem_dynamodb_update_item_refines(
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
    lemma_ddb_update_item_refines(
        store_s, later, store_tau, table, key_attrs, clauses, cond, ret_vals, ret_on_fail,
        encode_item, decode_item, snapshot, commit_ts,
    );
}

/// Spec 21 Operations (DeleteItem): lowered DeleteItem with ConditionExpression and ReturnValues refines atomic DeleteItem.
pub proof fn theorem_dynamodb_delete_item_refines(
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
    lemma_ddb_delete_item_refines(
        store_s, later, store_tau, table, key_attrs, cond, ret_vals, ret_on_fail, decode_item,
        snapshot, commit_ts,
    );
}

/// Spec 21 Operations (TransactWriteItems): lowered TransactWriteItems refines atomic multi-action execution and cancellation reasons.
pub proof fn theorem_dynamodb_transact_write_items_refines(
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
            let res = lower_ddb_transact_write_items(
                store_s, actions, encode_item, decode_item, snapshot,
            );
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
    lemma_ddb_transact_write_items_refines(
        store_s, later, store_tau, actions, encode_item, decode_item, snapshot, commit_ts,
    );
}

// ============================================================================
// 8. Objects Dialect Refinements (spec/19-objects.md)
// ============================================================================

/// Spec 19 Types: an S3 bucket's object rows, object indexes, part rows, part ranges and upload rows are pairwise disjoint.
pub proof fn theorem_s3_three_dataset_keys_disjoint(
    b: S3Bucket,
    key: Seq<u8>,
    seq_num: i64,
    oid: Seq<u8>,
    part_num: i64,
    upload_id: Seq<u8>,
)
    requires
        s3_bucket_wf(b),
    ensures
        s3_object_row_key(b, key, seq_num) != s3_latest_key_index(b, key),
        s3_object_row_key(b, key, seq_num) != s3_completed_upload_index(b, key, upload_id),
        s3_latest_key_index(b, key) != s3_completed_upload_index(b, key, upload_id),
        s3_object_row_key(b, key, seq_num) != s3_part_row_key(b, oid, part_num),
        s3_object_row_key(b, key, seq_num) != s3_upload_row_key(b, key, upload_id),
        s3_latest_key_index(b, key) != s3_part_row_key(b, oid, part_num),
        s3_latest_key_index(b, key) != s3_upload_row_key(b, key, upload_id),
        s3_completed_upload_index(b, key, upload_id) != s3_part_row_key(b, oid, part_num),
        s3_completed_upload_index(b, key, upload_id) != s3_upload_row_key(b, key, upload_id),
        s3_part_row_key(b, oid, part_num) != s3_upload_row_key(b, key, upload_id),
        !key_in_range(s3_upload_row_key(b, key, upload_id), s3_parts_range(b, oid)),
{
    lemma_s3_three_dataset_keys_disjoint(b, key, seq_num, oid, part_num, upload_id);
}

/// Spec 19 Types and Plans: an S3 part key lies in s3_parts_range(b, oid2) iff oid1 equals oid2 and part number p is in 1..=10,000.
pub proof fn theorem_s3_parts_range_exact(
    b: S3Bucket,
    oid1: Seq<u8>,
    p: i64,
    oid2: Seq<u8>,
)
    ensures
        key_in_range(s3_part_row_key(b, oid1, p), s3_parts_range(b, oid2))
            <==> (oid1 == oid2 && 1 <= p && p <= 10_000),
{
    lemma_s3_part_in_parts_range_iff(b, oid1, p, oid2);
}

/// Spec 19 Operations and Conditional Requests (GetObject): lowered GetObject equals S3 GetObject reference semantics with 412, 304 and Range slicing.
pub proof fn theorem_s3_get_object_refines(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    conds: S3ReadConds,
    byte_range: Option<(nat, nat)>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
)
    ensures
        lower_s3_get_object(store_s, b, key, conds, byte_range, decode_meta, decode_part, snapshot)
            == s3_get_object_spec(
                store_s,
                b,
                key,
                conds,
                byte_range,
                decode_meta,
                decode_part,
                snapshot,
            ),
{
    lemma_s3_get_object_refines(
        store_s, b, key, conds, byte_range, decode_meta, decode_part, snapshot,
    );
}

/// Spec 19 Operations and Conditional Requests (PutObject): lowered PutObject refines atomic PutObject and classifies 409, 404 and NoSuchBucket races.
pub proof fn theorem_s3_put_object_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    cond: S3WriteCond,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    encode_part: spec_fn(S3PartRow) -> Value,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        !new_meta.is_delete_marker,
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_s3_put_object(
            store_s,
            b,
            new_meta,
            payload,
            cond,
            encode_meta,
            decode_meta,
            encode_part,
            snapshot,
        ) {
            S3LoweredPlan::PreCommitError(S3Error::ServiceUnavailableCompacted) => {
                snapshot < store_s.watermark
            }
            S3LoweredPlan::PreCommitError(e) => {
                s3_put_object_spec(
                    store_s,
                    b,
                    new_meta,
                    payload,
                    cond,
                    encode_meta,
                    decode_meta,
                    encode_part,
                    snapshot,
                ) == Err((store_s, e))
            }
            S3LoweredPlan::RunTxn {
                txn,
                is_if_match,
                is_conditional,
                expected_obj_mod,
                has_upload_check,
            } => {
                let res = eval_txn(txn, store_tau, commit_ts);
                let dk = description_key(b.tenant, b.objects_id);
                let obj_rk = s3_object_row_key(b, new_meta.key, 0);
                let cur_obj_mod: Timestamp = match visible_record(store_tau, obj_rk, commit_ts) {
                    Some(r) => r.mod_ts,
                    None => 0,
                };
                match interpret_s3_txn_outcome(
                    res,
                    is_if_match,
                    is_conditional,
                    expected_obj_mod,
                    has_upload_check,
                ) {
                    Ok(after) => {
                        s3_put_object_spec(
                            store_tau,
                            b,
                            new_meta,
                            payload,
                            cond,
                            encode_meta,
                            decode_meta,
                            encode_part,
                            commit_ts,
                        ) == Ok(after)
                    }
                    Err((after, opt_err)) => {
                        after == store_tau
                            && (is_conditional ==> (
                                (visible_record(store_tau, dk, commit_ts).is_none()
                                    ==> opt_err == Some(S3Error::NoSuchBucket))
                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                    && cur_obj_mod == expected_obj_mod
                                    ==> opt_err.is_none())
                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                    && cur_obj_mod != expected_obj_mod && !is_if_match
                                    ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                    && cur_obj_mod != expected_obj_mod && is_if_match
                                    ==> (
                                        (visible_record(
                                            store_tau,
                                            s3_latest_key_index(b, new_meta.key),
                                            commit_ts,
                                        ).is_some()
                                            ==> opt_err
                                                == Some(S3Error::ConditionalRequestConflict))
                                        && (visible_record(
                                            store_tau,
                                            s3_latest_key_index(b, new_meta.key),
                                            commit_ts,
                                        ).is_none() ==> opt_err == Some(S3Error::NoSuchKey))
                                    ))
                            ))
                    }
                }
            }
        },
{
    lemma_s3_put_object_refines(
        store_s, later, store_tau, b, new_meta, payload, cond, encode_meta, decode_meta,
        encode_part, snapshot, commit_ts,
    );
}

/// Spec 19 Operations and Conditional Requests (DeleteObject): lowered DeleteObject refines atomic DeleteObject across unconditional and If-Match deletes.
pub proof fn theorem_s3_delete_object_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    key: Seq<u8>,
    cond: S3DeleteCond,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_s3_delete_object(store_s, b, key, cond, decode_meta, snapshot) {
            S3LoweredPlan::PreCommitError(S3Error::ServiceUnavailableCompacted) => {
                snapshot < store_s.watermark
            }
            S3LoweredPlan::PreCommitError(e) => {
                s3_delete_object_spec(store_s, b, key, cond, decode_meta, snapshot)
                    == Err((store_s, e))
            }
            S3LoweredPlan::RunTxn {
                txn,
                is_if_match,
                is_conditional,
                expected_obj_mod,
                has_upload_check,
            } => {
                let res = eval_txn(txn, store_tau, commit_ts);
                let dk = description_key(b.tenant, b.objects_id);
                let obj_rk = s3_object_row_key(b, key, 0);
                let cur_obj_mod: Timestamp = match visible_record(store_tau, obj_rk, commit_ts) {
                    Some(r) => r.mod_ts,
                    None => 0,
                };
                match interpret_s3_txn_outcome(
                    res,
                    is_if_match,
                    is_conditional,
                    expected_obj_mod,
                    has_upload_check,
                ) {
                    Ok(after) => {
                        s3_delete_object_spec(store_tau, b, key, cond, decode_meta, commit_ts)
                            == Ok(after)
                    }
                    Err((after, opt_err)) => {
                        after == store_tau
                            && (is_conditional ==> (
                                (visible_record(store_tau, dk, commit_ts).is_none()
                                    ==> opt_err == Some(S3Error::NoSuchBucket))
                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                    && cur_obj_mod == expected_obj_mod
                                    ==> opt_err.is_none())
                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                    && cur_obj_mod != expected_obj_mod
                                    ==> (
                                        (visible_record(
                                            store_tau,
                                            s3_latest_key_index(b, key),
                                            commit_ts,
                                        ).is_some()
                                            ==> opt_err
                                                == Some(S3Error::ConditionalRequestConflict))
                                        && (visible_record(
                                            store_tau,
                                            s3_latest_key_index(b, key),
                                            commit_ts,
                                        ).is_none() ==> opt_err == Some(S3Error::NoSuchKey))
                                    ))
                            ))
                    }
                }
            }
        },
{
    lemma_s3_delete_object_refines(
        store_s, later, store_tau, b, key, cond, decode_meta, snapshot, commit_ts,
    );
}

/// Spec 19 Operations (CreateMultipartUpload): lowered CreateMultipartUpload prevents upload_id reuse and transitions the upload to InProgress.
pub proof fn theorem_s3_create_multipart_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    urow: S3UploadRow,
    encode_upload: spec_fn(S3UploadRow) -> Value,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        decode_upload(encode_upload(urow)) == Some(urow),
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_s3_create_multipart(store_s, b, urow, encode_upload, snapshot) {
            Err(S3Error::ServiceUnavailableCompacted) => snapshot < store_s.watermark,
            Err(S3Error::NoSuchBucket) => read_s3_bucket_version(store_s, b, snapshot).is_none(),
            Err(_) => false,
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded, .. } => {
                    (succeeded <==> (
                        read_s3_bucket_version(store_tau, b, commit_ts)
                            == read_s3_bucket_version(store_s, b, snapshot)
                            && visible_record(
                                store_tau,
                                s3_upload_row_key(b, urow.key, urow.upload_id),
                                commit_ts,
                            ).is_none()
                            && visible_record(
                                store_tau,
                                s3_completed_upload_index(b, urow.key, urow.upload_id),
                                commit_ts,
                            ).is_none()
                            && scan_range(store_tau, s3_parts_range(b, urow.upload_id), commit_ts)
                                .len() == 0
                    ))
                        && (succeeded ==> (
                            read_s3_bucket_version(store_tau, b, commit_ts).is_some()
                                && observe_multipart_lifecycle(
                                    after,
                                    b,
                                    urow.key,
                                    urow.upload_id,
                                    decode_upload,
                                    decode_meta,
                                    commit_ts,
                                ) == S3MultipartLifecycle::InProgress(urow)
                        ))
                        && (!succeeded ==> after == store_tau)
                }
                TxnExecResult::Refused { .. } => false,
            },
        },
{
    lemma_s3_create_multipart_refines(
        store_s, later, store_tau, b, urow, encode_upload, decode_upload, decode_meta, snapshot,
        commit_ts,
    );
}

/// Spec 19 Operations (UploadPart): lowered UploadPart commits only while the upload row stays open and writes the target part without altering other parts.
pub proof fn theorem_s3_upload_part_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_number: i64,
    part: S3PartRow,
    other_part_num: i64,
    encode_part: spec_fn(S3PartRow) -> Value,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_s3_upload_part(
            store_s,
            b,
            key,
            upload_id,
            part_number,
            part,
            encode_part,
            snapshot,
        ) {
            Err(S3Error::ServiceUnavailableCompacted) => snapshot < store_s.watermark,
            Err(S3Error::InvalidArgument) => part_number < 1 || part_number > S3_MAX_PART_NUMBER,
            Err(S3Error::NoSuchBucket) => read_s3_bucket_version(store_s, b, snapshot).is_none(),
            Err(S3Error::NoSuchUpload) => {
                visible_record(store_s, s3_upload_row_key(b, key, upload_id), snapshot).is_none()
            }
            Err(_) => false,
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    1 <= part_number && part_number <= S3_MAX_PART_NUMBER
                        && visible_record(
                            store_tau,
                            s3_upload_row_key(b, key, upload_id),
                            commit_ts,
                        ).is_some()
                        && visible_record(after, s3_upload_row_key(b, key, upload_id), commit_ts)
                            == visible_record(
                                store_tau,
                                s3_upload_row_key(b, key, upload_id),
                                commit_ts,
                            )
                        && visible_value(
                            after,
                            s3_part_row_key(b, upload_id, part_number),
                            commit_ts,
                        ) == Some(encode_part(part))
                        && (other_part_num != part_number ==> visible_record(
                            after,
                            s3_part_row_key(b, upload_id, other_part_num),
                            commit_ts,
                        ) == visible_record(
                            store_tau,
                            s3_part_row_key(b, upload_id, other_part_num),
                            commit_ts,
                        ))
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            },
        },
{
    lemma_s3_upload_part_refines(
        store_s, later, store_tau, b, key, upload_id, part_number, part, other_part_num,
        encode_part, snapshot, commit_ts,
    );
}

/// Spec 19 Operations (AbortMultipartUpload): lowered AbortMultipartUpload deletes the upload row and range-deletes all staged parts including racing uploads.
pub proof fn theorem_s3_abort_multipart_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_num: i64,
    other_oid: Seq<u8>,
    other_part_num: i64,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        1 <= part_num && part_num <= S3_MAX_PART_NUMBER,
        other_oid != upload_id,
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        match lower_s3_abort_multipart(store_s, b, key, upload_id, snapshot) {
            Err(S3Error::ServiceUnavailableCompacted) => snapshot < store_s.watermark,
            Err(S3Error::NoSuchBucket) => read_s3_bucket_version(store_s, b, snapshot).is_none(),
            Err(S3Error::NoSuchUpload) => {
                visible_record(store_s, s3_upload_row_key(b, key, upload_id), snapshot).is_none()
            }
            Err(_) => false,
            Ok(txn) => match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    visible_record(after, s3_upload_row_key(b, key, upload_id), commit_ts).is_none()
                        && visible_record(
                            after,
                            s3_part_row_key(b, upload_id, part_num),
                            commit_ts,
                        )
                        .is_none()
                        && visible_record(
                            after,
                            s3_part_row_key(b, other_oid, other_part_num),
                            commit_ts,
                        ) == visible_record(
                            store_tau,
                            s3_part_row_key(b, other_oid, other_part_num),
                            commit_ts,
                        )
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            },
        },
{
    lemma_s3_abort_multipart_refines_and_wipes_racing_parts(
        store_s, later, store_tau, b, key, upload_id, part_num, other_oid, other_part_num,
        snapshot, commit_ts,
    );
}

/// Spec 19 Operations and Error Codes (CompleteMultipartUpload): manifest validation enforces non-empty ascending parts, ETag match and 5 MiB non-final sizes.
pub proof fn theorem_s3_complete_manifest_validation(
    b: S3Bucket,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    i: int,
    j: int,
)
    ensures
        manifest.len() == 0 ==> validate_complete_parts_manifest(
            b,
            upload_id,
            manifest,
            staged_scan,
            decode_part,
        ) == Err::<(Seq<i64>, Seq<nat>, nat), S3Error>(S3Error::InvalidRequest),
        (0 <= i < j < manifest.len() && manifest[i].part_number >= manifest[j].part_number)
            ==> validate_complete_parts_manifest(
                b,
                upload_id,
                manifest,
                staged_scan,
                decode_part,
            ) == Err::<(Seq<i64>, Seq<nat>, nat), S3Error>(S3Error::InvalidPartOrder),
        (0 <= i < manifest.len()
            && (manifest[i].part_number < 1 || manifest[i].part_number > S3_MAX_PART_NUMBER)
            && (forall|a: int, b_idx: int|
                0 <= a < b_idx < manifest.len()
                    ==> (#[trigger] manifest[a]).part_number
                        < (#[trigger] manifest[b_idx]).part_number))
            ==> validate_complete_parts_manifest(
                b,
                upload_id,
                manifest,
                staged_scan,
                decode_part,
            ) == Err::<(Seq<i64>, Seq<nat>, nat), S3Error>(S3Error::InvalidArgument),
        match validate_complete_parts_manifest(b, upload_id, manifest, staged_scan, decode_part) {
            Ok((nums, sizes, _total)) => {
                manifest.len() >= 1
                    && nums.len() == manifest.len()
                    && sizes.len() == manifest.len()
                    && (forall|k: int| 0 <= k < manifest.len() ==> {
                        let p = (#[trigger] manifest[k]).part_number;
                        1 <= p && p <= S3_MAX_PART_NUMBER && nums[k] == p
                            && match scan_entries_lookup(
                                staged_scan,
                                s3_part_row_key(b, upload_id, p),
                            ) {
                                Some(rec) => match decode_part(rec.value) {
                                    Some(part) => {
                                        part.etag == manifest[k].etag
                                            && sizes[k] == part.data.len()
                                    }
                                    None => false,
                                },
                                None => false,
                            }
                    })
                    && (forall|k: int| 0 <= k < manifest.len() - 1
                        ==> (#[trigger] sizes[k]) >= S3_MIN_MULTIPART_PART_BYTES)
            }
            Err(_) => true,
        },
{
    lemma_validate_complete_manifest_rules(
        b, upload_id, manifest, staged_scan, decode_part, i, j,
    );
}

/// Spec 19 Operations and Conditional Requests (CompleteMultipartUpload): lowered CompleteMultipartUpload refines atomic completion and classifies race errors.
pub proof fn theorem_s3_complete_multipart_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    final_etag: Seq<u8>,
    last_modified_us: i64,
    cond: S3WriteCond,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        forall|m: S3ObjectMeta|
            s3_meta_in_i64_bounds(m) ==> #[trigger] decode_meta(encode_meta(m)) == Some(m),
        match validate_complete_parts_manifest(
            b,
            upload_id,
            manifest,
            scan_range(store_s, s3_parts_range(b, upload_id), snapshot),
            decode_part,
        ) {
            Ok((_, part_sizes, total_size)) => {
                total_size <= i64::MAX as nat
                    && forall|k: int|
                        0 <= k < part_sizes.len() ==> (#[trigger] part_sizes[k]) <= i64::MAX as nat
            }
            Err(_) => true,
        },
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        commit_ts > store_last_ts(store_tau),
    ensures
        ({
            let res = lower_s3_complete_multipart(
                store_s,
                b,
                key,
                upload_id,
                manifest,
                final_etag,
                last_modified_us,
                cond,
                encode_meta,
                decode_meta,
                decode_part,
                snapshot,
            );
            if snapshot < store_s.watermark {
                res == Err::<(Txn, S3ObjectMeta), S3Error>(S3Error::ServiceUnavailableCompacted)
            } else {
                match res {
                    Err(e) => {
                        s3_complete_multipart_spec(
                            store_s,
                            b,
                            key,
                            upload_id,
                            manifest,
                            final_etag,
                            last_modified_us,
                            cond,
                            encode_meta,
                            decode_meta,
                            decode_part,
                            snapshot,
                        ) == Err((store_s, e))
                    }
                    Ok((txn, meta)) => {
                        let is_if_match = cond matches S3WriteCond::IfMatchEtag(_);
                        let is_cond = !(cond matches S3WriteCond::Unconditional);
                        let dk = description_key(b.tenant, b.objects_id);
                        let uk = s3_upload_row_key(b, key, upload_id);
                        let obj_rk = s3_object_row_key(b, key, 0);
                        let old_mod: Timestamp = match visible_record(store_s, obj_rk, snapshot) {
                            Some(r) => r.mod_ts,
                            None => 0,
                        };
                        let cur_obj_mod: Timestamp = match visible_record(
                            store_tau, obj_rk, commit_ts,
                        ) {
                            Some(r) => r.mod_ts,
                            None => 0,
                        };
                        let exec_res = eval_txn(txn, store_tau, commit_ts);
                        match exec_res {
                            TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                                s3_complete_multipart_spec(
                                    store_tau,
                                    b,
                                    key,
                                    upload_id,
                                    manifest,
                                    final_etag,
                                    last_modified_us,
                                    cond,
                                    encode_meta,
                                    decode_meta,
                                    decode_part,
                                    commit_ts,
                                ) == Ok((after, meta))
                                    && observe_multipart_lifecycle(
                                        after,
                                        b,
                                        key,
                                        upload_id,
                                        decode_upload,
                                        decode_meta,
                                        commit_ts,
                                    ) == S3MultipartLifecycle::Completed(meta)
                            }
                            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                                after == store_tau
                                    && match interpret_s3_txn_outcome(
                                        exec_res,
                                        is_if_match,
                                        is_cond,
                                        old_mod,
                                        true,
                                    ) {
                                        Err((out_store, opt_err)) => out_store == store_tau
                                            && (is_cond ==> (
                                                (visible_record(store_tau, dk, commit_ts).is_none()
                                                    ==> opt_err == Some(S3Error::NoSuchBucket))
                                                && (visible_record(
                                                    store_tau, dk, commit_ts,
                                                ).is_some()
                                                    && visible_record(
                                                        store_tau, uk, commit_ts,
                                                    ).is_none()
                                                    ==> opt_err == Some(S3Error::NoSuchUpload))
                                                && (visible_record(
                                                    store_tau, dk, commit_ts,
                                                ).is_some()
                                                    && visible_record(
                                                        store_tau, uk, commit_ts,
                                                    ).is_some()
                                                    && cur_obj_mod == old_mod
                                                    ==> opt_err.is_none())
                                                && (visible_record(
                                                    store_tau, dk, commit_ts,
                                                ).is_some()
                                                    && visible_record(
                                                        store_tau, uk, commit_ts,
                                                    ).is_some()
                                                    && cur_obj_mod != old_mod && !is_if_match
                                                    ==> opt_err
                                                        == Some(
                                                            S3Error::ConditionalRequestConflict,
                                                        ))
                                                && (visible_record(
                                                    store_tau, dk, commit_ts,
                                                ).is_some()
                                                    && visible_record(
                                                        store_tau, uk, commit_ts,
                                                    ).is_some()
                                                    && cur_obj_mod != old_mod && is_if_match
                                                    ==> (
                                                        (visible_record(
                                                            store_tau,
                                                            s3_latest_key_index(b, key),
                                                            commit_ts,
                                                        ).is_some()
                                                            ==> opt_err
                                                                == Some(
                                                                    S3Error::ConditionalRequestConflict,
                                                                ))
                                                        && (visible_record(
                                                            store_tau,
                                                            s3_latest_key_index(b, key),
                                                            commit_ts,
                                                        ).is_none()
                                                            ==> opt_err == Some(S3Error::NoSuchKey))
                                                    ))
                                            )),
                                        Ok(_) => false,
                                    }
                            }
                            TxnExecResult::Refused { store: after, .. } => after == store_tau,
                        }
                    }
                }
            }
        }),
{
    lemma_s3_complete_multipart_refines(
        store_s, later, store_tau, b, key, upload_id, manifest, final_etag, last_modified_us, cond,
        encode_meta, decode_meta, decode_upload, decode_part, snapshot, commit_ts,
    );
}

/// Spec 19 Operations (Multipart mutual exclusion): concurrent AbortMultipartUpload and CompleteMultipartUpload are mutually exclusive in both commit orders.
pub proof fn theorem_s3_abort_and_complete_mutually_exclusive(
    store_before_first: Store,
    abort_txn: Txn,
    complete_txn: Txn,
    meta: S3ObjectMeta,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    final_etag: Seq<u8>,
    last_modified_us: i64,
    cond: S3WriteCond,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    store_s: Store,
    snapshot: Timestamp,
    t_first: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        store_wf(store_s),
        store_wf(store_before_first),
        snapshot < t_first,
        t_first < commit_ts,
        t_first > store_last_ts(store_before_first),
        lower_s3_abort_multipart(store_s, b, key, upload_id, snapshot) == Ok(abort_txn),
        lower_s3_complete_multipart(
            store_s,
            b,
            key,
            upload_id,
            manifest,
            final_etag,
            last_modified_us,
            cond,
            encode_meta,
            decode_meta,
            decode_part,
            snapshot,
        ) == Ok((complete_txn, meta)),
    ensures
        match eval_txn(abort_txn, store_before_first, t_first) {
            TxnExecResult::Committed { store: store_after_abort, succeeded: true, .. } => {
                match eval_txn(complete_txn, store_after_abort, commit_ts) {
                    TxnExecResult::Committed { store: final_store, succeeded, .. } => {
                        !succeeded && final_store == store_after_abort
                    }
                    TxnExecResult::Refused { store: final_store, .. } => {
                        final_store == store_after_abort
                    }
                }
            }
            _ => true,
        },
        match eval_txn(complete_txn, store_before_first, t_first) {
            TxnExecResult::Committed { store: store_after_complete, succeeded: true, .. } => {
                match eval_txn(abort_txn, store_after_complete, commit_ts) {
                    TxnExecResult::Committed { store: final_store, succeeded, .. } => {
                        !succeeded && final_store == store_after_complete
                    }
                    TxnExecResult::Refused { store: final_store, .. } => {
                        final_store == store_after_complete
                    }
                }
            }
            _ => true,
        },
{
    lemma_s3_abort_and_complete_mutually_exclusive(
        store_before_first, abort_txn, complete_txn, meta, b, key, upload_id, manifest, final_etag,
        last_modified_us, cond, encode_meta, decode_meta, decode_part, store_s, snapshot, t_first,
        commit_ts,
    );
}

/// Spec 19 Operations and Plans (GetPart): lowered GetPart equals S3 GetPart reference semantics across in-progress, completed and absent uploads.
pub proof fn theorem_s3_get_part_refines(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_number: i64,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
)
    ensures
        lower_s3_get_part(
            store_s,
            b,
            key,
            upload_id,
            part_number,
            decode_upload,
            decode_meta,
            decode_part,
            snapshot,
        ) == s3_get_part_spec(
            store_s,
            b,
            key,
            upload_id,
            part_number,
            decode_upload,
            decode_meta,
            decode_part,
            snapshot,
        ),
{
    lemma_s3_get_part_refines(
        store_s, b, key, upload_id, part_number, decode_upload, decode_meta, decode_part, snapshot,
    );
}

// ============================================================================
// 9. Documents Dialect Refinements (spec/18-documents.md)
// ============================================================================

/// Spec 18 Types: every well-formed BSON scalar _id row key lies within the collection's half-open row span.
pub proof fn theorem_mongodb_doc_key_in_collection_range(col: MongoCollection, id: BsonScalarKey)
    requires
        bson_scalar_key_wf(id),
    ensures
        key_in_range(mongo_doc_row_key(col, id), mongo_collection_row_range(col)),
{
    lemma_mongo_doc_key_in_collection_range(col, id);
}

/// Spec 18 Plans rule 1: a point read on _id returns the exact result of a full collection scan with Eq on _id.
pub proof fn theorem_mongodb_find_by_id_matches_collection_scan(
    store_s: Store,
    col: MongoCollection,
    target_id: BsonScalarKey,
    decode_doc: spec_fn(Value) -> Option<FlatDoc>,
    snapshot: Timestamp,
)
    requires
        bson_scalar_key_wf(target_id),
        forall|rk: RawKey|
            key_in_range(rk, mongo_collection_row_range(col)) ==> match #[trigger] visible_value(
                store_s,
                rk,
                snapshot,
            ) {
                Some(v) => match decode_doc(v) {
                    Some(doc) => match flat_doc_lookup(doc, mongo_id_field()) {
                        Some(doc_id) => {
                            bson_scalar_key_wf(doc_id) && rk == mongo_doc_row_key(col, doc_id)
                        }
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
    lemma_mongo_find_by_id_matches_collection_scan(store_s, col, target_id, decode_doc, snapshot);
}

/// Spec 18 Operations (insert): lowered insertOne rejects pre-existing _id with DuplicateKey and refines atomic insertOne at commit_ts.
pub proof fn theorem_mongodb_insert_one_refines(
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
                mongo_insert_one_spec(store_s, col, doc, encode_doc, snapshot) == Err((store_s, e))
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
    lemma_mongo_insert_one_refines(
        store_s, later, store_tau, col, doc, encode_doc, snapshot, commit_ts,
    );
}

/// Spec 18 Operations (update): lowered updateOne and updateMany with $match, $set and $unset refine atomic update at commit_ts.
pub proof fn theorem_mongodb_update_refines(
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
    lemma_mongo_update_refines(
        store_s, later, store_tau, col, pred, updates, limit_one, encode_doc, decode_doc, snapshot,
        commit_ts,
    );
}

/// Spec 18 Operations (delete): lowered deleteOne and deleteMany with $match refine atomic delete at commit_ts.
pub proof fn theorem_mongodb_delete_refines(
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
    lemma_mongo_delete_refines(
        store_s, later, store_tau, col, pred, limit_one, decode_doc, snapshot, commit_ts,
    );
}

/// Spec 18 Operations (replace): lowered replaceOne preserves omitted _id, rejects _id changes with ImmutableField and refines atomic replaceOne.
pub proof fn theorem_mongodb_replace_one_refines(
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
    lemma_mongo_replace_one_refines(
        store_s, later, store_tau, col, pred, replacement, encode_doc, decode_doc, snapshot,
        commit_ts,
    );
}

} // verus!
