//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Formal semantics and lowering refinement proofs for Amazon S3 core object
//! operations (`PutObject`, `GetObject`, `DeleteObject`, conditional requests
//! and multipart upload state machine) from specification 19.

use crate::completeness::{
    eval_read_reqs, lemma_class_create, lemma_class_delete, lemma_class_point_read,
    lemma_class_range_read, lemma_class_read_dependent_write, lemma_class_replace,
    lemma_empty_branch_valid, lemma_guarded_txn_refines, lemma_pinned_mod_version_preserves_record,
    lemma_point_diagnostic_reads_branch, point_diagnostic_read_ops, schema_create, schema_delete,
    schema_read_dependent_write, schema_replace, unchanged_compares_for_reads, ReadReq, ReadVal,
    StoreOp,
};
use crate::embeddings::{
    embed_s3_object_version_key, embed_s3_part_key, embed_s3_upload_key,
    lemma_s3_embeddings_injective_and_ordered,
};
use crate::indexes::{description_key, index_key, row_key};
use crate::keys::{
    encode_tuple_spec, lemma_encode_tuple_injective, lemma_encode_tuple_strictly_monotone,
    lemma_tuple_lt_1, lemma_tuple_lt_concat, lemma_tuple_lt_prepend, lemma_tuple_valid_concat,
    tuple_canonical, tuple_valid, KeyValueSpec,
};
use crate::txn::{
    apply_ops, apply_single_op, check_atomic_targets, check_unique_branch_writes,
    combine_compares_eval, eval_compares, eval_single_compare, eval_txn, half_open_range,
    key_in_range, lemma_apply_ops_concat, lemma_apply_ops_single,
    lemma_check_atomic_targets_non_atomic, lemma_disjoint_point_and_range_ops_valid,
    lemma_eval_compares_all_true_iff, lemma_eval_compares_concat, lemma_eval_compares_four,
    lemma_eval_compares_prepend_one, lemma_eval_compares_single, lemma_eval_compares_three,
    lemma_eval_compares_two, lemma_eval_txn_compares_congruent,
    lemma_metadata_compare_never_refuses, lemma_ops_disjoint_from_key_preserve_record,
    lemma_range_create_zero_iff_empty, lemma_range_reads_preserve_store,
    lemma_second_compare_false_leaves_store_unchanged, lemma_visible_record_wf, op_point_write_key,
    point_range, read_key_at_snapshot, scan_entries_lookup, scan_range, store_last_ts, store_wf,
    visible_record, visible_value, Compare, CompareTarget, ComparesEval, KeyRange, LiveRecord, Op,
    OpResponse, RawKey, Store, StoreEvent, Timestamp, Txn, TxnExecResult,
};
use crate::value::{
    bytes_lt, lemma_bytes_lt_asymmetric, lemma_bytes_lt_irreflexive, lemma_bytes_lt_transitive,
    lemma_bytes_lt_trichotomy, CompareOp, Value,
};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. S3 Bucket Layout, Encoded Keys and Disjointness
// ============================================================================

/// Minimum non-final multipart part size required by S3 (`5 MiB = 5,242,880` bytes, `spec/19` line 263).
pub spec const S3_MIN_MULTIPART_PART_BYTES: nat = 5_242_880nat;

/// Maximum multipart part number allowed by S3 (`1..=10,000`, `spec/19` line 58).
pub spec const S3_MAX_PART_NUMBER: i64 = 10_000i64;

/// Three-dataset S3 bucket descriptor (`objects.<bucket>`, `objects_parts.<bucket>`, `objects_uploads.<bucket>`).
pub struct S3Bucket {
    pub tenant: i64,
    pub database: Seq<u8>,
    pub bucket_name: Seq<u8>,
    pub objects_id: i64,
    pub parts_id: i64,
    pub uploads_id: i64,
}

/// Well-formedness of an S3 bucket descriptor (its three companion datasets have distinct ids).
pub open spec fn s3_bucket_wf(b: S3Bucket) -> bool {
    b.objects_id != b.parts_id && b.objects_id != b.uploads_id && b.parts_id != b.uploads_id
}

/// Object metadata stored at `(key, seq)` in `objects.<bucket>`.
pub struct S3ObjectMeta {
    pub key: Seq<u8>,
    pub object_id: Seq<u8>,
    pub upload_id: Option<Seq<u8>>,
    pub etag: Seq<u8>,
    pub size: nat,
    pub last_modified_us: i64,
    pub is_delete_marker: bool,
    pub part_numbers: Seq<i64>,
    pub part_sizes: Seq<nat>,
}

/// Whether an `S3ObjectMeta`'s byte sizes fit in signed 64-bit core `Value::Int` (`spec/19`).
pub open spec fn s3_meta_in_i64_bounds(m: S3ObjectMeta) -> bool {
    m.size <= i64::MAX as nat
        && forall|i: int| 0 <= i < m.part_sizes.len() ==> (#[trigger] m.part_sizes[i]) <= i64::MAX as nat
}

/// Part metadata and payload stored at `(object_id, part_number)` in `objects_parts.<bucket>`.
pub struct S3PartRow {
    pub etag: Seq<u8>,
    pub data: Seq<u8>,
}

/// Open multipart upload metadata stored at `(key, upload_id)` in `objects_uploads.<bucket>`.
pub struct S3UploadRow {
    pub key: Seq<u8>,
    pub upload_id: Seq<u8>,
    pub initiated_us: i64,
}

/// Precondition header on S3 object writes (`PutObject`, `CompleteMultipartUpload`).
pub enum S3WriteCond {
    Unconditional,
    IfNoneMatchStar,
    IfNoneMatchEtag(Seq<u8>),
    IfMatchEtag(Seq<u8>),
}

/// Precondition header on S3 object deletes (`DeleteObject`).
pub enum S3DeleteCond {
    Unconditional,
    IfMatchStar,
    IfMatchEtag(Seq<u8>),
}

/// Precondition headers on S3 reads (`GetObject`, `HeadObject`) with S3 precedence rules (`spec/19` lines 228-235).
pub struct S3ReadConds {
    pub if_match: Option<Seq<u8>>,
    pub if_unmodified_since_sec: Option<i64>,
    pub if_none_match: Option<Seq<u8>>,
    pub if_modified_since_sec: Option<i64>,
}

/// Status returned by `GetPart` (`IN_PROGRESS` or `COMPLETED`, `spec/19` line 309).
pub enum S3MultipartStatus {
    InProgress,
    Completed,
}

/// Typed S3 error and status outcomes (`spec/19` Error Codes table).
pub enum S3Error {
    NoSuchBucket,
    NoSuchKey,
    NoSuchUpload,
    NoSuchPart,
    InvalidArgument,
    InvalidRequest,
    InvalidRange,
    InvalidPart,
    InvalidPartOrder,
    EntityTooSmall,
    PreconditionFailed,
    NotModified304,
    ConditionalRequestConflict,
    NotImplemented,
    ServiceUnavailableCompacted,
}

/// Encoded row key `(tenant, 2, objects_id, 0, key, seq)` in `objects.<bucket>`.
pub open spec fn s3_object_row_key(b: S3Bucket, key: Seq<u8>, seq_num: i64) -> RawKey {
    row_key(b.tenant, b.objects_id, embed_s3_object_version_key(key, seq_num))
}

/// Encoded index-1 key `(tenant, 2, objects_id, 1, latest_key)` tracking live current objects.
pub open spec fn s3_latest_key_index(b: S3Bucket, key: Seq<u8>) -> RawKey {
    index_key(b.tenant, b.objects_id, 1, seq![KeyValueSpec::Str(key)])
}

/// Encoded index-3 key `(tenant, 2, objects_id, 3, key, upload_id)` tracking completed multipart uploads.
pub open spec fn s3_completed_upload_index(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
) -> RawKey {
    index_key(
        b.tenant,
        b.objects_id,
        3,
        seq![KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)],
    )
}

/// Encoded part row key `(tenant, 2, parts_id, 0, object_id, part_number)` in `objects_parts.<bucket>`.
pub open spec fn s3_part_row_key(b: S3Bucket, object_id: Seq<u8>, part_number: i64) -> RawKey {
    row_key(b.tenant, b.parts_id, embed_s3_part_key(object_id, part_number))
}

/// Half-open byte range `[(object_id, 1), (object_id, 10001))` covering all valid parts `1..=10000` of `object_id`.
#[verifier::opaque]
pub open spec fn s3_parts_range(b: S3Bucket, object_id: Seq<u8>) -> KeyRange {
    half_open_range(s3_part_row_key(b, object_id, 1), s3_part_row_key(b, object_id, 10_001))
}

/// Encoded open-upload row key `(tenant, 2, uploads_id, 0, key, upload_id)` in `objects_uploads.<bucket>`.
pub open spec fn s3_upload_row_key(b: S3Bucket, key: Seq<u8>, upload_id: Seq<u8>) -> RawKey {
    row_key(b.tenant, b.uploads_id, embed_s3_upload_key(key, upload_id))
}

/// `s3_part_row_key` is injective and preserves `(object_id, part_number)` order via `lemma_s3_embeddings_injective_and_ordered` and `lemma_tuple_lt_prepend`.
proof fn lemma_s3_part_row_key_order(
    b: S3Bucket,
    oid1: Seq<u8>,
    p1: i64,
    oid2: Seq<u8>,
    p2: i64,
)
    ensures
        (s3_part_row_key(b, oid1, p1) == s3_part_row_key(b, oid2, p2))
            <==> (oid1 == oid2 && p1 == p2),
        bytes_lt(s3_part_row_key(b, oid1, p1), s3_part_row_key(b, oid2, p2))
            <==> (bytes_lt(oid1, oid2) || (oid1 == oid2 && p1 < p2)),
{
    reveal(crate::indexes::row_key);
    let pref = seq![
        KeyValueSpec::Int(b.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(b.parts_id),
        KeyValueSpec::Int(0),
    ];
    let k1 = embed_s3_part_key(oid1, p1);
    let k2 = embed_s3_part_key(oid2, p2);
    let t1 = crate::indexes::row_tuple(b.tenant, b.parts_id, k1);
    let t2 = crate::indexes::row_tuple(b.tenant, b.parts_id, k2);
    assert(t1 =~= pref + k1 && t2 =~= pref + k2);
    assert(tuple_canonical(pref) && tuple_canonical(k1) && tuple_canonical(k2));
    lemma_tuple_valid_concat(pref, k1);
    lemma_tuple_valid_concat(pref, k2);
    lemma_s3_embeddings_injective_and_ordered(
        Seq::empty(),
        Seq::empty(),
        0,
        0,
        oid1,
        oid2,
        p1,
        p2,
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
    );
    lemma_encode_tuple_strictly_monotone(k1, k2);
    lemma_encode_tuple_strictly_monotone(t1, t2);
    lemma_tuple_lt_prepend(pref, k1, k2);
    lemma_encode_tuple_injective(t1, t2);
    assert(t1.subrange(4, t1.len() as int) =~= k1);
    assert(t2.subrange(4, t2.len() as int) =~= k2);
}

/// Any tuple in dataset `other_ds != b.parts_id` encodes strictly outside `s3_parts_range(b, oid)`.
proof fn lemma_other_dataset_tuple_outside_parts_range(
    b: S3Bucket,
    other_ds: i64,
    rest: Seq<KeyValueSpec>,
    oid: Seq<u8>,
)
    requires
        other_ds != b.parts_id,
        tuple_valid(rest),
    ensures
        !key_in_range(
            encode_tuple_spec(
                seq![
                    KeyValueSpec::Int(b.tenant),
                    KeyValueSpec::Int(2),
                    KeyValueSpec::Int(other_ds),
                ] + rest,
            ),
            s3_parts_range(b, oid),
        ),
{
    reveal(crate::indexes::row_key);
    reveal(s3_parts_range);
    let p2 = seq![KeyValueSpec::Int(b.tenant), KeyValueSpec::Int(2)];
    let p_other = seq![
        KeyValueSpec::Int(b.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(other_ds),
    ];
    let t_other = p_other + rest;
    let lo_suf = seq![KeyValueSpec::Int(0)] + embed_s3_part_key(oid, 1);
    let hi_suf = seq![KeyValueSpec::Int(0)] + embed_s3_part_key(oid, 10_001);
    let t_lo = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 1));
    let t_hi = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 10_001));
    assert(t_other =~= p2 + (seq![KeyValueSpec::Int(other_ds)] + rest));
    assert(t_lo =~= p2 + (seq![KeyValueSpec::Int(b.parts_id)] + lo_suf));
    assert(t_hi =~= p2 + (seq![KeyValueSpec::Int(b.parts_id)] + hi_suf));
    assert(tuple_valid(p_other));
    lemma_tuple_valid_concat(p_other, rest);
    assert(tuple_valid(t_lo) && tuple_valid(t_hi));
    if other_ds < b.parts_id {
        lemma_tuple_lt_1(KeyValueSpec::Int(other_ds), KeyValueSpec::Int(b.parts_id));
        lemma_tuple_lt_concat(
            seq![KeyValueSpec::Int(other_ds)],
            rest,
            seq![KeyValueSpec::Int(b.parts_id)],
            lo_suf,
        );
        lemma_tuple_lt_prepend(
            p2,
            seq![KeyValueSpec::Int(other_ds)] + rest,
            seq![KeyValueSpec::Int(b.parts_id)] + lo_suf,
        );
        lemma_encode_tuple_strictly_monotone(t_other, t_lo);
        lemma_bytes_lt_asymmetric(encode_tuple_spec(t_other), encode_tuple_spec(t_lo));
        lemma_bytes_lt_irreflexive(encode_tuple_spec(t_lo));
    } else {
        lemma_tuple_lt_1(KeyValueSpec::Int(b.parts_id), KeyValueSpec::Int(other_ds));
        lemma_tuple_lt_concat(
            seq![KeyValueSpec::Int(b.parts_id)],
            hi_suf,
            seq![KeyValueSpec::Int(other_ds)],
            rest,
        );
        lemma_tuple_lt_prepend(
            p2,
            seq![KeyValueSpec::Int(b.parts_id)] + hi_suf,
            seq![KeyValueSpec::Int(other_ds)] + rest,
        );
        lemma_encode_tuple_strictly_monotone(t_hi, t_other);
        lemma_bytes_lt_asymmetric(encode_tuple_spec(t_hi), encode_tuple_spec(t_other));
    }
}

/// Part-range exactness lemma: `s3_part_row_key(b, oid1, p)` lies in `s3_parts_range(b, oid2)` if and only if `oid1 == oid2` and `1 <= p <= 10,000`.
pub proof fn lemma_s3_part_in_parts_range_iff(
    b: S3Bucket,
    oid1: Seq<u8>,
    p: i64,
    oid2: Seq<u8>,
)
    ensures
        key_in_range(s3_part_row_key(b, oid1, p), s3_parts_range(b, oid2))
            <==> (oid1 == oid2 && 1 <= p && p <= 10_000),
{
    reveal(s3_parts_range);
    lemma_s3_part_row_key_order(b, oid2, 1, oid1, p);
    lemma_s3_part_row_key_order(b, oid1, p, oid2, 10_001);
    lemma_bytes_lt_irreflexive(oid1);
    if bytes_lt(oid2, oid1) && bytes_lt(oid1, oid2) {
        lemma_bytes_lt_asymmetric(oid2, oid1);
    }
}

