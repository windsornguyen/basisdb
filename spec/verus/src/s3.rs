//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Formal semantics and lowering refinement proofs for Amazon S3 core object
//! operations (`PutObject`, `GetObject`, `DeleteObject`, conditional requests
//! and multipart upload state machine) from specification 19.

use crate::completeness::{
    lemma_empty_branch_valid, lemma_pinned_mod_version_preserves_record,
    lemma_unchanged_since_preserves_range_scan,
};
use crate::embeddings::{
    embed_s3_object_version_key, embed_s3_part_key, embed_s3_upload_key,
    lemma_s3_embeddings_injective_and_ordered,
};
use crate::indexes::{
    catalog_key, description_key, index_key, lemma_dataset_key_disjointness, row_key,
};
use crate::keys::{encode_tuple_spec, lemma_encode_tuple_injective, tuple_canonical, tuple_valid, KeyValueSpec};
use crate::txn::{
    apply_ops, apply_put_event, apply_single_op, check_atomic_targets, check_unique_branch_writes,
    eval_compares, eval_single_compare, eval_txn, half_open_range, key_in_range,
    lemma_point_range_singleton, lemma_scan_range_ignores_future_events,
    lemma_scan_range_sound_and_complete, lemma_visible_at_ignores_future_events,
    lemma_visible_record_wf, op_point_write_key, point_range, read_key_at_snapshot,
    scan_entries_lookup, scan_range, store_last_ts, store_wf, visible_record, visible_value,
    Compare, CompareTarget, ComparesEval, KeyRange, LiveRecord, Op, OpResponse, RawKey, Store,
    StoreEvent, StoreEventKind, Timestamp, Txn, TxnExecResult,
};
use crate::value::{
    bytes_lt, lemma_bytes_lt_asymmetric, lemma_bytes_lt_irreflexive, CompareOp, Value,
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
    reveal(crate::indexes::row_key);
    reveal(s3_parts_range);
    let t_probe = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid1, p));
    let t_lo = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid2, 1));
    let t_hi = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid2, 10_001));

    assert(tuple_valid(t_probe) && tuple_valid(t_lo) && tuple_valid(t_hi));
    assert(tuple_canonical(t_probe) && tuple_canonical(t_lo) && tuple_canonical(t_hi));
    crate::keys::lemma_encode_tuple_strictly_monotone(t_lo, t_probe);
    crate::keys::lemma_encode_tuple_strictly_monotone(t_probe, t_hi);
    lemma_encode_tuple_injective(t_lo, t_probe);
    lemma_bytes_lt_irreflexive(oid1);
    lemma_bytes_lt_irreflexive(oid2);

    reveal_with_fuel(crate::keys::tuple_lt, 7);
    assert(t_probe.subrange(1, 6).subrange(1, 5).subrange(1, 4).subrange(1, 3)
        =~= embed_s3_part_key(oid1, p));
    assert(t_lo.subrange(1, 6).subrange(1, 5).subrange(1, 4).subrange(1, 3)
        =~= embed_s3_part_key(oid2, 1));
    assert(t_hi.subrange(1, 6).subrange(1, 5).subrange(1, 4).subrange(1, 3)
        =~= embed_s3_part_key(oid2, 10_001));
    assert(embed_s3_part_key(oid1, p).subrange(1, 2) =~= seq![KeyValueSpec::Int(p)]);
    assert(embed_s3_part_key(oid2, 1).subrange(1, 2) =~= seq![KeyValueSpec::Int(1)]);
    assert(embed_s3_part_key(oid2, 10_001).subrange(1, 2) =~= seq![KeyValueSpec::Int(10_001)]);
    assert(embed_s3_part_key(oid1, p).subrange(1, 2).subrange(1, 1)
        =~= Seq::<KeyValueSpec>::empty());
    assert(embed_s3_part_key(oid2, 1).subrange(1, 2).subrange(1, 1)
        =~= Seq::<KeyValueSpec>::empty());
    assert(embed_s3_part_key(oid2, 10_001).subrange(1, 2).subrange(1, 1)
        =~= Seq::<KeyValueSpec>::empty());

    if bytes_lt(oid2, oid1) && bytes_lt(oid1, oid2) {
        lemma_bytes_lt_asymmetric(oid2, oid1);
    }
    if t_lo == t_probe {
        assert(t_lo[4] == t_probe[4] && t_lo[5] == t_probe[5]);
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

    // Prove `t_upl` cannot lie in `[t_lo, t_hi)` because `uploads_id != parts_id` at component 2!
    if key_in_range(encode_tuple_spec(t_upl), s3_parts_range(b, oid)) {
        crate::keys::lemma_encode_tuple_strictly_monotone(t_lo, t_upl);
        crate::keys::lemma_encode_tuple_strictly_monotone(t_upl, t_hi);
        if encode_tuple_spec(t_upl) == encode_tuple_spec(t_lo) {
            lemma_encode_tuple_injective(t_upl, t_lo);
            assert(t_upl[2] == KeyValueSpec::Int(b.uploads_id) && t_lo[2] == KeyValueSpec::Int(b.parts_id));
        } else {
            reveal_with_fuel(crate::keys::tuple_lt, 4);
            assert(crate::keys::tuple_lt(t_lo, t_upl));
            assert(crate::keys::tuple_lt(t_upl, t_hi));
            assert(b.parts_id < b.uploads_id && b.uploads_id < b.parts_id);
        }
    }
}

