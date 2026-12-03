# Objects

BasisDB's objects dialect speaks the S3 REST API: its buckets, keys, byte
ranges, listings, multipart uploads, conditional requests, versioning, user
metadata, checksums and presigned URLs. The bar is 100% coverage of that core
over the shared core model and catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)), with no private storage
format. The dialect decides what an S3 request means and what its rows look
like, while transactions, blobs and replication stay shared
([08-transactions.md](08-transactions.md), [14-storage.md](14-storage.md)).

This spec grows with the dialect. An operation, header or query parameter is
implemented only after its row in [Operations](#operations) gives its compares,
writes and errors.

## Conformance

Two checks define S3 core conformance, in this order of authority:

1. **The `ceph/s3-tests` core suite.** Every test in the core subset covering
   buckets, objects, byte ranges, listings, multipart uploads, conditional
   requests, versioning, user metadata, checksums and presigned URLs passes,
   and tests outside the core receive `NotImplemented` (HTTP 501).
2. **Differential testing against MinIO or AWS S3.** The generator in
   `basisdb-objtest` runs randomized sequences of supported operations,
   including concurrent conditional writes and multipart interleavings, against
   BasisDB and against MinIO or AWS S3, and stops at the first difference in
   status, headers, error code or body.

Any operation, header, query parameter or checksum algorithm outside the
supported core returns `NotImplemented` (HTTP 501). It never approximates.

## Levels

The objects dialect grows in four levels, and each level's exit needs only that
level and the ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Objects | `CreateBucket`, `HeadBucket`, `DeleteBucket`, `ListBuckets`, `PutObject`, `GetObject` (full and `Range`), `HeadObject`, `DeleteObject`, `DeleteObjects`, `CopyObject`, user metadata and `ListObjectsV2` with `prefix` and `delimiter` | Basic bucket, object, range, copy and `ListObjectsV2` tests in `ceph/s3-tests` pass, and `tests/objects/diff.sh` matches MinIO on single-part workloads |
| 2. Integrity and Conditions | Conditional requests (`If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since` and `CopyObject` source conditions), `CRC32C` and `SHA-256` checksums, and SigV4 header and presigned URL authentication | Conditional-request, checksum and presigned-URL tests in `ceph/s3-tests` pass, and concurrent conditional writes pass linearizability checks |
| 3. Multipart | `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`, `AbortMultipartUpload`, `ListParts`, `ListMultipartUploads`, composite and full-object `CRC32C` checksums, and `partNumber` reads | Multipart tests in `ceph/s3-tests` pass, and `tests/objects/diff.sh` matches MinIO on randomized multipart uploads, aborts and range reads |
| 4. Versioning | `PutBucketVersioning`, `GetBucketVersioning`, `ListObjectVersions`, `versionId` on `GetObject`, `HeadObject`, `DeleteObject`, `DeleteObjects` and `CopyObject`, delete markers and `suspended` buckets | Versioning tests in `ceph/s3-tests` pass, and the full differential suite matches MinIO or AWS S3 across versioned and suspended buckets |

## Types

| S3 type | Core value | Catalog type |
|---|---|---|
| Bucket name | `Str`, 3 to 63 lowercase DNS chars, no IPv4 literal or `..` | Dataset name |
| Object key | `Str`, 1 to 1,024 UTF-8 bytes | `text` |
| Version, upload and object IDs | `Str`, server-generated token or `"null"` | `text` |
| Object and part bytes | `Bytes`, inline up to 32 KiB or content-addressed blob | `bytes` |
| Size, part number, version sequence | `Int`, part numbers 1 to 10,000 | `int` |
| `is_latest`, `is_delete_marker` | `Bool` | `bool` |
| `Last-Modified`, `Initiated` | `Int`, microseconds since the Unix epoch | `timestamp` |
| `ETag`, HTTP headers, checksums | `Str` | `text` |
| User metadata (`x-amz-meta-*`) | `Map` of lowercase `Str` to `Str`, max 2 KiB total | `json` |
| Part layout (`part_numbers`, `part_sizes`) | `List` of `Int` | `list<int>` |

Every tenant key is a typed tuple starting with the tenant id, with tenant 0 in
a single-tenant deployment. Within the tenant's default database, each bucket
owns three datasets in the one catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)):