/// Cross-dataset key disjointness: object rows, object indexes, part rows (and part ranges) and upload rows never collide on a well-formed bucket.
pub proof fn lemma_s3_three_dataset_keys_disjoint(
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
    reveal(crate::indexes::row_key);
    reveal(crate::indexes::index_key);
    reveal(s3_parts_range);
    let t_obj = crate::indexes::row_tuple(b.tenant, b.objects_id, embed_s3_object_version_key(key, seq_num));
    let t_idx1 = crate::indexes::index_tuple(b.tenant, b.objects_id, 1, seq![KeyValueSpec::Str(key)]);
    let t_idx3 = crate::indexes::index_tuple(b.tenant, b.objects_id, 3, seq![KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)]);
    let t_part = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, part_num));
    let t_upl = crate::indexes::row_tuple(b.tenant, b.uploads_id, embed_s3_upload_key(key, upload_id));
    let t_lo = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 1));
    let t_hi = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 10_001));

    assert(tuple_valid(t_obj) && tuple_valid(t_idx1) && tuple_valid(t_idx3) && tuple_valid(t_part) && tuple_valid(t_upl));
    assert(tuple_valid(t_lo) && tuple_valid(t_hi));

    if encode_tuple_spec(t_obj) == encode_tuple_spec(t_idx1) {
        lemma_encode_tuple_injective(t_obj, t_idx1);
        assert(t_obj[3] == KeyValueSpec::Int(0) && t_idx1[3] == KeyValueSpec::Int(1));
    }
    if encode_tuple_spec(t_obj) == encode_tuple_spec(t_idx3) {
        lemma_encode_tuple_injective(t_obj, t_idx3);
        assert(t_obj[3] == KeyValueSpec::Int(0) && t_idx3[3] == KeyValueSpec::Int(3));
    }
    if encode_tuple_spec(t_idx1) == encode_tuple_spec(t_idx3) {
        lemma_encode_tuple_injective(t_idx1, t_idx3);
        assert(t_idx1[3] == KeyValueSpec::Int(1) && t_idx3[3] == KeyValueSpec::Int(3));
    }
    if encode_tuple_spec(t_obj) == encode_tuple_spec(t_part) {
        lemma_encode_tuple_injective(t_obj, t_part);
        assert(t_obj[2] == KeyValueSpec::Int(b.objects_id) && t_part[2] == KeyValueSpec::Int(b.parts_id));
    }
    if encode_tuple_spec(t_obj) == encode_tuple_spec(t_upl) {
        lemma_encode_tuple_injective(t_obj, t_upl);
        assert(t_obj[2] == KeyValueSpec::Int(b.objects_id) && t_upl[2] == KeyValueSpec::Int(b.uploads_id));
    }
    if encode_tuple_spec(t_idx1) == encode_tuple_spec(t_part) {
        lemma_encode_tuple_injective(t_idx1, t_part);
        assert(t_idx1[2] == KeyValueSpec::Int(b.objects_id) && t_part[2] == KeyValueSpec::Int(b.parts_id));
    }
    if encode_tuple_spec(t_idx1) == encode_tuple_spec(t_upl) {
        lemma_encode_tuple_injective(t_idx1, t_upl);
        assert(t_idx1[2] == KeyValueSpec::Int(b.objects_id) && t_upl[2] == KeyValueSpec::Int(b.uploads_id));
    }
    if encode_tuple_spec(t_idx3) == encode_tuple_spec(t_part) {
        lemma_encode_tuple_injective(t_idx3, t_part);
        assert(t_idx3[2] == KeyValueSpec::Int(b.objects_id) && t_part[2] == KeyValueSpec::Int(b.parts_id));
    }
    if encode_tuple_spec(t_idx3) == encode_tuple_spec(t_upl) {
        lemma_encode_tuple_injective(t_idx3, t_upl);
        assert(t_idx3[2] == KeyValueSpec::Int(b.objects_id) && t_upl[2] == KeyValueSpec::Int(b.uploads_id));
    }
    if encode_tuple_spec(t_part) == encode_tuple_spec(t_upl) {
        lemma_encode_tuple_injective(t_part, t_upl);
        assert(t_part[2] == KeyValueSpec::Int(b.parts_id) && t_upl[2] == KeyValueSpec::Int(b.uploads_id));
    }

    let upl_rest = seq![KeyValueSpec::Int(0)] + embed_s3_upload_key(key, upload_id);
    assert(tuple_valid(upl_rest));
    assert(t_upl =~= seq![KeyValueSpec::Int(b.tenant), KeyValueSpec::Int(2), KeyValueSpec::Int(b.uploads_id)] + upl_rest);
    lemma_other_dataset_tuple_outside_parts_range(b, b.uploads_id, upl_rest, oid);
}

// ============================================================================
// 2. Conditional Request Evaluation (`GetObject`, `PutObject`, `DeleteObject`)
// ============================================================================

/// Distinct object ids have disjoint `objects_parts` ranges.
proof fn lemma_s3_parts_ranges_disjoint(
    b: S3Bucket,
    oid1: Seq<u8>,
    oid2: Seq<u8>,
    rk: RawKey,
)
    requires
        oid1 != oid2,
        key_in_range(rk, s3_parts_range(b, oid1)),
    ensures
        !key_in_range(rk, s3_parts_range(b, oid2)),
{
    reveal(s3_parts_range);
    lemma_bytes_lt_trichotomy(oid1, oid2);
    let hi1 = s3_part_row_key(b, oid1, 10_001);
    let lo1 = s3_part_row_key(b, oid1, 1);
    let hi2 = s3_part_row_key(b, oid2, 10_001);
    let lo2 = s3_part_row_key(b, oid2, 1);
    if bytes_lt(oid1, oid2) {
        lemma_s3_part_row_key_order(b, oid1, 10_001, oid2, 1);
        lemma_bytes_lt_transitive(rk, hi1, lo2);
        if rk == lo2 {
            lemma_bytes_lt_irreflexive(lo2);
        } else if bytes_lt(lo2, rk) {
            lemma_bytes_lt_asymmetric(rk, lo2);
        }
    } else {
        lemma_s3_part_row_key_order(b, oid2, 10_001, oid1, 1);
        if rk == lo1 {
            lemma_bytes_lt_asymmetric(hi2, rk);
        } else {
            lemma_bytes_lt_transitive(hi2, lo1, rk);
            lemma_bytes_lt_asymmetric(hi2, rk);
        }
    }
}

/// Distinct upload ids have distinct index-3 completed upload keys.
proof fn lemma_s3_completed_upload_index_distinct(
    b: S3Bucket,
    key: Seq<u8>,
    u1: Seq<u8>,
    u2: Seq<u8>,
)
    requires
        u1 != u2,
    ensures
        s3_completed_upload_index(b, key, u1) != s3_completed_upload_index(b, key, u2),
{
    reveal(crate::indexes::index_key);
    let t1 = crate::indexes::index_tuple(b.tenant, b.objects_id, 3, seq![KeyValueSpec::Str(key), KeyValueSpec::Str(u1)]);
    let t2 = crate::indexes::index_tuple(b.tenant, b.objects_id, 3, seq![KeyValueSpec::Str(key), KeyValueSpec::Str(u2)]);
    assert(tuple_valid(t1) && tuple_valid(t2));
    if encode_tuple_spec(t1) == encode_tuple_spec(t2) {
        lemma_encode_tuple_injective(t1, t2);
        assert(t1[5] == t2[5]);
    }
}

/// Any completed-upload index-3 key (in `objects_id`) is distinct from any upload row key (in `uploads_id`).
proof fn lemma_s3_completed_upload_index_ne_upload_row(
    b: S3Bucket,
    key: Seq<u8>,
    u1: Seq<u8>,
    u2: Seq<u8>,
)
    requires
        s3_bucket_wf(b),
    ensures
        s3_completed_upload_index(b, key, u1) != s3_upload_row_key(b, key, u2),
{
    reveal(crate::indexes::index_key);
    reveal(crate::indexes::row_key);
    let t1 = crate::indexes::index_tuple(b.tenant, b.objects_id, 3, seq![KeyValueSpec::Str(key), KeyValueSpec::Str(u1)]);
    let t2 = crate::indexes::row_tuple(b.tenant, b.uploads_id, embed_s3_upload_key(key, u2));
    assert(tuple_valid(t1) && tuple_valid(t2));
    if encode_tuple_spec(t1) == encode_tuple_spec(t2) {
        lemma_encode_tuple_injective(t1, t2);
        assert(t1[2] == KeyValueSpec::Int(b.objects_id) && t2[2] == KeyValueSpec::Int(b.uploads_id));
    }
}

/// Whether `header_etag` matches `actual_etag` under RFC 9110 / S3 wildcard `*` semantics.
pub open spec fn etag_matches_header(actual_etag: Seq<u8>, header_etag: Seq<u8>) -> bool {
    header_etag == seq![b'*'] || actual_etag == header_etag
}

/// Evaluate `GetObject` / `HeadObject` conditional headers with S3 precedence and wildcard `*` support (`spec/19` lines 228-235).
pub open spec fn eval_s3_read_conds(meta: S3ObjectMeta, conds: S3ReadConds) -> Result<(), S3Error> {
    let lm_sec = meta.last_modified_us / 1_000_000;
    // `If-Match` takes precedence over `If-Unmodified-Since`.
    let step1: Result<(), S3Error> = match conds.if_match {
        Some(expected_etag) => {
            if etag_matches_header(meta.etag, expected_etag) {
                Ok(())
            } else {
                Err(S3Error::PreconditionFailed)
            }
        }
        None => match conds.if_unmodified_since_sec {
            Some(unmod_sec) => {
                if lm_sec <= unmod_sec {
                    Ok(())
                } else {
                    Err(S3Error::PreconditionFailed)
                }
            }
            None => Ok(()),
        },
    };
    match step1 {
        Err(e) => Err(e),
        Ok(()) => {
            // `If-None-Match` takes precedence over `If-Modified-Since`.
            match conds.if_none_match {
                Some(none_etag) => {
                    if !etag_matches_header(meta.etag, none_etag) {
                        Ok(())
                    } else {
                        Err(S3Error::NotModified304)
                    }
                }
                None => match conds.if_modified_since_sec {
                    Some(mod_sec) => {
                        if lm_sec > mod_sec {
                            Ok(())
                        } else {
                            Err(S3Error::NotModified304)
                        }
                    }
                    None => Ok(()),
                },
            }
        }
    }
}

/// Evaluate `S3WriteCond` against the current live object metadata (`None` if absent or delete marker).
pub open spec fn eval_s3_write_cond(
    cond: S3WriteCond,
    current_live: Option<S3ObjectMeta>,
) -> Result<(), S3Error> {
    match cond {
        S3WriteCond::Unconditional => Ok(()),
        S3WriteCond::IfNoneMatchEtag(_) => Err(S3Error::NotImplemented),
        S3WriteCond::IfNoneMatchStar => match current_live {
            None => Ok(()),
            Some(_) => Err(S3Error::PreconditionFailed),
        },
        S3WriteCond::IfMatchEtag(expected) => match current_live {
            None => Err(S3Error::NoSuchKey),
            Some(meta) => {
                if meta.etag == expected {
                    Ok(())
                } else {
                    Err(S3Error::PreconditionFailed)
                }
            }
        },
    }
}

/// Evaluate `S3DeleteCond` against the current object row (`None` if absent, `Some(meta)` possibly a delete marker).
pub open spec fn eval_s3_delete_cond(
    cond: S3DeleteCond,
    current_row: Option<S3ObjectMeta>,
) -> Result<(), S3Error> {
    match cond {
        S3DeleteCond::Unconditional => Ok(()),
        S3DeleteCond::IfMatchStar => match current_row {
            None => Err(S3Error::NoSuchKey),
            Some(meta) => {
                if meta.is_delete_marker {
                    Err(S3Error::PreconditionFailed)
                } else {
                    Ok(())
                }
            }
        },
        S3DeleteCond::IfMatchEtag(expected) => match current_row {
            None => Err(S3Error::NoSuchKey),
            Some(meta) => {
                if meta.is_delete_marker {
                    Err(S3Error::NoSuchKey)
                } else if meta.etag != expected {
                    Err(S3Error::PreconditionFailed)
                } else {
                    Ok(())
                }
            }
        },
    }
}

// ============================================================================
// 3. Core Object Operations (`GetObject`, `PutObject`, `DeleteObject`)
// ============================================================================

/// Read bucket description version (`objects.<bucket>` description key) at `ts`.
pub open spec fn read_s3_bucket_version(
    store: Store,
    b: S3Bucket,
    ts: Timestamp,
) -> Option<Timestamp> {
    match visible_record(store, description_key(b.tenant, b.objects_id), ts) {
        Some(r) => Some(r.mod_ts),
        None => None,
    }
}

/// Abstract `GetObject` semantics on an unversioned (`seq = 0`) single-part or empty object at `ts`.
pub open spec fn s3_get_object_spec(
    store: Store,
    b: S3Bucket,
    key: Seq<u8>,
    conds: S3ReadConds,
    byte_range: Option<(nat, nat)>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    ts: Timestamp,
) -> Result<(S3ObjectMeta, Seq<u8>), S3Error> {
    if ts < store.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else if read_s3_bucket_version(store, b, ts).is_none() {
        Err(S3Error::NoSuchBucket)
    } else {
        match visible_value(store, s3_object_row_key(b, key, 0), ts) {
            None => Err(S3Error::NoSuchKey),
            Some(raw_meta) => match decode_meta(raw_meta) {
                None => Err(S3Error::InvalidRequest),
                Some(meta) => {
                    if meta.is_delete_marker {
                        Err(S3Error::NoSuchKey)
                    } else {
                        match eval_s3_read_conds(meta, conds) {
                            Err(e) => Err(e),
                            Ok(()) => {
                                let body: Option<Seq<u8>> = if meta.size == 0 {
                                    Some(Seq::empty())
                                } else {
                                    let first_part: i64 = if meta.part_numbers.len() > 0 {
                                        meta.part_numbers[0]
                                    } else {
                                        1
                                    };
                                    match visible_value(
                                        store,
                                        s3_part_row_key(b, meta.object_id, first_part),
                                        ts,
                                    ) {
                                        Some(pv) => match decode_part(pv) {
                                            Some(part) => Some(part.data),
                                            None => None,
                                        },
                                        None => None,
                                    }
                                };
                                match body {
                                    None => Err(S3Error::NoSuchPart),
                                    Some(bytes) => match byte_range {
                                        None => Ok((meta, bytes)),
                                        Some((start, end_incl)) => {
                                            if start > end_incl || start >= bytes.len() {
                                                Err(S3Error::InvalidRange)
                                            } else {
                                                let clamped_end: int = if end_incl + 1 <= bytes.len() {
                                                    (end_incl + 1) as int
                                                } else {
                                                    bytes.len() as int
                                                };
                                                Ok((
                                                    meta,
                                                    bytes.subrange(start as int, clamped_end),
                                                ))
                                            }
                                        }
                                    },
                                }
                            }
                        }
                    }
                }
            },
        }
    }
}

/// Lowered `GetObject` plan executing snapshot reads at `snapshot`.
pub open spec fn lower_s3_get_object(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    conds: S3ReadConds,
    byte_range: Option<(nat, nat)>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
) -> Result<(S3ObjectMeta, Seq<u8>), S3Error> {
    match read_key_at_snapshot(store_s, description_key(b.tenant, b.objects_id), snapshot) {
        Err(_) => Err(S3Error::ServiceUnavailableCompacted),
        Ok(None) => Err(S3Error::NoSuchBucket),
        Ok(Some(_)) => match read_key_at_snapshot(store_s, s3_object_row_key(b, key, 0), snapshot) {
            Err(_) => Err(S3Error::ServiceUnavailableCompacted),
            Ok(None) => Err(S3Error::NoSuchKey),
            Ok(Some(rec)) => match decode_meta(rec.value) {
                None => Err(S3Error::InvalidRequest),
                Some(meta) => {
                    if meta.is_delete_marker {
                        Err(S3Error::NoSuchKey)
                    } else {
                        match eval_s3_read_conds(meta, conds) {
                            Err(e) => Err(e),
                            Ok(()) => {
                                let body: Option<Seq<u8>> = if meta.size == 0 {
                                    Some(Seq::empty())
                                } else {
                                    let first_part: i64 = if meta.part_numbers.len() > 0 {
                                        meta.part_numbers[0]
                                    } else {
                                        1
                                    };
                                    match read_key_at_snapshot(
                                        store_s,
                                        s3_part_row_key(b, meta.object_id, first_part),
                                        snapshot,
                                    ) {
                                        Ok(Some(prec)) => match decode_part(prec.value) {
                                            Some(part) => Some(part.data),
                                            None => None,
                                        },
                                        _ => None,
                                    }
                                };
                                match body {
                                    None => Err(S3Error::NoSuchPart),
                                    Some(bytes) => match byte_range {
                                        None => Ok((meta, bytes)),
                                        Some((start, end_incl)) => {
                                            if start > end_incl || start >= bytes.len() {
                                                Err(S3Error::InvalidRange)
                                            } else {
                                                let clamped_end: int = if end_incl + 1 <= bytes.len() {
                                                    (end_incl + 1) as int
                                                } else {
                                                    bytes.len() as int
                                                };
                                                Ok((
                                                    meta,
                                                    bytes.subrange(start as int, clamped_end),
                                                ))
                                            }
                                        }
                                    },
                                }
                            }
                        }
                    }
                }
            },
        },
    }
}

/// Refinement theorem for `GetObject` (including conditional headers `412`/`304` and byte-range slicing `206`/`416`).
pub proof fn lemma_s3_get_object_refines(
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
    let dk = description_key(b.tenant, b.objects_id);
    let obj_rk = s3_object_row_key(b, key, 0);
    lemma_s3_embeddings_injective_and_ordered(
        key,
        key,
        0,
        0,
        Seq::empty(),
        Seq::empty(),
        1,
        1,
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
    );
    lemma_class_point_read(store_s, dk, snapshot);
    lemma_class_point_read(store_s, obj_rk, snapshot);
    if let Ok(Some(rec)) = read_key_at_snapshot(store_s, obj_rk, snapshot) {
        if let Some(meta) = decode_meta(rec.value) {
            let first_part: i64 = if meta.part_numbers.len() > 0 { meta.part_numbers[0] } else { 1 };
            lemma_class_point_read(store_s, s3_part_row_key(b, meta.object_id, first_part), snapshot);
        }
    }
}

/// Build the opaque success-branch write list for `PutObject`, cleaning up any overwritten object's parts and completed-upload index 3 (`spec/19` line 156).
#[verifier::opaque]
pub open spec fn s3_put_write_ops(
    b: S3Bucket,
    cur_live: Option<S3ObjectMeta>,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    encode_part: spec_fn(S3PartRow) -> Value,
) -> Seq<Op> {
    let obj_rk = s3_object_row_key(b, new_meta.key, 0);
    let idx_k = s3_latest_key_index(b, new_meta.key);
    let base = seq![
        Op::Put { key: obj_rk, value: encode_meta(new_meta) },
        Op::Put { key: idx_k, value: Value::Str(new_meta.key) },
    ];
    let with_old_cleanup = match cur_live {
        None => base,
        Some(old_meta) => {
            let c1 = match old_meta.upload_id {
                Some(old_uid) => base.push(Op::DeleteKey {
                    key: s3_completed_upload_index(b, new_meta.key, old_uid),
                }),
                None => base,
            };
            if new_meta.size == 0 || old_meta.object_id != new_meta.object_id {
                c1.push(Op::DeleteRange { range: s3_parts_range(b, old_meta.object_id) })
            } else {
                c1
            }
        }
    };
    if new_meta.size > 0 {
        let part = S3PartRow { etag: new_meta.etag, data: payload };
        with_old_cleanup.push(Op::Put {
            key: s3_part_row_key(b, new_meta.object_id, 1),
            value: encode_part(part),
        })
    } else {
        with_old_cleanup
    }
}