// ============================================================================
// 2. Conditional Request Evaluation (`GetObject`, `PutObject`, `DeleteObject`)
// ============================================================================

/// Evaluate `GetObject` / `HeadObject` conditional headers with S3 precedence (`spec/19` lines 228-235).
pub open spec fn eval_s3_read_conds(meta: S3ObjectMeta, conds: S3ReadConds) -> Result<(), S3Error> {
    let lm_sec = meta.last_modified_us / 1_000_000;
    // `If-Match` takes precedence over `If-Unmodified-Since`.
    let step1: Result<(), S3Error> = match conds.if_match {
        Some(expected_etag) => {
            if meta.etag == expected_etag {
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
                    if meta.etag != none_etag {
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
                                    match visible_value(
                                        store,
                                        s3_part_row_key(b, meta.object_id, 1),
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
                                    match read_key_at_snapshot(
                                        store_s,
                                        s3_part_row_key(b, meta.object_id, 1),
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
}

/// Build the opaque success-branch write list for `PutObject`.
#[verifier::opaque]
pub open spec fn s3_put_write_ops(
    b: S3Bucket,
    new_meta: S3ObjectMeta,
    payload: Seq<u8>,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
    encode_part: spec_fn(S3PartRow) -> Value,
) -> Seq<Op> {
    let obj_rk = s3_object_row_key(b, new_meta.key, 0);
    let idx_k = s3_latest_key_index(b, new_meta.key);
    if new_meta.size > 0 {
        let part = S3PartRow { etag: new_meta.etag, data: payload };
        seq![
            Op::Put { key: obj_rk, value: encode_meta(new_meta) },
            Op::Put { key: idx_k, value: Value::Str(new_meta.key) },
            Op::Put { key: s3_part_row_key(b, new_meta.object_id, 1), value: encode_part(part) },
        ]
    } else {
        seq![
            Op::Put { key: obj_rk, value: encode_meta(new_meta) },
            Op::Put { key: idx_k, value: Value::Str(new_meta.key) },
        ]
    }
}

/// Branch-validity helper for `s3_put_write_ops`.
proof fn lemma_s3_put_write_ops_valid(
    b: S3Bucket,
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
        check_unique_branch_writes(s3_put_write_ops(b, new_meta, payload, encode_meta, encode_part))
            .is_none(),
        check_atomic_targets(
            s3_put_write_ops(b, new_meta, payload, encode_meta, encode_part),
            store_tau,
            commit_ts,
        )
        .is_none(),
{
    reveal(s3_put_write_ops);
    let ops = s3_put_write_ops(b, new_meta, payload, encode_meta, encode_part);
    lemma_s3_three_dataset_keys_disjoint(b, new_meta.key, 0, new_meta.object_id, 1, Seq::empty());
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
        && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {}
    assert forall|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len()
            && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
        Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
        _ => false,
    } by {}
    reveal_with_fuel(check_atomic_targets, 4);
    if ops.len() == 2 {
        assert(ops.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    } else {
        assert(ops.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    }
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
                let write_ops = s3_put_write_ops(b, new_meta, payload, encode_meta, encode_part);
                Ok(apply_ops(write_ops, store, commit_ts).0)
            }
        }
    }
}

/// Lowered plan for `PutObject`: either fails pre-commit at `snapshot` or runs `txn` (whose failure branch classifies `409` vs `404` on `If-Match`).
pub enum S3LoweredPlan {
    PreCommitError(S3Error),
    RunTxn { txn: Txn, is_if_match: bool, is_conditional: bool },
}

/// Map a committed `TxnExecResult` of `S3LoweredPlan::RunTxn` to an S3 API outcome (`Ok(store)` or `Err(S3Error)`).
pub open spec fn interpret_s3_txn_outcome(
    res: TxnExecResult,
    is_if_match: bool,
    is_conditional: bool,
) -> Result<Store, (Store, Option<S3Error>)> {
    match res {
        TxnExecResult::Committed { store: after, succeeded: true, .. } => Ok(after),
        TxnExecResult::Committed { store: after, succeeded: false, responses } => {
            if !is_conditional {
                // Unconditional write lost a race: coordinator retries at a fresh snapshot (`None` = retryable conflict).
                Err((after, None))
            } else if !is_if_match {
                // `If-None-Match: *` lost a race: returns `409 ConditionalRequestConflict` (`spec/19` line 196).
                Err((after, Some(S3Error::ConditionalRequestConflict)))
            } else {
                // `If-Match` failure branch read `latest_key` index (`spec/19` lines 203-206):
                // non-empty means a live replacement won (`409`), empty means a delete won (`404 NoSuchKey`).
                match if responses.len() > 0 { Some(responses[0]) } else { None } {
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
                        let write_ops =
                            s3_put_write_ops(b, new_meta, payload, encode_meta, encode_part);
                        let b_cmp = Compare::Point {
                            key: description_key(b.tenant, b.objects_id),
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
                        let fail_ops = if is_if_match {
                            seq![Op::RangeRead { range: point_range(idx_k), limit: Some(1) }]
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
                        }
                    }
                }
            }
        }
    }
}

/// Isolated helper characterizing the single-`RangeRead(point_range(idx_k), Some(1))` failure branch used by `If-Match` in S3 `PutObject` and `DeleteObject`.
proof fn lemma_point_range_read_branch(idx_k: RawKey, store_tau: Store, commit_ts: Timestamp)
    ensures
        ({
            let ops = seq![Op::RangeRead { range: point_range(idx_k), limit: Some(1) }];
            let (after, resps) = apply_ops(ops, store_tau, commit_ts);
            check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, store_tau, commit_ts).is_none()
                && after == store_tau
                && resps.len() == 1
                && match resps[0] {
                    OpResponse::Range { entries, .. } => {
                        (entries.len() > 0) <==> visible_record(store_tau, idx_k, commit_ts).is_some()
                    }
                    _ => false,
                }
        }),
{
    let ops = seq![Op::RangeRead { range: point_range(idx_k), limit: Some(1) }];
    assert(check_unique_branch_writes(ops).is_none()) by {
        assert forall|i: int, j: int|
            0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
            && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {}
        assert forall|i: int, j: int|
            0 <= i < ops.len() && 0 <= j < ops.len()
                && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
            _ => false,
        } by {}
    }
    reveal_with_fuel(check_atomic_targets, 2);
    reveal_with_fuel(apply_ops, 2);
    assert(ops.subrange(1, 1) =~= Seq::<Op>::empty());
    lemma_scan_range_sound_and_complete(store_tau.events, point_range(idx_k), commit_ts, idx_k);
    lemma_point_range_singleton(idx_k, idx_k);
    let scanned = scan_range(store_tau, point_range(idx_k), commit_ts);
    if visible_record(store_tau, idx_k, commit_ts).is_some() {
        assert(scan_entries_lookup(scanned, idx_k).is_some());
        assert(scanned.len() > 0);
        assert(crate::txn::apply_scan_limit(scanned, Some(1)).0.len() > 0);
    } else {
        if scanned.len() > 0 {
            let k0 = scanned[0].0;
            lemma_scan_range_sound_and_complete(
                store_tau.events,
                point_range(idx_k),
                commit_ts,
                k0,
            );
            lemma_point_range_singleton(idx_k, k0);
            assert(scan_entries_lookup(scanned, k0) == Some(scanned[0].1));
            assert(k0 == idx_k);
        }
        assert(scanned.len() == 0);
        assert(crate::txn::apply_scan_limit(scanned, Some(1)).0.len() == 0);
    }
}

/// Refinement theorem for `PutObject` across `Unconditional`, `If-None-Match: *`, `If-None-Match: <ETag>` (`501`), and `If-Match: <ETag>` (including failure-branch `409` vs `404` classification!).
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
            S3LoweredPlan::RunTxn { txn, is_if_match, is_conditional } => {
                let res = eval_txn(txn, store_tau, commit_ts);
                match interpret_s3_txn_outcome(res, is_if_match, is_conditional) {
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
                            && (is_if_match
                                && visible_record(store_tau, description_key(b.tenant, b.objects_id), commit_ts).is_some()
                                ==> (
                                    (visible_record(store_tau, s3_latest_key_index(b, new_meta.key), commit_ts).is_some()
                                        ==> opt_err == Some(S3Error::ConditionalRequestConflict))
                                    && (visible_record(store_tau, s3_latest_key_index(b, new_meta.key), commit_ts).is_none()
                                        ==> opt_err == Some(S3Error::NoSuchKey))
                                ))
                    }
                }
            }
        },
{
    if let S3LoweredPlan::RunTxn { txn, is_if_match, is_conditional } = lower_s3_put_object(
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
        let idx_k = s3_latest_key_index(b, new_meta.key);
        lemma_s3_put_write_ops_valid(
            b,
            new_meta,
            payload,
            encode_meta,
            encode_part,
            store_tau,
            commit_ts,
        );
        if is_if_match {
            lemma_point_range_read_branch(idx_k, store_tau, commit_ts);
        } else {
            lemma_empty_branch_valid(store_tau, commit_ts);
        }
        assert(!(eval_compares(txn.compares, store_tau, commit_ts) matches ComparesEval::Refused(_))) by {
            reveal_with_fuel(eval_compares, 3);
            assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
            assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        }

        let res = eval_txn(txn, store_tau, commit_ts);
        match res {
            TxnExecResult::Committed { succeeded: true, .. } => {
                reveal_with_fuel(eval_compares, 3);
                assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
                assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
                let dk = description_key(b.tenant, b.objects_id);
                let obj_rk = s3_object_row_key(b, new_meta.key, 0);
                assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
                assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
                lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
                lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);
            }
            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                assert(after == store_tau);
            }
            TxnExecResult::Refused { .. } => {}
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
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
        && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {}
    assert forall|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len()
            && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
        Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
        _ => false,
    } by {}
    reveal_with_fuel(check_atomic_targets, 5);
    if ops.len() == 2 {
        assert(ops.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    } else if ops.len() == 3 {
        assert(ops.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
    } else {
        assert(ops.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
            =~= Seq::<Op>::empty());
    }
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
                        let del_ops = s3_delete_write_ops(b, key, cur_row);
                        let b_cmp = Compare::Point {
                            key: description_key(b.tenant, b.objects_id),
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
                            seq![Op::RangeRead { range: point_range(idx_k), limit: Some(1) }]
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
    reveal(s3_parts_range);
    let t_obj = crate::indexes::row_tuple(b.tenant, b.objects_id, embed_s3_object_version_key(key, 0));
    let t_idx1 = crate::indexes::index_tuple(b.tenant, b.objects_id, 1, seq![KeyValueSpec::Str(key)]);
    let t_idx3 = crate::indexes::index_tuple(b.tenant, b.objects_id, 3, seq![KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)]);
    let t_lo = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 1));
    let t_hi = crate::indexes::row_tuple(b.tenant, b.parts_id, embed_s3_part_key(oid, 10_001));
    assert(tuple_valid(t_obj) && tuple_valid(t_idx1) && tuple_valid(t_idx3) && tuple_valid(t_lo) && tuple_valid(t_hi));

    if key_in_range(encode_tuple_spec(t_obj), s3_parts_range(b, oid)) {
        crate::keys::lemma_encode_tuple_strictly_monotone(t_lo, t_obj);
        crate::keys::lemma_encode_tuple_strictly_monotone(t_obj, t_hi);
        if encode_tuple_spec(t_obj) == encode_tuple_spec(t_lo) {
            lemma_encode_tuple_injective(t_obj, t_lo);
            assert(t_obj[2] != t_lo[2]);
        } else {
            reveal_with_fuel(crate::keys::tuple_lt, 4);
            assert(b.parts_id < b.objects_id && b.objects_id < b.parts_id);
        }
    }
    if key_in_range(encode_tuple_spec(t_idx1), s3_parts_range(b, oid)) {
        crate::keys::lemma_encode_tuple_strictly_monotone(t_lo, t_idx1);
        crate::keys::lemma_encode_tuple_strictly_monotone(t_idx1, t_hi);
        if encode_tuple_spec(t_idx1) == encode_tuple_spec(t_lo) {
            lemma_encode_tuple_injective(t_idx1, t_lo);
            assert(t_idx1[2] != t_lo[2]);
        } else {
            reveal_with_fuel(crate::keys::tuple_lt, 4);
            assert(b.parts_id < b.objects_id && b.objects_id < b.parts_id);
        }
    }
    if key_in_range(encode_tuple_spec(t_idx3), s3_parts_range(b, oid)) {
        crate::keys::lemma_encode_tuple_strictly_monotone(t_lo, t_idx3);
        crate::keys::lemma_encode_tuple_strictly_monotone(t_idx3, t_hi);
        if encode_tuple_spec(t_idx3) == encode_tuple_spec(t_lo) {
            lemma_encode_tuple_injective(t_idx3, t_lo);
            assert(t_idx3[2] != t_lo[2]);
        } else {
            reveal_with_fuel(crate::keys::tuple_lt, 4);
            assert(b.parts_id < b.objects_id && b.objects_id < b.parts_id);
        }
    }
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
            S3LoweredPlan::RunTxn { txn, is_if_match, is_conditional } => {
                let res = eval_txn(txn, store_tau, commit_ts);
                match interpret_s3_txn_outcome(res, is_if_match, is_conditional) {
                    Ok(after) => {
                        s3_delete_object_spec(store_tau, b, key, cond, decode_meta, commit_ts)
                            == Ok(after)
                    }
                    Err((after, _)) => after == store_tau,
                }
            }
        },
{
    if let S3LoweredPlan::RunTxn { txn, is_if_match, is_conditional } =
        lower_s3_delete_object(store_s, b, key, cond, decode_meta, snapshot)
    {
        let obj_rk = s3_object_row_key(b, key, 0);
        let cur_row = match visible_record(store_s, obj_rk, snapshot) {
            None => None,
            Some(r) => decode_meta(r.value),
        };
        let (oid, uid) = match cur_row {
            Some(m) => (m.object_id, match m.upload_id { Some(u) => u, None => Seq::empty() }),
            None => (Seq::empty(), Seq::empty()),
        };
        let idx_k = s3_latest_key_index(b, key);
        lemma_s3_delete_write_ops_valid(b, key, cur_row, store_tau, commit_ts);
        if is_conditional {
            lemma_point_range_read_branch(idx_k, store_tau, commit_ts);
        } else {
            lemma_empty_branch_valid(store_tau, commit_ts);
        }
        assert(!(eval_compares(txn.compares, store_tau, commit_ts) matches ComparesEval::Refused(_))) by {
            reveal_with_fuel(eval_compares, 3);
            assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
            assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        }

        match eval_txn(txn, store_tau, commit_ts) {
            TxnExecResult::Committed { succeeded: true, .. } => {
                reveal_with_fuel(eval_compares, 3);
                assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
                assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
                let dk = description_key(b.tenant, b.objects_id);
                assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
                assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
                lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
                lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);
            }
            TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                assert(after == store_tau);
            }
            TxnExecResult::Refused { .. } => {}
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

/// Step 1 (`CreateMultipartUpload`): `Create` class (`CreateVersion(upload_row) == 0`).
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
                    ],
                    success: seq![Op::Put { key: uk, value: encode_upload(urow) }],
                    failure: Seq::empty(),
                })
            }
        }
    }
}