- **`t/<tenant>/c/<database>/objects/<bucket>`** (`kind: "objects"`). Primary
  key `(key, seq)`, where `seq` is 0 while unversioned and strictly decreasing
  negative integers (`-1`, `-2`, ...) once versioned so the newest version
  sorts first. Columns: `key`, `seq`, `version_id`, `is_latest`,
  `is_delete_marker`, `latest_key` (equal to `key` when `is_latest` and not a
  delete marker, omitted otherwise), `object_id`, `size`, `etag`,
  `last_modified`, `content_type`, optional `content_encoding`,
  `content_disposition`, `content_language` and `cache_control`, `metadata`,
  optional `checksum_algorithm`, `checksum_value` and `checksum_type`,
  `part_numbers` and `part_sizes`. Unique indexes sit on `(latest_key)` and
  `(key, version_id)`. Its `dialect` map holds `versioning` (`"disabled"`,
  `"enabled"` or `"suspended"`), `parts_id` and `uploads_id`.
- **`t/<tenant>/c/<database>/objects_parts/<bucket>`** (`kind: "object_parts"`).
  Primary key `(object_id, part_number)`. Columns: `object_id`, `part_number`,
  `size`, `etag`, optional `checksum_algorithm` and `checksum_value`, and
  `data` (`bytes`).
- **`t/<tenant>/c/<database>/objects_uploads/<bucket>`**
  (`kind: "object_uploads"`). Primary key `(key, upload_id)`. Columns: `key`,
  `upload_id`, `initiated`, HTTP metadata columns, `metadata` and optional
  checksum configuration.