/// Branch-validity helper for `s3_put_write_ops`.
proof fn lemma_s3_put_write_ops_valid(
    b: S3Bucket,
    cur_live: Option<S3ObjectMeta>,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    encode_part: spec_fn(S3PartRow) -> Value,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
    ensures
        check_unique_branch_writes(
            s3_put_write_ops(b, cur_live, new_meta, payload, encode_meta, encode_part),
        )
        .is_none(),
        check_atomic_targets(
            s3_put_write_ops(b, cur_live, new_meta, payload, encode_meta, encode_part),
            store_tau,
            commit_ts,
        )
        .is_none(),
{
    reveal(s3_put_write_ops);
    let ops = s3_put_write_ops(b, cur_live, new_meta, payload, encode_meta, encode_part);
    let (old_oid, old_uid) = match cur_live {
        Some(om) => (om.object_id, match om.upload_id { Some(u) => u, None => Seq::empty() }),
        None => (Seq::empty(), Seq::empty()),
    };
    lemma_s3_three_dataset_keys_disjoint(b, new_meta.key, 0, new_meta.object_id, 1, old_uid);
    lemma_objects_keys_outside_parts_range(b, new_meta.key, old_uid, old_oid);
    if new_meta.size > 0 && old_oid != new_meta.object_id {
        lemma_s3_part_in_parts_range_iff(b, new_meta.object_id, 1, old_oid);
    }
    lemma_disjoint_point_and_range_ops_valid(ops, store_tau, commit_ts);
}

/// Abstract atomic `PutObject` on an unversioned (`disabled`) bucket at `commit_ts`.
pub open spec fn s3_put_object_spec(
    store: Store,
    b: S3Bucket,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    cond: S3WriteCond,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    encode_part: spec_fn(S3PartRow) -> Value,
    commit_ts: Timestamp,
) -> Result<Store, (Store, S3Error)> {
    if read_s3_bucket_version(store, b, commit_ts).is_none() {
        Err((store, S3Error::NoSuchBucket))
    } else {
        let obj_rk = s3_object_row_key(b, new_meta.key, 0);
        let cur_live = match visible_value(store, obj_rk, commit_ts) {
            None => None,
            Some(v) => match decode_meta(v) {
                Some(m) => if m.is_delete_marker { None } else { Some(m) },
                None => None,
            },
        };
        match eval_s3_write_cond(cond, cur_live) {
            Err(e) => Err((store, e)),
            Ok(()) => {
                let write_ops =
                    s3_put_write_ops(b, cur_live, new_meta, payload, encode_meta, encode_part);
                Ok(apply_ops(write_ops, store, commit_ts).0)
            }
        }
    }
}

/// Lowered plan for S3 writes and deletes: either fails pre-commit at `snapshot` or runs `txn` (whose failure branch classifies `NoSuchBucket`, `NoSuchUpload`, retryable conflict `None`, `409` and `404`).
pub enum S3LoweredPlan {
    PreCommitError(S3Error),
    RunTxn {
        txn: Txn,
        is_if_match: bool,
        is_conditional: bool,
        expected_obj_mod: Timestamp,
        has_upload_check: bool,
    },
}

/// Map a committed `TxnExecResult` of `S3LoweredPlan::RunTxn` to an S3 API outcome (`Ok(store)` or `Err((store, Option<S3Error>))`), distinguishing concurrent `DeleteBucket`, `PutBucketVersioning`, `AbortMultipartUpload` and object-key races.
pub open spec fn interpret_s3_txn_outcome(
    res: TxnExecResult,
    is_if_match: bool,
    is_conditional: bool,
    expected_obj_mod: Timestamp,
    has_upload_check: bool,
) -> Result<Store, (Store, Option<S3Error>)> {
    match res {
        TxnExecResult::Committed { store: after, succeeded: true, .. } => Ok(after),
        TxnExecResult::Committed { store: after, succeeded: false, responses } => {
            if !is_conditional {
                // Unconditional write lost a race: coordinator retries at a fresh snapshot (`None` = retryable conflict).
                Err((after, None))
            } else {
                // Conditional failure branch reads `[description_key, obj_rk, idx_k]` (and `uk` when `has_upload_check`).
                let bucket_live = match if responses.len() > 0 { Some(responses[0]) } else { None } {
                    Some(OpResponse::Range { entries, .. }) => entries.len() > 0,
                    _ => false,
                };
                if !bucket_live {
                    Err((after, Some(S3Error::NoSuchBucket)))
                } else {
                    let upload_missing = has_upload_check && match if responses.len() > 3 {
                        Some(responses[3])
                    } else {
                        None
                    } {
                        Some(OpResponse::Range { entries, .. }) => entries.len() == 0,
                        _ => false,
                    };
                    if upload_missing {
                        Err((after, Some(S3Error::NoSuchUpload)))
                    } else {
                        let cur_obj_mod: Timestamp = match if responses.len() > 1 {
                            Some(responses[1])
                        } else {
                            None
                        } {
                            Some(OpResponse::Range { entries, .. }) => {
                                if entries.len() > 0 { entries[0].1.mod_ts } else { 0 }
                            }
                            _ => 0,
                        };
                        if cur_obj_mod == expected_obj_mod {
                            // Object row did not change (e.g. concurrent PutBucketVersioning or staged part change): retry.
                            Err((after, None))
                        } else if !is_if_match {
                            // `If-None-Match: *` lost a race on `obj_rk`: `409 ConditionalRequestConflict` (`spec/19` line 196).
                            Err((after, Some(S3Error::ConditionalRequestConflict)))
                        } else {
                            // `If-Match` lost a race on `obj_rk`: live `idx_k` -> `409`, absent `idx_k` -> `404 NoSuchKey`.
                            match if responses.len() > 2 { Some(responses[2]) } else { None } {
                                Some(OpResponse::Range { entries, .. }) => {
                                    if entries.len() > 0 {
                                        Err((after, Some(S3Error::ConditionalRequestConflict)))
                                    } else {
                                        Err((after, Some(S3Error::NoSuchKey)))
                                    }
                                }
                                _ => Err((after, Some(S3Error::ConditionalRequestConflict))),
                            }
                        }
                    }
                }
            }
        }
        TxnExecResult::Refused { store: after, .. } => {
            Err((after, Some(S3Error::ServiceUnavailableCompacted)))
        }
    }
}

/// Lower `PutObject` on an unversioned bucket (`spec/19` lines 155-156 and 188-206).
pub open spec fn lower_s3_put_object(
    store_s: Store,
    b: S3Bucket,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    cond: S3WriteCond,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    encode_part: spec_fn(S3PartRow) -> Value,
    snapshot: Timestamp,
) -> S3LoweredPlan {
    if snapshot < store_s.watermark {
        S3LoweredPlan::PreCommitError(S3Error::ServiceUnavailableCompacted)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => S3LoweredPlan::PreCommitError(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let obj_rk = s3_object_row_key(b, new_meta.key, 0);
                let old_rec = visible_record(store_s, obj_rk, snapshot);
                let old_mod: Timestamp = match old_rec {
                    Some(r) => r.mod_ts,
                    None => 0,
                };
                let cur_live = match old_rec {
                    None => None,
                    Some(r) => match decode_meta(r.value) {
                        Some(m) => if m.is_delete_marker { None } else { Some(m) },
                        None => None,
                    },
                };
                match eval_s3_write_cond(cond, cur_live) {
                    Err(e) => S3LoweredPlan::PreCommitError(e),
                    Ok(()) => {
                        let idx_k = s3_latest_key_index(b, new_meta.key);
                        let dk = description_key(b.tenant, b.objects_id);
                        let write_ops = s3_put_write_ops(
                            b,
                            cur_live,
                            new_meta,
                            payload,
                            encode_meta,
                            encode_part,
                        );
                        let b_cmp = Compare::Point {
                            key: dk,
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: b_mod,
                            },
                        };
                        let row_cmp = Compare::Point {
                            key: obj_rk,
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: old_mod,
                            },
                        };
                        let is_if_match = cond matches S3WriteCond::IfMatchEtag(_);
                        let is_cond = !(cond matches S3WriteCond::Unconditional);
                        let fail_ops = if is_cond {
                            seq![
                                Op::RangeRead { range: point_range(dk), limit: Some(1) },
                                Op::RangeRead { range: point_range(obj_rk), limit: Some(1) },
                                Op::RangeRead { range: point_range(idx_k), limit: Some(1) },
                            ]
                        } else {
                            Seq::empty()
                        };
                        S3LoweredPlan::RunTxn {
                            txn: Txn {
                                compares: seq![b_cmp, row_cmp],
                                success: write_ops,
                                failure: fail_ops,
                            },
                            is_if_match,
                            is_conditional: is_cond,
                            expected_obj_mod: old_mod,
                            has_upload_check: false,
                        }
                    }
                }
            }
        }
    }
}

/// StoreOp wrapper for pre-computed point/range writes whose snapshot reads were narrowed to `ModVersion` guards.
spec fn s3_const_write_store_op(ops: Seq<Op>) -> StoreOp<()> {
    StoreOp { reads: Seq::empty(), compute: |_vals: Seq<ReadVal>| (ops, ()) }
}

/// Shared S3 diagnostic failure-branch helper for `PutObject`, `DeleteObject` (`opt_uk == None`) and `CompleteMultipartUpload` (`opt_uk == Some(uk)`), routing through `lemma_point_diagnostic_reads_branch`.
proof fn lemma_s3_diagnostic_failure_outcome(
    dk: RawKey,
    obj_rk: RawKey,
    idx_k: RawKey,
    opt_uk: Option<RawKey>,
    expected_obj_mod: Timestamp,
    is_if_match: bool,
    is_cond: bool,
    txn: Txn,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        txn.failure == if is_cond {
            match opt_uk {
                None => seq![
                    Op::RangeRead { range: point_range(dk), limit: Some(1) },
                    Op::RangeRead { range: point_range(obj_rk), limit: Some(1) },
                    Op::RangeRead { range: point_range(idx_k), limit: Some(1) },
                ],
                Some(uk) => seq![
                    Op::RangeRead { range: point_range(dk), limit: Some(1) },
                    Op::RangeRead { range: point_range(obj_rk), limit: Some(1) },
                    Op::RangeRead { range: point_range(idx_k), limit: Some(1) },
                    Op::RangeRead { range: point_range(uk), limit: Some(1) },
                ],
            }
        } else {
            Seq::empty()
        },
    ensures
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store_tau, commit_ts).is_none(),
        apply_ops(txn.failure, store_tau, commit_ts).0 == store_tau,
        ({
            let res = eval_txn(txn, store_tau, commit_ts);
            let cur_obj_mod: Timestamp = match visible_record(store_tau, obj_rk, commit_ts) {
                Some(r) => r.mod_ts,
                None => 0,
            };
            !(res matches TxnExecResult::Committed { succeeded: true, .. }) ==> match interpret_s3_txn_outcome(
                res,
                is_if_match,
                is_cond,
                expected_obj_mod,
                opt_uk.is_some(),
            ) {
                Err((after, opt_err)) => {
                    let up_ok = match opt_uk {
                        Some(uk) => visible_record(store_tau, uk, commit_ts).is_some(),
                        None => true,
                    };
                    after == store_tau
                        && ((res matches TxnExecResult::Committed { succeeded: false, .. } && is_cond) ==> (
                            (visible_record(store_tau, dk, commit_ts).is_none()
                                ==> opt_err == Some(S3Error::NoSuchBucket))
                            && (match opt_uk {
                                Some(uk) => visible_record(store_tau, dk, commit_ts).is_some()
                                    && visible_record(store_tau, uk, commit_ts).is_none()
                                    ==> opt_err == Some(S3Error::NoSuchUpload),
                                None => true,
                            })
                            && (visible_record(store_tau, dk, commit_ts).is_some()
                                && up_ok
                                && cur_obj_mod == expected_obj_mod
                                ==> opt_err.is_none())
                            && (visible_record(store_tau, dk, commit_ts).is_some()
                                && up_ok
                                && cur_obj_mod != expected_obj_mod && !is_if_match
                                ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                            && (visible_record(store_tau, dk, commit_ts).is_some()
                                && up_ok
                                && cur_obj_mod != expected_obj_mod && is_if_match
                                ==> (
                                    (visible_record(store_tau, idx_k, commit_ts).is_some()
                                        ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                    && (visible_record(store_tau, idx_k, commit_ts).is_none()
                                        ==> opt_err == Some(S3Error::NoSuchKey))
                                ))
                        ))
                }
                Ok(_) => false,
            }
        }),
{
    if is_cond {
        let diag_keys = match opt_uk {
            None => seq![dk, obj_rk, idx_k],
            Some(uk) => seq![dk, obj_rk, idx_k, uk],
        };
        assert(txn.failure =~= point_diagnostic_read_ops(diag_keys));
        lemma_point_diagnostic_reads_branch(diag_keys, store_tau, commit_ts);
        let (_, resps) = apply_ops(txn.failure, store_tau, commit_ts);
        assert(diag_keys[0] == dk && diag_keys[1] == obj_rk && diag_keys[2] == idx_k);
        let _ = (resps[0], resps[1], resps[2]);
        if let Some(uk) = opt_uk {
            assert(diag_keys[3] == uk);
            let _ = resps[3];
        }
    } else {
        lemma_empty_branch_valid(store_tau, commit_ts);
    }
}

/// Refinement theorem for `PutObject` across `Unconditional`, `If-None-Match: *`, `If-None-Match: <ETag>` (`501`), and `If-Match: <ETag>` (including failure-branch `NoSuchBucket`, retry `None`, `409` and `404` classification).
pub proof fn lemma_s3_put_object_refines(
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
                                        (visible_record(store_tau, s3_latest_key_index(b, new_meta.key), commit_ts).is_some()
                                            ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                        && (visible_record(store_tau, s3_latest_key_index(b, new_meta.key), commit_ts).is_none()
                                            ==> opt_err == Some(S3Error::NoSuchKey))
                                    ))
                            ))
                    }
                }
            }
        },
{
    lemma_s3_embeddings_injective_and_ordered(
        new_meta.key,
        new_meta.key,
        0,
        0,
        new_meta.object_id,
        new_meta.object_id,
        1,
        1,
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
    );
    if let S3LoweredPlan::RunTxn {
        txn,
        is_if_match,
        is_conditional,
        expected_obj_mod,
        ..
    } = lower_s3_put_object(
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
        let dk = description_key(b.tenant, b.objects_id);
        let obj_rk = s3_object_row_key(b, new_meta.key, 0);
        let idx_k = s3_latest_key_index(b, new_meta.key);
        let cur_live = match visible_record(store_s, obj_rk, snapshot) {
            None => None,
            Some(r) => match decode_meta(r.value) {
                Some(m) => if m.is_delete_marker { None } else { Some(m) },
                None => None,
            },
        };
        lemma_s3_put_write_ops_valid(
            b,
            cur_live,
            new_meta,
            payload,
            encode_meta,
            encode_part,
            store_tau,
            commit_ts,
        );
        lemma_s3_diagnostic_failure_outcome(
            dk,
            obj_rk,
            idx_k,
            None,
            expected_obj_mod,
            is_if_match,
            is_conditional,
            txn,
            store_tau,
            commit_ts,
        );
        let op = s3_const_write_store_op(txn.success);
        let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
        assert(txn.compares =~= txn.compares + base.compares);
        assert forall|i: int| 0 <= i < txn.compares.len() implies !(eval_single_compare(
            #[trigger] txn.compares[i],
            store_tau,
            commit_ts,
        ) matches ComparesEval::Refused(_)) by {
            lemma_metadata_compare_never_refuses(txn.compares[i], store_tau, commit_ts);
        }
        lemma_guarded_txn_refines(txn.compares, base, txn, store_tau, commit_ts);
        lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);

        if let TxnExecResult::Committed { succeeded: true, .. } = eval_txn(txn, store_tau, commit_ts)
        {
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);
        }
    }
}

/// Build the opaque success-branch delete list for `DeleteObject`.
#[verifier::opaque]
pub open spec fn s3_delete_write_ops(
    b: S3Bucket,
    key: Seq<u8>,
    cur_row: Option<S3ObjectMeta>,
) -> Seq<Op> {
    let obj_rk = s3_object_row_key(b, key, 0);
    let idx_k = s3_latest_key_index(b, key);
    match cur_row {
        None => seq![Op::DeleteKey { key: obj_rk }, Op::DeleteKey { key: idx_k }],
        Some(meta) => {
            let base = seq![Op::DeleteKey { key: obj_rk }, Op::DeleteKey { key: idx_k }];
            let with_upl = match meta.upload_id {
                Some(uid) => base.push(Op::DeleteKey {
                    key: s3_completed_upload_index(b, key, uid),
                }),
                None => base,
            };
            with_upl.push(Op::DeleteRange { range: s3_parts_range(b, meta.object_id) })
        }
    }
}

/// Branch-validity helper for `s3_delete_write_ops`.
proof fn lemma_s3_delete_write_ops_valid(
    b: S3Bucket,
    key: Seq<u8>,
    cur_row: Option<S3ObjectMeta>,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
    ensures
        check_unique_branch_writes(s3_delete_write_ops(b, key, cur_row)).is_none(),
        check_atomic_targets(s3_delete_write_ops(b, key, cur_row), store_tau, commit_ts).is_none(),
{
    reveal(s3_delete_write_ops);
    let ops = s3_delete_write_ops(b, key, cur_row);
    let (oid, uid) = match cur_row {
        Some(m) => (m.object_id, match m.upload_id { Some(u) => u, None => Seq::empty() }),
        None => (Seq::empty(), Seq::empty()),
    };
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, oid, 1, uid);
    lemma_objects_keys_outside_parts_range(b, key, uid, oid);
    lemma_disjoint_point_and_range_ops_valid(ops, store_tau, commit_ts);
}