/// Refinement theorem for `CreateMultipartUpload`: commits if and only if the bucket description is unchanged and `(key, upload_id)` was absent, transitioning the upload to `InProgress`.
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
                TxnExecResult::Committed { store: after, succeeded: true, .. } => {
                    read_s3_bucket_version(store_tau, b, commit_ts).is_some()
                        && visible_record(store_tau, s3_upload_row_key(b, urow.key, urow.upload_id), commit_ts).is_none()
                        && observe_multipart_lifecycle(
                            after,
                            b,
                            urow.key,
                            urow.upload_id,
                            decode_upload,
                            decode_meta,
                            commit_ts,
                        ) == S3MultipartLifecycle::InProgress(urow)
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { .. } => false,
            },
        },
{
    if let Ok(txn) = lower_s3_create_multipart(store_s, b, urow, encode_upload, snapshot) {
        let uk = s3_upload_row_key(b, urow.key, urow.upload_id);
        crate::completeness::lemma_single_op_branch_unique(Op::Put {
            key: uk,
            value: encode_upload(urow),
        });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 3);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
        assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let dk = description_key(b.tenant, b.objects_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            if let Some(urec) = visible_record(store_tau, uk, commit_ts) {
                lemma_visible_record_wf(store_tau.events, uk, commit_ts);
                assert(urec.create_ts > 0);
            }
            assert(after.events.drop_last() =~= store_tau.events);
            assert(visible_value(after, uk, commit_ts) == Some(encode_upload(urow)));
        }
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
        lemma_dataset_key_disjointness(
            b.tenant,
            b.parts_id,
            1,
            Seq::empty(),
            Seq::empty(),
            Seq::empty(),
            embed_s3_part_key(upload_id, part_number),
            embed_s3_part_key(upload_id, other_part_num),
            Seq::empty(),
            Seq::empty(),
        );
        if other_part_num != part_number {
            assert(embed_s3_part_key(upload_id, part_number)[1]
                != embed_s3_part_key(upload_id, other_part_num)[1]);
            assert(pk != opk);
        }

        crate::completeness::lemma_single_op_branch_unique(Op::Put {
            key: pk,
            value: encode_part(part),
        });
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 3);
        reveal_with_fuel(check_atomic_targets, 2);
        reveal_with_fuel(apply_ops, 2);
        assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
        assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            let dk = description_key(b.tenant, b.objects_id);
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, uk, snapshot, commit_ts);
            assert(after.events.drop_last() =~= store_tau.events);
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
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, part_num, upload_id);
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, other_oid, other_part_num, upload_id);
        lemma_s3_part_in_parts_range_iff(b, upload_id, part_num, upload_id);
        lemma_s3_part_in_parts_range_iff(b, other_oid, other_part_num, upload_id);

        assert(check_unique_branch_writes(txn.success).is_none()) by {
            assert forall|i: int, j: int|
                0 <= i < j < txn.success.len() implies !(op_point_write_key(#[trigger] txn.success[i]).is_some()
                && op_point_write_key(txn.success[i]) == op_point_write_key(#[trigger] txn.success[j])) by {}
            assert forall|i: int, j: int|
                0 <= i < txn.success.len() && 0 <= j < txn.success.len()
                    && op_point_write_key(#[trigger] txn.success[i]).is_some() implies !match #[trigger] txn.success[j] {
                Op::DeleteRange { range } => key_in_range(op_point_write_key(txn.success[i]).unwrap(), range),
                _ => false,
            } by {}
        }
        lemma_empty_branch_valid(store_tau, commit_ts);
        reveal_with_fuel(eval_compares, 3);
        reveal_with_fuel(check_atomic_targets, 3);
        reveal_with_fuel(apply_ops, 3);
        assert(txn.compares.subrange(1, 2) =~= seq![txn.compares[1]]);
        assert(txn.compares.subrange(1, 2).subrange(1, 1) =~= Seq::<Compare>::empty());
        assert(txn.success.subrange(1, 2) =~= seq![txn.success[1]]);
        assert(txn.success.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());

        if let TxnExecResult::Committed { store: after, succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            reveal_with_fuel(crate::txn::visible_at, 3);
            let mid = apply_single_op(txn.success[0], store_tau, commit_ts).0;
            assert(mid.events.drop_last() =~= store_tau.events);
            assert(after.events.drop_last() =~= mid.events);
            assert(!key_in_range(uk, s3_parts_range(b, upload_id)));
            assert(key_in_range(
                s3_part_row_key(b, upload_id, part_num),
                s3_parts_range(b, upload_id),
            ));
            assert(!key_in_range(
                s3_part_row_key(b, other_oid, other_part_num),
                s3_parts_range(b, upload_id),
            ));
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

/// Manifest validation enforces non-empty strictly ascending part numbers in `1..=10,000` and non-final part size `>= 5 MiB`.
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
{
    reveal(validate_complete_parts_manifest);
}

/// Build the opaque success-branch write list for `CompleteMultipartUpload`.
#[verifier::opaque]
pub open spec fn s3_complete_write_ops(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
    meta: S3ObjectMeta,
    encode_meta: spec_fn(S3ObjectMeta) -> Value,
) -> Seq<Op> {
    seq![
        Op::Put { key: s3_object_row_key(b, key, 0), value: encode_meta(meta) },
        Op::Put { key: s3_latest_key_index(b, key), value: Value::Str(key) },
        Op::Put { key: s3_completed_upload_index(b, key, upload_id), value: Value::Str(upload_id) },
        Op::DeleteKey { key: s3_upload_row_key(b, key, upload_id) },
    ]
}

/// Branch-validity and lifecycle post-state helper for `s3_complete_write_ops`.
proof fn lemma_s3_complete_write_ops_effect(
    b: S3Bucket,
    key: Seq<u8>,
    upload_id: Seq<u8>,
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
    ensures
        ({
            let ops = s3_complete_write_ops(b, key, upload_id, meta, encode_meta);
            let after = apply_ops(ops, store_tau, commit_ts).0;
            check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, store_tau, commit_ts).is_none()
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
    reveal(s3_complete_write_ops);
    let ops = s3_complete_write_ops(b, key, upload_id, meta, encode_meta);
    lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
    assert(check_unique_branch_writes(ops).is_none()) by {
        assert forall|i: int, j: int|
            0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
            && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {}
        assert forall|i: int, j: int|
            0 <= i < ops.len() && 0 <= j < ops.len()
                && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
            _ => false,
        } by {}
    }
    reveal_with_fuel(check_atomic_targets, 5);
    assert(ops.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
        =~= Seq::<Op>::empty());

    let after = apply_ops(ops, store_tau, commit_ts).0;
    reveal_with_fuel(apply_ops, 5);
    reveal_with_fuel(crate::txn::visible_at, 5);
    let m1 = apply_single_op(ops[0], store_tau, commit_ts).0;
    let m2 = apply_single_op(ops[1], m1, commit_ts).0;
    let m3 = apply_single_op(ops[2], m2, commit_ts).0;
    let m4 = apply_single_op(ops[3], m3, commit_ts).0;
    assert(ops.subrange(1, 4) =~= seq![ops[1], ops[2], ops[3]]);
    assert(ops.subrange(1, 4).subrange(1, 3) =~= seq![ops[2], ops[3]]);
    assert(ops.subrange(1, 4).subrange(1, 3).subrange(1, 2) =~= seq![ops[3]]);
    assert(after == m4);
    assert(m4.events.drop_last() =~= m3.events);
    assert(m3.events.drop_last() =~= m2.events);
    assert(m2.events.drop_last() =~= m1.events);
    assert(m1.events.drop_last() =~= store_tau.events);

    let uk = s3_upload_row_key(b, key, upload_id);
    let obj_rk = s3_object_row_key(b, key, 0);
    assert(visible_value(after, uk, commit_ts).is_none());
    assert(visible_value(after, s3_completed_upload_index(b, key, upload_id), commit_ts)
        == Some(Value::Str(upload_id)));
    assert(visible_value(after, obj_rk, commit_ts) == Some(encode_meta(meta)));
}

/// Step 4 (`CompleteMultipartUpload`): validates manifest against staged parts scan, enforces `UnchangedSince` on `s3_parts_range(b, upload_id)`, writes completed object row (`object_id = upload_id`, `upload_id = Some(upload_id)`), `latest_key` index 1 and `(key, upload_id)` index 3, and deletes `upload_row` (`spec/19` line 171).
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
                            let write_ops =
                                s3_complete_write_ops(b, key, upload_id, meta, encode_meta);
                            Ok((apply_ops(write_ops, store, commit_ts).0, meta))
                        }
                    }
                }
            }
        }
    }
}