A key whose escaped tuple encoding exceeds the 1,280-byte core key limit
([14-storage.md](14-storage.md#keys)) returns `KeyTooLongError`.

Every other dialect reads these datasets through their standard catalog types:
SQL reads `objects.<bucket>` as object versions, `objects_parts.<bucket>` as
parts (`data` as `BYTEA`, returning `54000` past SQL's buffer limit) and
`objects_uploads.<bucket>` as open uploads. Documents reads each row as a `Map`,
Key-Value reads by primary key, and Analytical reads `objects.<bucket>` and may
build columnar projections over its metadata columns. Because a description
binds every writer
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)),
direct writes to `objects`, `object_parts` or `object_uploads` datasets from
any other dialect are refused with that dialect's typed error (SQL `0A000`).

In reverse, a `table` or `documents` dataset in the `objects` schema with a
single `text` primary key within 1,024 UTF-8 bytes is readable by `GetObject`
(with `Range`), `HeadObject`, `ListObjectsV2` and `CopyObject` as source: each
row renders as canonical UTF-8 JSON (`Content-Type: application/json`), with
`Last-Modified` from the row's mod timestamp and `ETag` from the MD5 of those
bytes. Rows containing `bytes`, `decimal`, `interval` or non-finite `float`,
datasets with a composite, non-`text` or absent primary key, and all S3 writes,
versioned reads or multipart calls on non-`objects` datasets return
`NotImplemented`.

## Operations

Each operation reads the bucket's catalog entry and description, plus any
companion parts or uploads descriptions it touches, at its snapshot and
compares them at the versions read, so a concurrent `DeleteBucket` or
`PutBucketVersioning` fails the transaction instead of writing into a deleted
or changed bucket.

| Operation | Compares, besides the catalog entries and descriptions | Writes |
|---|---|---|
| `CreateBucket` | None of the three catalog entries exist, `t/<tenant>/next` and the three schema entries are unchanged | Three catalog entries, three descriptions and `t/<tenant>/next` incremented by 3 |
| `HeadBucket`, `ListBuckets`, `GetBucketVersioning` | None | None |
| `DeleteBucket` | `objects.<bucket>` and `objects_uploads.<bucket>` row ranges are empty and unchanged since the snapshot | Deletes all three catalog entries and dataset prefixes |
| `PutBucketVersioning` | None | Updated bucket description with `dialect.versioning` set to `"enabled"` or `"suspended"` |
| `PutObject` | Target key's latest version (and `(key, "null")` index when `suspended`), plus `If-Match` or `If-None-Match` target | New row `(key, new_seq)`, indexes, part `(object_id, 1)` if `size > 0`, demotes prior latest, deletes overwritten `"null"` row and range-deletes its parts |
| `GetObject`, `HeadObject`, `ListObjectsV2`, `ListObjectVersions`, `ListParts`, `ListMultipartUploads` | None | None |
| `DeleteObject` (no `versionId`) | Same key and `If-Match` compares as `PutObject` | On `disabled`, deletes `(key, 0)`, indexes and parts. On `enabled` or `suspended`, demotes prior latest, deletes any `"null"` version on `suspended` and inserts a delete marker `(key, new_seq)` |
| `DeleteObject` (with `versionId`) | `(key, versionId)` index and `(key, seq)` at versions read, absent included, plus key version range through `(key, next_seq)` if `is_latest` | Deletes `(key, seq)`, indexes and parts if not a delete marker. If `is_latest`, promotes `(key, next_seq)` and restores its `latest_key` index if live |
| `DeleteObjects` | Runs each `(key, versionId?)` in request order as one `DeleteObject` transaction | Per-entry writes as `DeleteObject` |
| `CopyObject` | Source row (and version index) unchanged, source parts range `[(src_object_id, 1), (src_object_id, 10001))` unchanged since snapshot, plus destination compares as `PutObject` | New part rows `(dst_object_id, p)` reusing source `Bytes` values, plus destination row, indexes and cleanup as `PutObject` |
| `CreateMultipartUpload` | Upload row `(key, upload_id)` does not exist | Upload row `(key, upload_id)` in `objects_uploads.<bucket>` |
| `UploadPart` | Upload row `(key, upload_id)` exists and is unchanged | Part row `(upload_id, part_number)` in `objects_parts.<bucket>` |
| `CompleteMultipartUpload` | Upload row unchanged, staged parts range `[(upload_id, 1), (upload_id, 10001))` unchanged since snapshot, plus target key and conditional compares as `PutObject` | Version row `(key, new_seq)` with `object_id = upload_id`, `part_numbers` and `part_sizes`, deletes upload row and any omitted staged parts |
| `AbortMultipartUpload` | Upload row `(key, upload_id)` at the version read, absent included | Deletes upload row and range-deletes `[(upload_id, 1), (upload_id, 10001))` in `objects_parts.<bucket>` |

On `disabled` buckets, `PutObject` and `DeleteObject` pin `(key, 0)` at the
version read, absent included. On `enabled` and `suspended` buckets, they
compare `[(key, i64::MIN), (key, old_seq)]` (or `[(key, i64::MIN), (key, 1))`
when absent) unchanged since the snapshot and `(key, new_seq)` absent, so
racing writes serialize onto distinct sequence numbers. `If-None-Match: *`
compares the `latest_key` index entry for `key` absent, and `If-Match` compares
the matched latest row unchanged. Payloads over 32 KiB upload as
content-addressed blobs before commit ([14-storage.md](14-storage.md)), and the
cluster sweeper reclaims unreferenced blobs from failed commits after the grace
period. `last_modified` and `initiated` take the coordinator's `now().latest`
before proposal so apply is deterministic. A `CopyObject` or omitted-part
cleanup past the 1,024-operation limit ([14-storage.md](14-storage.md#limits))
returns `NotImplemented` until intents ([08-transactions.md](08-transactions.md#intents))
land.

| Outcome | S3 error code and HTTP status |
|---|---|
| Bucket absent from the tenant catalog | `NoSuchBucket` (404) |
| Bucket or dataset name already taken in the tenant | `BucketAlreadyOwnedByYou` (409) |
| Bucket name fails S3 naming rules | `InvalidBucketName` (400) |
| `DeleteBucket` finds objects, old versions, delete markers or open uploads | `BucketNotEmpty` (409) |
| Object absent or latest version is a delete marker | `NoSuchKey` (404) |
| Requested `versionId` absent | `NoSuchVersion` (404) |
| Multipart upload absent, completed or aborted | `NoSuchUpload` (404) |
| Key exceeds 1,024 UTF-8 bytes or 1,280 encoded key bytes | `KeyTooLongError` (400) |
| Object or part exceeds 5 GiB | `EntityTooLarge` (400) |
| Non-final multipart part is smaller than 5 MiB | `EntityTooSmall` (400) |
| Part missing or ETag mismatches on `CompleteMultipartUpload` | `InvalidPart` (400) |
| Part numbers unsorted or duplicated on `CompleteMultipartUpload` | `InvalidPartOrder` (400) |
| User metadata exceeds 2 KiB total | `MetadataTooLarge` (400) |
| `Content-MD5`, `CRC32C` or `SHA-256` digest mismatches | `BadDigest` (400) |
| `Range` header is unsatisfiable | `InvalidRange` (416) |
| `If-Match`, `If-Unmodified-Since` or write `If-None-Match` fails | `PreconditionFailed` (412) |
| Read `If-None-Match` or `If-Modified-Since` matches | `304 Not Modified` (no body) |
| Write conflict persists past the request deadline | `ConditionalRequestConflict` (409) |
| Snapshot falls below watermark or node is unavailable | `ServiceUnavailable` (503) |
| Commit outcome is unknown | `InternalError` (500) |
| Invalid signature or expired presigned URL | `SignatureDoesNotMatch` or `AccessDenied` (403) |
| Request timestamp exceeds the SigV4 skew window | `RequestTimeTooSkewed` (403) |
| Unsupported operation, header, query parameter, checksum or cross-dialect write | `NotImplemented` (501) |

## Plans

Reads run at one snapshot without acquiring locks:

- **Point reads (`GetObject`, `HeadObject`).** Without `versionId`, seek the
  first row in `[(key, i64::MIN), (key, 1))`. With `versionId`, look up
  `(key, versionId)` in the version index. A delete marker returns `404
  NoSuchKey` (or `405 MethodNotAllowed` when addressed by `versionId`) with
  `x-amz-delete-marker: true`. Conditional read headers evaluate in S3 order
  (`If-Match`, `If-Unmodified-Since`, `If-None-Match`, `If-Modified-Since`),
  truncating `last_modified` to whole seconds for HTTP-date comparisons.
- **Byte-range and `partNumber` reads.** Single ranges (`bytes=start-end`,
  `bytes=start-`, `bytes=-suffix`) map `[start, end]` across `part_sizes` in
  memory, point-read only overlapping `(object_id, part_number)` rows at the
  same snapshot and slice their inline bytes or blobs, returning `206 Partial
  Content` with `Content-Range`. Multi-range headers follow S3 by returning the
  full object with `200 OK`. `partNumber=k` reads only the `k`-th listed part.
- **Listings (`ListObjectsV2`, `ListObjectVersions`).** `ListObjectsV2` scans
  the `latest_key` index in UTF-8 byte order, bounded by `prefix` and before
  the `FF` (`Null`) tag so old versions and delete markers are skipped.
  `ListObjectVersions` scans primary keys `(key, seq)` in UTF-8 key order and
  newest-first version order. With `delimiter`, emitting a common prefix seeks
  directly past that prefix so each virtual directory costs one seek.
  `max-keys` defaults to and caps at 1,000.
- **Zero-copy copies and zero-rewrite multipart assembly.** `CopyObject`
  reuses source part `Bytes` values so content-addressed blobs copy zero
  payload bytes. `CompleteMultipartUpload` keeps part rows under
  `object_id = upload_id` and records `part_numbers` and `part_sizes` on the
  version row, validating all staged parts with one range compare.
  `AbortMultipartUpload` and version deletes reclaim parts with one range
  delete ([14-storage.md](14-storage.md#range-tombstones)), and the cluster
  sweeper frees unreferenced blobs
  ([14-storage.md](14-storage.md#garbage-collection)).

## Transactions

Every S3 request is serializable
([08-transactions.md](08-transactions.md#guarantees)) and externally consistent
under bounded time ([03-external-consistency.md](03-external-consistency.md)).
S3 guarantees strong read-after-write consistency while leaving concurrent
writes to one key unordered and `DeleteObjects` non-atomic across keys. BasisDB
runs every read and write serializable, which S3 allows.

If a write fails a compare because a concurrent write landed, the coordinator
reruns it at a fresh snapshot until the request's deadline, matching single
statements in [16-sql.md](16-sql.md#transactions). On rerun, a conditional
write re-evaluates `If-Match` or `If-None-Match` and returns `412
PreconditionFailed` when invalidated, or `409 ConditionalRequestConflict` if
contention persists past the deadline. `DeleteObjects` commits each entry as
its own serializable transaction in request order. Read-only requests read at
one closed snapshot ([01-mvcc.md](01-mvcc.md#reads)) and may use a follower
that has closed that timestamp
([06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)).
Any request for stale or unverified reads returns `NotImplemented` (501).

## Protocol

BasisDB serves the S3 REST XML API over HTTP/1.1 and HTTP/2, with path-style
(`/<bucket>/<key>`) and virtual-hosted-style (`<bucket>.<host>/<key>`)
addressing. Authenticated deployments require TLS and verify AWS Signature
Version 4 (`AWS4-HMAC-SHA256`) in `Authorization` headers (including
`UNSIGNED-PAYLOAD` and streaming chunk signatures) and query-string presigned
URLs (`GET`, `HEAD`, `PUT`, `DELETE`, `X-Amz-Expires` in 1 to 604,800 seconds).
Presigned URL expiry uses bounded time ([02-timestamps.md](02-timestamps.md)):
a URL is expired once `now().earliest` passes `signed_at + expires`. Local mode
on loopback needs neither TLS nor signatures.

`PutObject` and `UploadPart` honor `Expect: 100-continue` so auth, bucket and
precondition errors fail before the client streams the body. Checksums support
`CRC32C` and `SHA256` on single-part uploads, composite checksums on multipart
uploads and algebraically combined `FULL_OBJECT` `CRC32C` on multipart uploads,
returned on `GetObject` and `HeadObject` when `x-amz-checksum-mode: ENABLED` is
sent. Errors return S3's XML `<Error>` document, or status and headers alone on
`HEAD`.

## Out of Scope

These are outside the core and return `NotImplemented` (HTTP 501):

- Bucket policies, ACLs, IAM policy evaluation, CORS and static website hosting
- Lifecycle rules, storage classes, transitions and archival restore
- Object Lock (retention and legal hold) and MFA Delete
- Object tagging
- Per-object server-side encryption headers (`SSE-S3`, `SSE-KMS`, `SSE-C`),
  since BasisDB encrypts all storage at rest under tenant envelope keys by
  default
- Cross-region replication, event notifications, access logging, requester pays
  and S3 Select
- `UploadPartCopy`, `RestoreObject`, `AppendObject` and browser `POST` uploads
- Checksum algorithms other than `CRC32C` and `SHA-256`, and Signature Version 2

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | The core ceph s3-tests suite passes | `tests/objects/s3-tests.sh` | pending |
| Conformance 2 | Objects answers match MinIO | `tests/objects/diff.sh` | pending |
| Contract 1 | Objects stores metadata and parts as typed rows | `basisdb-objtest` property | pending |
| Contract 3 | An unsupported S3 request returns NotImplemented and writes nothing | `basisdb-objtest` property | pending |
| Contract 4 | Concurrent conditional object writes serialize | cluster driver | pending |
| Multipart | CompleteMultipartUpload and AbortMultipartUpload never produce a torn object | cluster driver | pending |
| Versioning | Deleting a latest version promotes the previous version | `basisdb-objtest` property | pending |
| Cross-dialect | An object written through S3 reads the same through SQL | cluster driver | pending |