/// Abstract atomic `DeleteObject` on an unversioned (`disabled`) bucket at `commit_ts` (`spec/19` line 164).
pub open spec fn s3_delete_object_spec(
    store: Store,
    b: S3Bucket,
    key: Seq<u8>,
    cond: S3DeleteCond,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    commit_ts: Timestamp,
) -> Result<Store, (Store, S3Error)> {
    if read_s3_bucket_version(store, b, commit_ts).is_none() {
        Err((store, S3Error::NoSuchBucket))
    } else {
        let obj_rk = s3_object_row_key(b, key, 0);
        let cur_row = match visible_value(store, obj_rk, commit_ts) {
            None => None,
            Some(v) => decode_meta(v),
        };
        match eval_s3_delete_cond(cond, cur_row) {
            Err(e) => Err((store, e)),
            Ok(()) => {
                let del_ops = s3_delete_write_ops(b, key, cur_row);
                Ok(apply_ops(del_ops, store, commit_ts).0)
            }
        }
    }
}

/// Lower `DeleteObject` on an unversioned bucket (`spec/19` line 164 and lines 207-220).
pub open spec fn lower_s3_delete_object(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    cond: S3DeleteCond,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    snapshot: Timestamp,
) -> S3LoweredPlan {
    if snapshot < store_s.watermark {
        S3LoweredPlan::PreCommitError(S3Error::ServiceUnavailableCompacted)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => S3LoweredPlan::PreCommitError(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let obj_rk = s3_object_row_key(b, key, 0);
                let old_rec = visible_record(store_s, obj_rk, snapshot);
                let old_mod: Timestamp = match old_rec {
                    Some(r) => r.mod_ts,
                    None => 0,
                };
                let cur_row = match old_rec {
                    None => None,
                    Some(r) => decode_meta(r.value),
                };
                match eval_s3_delete_cond(cond, cur_row) {
                    Err(e) => S3LoweredPlan::PreCommitError(e),
                    Ok(()) => {
                        let idx_k = s3_latest_key_index(b, key);
                        let dk = description_key(b.tenant, b.objects_id);
                        let del_ops = s3_delete_write_ops(b, key, cur_row);
                        let b_cmp = Compare::Point {
                            key: dk,
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: b_mod,
                            },
                        };
                        let row_cmp = Compare::Point {
                            key: obj_rk,
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: old_mod,
                            },
                        };
                        let is_cond = !(cond matches S3DeleteCond::Unconditional);
                        let fail_ops = if is_cond {
                            seq![
                                Op::RangeRead { range: point_range(dk), limit: Some(1) },
                                Op::RangeRead { range: point_range(obj_rk), limit: Some(1) },
                                Op::RangeRead { range: point_range(idx_k), limit: Some(1) },
                            ]
                        } else {
                            Seq::empty()
                        };
                        S3LoweredPlan::RunTxn {
                            txn: Txn {
                                compares: seq![b_cmp, row_cmp],
                                success: del_ops,
                                failure: fail_ops,
                            },
                            is_if_match: is_cond,
                            is_conditional: is_cond,
                            expected_obj_mod: old_mod,
                            has_upload_check: false,
                        }
                    }
                }
            }
        }
    }
}

/// Helper proving `objects`-dataset keys never lie inside `s3_parts_range(b, oid)`.
proof fn lemma_objects_keys_outside_parts_range(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    oid: Seq<u8>,
)
    requires
        s3_bucket_wf(b),
    ensures
        !key_in_range(s3_object_row_key(b, key, 0), s3_parts_range(b, oid)),
        !key_in_range(s3_latest_key_index(b, key), s3_parts_range(b, oid)),
        !key_in_range(s3_completed_upload_index(b, key, upload_id), s3_parts_range(b, oid)),
{
    reveal(crate::indexes::row_key);
    reveal(crate::indexes::index_key);
    let r_obj = seq![KeyValueSpec::Int(0)] + embed_s3_object_version_key(key, 0);
    let r_idx1 = seq![KeyValueSpec::Int(1), KeyValueSpec::Str(key)];
    let r_idx3 = seq![KeyValueSpec::Int(3), KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)];
    assert(tuple_valid(r_obj) && tuple_valid(r_idx1) && tuple_valid(r_idx3));
    let p_obj = seq![
        KeyValueSpec::Int(b.tenant),
        KeyValueSpec::Int(2),
        KeyValueSpec::Int(b.objects_id),
    ];
    assert(crate::indexes::row_tuple(b.tenant, b.objects_id, embed_s3_object_version_key(key, 0))
        =~= p_obj + r_obj);
    assert(crate::indexes::index_tuple(b.tenant, b.objects_id, 1, seq![KeyValueSpec::Str(key)])
        =~= p_obj + r_idx1);
    assert(crate::indexes::index_tuple(
        b.tenant,
        b.objects_id,
        3,
        seq![KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)],
    ) =~= p_obj + r_idx3);
    lemma_other_dataset_tuple_outside_parts_range(b, b.objects_id, r_obj, oid);
    lemma_other_dataset_tuple_outside_parts_range(b, b.objects_id, r_idx1, oid);
    lemma_other_dataset_tuple_outside_parts_range(b, b.objects_id, r_idx3, oid);
}

/// Refinement theorem for `DeleteObject` across `Unconditional`, `If-Match: *` and `If-Match: <ETag>`.
pub proof fn lemma_s3_delete_object_refines(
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
                                        (visible_record(store_tau, s3_latest_key_index(b, key), commit_ts).is_some()
                                            ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                        && (visible_record(store_tau, s3_latest_key_index(b, key), commit_ts).is_none()
                                            ==> opt_err == Some(S3Error::NoSuchKey))
                                    ))
                            ))
                    }
                }
            }
        },
{
    lemma_s3_embeddings_injective_and_ordered(
        key,
        key,
        0,
        0,
        Seq::empty(),
        Seq::empty(),
        1,
        1,
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
        Seq::empty(),
    );
    if let S3LoweredPlan::RunTxn {
        txn,
        is_if_match,
        is_conditional,
        expected_obj_mod,
        ..
    } = lower_s3_delete_object(store_s, b, key, cond, decode_meta, snapshot)
    {
        let dk = description_key(b.tenant, b.objects_id);
        let obj_rk = s3_object_row_key(b, key, 0);
        let cur_row = match visible_record(store_s, obj_rk, snapshot) {
            None => None,
            Some(r) => decode_meta(r.value),
        };
        let idx_k = s3_latest_key_index(b, key);
        lemma_s3_delete_write_ops_valid(b, key, cur_row, store_tau, commit_ts);
        lemma_s3_diagnostic_failure_outcome(
            dk,
            obj_rk,
            idx_k,
            None,
            expected_obj_mod,
            is_if_match,
            is_conditional,
            txn,
            store_tau,
            commit_ts,
        );
        let op = s3_const_write_store_op(txn.success);
        let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
        assert(txn.compares =~= txn.compares + base.compares);
        assert forall|i: int| 0 <= i < txn.compares.len() implies !(eval_single_compare(
            #[trigger] txn.compares[i],
            store_tau,
            commit_ts,
        ) matches ComparesEval::Refused(_)) by {
            lemma_metadata_compare_never_refuses(txn.compares[i], store_tau, commit_ts);
        }
        lemma_guarded_txn_refines(txn.compares, base, txn, store_tau, commit_ts);
        lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);

        if let TxnExecResult::Committed { succeeded: true, .. } = eval_txn(txn, store_tau, commit_ts)
        {
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);
        }
    }
}

// ============================================================================
// 4. Multipart Upload State Machine (`Create`, `UploadPart`, `Complete`, `Abort`, `GetPart`)
// ============================================================================

/// Manifest entry `(part_number, etag)` supplied in `CompleteMultipartUpload`.
pub struct S3CompletePartSpec {
    pub part_number: i64,
    pub etag: Seq<u8>,
}

/// Abstract lifecycle state of `(key, upload_id)` in the S3 multipart state machine.
pub enum S3MultipartLifecycle {
    AbsentOrAborted,
    InProgress(S3UploadRow),
    Completed(S3ObjectMeta),
}

/// Observe the multipart lifecycle state of `(key, upload_id)` in `store` at `ts` (`spec/19` lines 294-303).
pub open spec fn observe_multipart_lifecycle(
    store: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    ts: Timestamp,
) -> S3MultipartLifecycle {
    match visible_value(store, s3_upload_row_key(b, key, upload_id), ts) {
        Some(uv) => match decode_upload(uv) {
            Some(urow) => S3MultipartLifecycle::InProgress(urow),
            None => S3MultipartLifecycle::AbsentOrAborted,
        },
        None => {
            // Check completed `(key, upload_id)` index 3 (`spec/19` line 298).
            match visible_value(store, s3_completed_upload_index(b, key, upload_id), ts) {
                None => S3MultipartLifecycle::AbsentOrAborted,
                Some(_) => match visible_value(store, s3_object_row_key(b, key, 0), ts) {
                    Some(mv) => match decode_meta(mv) {
                        Some(meta) => {
                            if !meta.is_delete_marker && meta.upload_id == Some(upload_id) {
                                S3MultipartLifecycle::Completed(meta)
                            } else {
                                S3MultipartLifecycle::AbsentOrAborted
                            }
                        }
                        None => S3MultipartLifecycle::AbsentOrAborted,
                    },
                    None => S3MultipartLifecycle::AbsentOrAborted,
                },
            }
        }
    }
}

/// Step 1 (`CreateMultipartUpload`): `Create` class guarding against upload-id reuse across open uploads, completed index-3 entries and live parts.
pub open spec fn lower_s3_create_multipart(
    store_s: Store,
    b: S3Bucket,
    urow: S3UploadRow,
    encode_upload: spec_fn(S3UploadRow) -> Value,
    snapshot: Timestamp,
) -> Result<Txn, S3Error> {
    if snapshot < store_s.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => Err(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let uk = s3_upload_row_key(b, urow.key, urow.upload_id);
                Ok(Txn {
                    compares: seq![
                        Compare::Point {
                            key: description_key(b.tenant, b.objects_id),
                            target: CompareTarget::ModVersion {
                                op: CompareOp::Equal,
                                expected_ts: b_mod,
                            },
                        },
                        Compare::Point {
                            key: uk,
                            target: CompareTarget::CreateVersion {
                                op: CompareOp::Equal,
                                expected_ts: 0,
                            },
                        },
                        Compare::Point {
                            key: s3_completed_upload_index(b, urow.key, urow.upload_id),
                            target: CompareTarget::CreateVersion {
                                op: CompareOp::Equal,
                                expected_ts: 0,
                            },
                        },
                        Compare::Range {
                            range: s3_parts_range(b, urow.upload_id),
                            target: CompareTarget::CreateVersion {
                                op: CompareOp::Equal,
                                expected_ts: 0,
                            },
                        },
                    ],
                    success: seq![Op::Put { key: uk, value: encode_upload(urow) }],
                    failure: Seq::empty(),
                })
            }
        }
    }
}

/// Swapping `c1` to the end of `seq![c0, c1, c2, c3]` when none of `c0..c3` refuses preserves `eval_compares` and characterizes `AllTrue`.
proof fn lemma_s3_create_compares_eq_guarded(
    c0: Compare,
    c1: Compare,
    c2: Compare,
    c3: Compare,
    store: Store,
    ts: Timestamp,
)
    requires
        !(eval_single_compare(c0, store, ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(c1, store, ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(c2, store, ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(c3, store, ts) matches ComparesEval::Refused(_)),
    ensures
        eval_compares(seq![c0, c1, c2, c3], store, ts)
            == eval_compares(seq![c0, c2, c3] + seq![c1], store, ts),
        (eval_compares(seq![c0, c1, c2, c3], store, ts) == ComparesEval::AllTrue) <==> (
            eval_single_compare(c0, store, ts) == ComparesEval::AllTrue
                && eval_single_compare(c1, store, ts) == ComparesEval::AllTrue
                && eval_single_compare(c2, store, ts) == ComparesEval::AllTrue
                && eval_single_compare(c3, store, ts) == ComparesEval::AllTrue
        ),
{
    lemma_eval_compares_four(c0, c1, c2, c3, store, ts);
    lemma_eval_compares_four(c0, c2, c3, c1, store, ts);
    assert(seq![c0, c2, c3] + seq![c1] == seq![c0, c2, c3, c1]) by {
        assert(seq![c0, c2, c3] + seq![c1] =~= seq![c0, c2, c3, c1]);
    }
}

/// Refinement theorem for `CreateMultipartUpload`: commits if and only if the bucket description is unchanged, `(key, upload_id)` is absent from both `objects_uploads` and completed index 3, and `s3_parts_range(b, urow.upload_id)` has no live parts, transitioning the upload to `InProgress`.
pub proof fn lemma_s3_create_multipart_refines(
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
    lemma_s3_three_dataset_keys_disjoint(b, urow.key, 0, urow.upload_id, 1, urow.upload_id);
    if let Ok(txn) = lower_s3_create_multipart(store_s, b, urow, encode_upload, snapshot) {
        let dk = description_key(b.tenant, b.objects_id);
        let uk = s3_upload_row_key(b, urow.key, urow.upload_id);
        let idx3 = s3_completed_upload_index(b, urow.key, urow.upload_id);
        let pr = s3_parts_range(b, urow.upload_id);
        let c0 = txn.compares[0];
        let c1 = txn.compares[1];
        let c2 = txn.compares[2];
        let c3 = txn.compares[3];
        let base = schema_create(uk, encode_upload(urow));
        let guards = seq![c0, c2, c3];
        let reordered = Txn {
            compares: guards + base.compares,
            success: base.success,
            failure: Seq::empty(),
        };
        lemma_visible_record_wf(store_s.events, dk, snapshot);
        lemma_visible_record_wf(store_tau.events, dk, commit_ts);
        lemma_visible_record_wf(store_tau.events, uk, commit_ts);
        lemma_visible_record_wf(store_tau.events, idx3, commit_ts);
        lemma_range_create_zero_iff_empty(store_tau, pr, commit_ts);
        lemma_metadata_compare_never_refuses(c0, store_tau, commit_ts);
        lemma_metadata_compare_never_refuses(c1, store_tau, commit_ts);
        lemma_metadata_compare_never_refuses(c2, store_tau, commit_ts);
        lemma_metadata_compare_never_refuses(c3, store_tau, commit_ts);
        assert forall|i: int| 0 <= i < guards.len() implies !(eval_single_compare(
            #[trigger] guards[i],
            store_tau,
            commit_ts,
        ) matches ComparesEval::Refused(_)) by {}
        assert(txn.compares =~= seq![c0, c1, c2, c3]);
        assert(base.compares =~= seq![c1]);
        lemma_s3_create_compares_eq_guarded(c0, c1, c2, c3, store_tau, commit_ts);
        assert(eval_txn(txn, store_tau, commit_ts) == eval_txn(reordered, store_tau, commit_ts));
        lemma_empty_branch_valid(store_tau, commit_ts);
        lemma_guarded_txn_refines(guards, base, reordered, store_tau, commit_ts);
        lemma_class_create(store_tau, uk, encode_upload(urow), commit_ts, uk);
    }
}

/// Step 2 (`UploadPart`): validates `1 <= part_number <= 10,000`, pins open `upload_row`, and writes `(upload_id, part_number)` in `objects_parts` (`spec/19` line 169).
pub open spec fn lower_s3_upload_part(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_number: i64,
    part: S3PartRow,
    encode_part: spec_fn(S3PartRow) -> Value,
    snapshot: Timestamp,
) -> Result<Txn, S3Error> {
    if snapshot < store_s.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else if part_number < 1 || part_number > S3_MAX_PART_NUMBER {
        Err(S3Error::InvalidArgument)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => Err(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let uk = s3_upload_row_key(b, key, upload_id);
                match visible_record(store_s, uk, snapshot) {
                    None => Err(S3Error::NoSuchUpload),
                    Some(urec) => {
                        let pk = s3_part_row_key(b, upload_id, part_number);
                        Ok(Txn {
                            compares: seq![
                                Compare::Point {
                                    key: description_key(b.tenant, b.objects_id),
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: b_mod,
                                    },
                                },
                                Compare::Point {
                                    key: uk,
                                    target: CompareTarget::ModVersion {
                                        op: CompareOp::Equal,
                                        expected_ts: urec.mod_ts,
                                    },
                                },
                            ],
                            success: seq![Op::Put { key: pk, value: encode_part(part) }],
                            failure: Seq::empty(),
                        })
                    }
                }
            }
        }
    }
}

/// Refinement theorem for `UploadPart`: commits only while `(key, upload_id)` remains open at `commit_ts`, writing `(upload_id, part_number)` without modifying `upload_row` or other part numbers.
pub proof fn lemma_s3_upload_part_refines(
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
                        && visible_record(store_tau, s3_upload_row_key(b, key, upload_id), commit_ts).is_some()
                        && visible_record(after, s3_upload_row_key(b, key, upload_id), commit_ts)
                            == visible_record(store_tau, s3_upload_row_key(b, key, upload_id), commit_ts)
                        && visible_value(after, s3_part_row_key(b, upload_id, part_number), commit_ts)
                            == Some(encode_part(part))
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
    if let Ok(txn) = lower_s3_upload_part(
        store_s,
        b,
        key,
        upload_id,
        part_number,
        part,
        encode_part,
        snapshot,
    ) {
        let uk = s3_upload_row_key(b, key, upload_id);
        let pk = s3_part_row_key(b, upload_id, part_number);
        let opk = s3_part_row_key(b, upload_id, other_part_num);
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, part_number, upload_id);
        lemma_s3_part_row_key_order(b, upload_id, part_number, upload_id, other_part_num);

        let cur_pk_mod: Timestamp = match visible_record(store_tau, pk, commit_ts) {
            Some(rec) => rec.mod_ts,
            None => 0,
        };
        let guards = txn.compares;
        let base = schema_replace(pk, cur_pk_mod, encode_part(part));
        let guarded = Txn {
            compares: guards + base.compares,
            success: base.success,
            failure: Seq::empty(),
        };
        assert forall|i: int| 0 <= i < guards.len() implies !(eval_single_compare(
            #[trigger] guards[i],
            store_tau,
            commit_ts,
        ) matches ComparesEval::Refused(_)) by {
            lemma_metadata_compare_never_refuses(guards[i], store_tau, commit_ts);
        }
        lemma_empty_branch_valid(store_tau, commit_ts);
        assert(guards =~= seq![guards[0]] + seq![guards[1]]);
        lemma_eval_compares_prepend_one(guards[0], seq![guards[1]], store_tau, commit_ts);
        lemma_eval_compares_single(guards[1], store_tau, commit_ts);
        assert(base.compares =~= seq![base.compares[0]]);
        lemma_eval_compares_single(base.compares[0], store_tau, commit_ts);
        assert(eval_single_compare(base.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        lemma_eval_compares_concat(guards, base.compares, store_tau, commit_ts);
        assert(eval_compares(txn.compares, store_tau, commit_ts)
            == eval_compares(guarded.compares, store_tau, commit_ts));
        assert(eval_txn(txn, store_tau, commit_ts) == eval_txn(guarded, store_tau, commit_ts));
        lemma_guarded_txn_refines(guards, base, guarded, store_tau, commit_ts);
        lemma_class_replace(store_tau, pk, cur_pk_mod, encode_part(part), commit_ts, uk);
        lemma_class_replace(store_tau, pk, cur_pk_mod, encode_part(part), commit_ts, opk);

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            assert(eval_single_compare(guards[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, uk, snapshot, commit_ts);
        }
    }
}

/// Step 3 (`AbortMultipartUpload`): pins `upload_row`, deletes `upload_row`, and range-deletes `[(upload_id, 1), (upload_id, 10001))` (`spec/19` line 172).
pub open spec fn lower_s3_abort_multipart(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    snapshot: Timestamp,
) -> Result<Txn, S3Error> {
    if snapshot < store_s.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => Err(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let uk = s3_upload_row_key(b, key, upload_id);
                match visible_record(store_s, uk, snapshot) {
                    None => Err(S3Error::NoSuchUpload),
                    Some(urec) => Ok(Txn {
                        compares: seq![
                            Compare::Point {
                                key: description_key(b.tenant, b.objects_id),
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: b_mod,
                                },
                            },
                            Compare::Point {
                                key: uk,
                                target: CompareTarget::ModVersion {
                                    op: CompareOp::Equal,
                                    expected_ts: urec.mod_ts,
                                },
                            },
                        ],
                        success: seq![
                            Op::DeleteKey { key: uk },
                            Op::DeleteRange { range: s3_parts_range(b, upload_id) },
                        ],
                        failure: Seq::empty(),
                    }),
                }
            }
        }
    }
}