/// Lower `CompleteMultipartUpload` at `snapshot` (`spec/19` line 171).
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
                                let obj_rk = s3_object_row_key(b, key, 0);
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
                                            meta,
                                            encode_meta,
                                        );
                                        Ok((
                                            Txn {
                                                compares: cmps,
                                                success: write_ops,
                                                failure: Seq::empty(),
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

/// Refinement and state-transition theorem for `CompleteMultipartUpload`: refines atomic `s3_complete_multipart_spec` at `commit_ts` and atomically transitions `(key, upload_id)` from `InProgress` to `Completed(meta)`!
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
        forall|m: S3ObjectMeta| #[trigger] decode_meta(encode_meta(m)) == Some(m),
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
                    Ok((txn, meta)) => match eval_txn(txn, store_tau, commit_ts) {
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
                        TxnExecResult::Committed { store: after, succeeded: false, .. }
                        | TxnExecResult::Refused { store: after, .. } => after == store_tau,
                    },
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
        assert(decode_meta(encode_meta(meta)) == Some(meta));
        lemma_s3_complete_write_ops_effect(
            b,
            key,
            upload_id,
            meta,
            encode_meta,
            decode_meta,
            decode_upload,
            store_tau,
            commit_ts,
        );
        lemma_empty_branch_valid(store_tau, commit_ts);

        if let TxnExecResult::Committed { succeeded: true, .. } =
            eval_txn(txn, store_tau, commit_ts)
        {
            reveal_with_fuel(eval_compares, 5);
            assert(txn.compares.subrange(1, 4)[0] == txn.compares[1]);
            assert(txn.compares.subrange(1, 4).subrange(1, 3)[0] == txn.compares[2]);
            assert(txn.compares.subrange(1, 4).subrange(1, 3).subrange(1, 2)[0]
                == txn.compares[3]);
            assert(txn.compares.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
                =~= Seq::<Compare>::empty());
            assert(eval_single_compare(txn.compares[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[1], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[2], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_single_compare(txn.compares[3], store_tau, commit_ts) == ComparesEval::AllTrue);

            let dk = description_key(b.tenant, b.objects_id);
            let uk = s3_upload_row_key(b, key, upload_id);
            let obj_rk = s3_object_row_key(b, key, 0);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, dk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, uk, snapshot, commit_ts);
            lemma_pinned_mod_version_preserves_record(store_s, later, store_tau, obj_rk, snapshot, commit_ts);

            lemma_unchanged_since_preserves_range_scan(
                store_tau.events,
                s3_parts_range(b, upload_id),
                snapshot,
                commit_ts,
            );
            lemma_scan_range_ignores_future_events(
                store_s.events,
                later,
                s3_parts_range(b, upload_id),
                snapshot,
            );
            assert(scan_range(store_tau, s3_parts_range(b, upload_id), commit_ts)
                == scan_range(store_s, s3_parts_range(b, upload_id), snapshot));
        }
    }
}

/// Mutual-exclusion theorem (`spec/19` Multipart property): if `AbortMultipartUpload` committed at `t_abort`, a racing `CompleteMultipartUpload` planned from an earlier snapshot `snapshot < t_abort` cannot succeed at `commit_ts > t_abort` (never producing a torn object).
pub proof fn lemma_s3_abort_and_complete_mutually_exclusive(
    store_before_abort: Store,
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
    t_abort: Timestamp,
    commit_ts: Timestamp,
)
    requires
        s3_bucket_wf(b),
        store_wf(store_s),
        store_wf(store_before_abort),
        snapshot < t_abort,
        t_abort < commit_ts,
        t_abort > store_last_ts(store_before_abort),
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
        match eval_txn(abort_txn, store_before_abort, t_abort) {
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

    assert(check_unique_branch_writes(abort_txn.success).is_none()) by {
        lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
        assert forall|i: int, j: int|
            0 <= i < j < abort_txn.success.len() implies !(op_point_write_key(#[trigger] abort_txn.success[i]).is_some()
            && op_point_write_key(abort_txn.success[i]) == op_point_write_key(#[trigger] abort_txn.success[j])) by {}
        assert forall|i: int, j: int|
            0 <= i < abort_txn.success.len() && 0 <= j < abort_txn.success.len()
                && op_point_write_key(#[trigger] abort_txn.success[i]).is_some() implies !match #[trigger] abort_txn.success[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(abort_txn.success[i]).unwrap(), range),
            _ => false,
        } by {}
    }

    if let TxnExecResult::Committed { store: store_after_abort, succeeded: true, .. } =
        eval_txn(abort_txn, store_before_abort, t_abort)
    {
        assert(visible_record(store_after_abort, uk, commit_ts).is_none()) by {
            lemma_s3_three_dataset_keys_disjoint(b, key, 0, upload_id, 1, upload_id);
            reveal_with_fuel(apply_ops, 3);
            reveal_with_fuel(crate::txn::visible_at, 3);
            assert(abort_txn.success.subrange(1, 2) =~= seq![abort_txn.success[1]]);
            assert(abort_txn.success.subrange(1, 2).subrange(1, 1) =~= Seq::<Op>::empty());
            let mid = apply_single_op(abort_txn.success[0], store_before_abort, t_abort).0;
            assert(mid.events.drop_last() =~= store_before_abort.events);
            assert(store_after_abort.events.drop_last() =~= mid.events);
            assert(!key_in_range(uk, s3_parts_range(b, upload_id)));
        }

        // `complete_txn.compares[1]` checks `ModVersion(uk) == urec.mod_ts > 0`, which is `SomeFalse`!
        assert(eval_compares(complete_txn.compares, store_after_abort, commit_ts)
            != ComparesEval::AllTrue) by {
            assert(eval_single_compare(complete_txn.compares[1], store_after_abort, commit_ts)
                == ComparesEval::SomeFalse);
            reveal_with_fuel(eval_compares, 5);
            assert(complete_txn.compares.subrange(1, 4)[0] == complete_txn.compares[1]);
        }
        lemma_empty_branch_valid(store_after_abort, commit_ts);
    }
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
}

} // verus!