/// Refinement and orphan-elimination theorem for `AbortMultipartUpload`: even when concurrent `UploadPart` transactions wrote staged parts in `(snapshot, commit_ts)`, `AbortMultipartUpload` deletes `upload_row` and wipes out every staged part `1..=10,000` of `upload_id` while leaving every other upload's parts untouched!
pub proof fn lemma_s3_abort_multipart_refines_and_wipes_racing_parts(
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
    if let Ok(txn) = lower_s3_abort_multipart(store_s, b, key, upload_id, snapshot) {
        let uk = s3_upload_row_key(b, key, upload_id);
        let urec = visible_record(store_s, uk, snapshot).unwrap();
        let pr = s3_parts_range(b, upload_id);
        let target_pk = s3_part_row_key(b, upload_id, part_num);
        let other_pk = s3_part_row_key(b, other_oid, other_part_num);
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, part_num, upload_id);
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, other_oid, other_part_num, upload_id);
        lemma_s3_part_in_parts_range_iff(b, upload_id, part_num, upload_id);
        lemma_s3_part_in_parts_range_iff(b, other_oid, other_part_num, upload_id);
        lemma_disjoint_point_and_range_ops_valid(txn.success, store_tau, commit_ts);
        lemma_empty_branch_valid(store_tau, commit_ts);

        let guards = seq![txn.compares[0]];
        let base_del = schema_delete(uk, urec.mod_ts);
        let guarded_del = Txn {
            compares: guards + base_del.compares,
            success: base_del.success,
            failure: Seq::empty(),
        };
        assert(txn.compares =~= guards + base_del.compares);
        lemma_metadata_compare_never_refuses(guards[0], store_tau, commit_ts);
        lemma_guarded_txn_refines(guards, base_del, guarded_del, store_tau, commit_ts);
        lemma_class_delete(store_tau, uk, urec.mod_ts, commit_ts, other_pk);

        if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            assert(eval_compares(guarded_del.compares, store_tau, commit_ts) == ComparesEval::AllTrue);
            let del_range_op = Op::DeleteRange { range: pr };
            assert(txn.success =~= base_del.success + seq![del_range_op]);
            lemma_apply_ops_concat(base_del.success, seq![del_range_op], store_tau, commit_ts);
            lemma_apply_ops_single(Op::DeleteKey { key: uk }, store_tau, commit_ts);
            let mid = apply_single_op(Op::DeleteKey { key: uk }, store_tau, commit_ts).0;
            lemma_apply_ops_single(del_range_op, mid, commit_ts);
            assert(after.events.drop_last() =~= mid.events);
            assert(!key_in_range(uk, pr));
            assert(key_in_range(target_pk, pr));
            assert(!key_in_range(other_pk, pr));
        }
    }
}

/// Validate `CompleteMultipartUpload` manifest ordering (`InvalidPartOrder`), part presence/ETag (`InvalidPart`) and 5 MiB non-final part size (`EntityTooSmall`).
#[verifier::opaque]
pub open spec fn validate_complete_parts_manifest(
    b: S3Bucket,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
) -> Result<(Seq<i64>, Seq<nat>, nat), S3Error> {
    if manifest.len() == 0 {
        Err(S3Error::InvalidRequest)
    } else if exists|i: int, j: int|
        0 <= i < j < manifest.len()
            && (#[trigger] manifest[i]).part_number >= (#[trigger] manifest[j]).part_number
    {
        Err(S3Error::InvalidPartOrder)
    } else if exists|i: int|
        0 <= i < manifest.len()
            && ((#[trigger] manifest[i]).part_number < 1
                || manifest[i].part_number > S3_MAX_PART_NUMBER)
    {
        Err(S3Error::InvalidArgument)
    } else {
        validate_manifest_entries_against_scan(b, upload_id, manifest, staged_scan, decode_part)
    }
}

/// Recursive helper verifying each manifest entry against `staged_scan` and enforcing `size >= 5 MiB` on all non-final parts.
pub open spec fn validate_manifest_entries_against_scan(
    b: S3Bucket,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
) -> Result<(Seq<i64>, Seq<nat>, nat), S3Error>
    decreases manifest.len(),
{
    if manifest.len() == 0 {
        Ok((Seq::empty(), Seq::empty(), 0nat))
    } else {
        let spec_entry = manifest[0];
        let pk = s3_part_row_key(b, upload_id, spec_entry.part_number);
        match scan_entries_lookup(staged_scan, pk) {
            None => Err(S3Error::InvalidPart),
            Some(rec) => match decode_part(rec.value) {
                None => Err(S3Error::InvalidPart),
                Some(part) => {
                    if part.etag != spec_entry.etag {
                        Err(S3Error::InvalidPart)
                    } else if manifest.len() > 1 && part.data.len() < S3_MIN_MULTIPART_PART_BYTES {
                        Err(S3Error::EntityTooSmall)
                    } else {
                        match validate_manifest_entries_against_scan(
                            b,
                            upload_id,
                            manifest.subrange(1, manifest.len() as int),
                            staged_scan,
                            decode_part,
                        ) {
                            Err(e) => Err(e),
                            Ok((nums, sizes, total)) => Ok((
                                seq![spec_entry.part_number] + nums,
                                seq![part.data.len()] + sizes,
                                part.data.len() + total,
                            )),
                        }
                    }
                }
            },
        }
    }
}

/// Inductive helper characterizing `Ok((nums, sizes, _))` from `validate_manifest_entries_against_scan`.
proof fn lemma_validate_manifest_entries_ok_props(
    b: S3Bucket,
    upload_id: Seq<u8>,
    manifest: Seq<S3CompletePartSpec>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
)
    ensures
        match validate_manifest_entries_against_scan(b, upload_id, manifest, staged_scan, decode_part) {
            Ok((nums, sizes, _)) => {
                nums.len() == manifest.len()
                    && sizes.len() == manifest.len()
                    && (forall|k: int| 0 <= k < manifest.len() ==> {
                        let p = (#[trigger] manifest[k]).part_number;
                        nums[k] == p
                            && match scan_entries_lookup(staged_scan, s3_part_row_key(b, upload_id, p)) {
                                Some(rec) => match decode_part(rec.value) {
                                    Some(part) => part.etag == manifest[k].etag && sizes[k] == part.data.len(),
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
    decreases manifest.len(),
{
    if manifest.len() > 0 {
        let rest = manifest.subrange(1, manifest.len() as int);
        lemma_validate_manifest_entries_ok_props(b, upload_id, rest, staged_scan, decode_part);
        if let Ok((nums, sizes, _)) =
            validate_manifest_entries_against_scan(b, upload_id, manifest, staged_scan, decode_part)
        {
            if let Ok((rnums, rsizes, _)) =
                validate_manifest_entries_against_scan(b, upload_id, rest, staged_scan, decode_part)
            {
                assert forall|k: int| 0 <= k < manifest.len() implies {
                    let p = (#[trigger] manifest[k]).part_number;
                    nums[k] == p
                        && match scan_entries_lookup(staged_scan, s3_part_row_key(b, upload_id, p)) {
                            Some(rec) => match decode_part(rec.value) {
                                Some(part) => part.etag == manifest[k].etag && sizes[k] == part.data.len(),
                                None => false,
                            },
                            None => false,
                        }
                } by {
                    if k > 0 {
                        assert(manifest[k] == rest[k - 1]);
                        assert(nums[k] == rnums[k - 1]);
                        assert(sizes[k] == rsizes[k - 1]);
                    }
                }
                assert forall|k: int| 0 <= k < manifest.len() - 1
                    implies (#[trigger] sizes[k]) >= S3_MIN_MULTIPART_PART_BYTES by {
                    if k > 0 {
                        assert(sizes[k] == rsizes[k - 1]);
                    }
                }
            }
        }
    }
}

/// Manifest validation enforces non-empty strictly ascending part numbers in `1..=10,000`, staged part presence and ETag match, and non-final part size `>= 5 MiB`.
pub proof fn lemma_validate_complete_manifest_rules(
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
                    ==> (#[trigger] manifest[a]).part_number < (#[trigger] manifest[b_idx]).part_number))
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
                            && match scan_entries_lookup(staged_scan, s3_part_row_key(b, upload_id, p)) {
                                Some(rec) => match decode_part(rec.value) {
                                    Some(part) => part.etag == manifest[k].etag && sizes[k] == part.data.len(),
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
    reveal(validate_complete_parts_manifest);
    lemma_validate_manifest_entries_ok_props(b, upload_id, manifest, staged_scan, decode_part);
}

/// Emit `Op::DeleteKey` for every staged part in `staged_scan` omitted from `kept_part_numbers` (`spec/19` line 171).
pub open spec fn omitted_staged_part_deletes(
    b: S3Bucket,
    upload_id: Seq<u8>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    kept_part_numbers: Seq<i64>,
) -> Seq<Op>
    decreases staged_scan.len(),
{
    if staged_scan.len() == 0 {
        Seq::empty()
    } else {
        let rk = staged_scan[0].0;
        let rest = omitted_staged_part_deletes(
            b,
            upload_id,
            staged_scan.subrange(1, staged_scan.len() as int),
            kept_part_numbers,
        );
        if exists|k: int|
            0 <= k < kept_part_numbers.len()
                && rk == s3_part_row_key(b, upload_id, #[trigger] kept_part_numbers[k])
        {
            rest
        } else {
            seq![Op::DeleteKey { key: rk }] + rest
        }
    }
}

/// Helper: `omitted_staged_part_deletes` over a strictly sorted scan inside `s3_parts_range(b, upload_id)` emits strictly sorted `DeleteKey` ops inside that range.
proof fn lemma_omitted_staged_part_deletes_shape(
    b: S3Bucket,
    upload_id: Seq<u8>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    kept_part_numbers: Seq<i64>,
    store: Store,
    ts: Timestamp,
)
    requires
        crate::txn::scan_entries_sorted(staged_scan),
        forall|i: int|
            0 <= i < staged_scan.len()
                ==> key_in_range((#[trigger] staged_scan[i]).0, s3_parts_range(b, upload_id)),
    ensures
        ({
            let ops = omitted_staged_part_deletes(b, upload_id, staged_scan, kept_part_numbers);
            (forall|i: int|
                0 <= i < ops.len() ==> match #[trigger] ops[i] {
                    Op::DeleteKey { key } => key_in_range(key, s3_parts_range(b, upload_id))
                        && exists|s: int| #![auto] 0 <= s < staged_scan.len() && staged_scan[s].0 == key,
                    _ => false,
                })
                && (forall|i: int, j: int|
                    0 <= i < j < ops.len() ==> match (#[trigger] ops[i], #[trigger] ops[j]) {
                        (Op::DeleteKey { key: k1 }, Op::DeleteKey { key: k2 }) => bytes_lt(k1, k2),
                        _ => false,
                    })
                && check_atomic_targets(ops, store, ts).is_none()
        }),
    decreases staged_scan.len(),
{
    let ops = omitted_staged_part_deletes(b, upload_id, staged_scan, kept_part_numbers);
    if staged_scan.len() == 0 {
        lemma_empty_branch_valid(store, ts);
    } else {
        let rest_scan = staged_scan.subrange(1, staged_scan.len() as int);
        assert(crate::txn::scan_entries_sorted(rest_scan)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest_scan.len() implies bytes_lt(
                #[trigger] rest_scan[i].0,
                #[trigger] rest_scan[j].0,
            ) by {
                assert(rest_scan[i] == staged_scan[i + 1]);
                assert(rest_scan[j] == staged_scan[j + 1]);
            }
        }
        assert forall|i: int|
            0 <= i < rest_scan.len()
                implies key_in_range((#[trigger] rest_scan[i]).0, s3_parts_range(b, upload_id)) by {
            assert(rest_scan[i] == staged_scan[i + 1]);
        }
        lemma_omitted_staged_part_deletes_shape(b, upload_id, rest_scan, kept_part_numbers, store, ts);
        let tail = omitted_staged_part_deletes(b, upload_id, rest_scan, kept_part_numbers);
        let rk = staged_scan[0].0;
        let is_kept = exists|k: int|
            0 <= k < kept_part_numbers.len()
                && rk == s3_part_row_key(b, upload_id, #[trigger] kept_part_numbers[k]);
        if is_kept {
            assert(ops == tail);
            assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
                Op::DeleteKey { key } => key_in_range(key, s3_parts_range(b, upload_id))
                    && exists|s: int| #![auto] 0 <= s < staged_scan.len() && staged_scan[s].0 == key,
                _ => false,
            } by {
                if let Op::DeleteKey { key } = ops[i] {
                    let s0 = choose|s: int| #![auto] 0 <= s < rest_scan.len() && rest_scan[s].0 == key;
                    assert(staged_scan[s0 + 1].0 == key);
                }
            }
        } else {
            assert(ops == seq![Op::DeleteKey { key: rk }] + tail);
            assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
                Op::DeleteKey { key } => key_in_range(key, s3_parts_range(b, upload_id))
                    && exists|s: int| #![auto] 0 <= s < staged_scan.len() && staged_scan[s].0 == key,
                _ => false,
            } by {
                if i == 0 {
                    assert(staged_scan[0].0 == rk);
                } else {
                    assert(ops[i] == tail[i - 1]);
                    if let Op::DeleteKey { key } = tail[i - 1] {
                        let s0 = choose|s: int| #![auto] 0 <= s < rest_scan.len() && rest_scan[s].0 == key;
                        assert(staged_scan[s0 + 1].0 == key);
                    }
                }
            }
            assert forall|i: int, j: int|
                0 <= i < j < ops.len() implies match (#[trigger] ops[i], #[trigger] ops[j]) {
                    (Op::DeleteKey { key: k1 }, Op::DeleteKey { key: k2 }) => bytes_lt(k1, k2),
                    _ => false,
                } by {
                if i == 0 {
                    assert(ops[j] == tail[j - 1]);
                    if let Op::DeleteKey { key: k2 } = tail[j - 1] {
                        let s0 = choose|s: int| #![auto] 0 <= s < rest_scan.len() && rest_scan[s].0 == k2;
                        assert(staged_scan[s0 + 1].0 == k2);
                        assert(bytes_lt(staged_scan[0].0, staged_scan[s0 + 1].0));
                    }
                } else {
                    assert(ops[i] == tail[i - 1] && ops[j] == tail[j - 1]);
                }
            }
            assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
                Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
                _ => true,
            } by {
                assert(match ops[i] { Op::DeleteKey { .. } => true, _ => false });
            }
            lemma_check_atomic_targets_non_atomic(ops, store, ts);
        }
    }
}

/// Build the opaque success-branch write list for `CompleteMultipartUpload`, deleting omitted staged parts and any overwritten object's parts and completed-upload index 3 (`spec/19` line 171).
#[verifier::opaque]
pub open spec fn s3_complete_write_ops(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
) -> Seq<Op> {
    let base = seq![
        Op::Put { key: s3_object_row_key(b, key, 0), value: encode_meta(meta) },
        Op::Put { key: s3_latest_key_index(b, key), value: Value::Str(key) },
        Op::Put { key: s3_completed_upload_index(b, key, upload_id), value: Value::Str(upload_id) },
        Op::DeleteKey { key: s3_upload_row_key(b, key, upload_id) },
    ] + omitted_staged_part_deletes(b, upload_id, staged_scan, meta.part_numbers);
    match cur_live {
        None => base,
        Some(old_meta) => {
            let c1 = match old_meta.upload_id {
                Some(old_uid) => if old_uid != upload_id {
                    base.push(Op::DeleteKey {
                        key: s3_completed_upload_index(b, key, old_uid),
                    })
                } else {
                    base
                },
                None => base,
            };
            if old_meta.object_id != upload_id {
                c1.push(Op::DeleteRange { range: s3_parts_range(b, old_meta.object_id) })
            } else {
                c1
            }
        }
    }
}

/// Old-object cleanup operations appended to `s3_complete_write_ops` when overwriting an existing object.
spec fn s3_complete_old_cleanup_ops(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
) -> Seq<Op> {
    match cur_live {
        None => Seq::empty(),
        Some(old_meta) => {
            let c1: Seq<Op> = match old_meta.upload_id {
                Some(old_uid) => if old_uid != upload_id {
                    seq![Op::DeleteKey { key: s3_completed_upload_index(b, key, old_uid) }]
                } else {
                    Seq::empty()
                },
                None => Seq::empty(),
            };
            if old_meta.object_id != upload_id {
                c1.push(Op::DeleteRange { range: s3_parts_range(b, old_meta.object_id) })
            } else {
                c1
            }
        }
    }
}

/// Helper proving point-write keys in `head4 + omitted + old_cleanup` are pairwise distinct.
proof fn lemma_s3_complete_ops_distinct_point_keys(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    head4: Seq<Op>,
    omitted: Seq<Op>,
    old_cleanup: Seq<Op>,
    ops: Seq<Op>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
)
    requires
        s3_bucket_wf(b),
        head4 == seq![
            Op::Put { key: s3_object_row_key(b, key, 0), value: encode_meta(meta) },
            Op::Put { key: s3_latest_key_index(b, key), value: Value::Str(key) },
            Op::Put { key: s3_completed_upload_index(b, key, upload_id), value: Value::Str(upload_id) },
            Op::DeleteKey { key: s3_upload_row_key(b, key, upload_id) },
        ],
        old_cleanup == s3_complete_old_cleanup_ops(b, key, upload_id, cur_live),
        ops == head4 + (omitted + old_cleanup),
        forall|i: int|
            0 <= i < omitted.len() ==> match #[trigger] omitted[i] {
                Op::DeleteKey { key: dk } => key_in_range(dk, s3_parts_range(b, upload_id)),
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < omitted.len() ==> match (#[trigger] omitted[i], #[trigger] omitted[j]) {
                (Op::DeleteKey { key: k1 }, Op::DeleteKey { key: k2 }) => bytes_lt(k1, k2),
                _ => false,
            },
    ensures
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> !(op_point_write_key(#[trigger] ops[i]).is_some()
                && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])),
{
    let old_uid = match cur_live {
        Some(om) => match om.upload_id { Some(u) => u, None => Seq::empty() },
        None => Seq::empty(),
    };
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, old_uid);
    lemma_s3_completed_upload_index_ne_upload_row(b, key, old_uid, upload_id);
    lemma_objects_keys_outside_parts_range(b, key, upload_id, upload_id);
    lemma_objects_keys_outside_parts_range(b, key, old_uid, upload_id);
    if old_uid != upload_id {
        lemma_s3_completed_upload_index_distinct(b, key, old_uid, upload_id);
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
        && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {
        let n_om = omitted.len();
        if i < 4 && j < 4 {
        } else if i < 4 && 4 <= j < 4 + n_om {
            assert(ops[j] == omitted[j - 4]);
            if let Op::DeleteKey { key: dk } = omitted[j - 4] {
                assert(key_in_range(dk, s3_parts_range(b, upload_id)));
            }
        } else if 4 <= i < 4 + n_om && 4 <= j < 4 + n_om {
            assert(ops[i] == omitted[i - 4] && ops[j] == omitted[j - 4]);
            if let (Op::DeleteKey { key: k1 }, Op::DeleteKey { key: k2 }) = (omitted[i - 4], omitted[j - 4]) {
                assert(bytes_lt(k1, k2));
                if k1 == k2 {
                    lemma_bytes_lt_irreflexive(k1);
                }
            }
        } else if i < 4 && j >= 4 + n_om {
            assert(ops[j] == old_cleanup[j - 4 - n_om]);
        } else if 4 <= i < 4 + n_om && j >= 4 + n_om {
            assert(ops[i] == omitted[i - 4] && ops[j] == old_cleanup[j - 4 - n_om]);
            if let Op::DeleteKey { key: dk } = omitted[i - 4] {
                assert(key_in_range(dk, s3_parts_range(b, upload_id)));
            }
        } else {
            assert(ops[i] == old_cleanup[i - 4 - n_om] && ops[j] == old_cleanup[j - 4 - n_om]);
        }
    }
}

/// Branch-validity helper for `s3_complete_write_ops` (isolated from post-state proofs for fast verification).
proof fn lemma_s3_complete_write_ops_valid(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        crate::txn::scan_entries_sorted(staged_scan),
        forall|i: int|
            0 <= i < staged_scan.len()
                ==> key_in_range((#[trigger] staged_scan[i]).0, s3_parts_range(b, upload_id)),
    ensures
        ({
            let ops = s3_complete_write_ops(b, key, upload_id, cur_live, staged_scan, meta, encode_meta);
            check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, store_tau, commit_ts).is_none()
        }),
{
    reveal(s3_complete_write_ops);
    let head4 = seq![
        Op::Put { key: s3_object_row_key(b, key, 0), value: encode_meta(meta) },
        Op::Put { key: s3_latest_key_index(b, key), value: Value::Str(key) },
        Op::Put { key: s3_completed_upload_index(b, key, upload_id), value: Value::Str(upload_id) },
        Op::DeleteKey { key: s3_upload_row_key(b, key, upload_id) },
    ];
    let omitted = omitted_staged_part_deletes(b, upload_id, staged_scan, meta.part_numbers);
    let old_cleanup = s3_complete_old_cleanup_ops(b, key, upload_id, cur_live);
    let ops = s3_complete_write_ops(b, key, upload_id, cur_live, staged_scan, meta, encode_meta);
    assert(ops =~= head4 + (omitted + old_cleanup));

    lemma_omitted_staged_part_deletes_shape(b, upload_id, staged_scan, meta.part_numbers, store_tau, commit_ts);
    lemma_s3_complete_ops_distinct_point_keys(
        b, key, upload_id, cur_live, head4, omitted, old_cleanup, ops, meta, encode_meta,
    );

    let (old_oid, old_uid) = match cur_live {
        Some(om) => (om.object_id, match om.upload_id { Some(u) => u, None => Seq::empty() }),
        None => (Seq::empty(), Seq::empty()),
    };
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, old_oid, 1, upload_id);
    lemma_objects_keys_outside_parts_range(b, key, old_uid, old_oid);
    lemma_objects_keys_outside_parts_range(b, key, upload_id, old_oid);

    assert forall|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len()
            && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
        Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
        _ => false,
    } by {
        let n_om = omitted.len();
        if j < 4 {
        } else if j < 4 + n_om {
            assert(ops[j] == omitted[j - 4]);
        } else {
            assert(ops[j] == old_cleanup[j - 4 - n_om]);
            if let Op::DeleteRange { range } = ops[j] {
                assert(range == s3_parts_range(b, old_oid));
                assert(old_oid != upload_id);
                if i < 4 {
                } else if i < 4 + n_om {
                    assert(ops[i] == omitted[i - 4]);
                    if let Op::DeleteKey { key: dk } = omitted[i - 4] {
                        lemma_s3_parts_ranges_disjoint(b, upload_id, old_oid, dk);
                    }
                } else {
                    assert(ops[i] == old_cleanup[i - 4 - n_om]);
                }
            }
        }
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !match (#[trigger] ops[i], #[trigger] ops[j]) {
            (Op::DeleteRange { .. }, Op::DeleteRange { .. }) => true,
            _ => false,
        } by {
        let n_om = omitted.len();
        if i < 4 {
        } else if i < 4 + n_om {
            assert(ops[i] == omitted[i - 4]);
        } else {
            assert(ops[i] == old_cleanup[i - 4 - n_om] && ops[j] == old_cleanup[j - 4 - n_om]);
        }
    }
    assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
        Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
        _ => true,
    } by {
        let n_om = omitted.len();
        if i < 4 {
        } else if i < 4 + n_om {
            assert(ops[i] == omitted[i - 4]);
            assert(match omitted[i - 4] { Op::DeleteKey { .. } => true, _ => false });
        } else {
            assert(ops[i] == old_cleanup[i - 4 - n_om]);
        }
    }
    lemma_disjoint_point_and_range_ops_valid(ops, store_tau, commit_ts);
}

/// Isolated helper: applying the 4 head writes of `CompleteMultipartUpload` sets `uk` absent, `idx3 == upload_id` and `obj_rk == encode_meta(meta)`.
proof fn lemma_s3_complete_head4_effect(
    obj_rk: RawKey,
    idx_k: RawKey,
    idx3: RawKey,
    uk: RawKey,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        obj_rk != idx_k && obj_rk != idx3 && obj_rk != uk
            && idx_k != idx3 && idx_k != uk && idx3 != uk,
    ensures
        ({
            let head4 = seq![
                Op::Put { key: obj_rk, value: encode_meta(meta) },
                Op::Put { key: idx_k, value: Value::Str(key) },
                Op::Put { key: idx3, value: Value::Str(upload_id) },
                Op::DeleteKey { key: uk },
            ];
            let mid = apply_ops(head4, store_tau, commit_ts).0;
            visible_record(mid, uk, commit_ts).is_none()
                && visible_value(mid, idx3, commit_ts) == Some(Value::Str(upload_id))
                && visible_value(mid, obj_rk, commit_ts) == Some(encode_meta(meta))
        }),
{
    let o0 = Op::Put { key: obj_rk, value: encode_meta(meta) };
    let o1 = Op::Put { key: idx_k, value: Value::Str(key) };
    let o2 = Op::Put { key: idx3, value: Value::Str(upload_id) };
    let o3 = Op::DeleteKey { key: uk };
    let head4 = seq![o0, o1, o2, o3];
    assert(head4 =~= seq![o0] + (seq![o1] + (seq![o2] + seq![o3])));
    let m1 = apply_single_op(o0, store_tau, commit_ts).0;
    let m2 = apply_single_op(o1, m1, commit_ts).0;
    let m3 = apply_single_op(o2, m2, commit_ts).0;
    let m4 = apply_single_op(o3, m3, commit_ts).0;
    lemma_apply_ops_concat(seq![o0], seq![o1] + (seq![o2] + seq![o3]), store_tau, commit_ts);
    lemma_apply_ops_single(o0, store_tau, commit_ts);
    lemma_apply_ops_concat(seq![o1], seq![o2] + seq![o3], m1, commit_ts);
    lemma_apply_ops_single(o1, m1, commit_ts);
    lemma_apply_ops_concat(seq![o2], seq![o3], m2, commit_ts);
    lemma_apply_ops_single(o2, m2, commit_ts);
    lemma_apply_ops_single(o3, m3, commit_ts);
    assert(apply_ops(head4, store_tau, commit_ts).0 == m4);
    assert(m1.events.drop_last() =~= store_tau.events);
    assert(m2.events.drop_last() =~= m1.events);
    assert(m3.events.drop_last() =~= m2.events);
    assert(m4.events.drop_last() =~= m3.events);
    assert(visible_value(m1, obj_rk, commit_ts) == Some(encode_meta(meta)));
    assert(visible_value(m2, obj_rk, commit_ts) == Some(encode_meta(meta)));
    assert(visible_value(m3, obj_rk, commit_ts) == Some(encode_meta(meta)));
    assert(visible_value(m3, idx3, commit_ts) == Some(Value::Str(upload_id)));
}

/// Lifecycle post-state helper for `s3_complete_write_ops`.
proof fn lemma_s3_complete_write_ops_effect(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    staged_scan: Seq<(RawKey, LiveRecord)>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    store_tau: Store,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        !meta.is_delete_marker,
        meta.upload_id == Some(upload_id),
        decode_meta(encode_meta(meta)) == Some(meta),
        crate::txn::scan_entries_sorted(staged_scan),
        forall|i: int|
            0 <= i < staged_scan.len()
                ==> key_in_range((#[trigger] staged_scan[i]).0, s3_parts_range(b, upload_id)),
    ensures
        ({
            let ops = s3_complete_write_ops(b, key, upload_id, cur_live, staged_scan, meta, encode_meta);
            let after = apply_ops(ops, store_tau, commit_ts).0;
            check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, store_tau, commit_ts).is_none()
                && visible_record(after, s3_upload_row_key(b, key, upload_id), commit_ts).is_none()
                && observe_multipart_lifecycle(
                    after,
                    b,
                    key,
                    upload_id,
                    decode_upload,
                    decode_meta,
                    commit_ts,
                ) == S3MultipartLifecycle::Completed(meta)
        }),
{
    lemma_s3_complete_write_ops_valid(
        b,
        key,
        upload_id,
        cur_live,
        staged_scan,
        meta,
        encode_meta,
        store_tau,
        commit_ts,
    );
    reveal(s3_complete_write_ops);
    let obj_rk = s3_object_row_key(b, key, 0);
    let idx_k = s3_latest_key_index(b, key);
    let idx3 = s3_completed_upload_index(b, key, upload_id);
    let uk = s3_upload_row_key(b, key, upload_id);
    let head4 = seq![
        Op::Put { key: obj_rk, value: encode_meta(meta) },
        Op::Put { key: idx_k, value: Value::Str(key) },
        Op::Put { key: idx3, value: Value::Str(upload_id) },
        Op::DeleteKey { key: uk },
    ];
    let omitted = omitted_staged_part_deletes(b, upload_id, staged_scan, meta.part_numbers);
    let old_cleanup = s3_complete_old_cleanup_ops(b, key, upload_id, cur_live);
    let tail = omitted + old_cleanup;
    let ops = s3_complete_write_ops(b, key, upload_id, cur_live, staged_scan, meta, encode_meta);
    assert(ops =~= head4 + tail);

    lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
    lemma_objects_keys_outside_parts_range(b, key, upload_id, upload_id);
    lemma_omitted_staged_part_deletes_shape(b, upload_id, staged_scan, meta.part_numbers, store_tau, commit_ts);

    let (old_oid, old_uid) = match cur_live {
        Some(om) => (om.object_id, match om.upload_id { Some(u) => u, None => Seq::empty() }),
        None => (Seq::empty(), Seq::empty()),
    };
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, old_oid, 1, old_uid);
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, old_oid, 1, upload_id);
    lemma_s3_completed_upload_index_ne_upload_row(b, key, old_uid, upload_id);
    lemma_objects_keys_outside_parts_range(b, key, upload_id, old_oid);
    if old_uid != upload_id {
        lemma_s3_completed_upload_index_distinct(b, key, old_uid, upload_id);
    }

    let mid = apply_ops(head4, store_tau, commit_ts).0;
    lemma_apply_ops_concat(head4, tail, store_tau, commit_ts);
    let after = apply_ops(ops, store_tau, commit_ts).0;
    assert(after == apply_ops(tail, mid, commit_ts).0);

    lemma_s3_complete_head4_effect(
        obj_rk,
        idx_k,
        idx3,
        uk,
        key,
        upload_id,
        meta,
        encode_meta,
        store_tau,
        commit_ts,
    );

    assert forall|i: int| 0 <= i < tail.len() implies match #[trigger] tail[i] {
        Op::Put { key: k, .. }
        | Op::DeleteKey { key: k }
        | Op::AtomicBytes { key: k, .. }
        | Op::MutateMap { key: k, .. } => k != uk && k != idx3 && k != obj_rk,
        Op::DeleteRange { range } => !key_in_range(uk, range)
            && !key_in_range(idx3, range)
            && !key_in_range(obj_rk, range),
        Op::RangeRead { .. } => true,
    } by {
        if i < omitted.len() {
            assert(tail[i] == omitted[i]);
        } else {
            assert(tail[i] == old_cleanup[i - omitted.len()]);
        }
    }
    lemma_ops_disjoint_from_key_preserve_record(tail, mid, commit_ts, uk);
    lemma_ops_disjoint_from_key_preserve_record(tail, mid, commit_ts, idx3);
    lemma_ops_disjoint_from_key_preserve_record(tail, mid, commit_ts, obj_rk);
}

/// Step 4 (`CompleteMultipartUpload`): validates manifest against staged parts scan, enforces `UnchangedSince` on `s3_parts_range(b, upload_id)`, writes completed object row (`object_id = upload_id`, `upload_id = Some(upload_id)`), `latest_key` index 1 and `(key, upload_id)` index 3, deletes `upload_row` and omitted staged parts, and cleans up any overwritten object (`spec/19` line 171).
pub open spec fn s3_complete_multipart_spec(
    store: Store,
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
    commit_ts: Timestamp,
) -> Result<(Store, S3ObjectMeta), (Store, S3Error)> {
    if read_s3_bucket_version(store, b, commit_ts).is_none() {
        Err((store, S3Error::NoSuchBucket))
    } else {
        let uk = s3_upload_row_key(b, key, upload_id);
        if visible_record(store, uk, commit_ts).is_none() {
            Err((store, S3Error::NoSuchUpload))
        } else {
            let staged = scan_range(store, s3_parts_range(b, upload_id), commit_ts);
            match validate_complete_parts_manifest(b, upload_id, manifest, staged, decode_part) {
                Err(e) => Err((store, e)),
                Ok((part_numbers, part_sizes, total_size)) => {
                    let obj_rk = s3_object_row_key(b, key, 0);
                    let cur_live = match visible_value(store, obj_rk, commit_ts) {
                        None => None,
                        Some(v) => match decode_meta(v) {
                            Some(m) => if m.is_delete_marker { None } else { Some(m) },
                            None => None,
                        },
                    };
                    match eval_s3_write_cond(cond, cur_live) {
                        Err(e) => Err((store, e)),
                        Ok(()) => {
                            let meta = S3ObjectMeta {
                                key,
                                object_id: upload_id,
                                upload_id: Some(upload_id),
                                etag: final_etag,
                                size: total_size,
                                last_modified_us,
                                is_delete_marker: false,
                                part_numbers,
                                part_sizes,
                            };
                            let write_ops = s3_complete_write_ops(
                                b,
                                key,
                                upload_id,
                                cur_live,
                                staged,
                                meta,
                                encode_meta,
                            );
                            Ok((apply_ops(write_ops, store, commit_ts).0, meta))
                        }
                    }
                }
            }
        }
    }
}

/// Lower `CompleteMultipartUpload` at `snapshot` (`spec/19` line 171 and lines 188-206).
pub open spec fn lower_s3_complete_multipart(
    store_s: Store,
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
    snapshot: Timestamp,
) -> Result<(Txn, S3ObjectMeta), S3Error> {
    if snapshot < store_s.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else {
        match read_s3_bucket_version(store_s, b, snapshot) {
            None => Err(S3Error::NoSuchBucket),
            Some(b_mod) => {
                let uk = s3_upload_row_key(b, key, upload_id);
                match visible_record(store_s, uk, snapshot) {
                    None => Err(S3Error::NoSuchUpload),
                    Some(urec) => {
                        let staged = scan_range(store_s, s3_parts_range(b, upload_id), snapshot);
                        match validate_complete_parts_manifest(
                            b,
                            upload_id,
                            manifest,
                            staged,
                            decode_part,
                        ) {
                            Err(e) => Err(e),
                            Ok((part_numbers, part_sizes, total_size)) => {
                                let dk = description_key(b.tenant, b.objects_id);
                                let obj_rk = s3_object_row_key(b, key, 0);
                                let idx_k = s3_latest_key_index(b, key);
                                let old_rec = visible_record(store_s, obj_rk, snapshot);
                                let old_mod: Timestamp = match old_rec {
                                    Some(r) => r.mod_ts,
                                    None => 0,
                                };
                                let cur_live = match old_rec {
                                    None => None,
                                    Some(r) => match decode_meta(r.value) {
                                        Some(m) => if m.is_delete_marker { None } else { Some(m) },
                                        None => None,
                                    },
                                };
                                match eval_s3_write_cond(cond, cur_live) {
                                    Err(e) => Err(e),
                                    Ok(()) => {
                                        let meta = S3ObjectMeta {
                                            key,
                                            object_id: upload_id,
                                            upload_id: Some(upload_id),
                                            etag: final_etag,
                                            size: total_size,
                                            last_modified_us,
                                            is_delete_marker: false,
                                            part_numbers,
                                            part_sizes,
                                        };
                                        let cmps = seq![
                                            Compare::Point {
                                                key: dk,
                                                target: CompareTarget::ModVersion {
                                                    op: CompareOp::Equal,
                                                    expected_ts: b_mod,
                                                },
                                            },
                                            Compare::Point {
                                                key: uk,
                                                target: CompareTarget::ModVersion {
                                                    op: CompareOp::Equal,
                                                    expected_ts: urec.mod_ts,
                                                },
                                            },
                                            Compare::UnchangedSince {
                                                range: s3_parts_range(b, upload_id),
                                                snapshot,
                                            },
                                            Compare::Point {
                                                key: obj_rk,
                                                target: CompareTarget::ModVersion {
                                                    op: CompareOp::Equal,
                                                    expected_ts: old_mod,
                                                },
                                            },
                                        ];
                                        let write_ops = s3_complete_write_ops(
                                            b,
                                            key,
                                            upload_id,
                                            cur_live,
                                            staged,
                                            meta,
                                            encode_meta,
                                        );
                                        let is_cond = !(cond matches S3WriteCond::Unconditional);
                                        let fail_ops = if is_cond {
                                            seq![
                                                Op::RangeRead { range: point_range(dk), limit: Some(1) },
                                                Op::RangeRead { range: point_range(obj_rk), limit: Some(1) },
                                                Op::RangeRead { range: point_range(idx_k), limit: Some(1) },
                                                Op::RangeRead { range: point_range(uk), limit: Some(1) },
                                            ]
                                        } else {
                                            Seq::empty()
                                        };
                                        Ok((
                                            Txn {
                                                compares: cmps,
                                                success: write_ops,
                                                failure: fail_ops,
                                            },
                                            meta,
                                        ))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Swapping a non-refusing guard `g2` past `unch` preserves `eval_compares` across all outcomes (`AllTrue`, `SomeFalse`, `Refused`).
proof fn lemma_s3_complete_compares_eq_guarded(
    g0: Compare,
    g1: Compare,
    unch: Compare,
    g2: Compare,
    store: Store,
    ts: Timestamp,
)
    requires
        !(eval_single_compare(g0, store, ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(g1, store, ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(g2, store, ts) matches ComparesEval::Refused(_)),
    ensures
        eval_compares(seq![g0, g1, unch, g2], store, ts)
            == eval_compares(seq![g0, g1, g2] + seq![unch], store, ts),
{
    lemma_eval_compares_four(g0, g1, unch, g2, store, ts);
    lemma_eval_compares_four(g0, g1, g2, unch, store, ts);
    assert(seq![g0, g1, g2] + seq![unch] == seq![g0, g1, g2, unch]) by {
        assert(seq![g0, g1, g2] + seq![unch] =~= seq![g0, g1, g2, unch]);
    }
}

/// Build the Class 7 `StoreOp<S3ObjectMeta>` for `CompleteMultipartUpload` scanning `s3_parts_range(b, upload_id)`.
#[verifier::opaque]
spec fn s3_complete_store_op(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
) -> StoreOp<S3ObjectMeta> {
    StoreOp {
        reads: seq![ReadReq::Range(s3_parts_range(b, upload_id))],
        compute: |vals: Seq<ReadVal>|
            match vals[0] {
                ReadVal::Range(entries) => (
                    s3_complete_write_ops(
                        b, key, upload_id, cur_live, entries, meta, encode_meta,
                    ),
                    meta,
                ),
                _ => (Seq::empty(), meta),
            },
    }
}

/// Unfold the single-range `StoreOp` for `CompleteMultipartUpload`.
proof fn lemma_s3_complete_store_op_unfold(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    store_s: Store,
    snapshot: Timestamp,
    store_tau: Store,
    commit_ts: Timestamp,
)
    ensures
        ({
            let pr = s3_parts_range(b, upload_id);
            let op = s3_complete_store_op(b, key, upload_id, cur_live, meta, encode_meta);
            let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
            base.compares == seq![Compare::UnchangedSince { range: pr, snapshot }]
                && base.success
                    == s3_complete_write_ops(
                        b,
                        key,
                        upload_id,
                        cur_live,
                        scan_range(store_s, pr, snapshot),
                        meta,
                        encode_meta,
                    )
                && base.failure == Seq::<Op>::empty()
                && eval_read_reqs(op.reads, store_s, snapshot)
                    == seq![ReadVal::Range(scan_range(store_s, pr, snapshot))]
                && eval_read_reqs(op.reads, store_tau, commit_ts)
                    == seq![ReadVal::Range(scan_range(store_tau, pr, commit_ts))]
        }),
{
    reveal(s3_complete_store_op);
    let pr = s3_parts_range(b, upload_id);
    let op = s3_complete_store_op(b, key, upload_id, cur_live, meta, encode_meta);
    let empty_reqs = Seq::<ReadReq>::empty();
    assert(op.reads.subrange(1, 1) =~= empty_reqs);
    assert(unchanged_compares_for_reads(empty_reqs, snapshot) == Seq::<Compare>::empty());
    assert(eval_read_reqs(empty_reqs, store_s, snapshot) == Seq::<ReadVal>::empty());
    assert(eval_read_reqs(empty_reqs, store_tau, commit_ts) == Seq::<ReadVal>::empty());
    assert(unchanged_compares_for_reads(op.reads, snapshot)
        =~= seq![Compare::UnchangedSince { range: pr, snapshot }]);
    assert(eval_read_reqs(op.reads, store_s, snapshot)
        =~= seq![ReadVal::Range(scan_range(store_s, pr, snapshot))]);
    assert(eval_read_reqs(op.reads, store_tau, commit_ts)
        =~= seq![ReadVal::Range(scan_range(store_tau, pr, commit_ts))]);
}

/// Establish sortedness and range membership of `scan_range(store, s3_parts_range(b, upload_id), ts)` via `lemma_class_range_read` without revealing `s3_parts_range` in callers.
proof fn lemma_s3_staged_parts_scan_wf(
    store: Store,
    b: S3Bucket,
    upload_id: Seq<u8>,
    ts: Timestamp,
)
    requires
        store_wf(store),
        ts >= store.watermark,
    ensures
        crate::txn::scan_entries_sorted(scan_range(store, s3_parts_range(b, upload_id), ts)),
        forall|i: int|
            0 <= i < scan_range(store, s3_parts_range(b, upload_id), ts).len()
                ==> key_in_range(
                    (#[trigger] scan_range(store, s3_parts_range(b, upload_id), ts)[i]).0,
                    s3_parts_range(b, upload_id),
                ),
{
    reveal(s3_parts_range);
    lemma_class_range_read(
        store,
        s3_part_row_key(b, upload_id, 1),
        s3_part_row_key(b, upload_id, 10_001),
        ts,
        Seq::empty(),
    );
}

/// Apply `lemma_guarded_txn_refines` + `lemma_class_read_dependent_write` to the 4-compare `CompleteMultipartUpload` transaction without unfolding `lower_s3_complete_multipart` or `s3_complete_multipart_spec`.
proof fn lemma_s3_complete_txn_commits_unchanged(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    after: Store,
    responses: Seq<OpResponse>,
    txn: Txn,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    cur_live: Option<S3ObjectMeta>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    c0: Compare,
    c1: Compare,
    c3: Compare,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        !(eval_single_compare(c0, store_tau, commit_ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(c1, store_tau, commit_ts) matches ComparesEval::Refused(_)),
        !(eval_single_compare(c3, store_tau, commit_ts) matches ComparesEval::Refused(_)),
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store_tau, commit_ts).is_none(),
        apply_ops(txn.failure, store_tau, commit_ts).0 == store_tau,
        txn.compares == seq![
            c0,
            c1,
            Compare::UnchangedSince { range: s3_parts_range(b, upload_id), snapshot },
            c3,
        ],
        txn.success == s3_complete_write_ops(
            b,
            key,
            upload_id,
            cur_live,
            scan_range(store_s, s3_parts_range(b, upload_id), snapshot),
            meta,
            encode_meta,
        ),
        eval_txn(txn, store_tau, commit_ts) == (TxnExecResult::Committed {
            store: after,
            succeeded: true,
            responses,
        }),
    ensures
        eval_single_compare(c0, store_tau, commit_ts) == ComparesEval::AllTrue,
        eval_single_compare(c1, store_tau, commit_ts) == ComparesEval::AllTrue,
        eval_single_compare(c3, store_tau, commit_ts) == ComparesEval::AllTrue,
        scan_range(store_tau, s3_parts_range(b, upload_id), commit_ts)
            == scan_range(store_s, s3_parts_range(b, upload_id), snapshot),
        after == apply_ops(txn.success, store_tau, commit_ts).0,
{
    let op = s3_complete_store_op(b, key, upload_id, cur_live, meta, encode_meta);
    lemma_s3_complete_store_op_unfold(
        b, key, upload_id, cur_live, meta, encode_meta, store_s, snapshot, store_tau, commit_ts,
    );
    let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
    let guards = seq![c0, c1, c3];
    let guarded = Txn {
        compares: guards + base.compares,
        success: base.success,
        failure: txn.failure,
    };
    assert forall|i: int| 0 <= i < guards.len() implies !(eval_single_compare(
        #[trigger] guards[i],
        store_tau,
        commit_ts,
    ) matches ComparesEval::Refused(_)) by {}
    let unch = Compare::UnchangedSince { range: s3_parts_range(b, upload_id), snapshot };
    lemma_s3_complete_compares_eq_guarded(c0, c1, unch, c3, store_tau, commit_ts);
    lemma_eval_txn_compares_congruent(txn, guarded, store_tau, commit_ts);
    lemma_guarded_txn_refines(guards, base, guarded, store_tau, commit_ts);
    lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
    assert(eval_single_compare(guards[0], store_tau, commit_ts) == ComparesEval::AllTrue);
    assert(eval_single_compare(guards[1], store_tau, commit_ts) == ComparesEval::AllTrue);
    assert(eval_single_compare(guards[2], store_tau, commit_ts) == ComparesEval::AllTrue);
    assert(eval_read_reqs(op.reads, store_tau, commit_ts)[0]
        == eval_read_reqs(op.reads, store_s, snapshot)[0]);
}

/// Success-branch corollary for `CompleteMultipartUpload` via `lemma_s3_complete_txn_commits_unchanged` and `lemma_s3_complete_write_ops_effect`.
proof fn lemma_s3_complete_committed_true_refines(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    after: Store,
    responses: Seq<OpResponse>,
    txn: Txn,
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
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        forall|m: S3ObjectMeta| s3_meta_in_i64_bounds(m) ==> #[trigger] decode_meta(encode_meta(m)) == Some(m),
        match validate_complete_parts_manifest(
            b,
            upload_id,
            manifest,
            scan_range(store_s, s3_parts_range(b, upload_id), snapshot),
            decode_part,
        ) {
            Ok((_, part_sizes, total_size)) => {
                total_size <= i64::MAX as nat
                    && forall|k: int| 0 <= k < part_sizes.len() ==> (#[trigger] part_sizes[k]) <= i64::MAX as nat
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
        ) == Ok((txn, meta)),
        eval_txn(txn, store_tau, commit_ts) == (TxnExecResult::Committed {
            store: after,
            succeeded: true,
            responses,
        }),
    ensures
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
        ) == Ok((after, meta)),
        observe_multipart_lifecycle(
            after,
            b,
            key,
            upload_id,
            decode_upload,
            decode_meta,
            commit_ts,
        ) == S3MultipartLifecycle::Completed(meta),
{
    let dk = description_key(b.tenant, b.objects_id);
    let uk = s3_upload_row_key(b, key, upload_id);
    let obj_rk = s3_object_row_key(b, key, 0);
    let pr = s3_parts_range(b, upload_id);
    let staged = scan_range(store_s, pr, snapshot);
    let cur_live = match visible_record(store_s, obj_rk, snapshot) {
        None => None,
        Some(r) => match decode_meta(r.value) {
            Some(m) => if m.is_delete_marker { None } else { Some(m) },
            None => None,
        },
    };
    assert(s3_meta_in_i64_bounds(meta));
    assert(decode_meta(encode_meta(meta)) == Some(meta));
    let idx_k = s3_latest_key_index(b, key);
    let is_if_match = cond matches S3WriteCond::IfMatchEtag(_);
    let is_cond = !(cond matches S3WriteCond::Unconditional);
    let old_mod: Timestamp = match visible_record(store_s, obj_rk, snapshot) {
        Some(r) => r.mod_ts,
        None => 0,
    };
    lemma_s3_diagnostic_failure_outcome(
        dk, obj_rk, idx_k, Some(uk), old_mod, is_if_match, is_cond, txn, store_tau, commit_ts,
    );
    lemma_s3_staged_parts_scan_wf(store_s, b, upload_id, snapshot);
    lemma_s3_complete_write_ops_effect(
        b, key, upload_id, cur_live, staged, meta, encode_meta, decode_meta, decode_upload,
        store_tau, commit_ts,
    );
    lemma_metadata_compare_never_refuses(txn.compares[0], store_tau, commit_ts);
    lemma_metadata_compare_never_refuses(txn.compares[1], store_tau, commit_ts);
    lemma_metadata_compare_never_refuses(txn.compares[3], store_tau, commit_ts);
    lemma_s3_complete_txn_commits_unchanged(
        store_s, later, store_tau, after, responses, txn, b, key, upload_id, cur_live, meta,
        encode_meta, txn.compares[0], txn.compares[1], txn.compares[3], snapshot, commit_ts,
    );
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, uk, snapshot, commit_ts);
    lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);
}

/// Refinement and state-transition theorem for `CompleteMultipartUpload`: refines atomic `s3_complete_multipart_spec` at `commit_ts`, atomically transitions `(key, upload_id)` from `InProgress` to `Completed(meta)`, and classifies conditional failure races (`NoSuchBucket`, `NoSuchUpload`, retry `None`, `409` and `404`).
pub proof fn lemma_s3_complete_multipart_refines(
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
        forall|m: S3ObjectMeta| s3_meta_in_i64_bounds(m) ==> #[trigger] decode_meta(encode_meta(m)) == Some(m),
        match validate_complete_parts_manifest(
            b,
            upload_id,
            manifest,
            scan_range(store_s, s3_parts_range(b, upload_id), snapshot),
            decode_part,
        ) {
            Ok((_, part_sizes, total_size)) => {
                total_size <= i64::MAX as nat
                    && forall|k: int| 0 <= k < part_sizes.len() ==> (#[trigger] part_sizes[k]) <= i64::MAX as nat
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
                        let cur_obj_mod: Timestamp = match visible_record(store_tau, obj_rk, commit_ts) {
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
                                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                                    && visible_record(store_tau, uk, commit_ts).is_none()
                                                    ==> opt_err == Some(S3Error::NoSuchUpload))
                                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                                    && visible_record(store_tau, uk, commit_ts).is_some()
                                                    && cur_obj_mod == old_mod
                                                    ==> opt_err.is_none())
                                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                                    && visible_record(store_tau, uk, commit_ts).is_some()
                                                    && cur_obj_mod != old_mod && !is_if_match
                                                    ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                                && (visible_record(store_tau, dk, commit_ts).is_some()
                                                    && visible_record(store_tau, uk, commit_ts).is_some()
                                                    && cur_obj_mod != old_mod && is_if_match
                                                    ==> (
                                                        (visible_record(store_tau, s3_latest_key_index(b, key), commit_ts).is_some()
                                                            ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                                        && (visible_record(store_tau, s3_latest_key_index(b, key), commit_ts).is_none()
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
    if let Ok((txn, meta)) = lower_s3_complete_multipart(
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
    ) {
        let dk = description_key(b.tenant, b.objects_id);
        let uk = s3_upload_row_key(b, key, upload_id);
        let obj_rk = s3_object_row_key(b, key, 0);
        let idx_k = s3_latest_key_index(b, key);
        let is_if_match = cond matches S3WriteCond::IfMatchEtag(_);
        let is_cond = !(cond matches S3WriteCond::Unconditional);
        let old_mod: Timestamp = match visible_record(store_s, obj_rk, snapshot) {
            Some(r) => r.mod_ts,
            None => 0,
        };
        match eval_txn(txn, store_tau, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                lemma_s3_complete_committed_true_refines(
                    store_s, later, store_tau, after, responses, txn, meta, b, key, upload_id,
                    manifest, final_etag, last_modified_us, cond, encode_meta, decode_meta,
                    decode_upload, decode_part, snapshot, commit_ts,
                );
            }
            _ => {
                lemma_s3_diagnostic_failure_outcome(
                    dk, obj_rk, idx_k, Some(uk), old_mod, is_if_match, is_cond, txn, store_tau,
                    commit_ts,
                );
            }
        }
    }
}

/// Isolated helper: applying `AbortMultipartUpload`'s two success ops (`DeleteKey(uk)` + `DeleteRange(pr)`) leaves `uk` absent at `commit_ts >= t_first`.
proof fn lemma_s3_abort_ops_delete_uk(
    uk: RawKey,
    pr: KeyRange,
    store_before_first: Store,
    t_first: Timestamp,
    commit_ts: Timestamp,
)
    requires
        t_first < commit_ts,
        !key_in_range(uk, pr),
    ensures
        visible_record(
            apply_ops(seq![Op::DeleteKey { key: uk }, Op::DeleteRange { range: pr }], store_before_first, t_first).0,
            uk,
            commit_ts,
        ).is_none(),
{
    let o0 = Op::DeleteKey { key: uk };
    let o1 = Op::DeleteRange { range: pr };
    let ops = seq![o0, o1];
    assert(ops =~= seq![o0] + seq![o1]);
    let mid = apply_single_op(o0, store_before_first, t_first).0;
    let after = apply_single_op(o1, mid, t_first).0;
    lemma_apply_ops_concat(seq![o0], seq![o1], store_before_first, t_first);
    lemma_apply_ops_single(o0, store_before_first, t_first);
    lemma_apply_ops_single(o1, mid, t_first);
    assert(apply_ops(ops, store_before_first, t_first).0 == after);
    assert(mid.events.drop_last() =~= store_before_first.events);
    assert(after.events.drop_last() =~= mid.events);
    assert(visible_record(mid, uk, commit_ts).is_none());
}

/// Helper: Direction 1 of Abort/Complete mutual exclusion (Abort commits first ==> Complete fails).
proof fn lemma_s3_abort_first_blocks_complete(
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
{
    let uk = s3_upload_row_key(b, key, upload_id);
    let urec = visible_record(store_s, uk, snapshot).unwrap();
    lemma_visible_record_wf(store_s.events, uk, snapshot);
    assert(urec.mod_ts > 0);
    assert(complete_txn.compares.len() == 4);
    assert(complete_txn.compares[1] == Compare::Point {
        key: uk,
        target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: urec.mod_ts },
    });
    assert forall|i: int| 0 <= i < complete_txn.failure.len() implies match #[trigger] complete_txn.failure[i] {
        Op::RangeRead { .. } => true,
        _ => false,
    } by {}

    if let TxnExecResult::Committed { store: store_after_abort, succeeded: true, .. } =
        eval_txn(abort_txn, store_before_first, t_first)
    {
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
        lemma_s3_abort_ops_delete_uk(
            uk,
            s3_parts_range(b, upload_id),
            store_before_first,
            t_first,
            commit_ts,
        );
        assert(visible_record(store_after_abort, uk, commit_ts).is_none());
        lemma_range_reads_preserve_store(complete_txn.failure, store_after_abort, commit_ts);
        lemma_second_compare_false_leaves_store_unchanged(
            complete_txn,
            store_after_abort,
            commit_ts,
        );
    }
}

/// Key absence after `apply_ops` at `t_first` persists at any `commit_ts >= t_first`.
proof fn lemma_apply_ops_record_persists_to_later_ts(
    ops: Seq<Op>,
    store_before: Store,
    uk: RawKey,
    t_first: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_before),
        t_first > store_last_ts(store_before),
        t_first <= commit_ts,
    ensures
        visible_record(apply_ops(ops, store_before, t_first).0, uk, commit_ts)
            == visible_record(apply_ops(ops, store_before, t_first).0, uk, t_first),
{
    let store_after = apply_ops(ops, store_before, t_first).0;
    crate::txn::lemma_apply_ops_wf_and_ts(ops, store_before, t_first);
    let added = choose|added: Seq<StoreEvent>|
        store_after.events == store_before.events + added
            && forall|i: int| 0 <= i < added.len() ==> (#[trigger] added[i]).ts == t_first;
    assert(store_after.events.len() == 0 || store_after.events.last().ts <= t_first) by {
        if store_after.events.len() > 0 {
            if added.len() > 0 {
                assert(store_after.events.last() == added[added.len() - 1]);
            } else {
                assert(store_after.events =~= store_before.events);
            }
        }
    }
    crate::completeness::lemma_visible_at_capped_at_last_ts(
        store_after.events,
        uk,
        t_first,
        commit_ts,
    );
}

/// Helper: Direction 2 of Abort/Complete mutual exclusion (Complete commits first ==> Abort fails).
proof fn lemma_s3_complete_first_blocks_abort(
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
    let uk = s3_upload_row_key(b, key, upload_id);
    let obj_rk = s3_object_row_key(b, key, 0);
    let urec = visible_record(store_s, uk, snapshot).unwrap();
    lemma_visible_record_wf(store_s.events, uk, snapshot);
    assert(urec.mod_ts > 0);
    assert(abort_txn.compares.len() == 2);
    assert(abort_txn.compares[1] == Compare::Point {
        key: uk,
        target: CompareTarget::ModVersion { op: CompareOp::Equal, expected_ts: urec.mod_ts },
    });
    assert(abort_txn.failure == Seq::<Op>::empty());

    if let TxnExecResult::Committed { store: store_after_complete, succeeded: true, .. } =
        eval_txn(complete_txn, store_before_first, t_first)
    {
        let staged = scan_range(store_s, s3_parts_range(b, upload_id), snapshot);
        let cur_live = match visible_record(store_s, obj_rk, snapshot) {
            None => None,
            Some(r) => match decode_meta(r.value) {
                Some(m) => if m.is_delete_marker { None } else { Some(m) },
                None => None,
            },
        };
        lemma_s3_staged_parts_scan_wf(store_s, b, upload_id, snapshot);
        let ghost id_dec: spec_fn(Value) -> Option<S3ObjectMeta> = |_v: Value| Some(meta);
        let ghost dummy_upl: spec_fn(Value) -> Option<S3UploadRow> = |_v: Value| None;
        lemma_s3_complete_write_ops_effect(
            b, key, upload_id, cur_live, staged, meta, encode_meta, id_dec, dummy_upl,
            store_before_first, t_first,
        );
        lemma_apply_ops_record_persists_to_later_ts(
            complete_txn.success,
            store_before_first,
            uk,
            t_first,
            commit_ts,
        );
        assert(visible_record(store_after_complete, uk, commit_ts).is_none());
        lemma_empty_branch_valid(store_after_complete, commit_ts);
        lemma_second_compare_false_leaves_store_unchanged(
            abort_txn,
            store_after_complete,
            commit_ts,
        );
    }
}

/// Mutual-exclusion theorem (`spec/19` Multipart property): `AbortMultipartUpload` and `CompleteMultipartUpload` planned from the same snapshot are mutually exclusive in both commit orders (if `Abort` commits first, `Complete` fails without writing, and if `Complete` commits first, `Abort` fails without running `DeleteRange` on the completed object's parts).
pub proof fn lemma_s3_abort_and_complete_mutually_exclusive(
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
    lemma_s3_abort_first_blocks_complete(
        store_before_first, abort_txn, complete_txn, meta, b, key, upload_id, manifest,
        final_etag, last_modified_us, cond, encode_meta, decode_meta, decode_part, store_s,
        snapshot, t_first, commit_ts,
    );
    lemma_s3_complete_first_blocks_abort(
        store_before_first, abort_txn, complete_txn, meta, b, key, upload_id, manifest,
        final_etag, last_modified_us, cond, encode_meta, decode_meta, decode_part, store_s,
        snapshot, t_first, commit_ts,
    );
}

/// Whether `part_numbers` equals the consecutive sequence `[1, 2, ..., part_numbers.len()]` (`spec/19` line 301).
pub open spec fn part_numbers_consecutive_from_one(part_numbers: Seq<i64>) -> bool {
    forall|i: int| 0 <= i < part_numbers.len() ==> #[trigger] part_numbers[i] == i + 1
}

/// Step 5 (`GetPart`, `spec/19` lines 291-312): reads a part across `IN_PROGRESS` and `COMPLETED` uploads, rejecting non-consecutive completed uploads with `InvalidRequest`.
pub open spec fn s3_get_part_spec(
    store: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_number: i64,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    ts: Timestamp,
) -> Result<(S3MultipartStatus, S3PartRow), S3Error> {
    if ts < store.watermark {
        Err(S3Error::ServiceUnavailableCompacted)
    } else if read_s3_bucket_version(store, b, ts).is_none() {
        Err(S3Error::NoSuchBucket)
    } else if part_number < 1 || part_number > S3_MAX_PART_NUMBER {
        Err(S3Error::InvalidArgument)
    } else {
        match observe_multipart_lifecycle(store, b, key, upload_id, decode_upload, decode_meta, ts) {
            S3MultipartLifecycle::AbsentOrAborted => Err(S3Error::NoSuchUpload),
            S3MultipartLifecycle::InProgress(_) => {
                match visible_value(store, s3_part_row_key(b, upload_id, part_number), ts) {
                    None => Err(S3Error::NoSuchPart),
                    Some(pv) => match decode_part(pv) {
                        Some(part) => Ok((S3MultipartStatus::InProgress, part)),
                        None => Err(S3Error::InvalidRequest),
                    },
                }
            }
            S3MultipartLifecycle::Completed(meta) => {
                if !part_numbers_consecutive_from_one(meta.part_numbers) {
                    Err(S3Error::InvalidRequest)
                } else if part_number > meta.part_numbers.len() as i64 {
                    Err(S3Error::NoSuchPart)
                } else {
                    match visible_value(store, s3_part_row_key(b, upload_id, part_number), ts) {
                        None => Err(S3Error::NoSuchPart),
                        Some(pv) => match decode_part(pv) {
                            Some(part) => Ok((S3MultipartStatus::Completed, part)),
                            None => Err(S3Error::InvalidRequest),
                        },
                    }
                }
            }
        }
    }
}

/// Lowered `GetPart` snapshot plan (`spec/19` lines 294-307).
pub open spec fn lower_s3_get_part(
    store_s: Store,
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    part_number: i64,
    decode_upload: spec_fn(Value) -> Option<S3UploadRow>,
    decode_meta: spec_fn(Value) -> Option<S3ObjectMeta>,
    decode_part: spec_fn(Value) -> Option<S3PartRow>,
    snapshot: Timestamp,
) -> Result<(S3MultipartStatus, S3PartRow), S3Error> {
    match read_key_at_snapshot(store_s, description_key(b.tenant, b.objects_id), snapshot) {
        Err(_) => Err(S3Error::ServiceUnavailableCompacted),
        Ok(None) => Err(S3Error::NoSuchBucket),
        Ok(Some(_)) => {
            if part_number < 1 || part_number > S3_MAX_PART_NUMBER {
                Err(S3Error::InvalidArgument)
            } else {
                // Point-read `objects_uploads.<bucket>` first.
                match read_key_at_snapshot(store_s, s3_upload_row_key(b, key, upload_id), snapshot) {
                    Err(_) => Err(S3Error::ServiceUnavailableCompacted),
                    Ok(Some(urec)) => match decode_upload(urec.value) {
                        None => Err(S3Error::NoSuchUpload),
                        Some(_) => match read_key_at_snapshot(
                            store_s,
                            s3_part_row_key(b, upload_id, part_number),
                            snapshot,
                        ) {
                            Ok(Some(prec)) => match decode_part(prec.value) {
                                Some(part) => Ok((S3MultipartStatus::InProgress, part)),
                                None => Err(S3Error::InvalidRequest),
                            },
                            _ => Err(S3Error::NoSuchPart),
                        },
                    },
                    Ok(None) => {
                        // Fall back to index 3 `(key, upload_id)` and completed object row.
                        match read_key_at_snapshot(
                            store_s,
                            s3_completed_upload_index(b, key, upload_id),
                            snapshot,
                        ) {
                            Ok(Some(_)) => match read_key_at_snapshot(
                                store_s,
                                s3_object_row_key(b, key, 0),
                                snapshot,
                            ) {
                                Ok(Some(mrec)) => match decode_meta(mrec.value) {
                                    Some(meta) => {
                                        if meta.is_delete_marker
                                            || meta.upload_id != Some(upload_id)
                                        {
                                            Err(S3Error::NoSuchUpload)
                                        } else if !part_numbers_consecutive_from_one(
                                            meta.part_numbers,
                                        ) {
                                            Err(S3Error::InvalidRequest)
                                        } else if part_number > meta.part_numbers.len() as i64 {
                                            Err(S3Error::NoSuchPart)
                                        } else {
                                            match read_key_at_snapshot(
                                                store_s,
                                                s3_part_row_key(b, upload_id, part_number),
                                                snapshot,
                                            ) {
                                                Ok(Some(prec)) => match decode_part(prec.value) {
                                                    Some(part) => {
                                                        Ok((S3MultipartStatus::Completed, part))
                                                    }
                                                    None => Err(S3Error::InvalidRequest),
                                                },
                                                _ => Err(S3Error::NoSuchPart),
                                            }
                                        }
                                    }
                                    None => Err(S3Error::NoSuchUpload),
                                },
                                _ => Err(S3Error::NoSuchUpload),
                            },
                            _ => Err(S3Error::NoSuchUpload),
                        }
                    }
                }
            }
        }
    }
}

/// Refinement theorem for `GetPart`: `lower_s3_get_part` equals `s3_get_part_spec` across all `IN_PROGRESS`, `COMPLETED` (consecutive and non-consecutive) and `AbsentOrAborted` states.
pub proof fn lemma_s3_get_part_refines(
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
    lemma_s3_embeddings_injective_and_ordered(
        key,
        key,
        0,
        0,
        upload_id,
        upload_id,
        part_number,
        part_number,
        upload_id,
        upload_id,
        Seq::empty(),
        Seq::empty(),
    );
    lemma_class_point_read(store_s, description_key(b.tenant, b.objects_id), snapshot);
    lemma_class_point_read(store_s, s3_upload_row_key(b, key, upload_id), snapshot);
    lemma_class_point_read(store_s, s3_completed_upload_index(b, key, upload_id), snapshot);
    lemma_class_point_read(store_s, s3_object_row_key(b, key, 0), snapshot);
    lemma_class_point_read(store_s, s3_part_row_key(b, upload_id, part_number), snapshot);
}

} // verus!
