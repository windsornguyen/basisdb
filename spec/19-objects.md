# Objects

BasisDB's objects dialect targets full Amazon S3 object API compatibility:
buckets, keys, byte ranges, listings, conditional requests, multipart uploads,
in-progress and completed part reads with `GetPart`, versioning, object
tagging, user metadata, checksums and presigned URLs. Every operation lowers
into the shared core model and catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)), with no private storage
format. The dialect decides what an S3 request means and what its rows look
like. Transactions, immutable content-addressed blobs, change streams and
replication stay shared ([01-mvcc.md](01-mvcc.md),
[08-transactions.md](08-transactions.md), [14-storage.md](14-storage.md)).

This spec grows with the dialect. An operation, header or query parameter is
implemented only after its row in [Operations](#operations) gives its operation
class, compares, writes and S3 errors.

## Conformance

Two checks define S3 object API conformance, in this order of authority:

1. **The `ceph/s3-tests` object API suite.** Every test covering buckets,
   objects, byte ranges, listings, conditional requests, multipart uploads,
   versioning, object tagging, user metadata, checksums and presigned URLs
   passes. Tests targeting AWS account infrastructure in
   [Out of Scope](#out-of-scope) receive `NotImplemented` (HTTP 501).
2. **Differential testing against AWS S3 or MinIO.** The generator in
   `basisdb-objtest` runs randomized sequences of supported operations against
   BasisDB and against AWS S3 or MinIO, including concurrent conditional writes
   and deletes, multipart interleavings, `GetPart` reads during and after
   uploads, versioning, tagging and checksums. It stops at the first difference
   in status, headers, error code or body.

Only AWS account infrastructure is out of scope, never storage semantics. Any
feature listed in [Out of Scope](#out-of-scope) returns `NotImplemented`
(HTTP 501). The dialect never approximates.

## Levels

The objects dialect grows in four levels. Each level's exit needs only that
level and the ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Objects | `CreateBucket`, `HeadBucket`, `DeleteBucket`, `ListBuckets`, `PutObject`, `GetObject` (full and `Range`), `HeadObject`, `DeleteObject`, `DeleteObjects`, `CopyObject`, user metadata (`x-amz-meta-*`), object tagging (`PutObjectTagging`, `GetObjectTagging`, `DeleteObjectTagging`), `ListObjects` and `ListObjectsV2` with `prefix` and `delimiter` | Basic bucket, object, range, copy, tagging, `ListObjects` and `ListObjectsV2` tests in `ceph/s3-tests` pass, and `tests/objects/diff.sh` matches AWS S3 or MinIO on single-part workloads |
| 2. Integrity and Conditions | Conditional reads on `GetObject`, `HeadObject` and `CopyObject` source, conditional writes (`If-Match`, `If-None-Match`) on `PutObject` and `CopyObject`, conditional deletes (`If-Match`) on `DeleteObject` and `DeleteObjects`, `CRC32`, `CRC32C`, `SHA1`, `SHA256` and `CRC64NVME` checksums, `GetObjectAttributes`, and SigV4 header and presigned URL authentication | Conditional-request, checksum, `GetObjectAttributes` and presigned-URL tests in `ceph/s3-tests` pass, and concurrent conditional writes and deletes pass linearizability checks |
| 3. Multipart | `CreateMultipartUpload`, `UploadPart`, `UploadPartCopy`, `CompleteMultipartUpload` (including conditional writes), `AbortMultipartUpload`, `ListParts`, `ListMultipartUploads`, `GetPart` for in-progress and completed uploads, the `s3:MultipartUpload:PartUploaded` change feed on `objects_parts`, composite and `FULL_OBJECT` checksums, `GetObjectAttributes` `ObjectParts`, and `GetObject` and `HeadObject` `partNumber` reads | Multipart and `GetPart` tests pass, and `tests/objects/diff.sh` matches AWS S3 on randomized multipart uploads, `UploadPartCopy`, aborts, part replacements and range reads |
| 4. Versioning | `PutBucketVersioning`, `GetBucketVersioning`, `ListObjectVersions`, `versionId` across `GetObject`, `HeadObject`, `GetObjectAttributes`, `DeleteObject`, `DeleteObjects`, `CopyObject`, `UploadPartCopy`, `PutObjectTagging`, `GetObjectTagging` and `DeleteObjectTagging`, delete markers and `suspended` buckets | Versioning tests in `ceph/s3-tests` pass, and the full differential suite matches AWS S3 across versioned and suspended buckets |

## Types

| S3 type | Core value | Catalog type |
|---|---|---|
| Bucket name | `Str`, 3 to 63 lowercase DNS chars, no IPv4 literal or `..` | Dataset name |
| Object key | `Str`, 1 to 1,024 UTF-8 bytes | `text` |
| Version, upload and object IDs | `Str`, 1 to 32 NUL-free ASCII bytes (server-generated token or `"null"`) | `text` |
| Object and part bytes | `Bytes`, inline up to 32 KiB or immutable content-addressed blob | `bytes` |
| Size, part number, version sequence | `Int`, part numbers 1 to 10,000 | `int` |
| `is_latest`, `is_delete_marker` | `Bool` | `bool` |
| `Last-Modified`, `Initiated` | `Int`, microseconds since the Unix epoch | `timestamp` |
| `ETag`, HTTP headers, checksums | `Str` | `text` |
| User metadata (`x-amz-meta-*`) | `Map` of lowercase `Str` to `Str`, max 2 KiB total | `json` |
| Object tags (`PutObjectTagging`, `x-amz-tagging`) | `Map` of case-sensitive `Str` to `Str`, max 10 tags, key 1 to 128 chars, value 0 to 256 chars | `json` |
| Part layout (`part_numbers`, `part_sizes`) | `List` of `Int` | `list<int>` |

Every S3 type above embeds into core `Value` as listed in the S3 column of
[07-sql-kv-unification.md](07-sql-kv-unification.md#classification).

Every tenant key is a typed tuple starting with the tenant id, with tenant 0 in
a single-tenant deployment
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)):
`t/<tenant>/next` encodes `(tenant, 0)`, catalog entries encode
`(tenant, 1, database, schema, name)`, dataset descriptions encode
`(tenant, 2, id)`, rows encode `(tenant, 2, id, 0, primary key...)` and
indexes encode `(tenant, 2, id, index_id, index key...)` with index ids from 1.
Bucket names are unique within a tenant's `objects` schema. Within the tenant's
default database, each bucket owns three datasets in the one catalog:

- **`t/<tenant>/c/<database>/objects/<bucket>`** (`kind: "objects"`). Row tuple
  `(tenant, 2, objects_id, 0, key, seq)`, where `seq` is 0 while unversioned
  and strictly decreasing negative integers (`-1`, `-2`, ...) once versioned so
  the newest version sorts first. Columns: `key`, `seq`, `version_id`,
  `is_latest`, `is_delete_marker`, `latest_key` (equal to `key` when
  `is_latest` and not a delete marker, omitted otherwise), `object_id` (a fresh
  token per live object write, equal to `upload_id` on
  `CompleteMultipartUpload`), optional `upload_id` (set to the initiating
  `upload_id` by `CompleteMultipartUpload`, omitted otherwise), `size`, `etag`,
  `last_modified`, `content_type`, optional `content_encoding`,
  `content_disposition`, `content_language`, `cache_control` and `expires`,
  `metadata`, `tags`, optional `checksum_algorithm`, `checksum_value` and
  `checksum_type` (present on live object versions, omitted on delete markers),
  `part_numbers` and `part_sizes`. Unique indexes sit on `(latest_key)` (index
  1, tuple `(tenant, 2, objects_id, 1, latest_key)` when present, or
  `(tenant, 2, objects_id, 1, Null, key, seq)` when omitted), `(key, version_id)`
  (index 2, tuple `(tenant, 2, objects_id, 2, key, version_id)`) and
  `(upload_id)` (index 3, tuple `(tenant, 2, objects_id, 3, upload_id)` when
  present, or `(tenant, 2, objects_id, 3, Null, key, seq)` when omitted). Its
  `dialect` map holds `versioning` (`"disabled"`, `"enabled"` or `"suspended"`),
  `parts_id` and `uploads_id`.
- **`t/<tenant>/c/<database>/objects_parts/<bucket>`** (`kind: "object_parts"`).
  Row tuple `(tenant, 2, parts_id, 0, object_id, part_number)`. Columns:
  `object_id`, `part_number`, `key`, optional `upload_id` (present for
  multipart parts written by `UploadPart` and `UploadPartCopy`, omitted for
  single-part `PutObject` and `CopyObject`), `size`, `etag`,
  `checksum_algorithm`, `checksum_value`, and `data` (`bytes`). Payloads above
  the 32 KiB blob threshold are stored as immutable content-addressed blobs
  sealed in AES-256-GCM frames under per-file data keys wrapped by the range's
  key-encryption key ([14-storage.md](14-storage.md#encryption-at-rest)).
- **`t/<tenant>/c/<database>/objects_uploads/<bucket>`**
  (`kind: "object_uploads"`). Row tuple
  `(tenant, 2, uploads_id, 0, key, upload_id)`. Columns: `key`, `upload_id`,
  `initiated`, HTTP metadata columns, `metadata`, `tags`, `checksum_algorithm`
  and `checksum_type`.

An object key whose `Str` key encoding (including its `02` tag and `00 01`
terminator) exceeds 1,221 bytes is rejected up front with `KeyTooLongError`, so
every tuple across all three datasets, any `i64` tenant, dataset ID or `seq`,
and any 32-byte server ID stays within the 1,280-byte core key limit
([14-storage.md](14-storage.md#keys)).

Every other dialect reads these datasets through their standard catalog types:
SQL reads `objects.<bucket>` as object versions, `objects_parts.<bucket>` as
parts (`data` as `BYTEA`, returning `54000` past SQL's buffer limit) and
`objects_uploads.<bucket>` as open uploads. Documents reads each row as a
`Map`, Key-Value reads by primary key, and Analytical reads `objects.<bucket>`
and may build columnar projections over its metadata columns. Every insert,
update or delete of rows in `objects`, `object_parts` or `object_uploads` lowers
through the shared dataset-write path
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
That path reads and compares the catalog entry and description of every dataset
touched, checks each column's `type`, `not_null` and `dialect` rules, maintains
all declared indexes atomically with row changes by diffing old and new index
entries so each index key is written at most once
([07-sql-kv-unification.md](07-sql-kv-unification.md#indexes-are-a-derived-view)),
and permits range-deletes on indexless `object_parts`. Because a description
binds every writer, direct writes to `objects`, `object_parts` or
`object_uploads` datasets from any other dialect, and raw key-value writes
overlapping their keys, are refused with a typed error (SQL `0A000`).

In reverse, a `table` or `documents` dataset in the `objects` schema with a
single `text` primary key within 1,024 UTF-8 bytes is readable by `GetObject`
(with `Range`), `HeadObject`, `ListObjects`, `ListObjectsV2` and `CopyObject` as
source: each row renders as canonical UTF-8 JSON
(`Content-Type: application/json`), with `Last-Modified` from the row's mod
timestamp and `ETag` from the MD5 of those bytes. Rows containing `bytes`,
`decimal`, `interval` or non-finite `float`, datasets with a composite,
non-`text` or absent primary key, and all S3 writes, versioned reads, tagging
calls or multipart calls on non-`objects` datasets return `NotImplemented`.

## Operations

Every row below names one of the seven operation classes in
[07-sql-kv-unification.md](07-sql-kv-unification.md#why-values-and-transactions-suffice):
`Point read`, `Range read`, `Create`, `Replace`, `Mutate`, `Delete` or
`Read-dependent write`. S3 has no `Mutate` operations. Through the shared
dataset-write path, each operation reads the bucket's catalog entry and
description, plus the catalog entry and description of every companion
`objects_parts.<bucket>` or `objects_uploads.<bucket>` dataset it touches, at
its snapshot and compares all of them at the versions read. A concurrent
`DeleteBucket` or `PutBucketVersioning` therefore fails the transaction instead
of writing into a deleted or changed bucket. Every authenticated request may
also return `SignatureDoesNotMatch`, `AccessDenied`, `RequestTimeTooSkewed`,
`ServiceUnavailable`, `InternalError` or `NotImplemented`.

| Operation | Class | Compares, besides the catalog entries and descriptions | Writes | S3 errors |
|---|---|---|---|---|
| `CreateBucket` | `Read-dependent write` | `(tenant, 1, database)` exists and is unchanged, none of the three catalog entries exist, and `(tenant, 0)` and the three schema entries `(tenant, 1, database, schema)` are unchanged, absent included | `{}` for any absent schema entry among `objects`, `objects_parts` and `objects_uploads`, three catalog entries, three descriptions and `(tenant, 0)` incremented by 3 | `InvalidBucketName`, `BucketAlreadyOwnedByYou`, `MalformedXML` |
| `HeadBucket` | `Point read` | None | None | `NoSuchBucket` |
| `ListBuckets` | `Range read` | None | None | `AccessDenied` |
| `GetBucketVersioning` | `Point read` | None | None | `NoSuchBucket` |
| `PutBucketVersioning` | `Read-dependent write` | None | Updated bucket description with `dialect.versioning` set to `"enabled"` or `"suspended"` | `NoSuchBucket`, `MalformedXML`, `IllegalVersioningConfigurationException` |
| `DeleteBucket` | `Read-dependent write` | `objects.<bucket>` and `objects_uploads.<bucket>` row ranges are empty and unchanged since the snapshot | Deletes all three catalog entries and range-deletes all three dataset prefixes | `NoSuchBucket`, `BucketNotEmpty` |
| `PutObject` (unversioned bucket, `If-None-Match: *`) | `Create` | `latest_key` index `(tenant, 2, objects_id, 1, key)` and `(key, 0)` are absent | New row `(key, 0)` with `version_id = "null"`, all three dataset indexes via the shared dataset-write path, `tags`, and part `(object_id, 1)` if `size > 0` | `NoSuchBucket`, `KeyTooLongError`, `InvalidRequest`, `EntityTooLarge`, `MetadataTooLarge`, `InvalidTag`, `BadDigest`, `PreconditionFailed`, `ConditionalRequestConflict`, `NotImplemented` |
| `PutObject` (unversioned bucket, unconditional or `If-Match`) | `Replace` | `(key, 0)` at the version read, absent included (and matched live `(key, 0)` unchanged when `If-Match` is set) | Replaces `(key, 0)` in place with `version_id = "null"`, range-deletes any prior `(key, 0)` parts, writes `tags`, writes part `(object_id, 1)` if `size > 0`, and updates all three dataset indexes via the shared dataset-write path | `NoSuchBucket`, `NoSuchKey`, `KeyTooLongError`, `InvalidRequest`, `EntityTooLarge`, `MetadataTooLarge`, `InvalidTag`, `BadDigest`, `PreconditionFailed`, `ConditionalRequestConflict` |
| `PutObject` (versioned or suspended bucket, unconditional, `If-Match` or `If-None-Match: *`) | `Read-dependent write` | Target key version range `[(key, i64::MIN), (key, old_seq + 1))` (or `[(key, i64::MIN), (key, 1))` when absent) unchanged since the snapshot, plus `(key, "null")` index and any matched `"null"` row `(key, null_seq)` at the versions read, absent included, on `suspended`. With `If-None-Match: *`, `latest_key` index `(tenant, 2, objects_id, 1, key)` is absent. With `If-Match`, matched live `(key, old_seq)` is unchanged at the version read | Inserts `(key, new_seq)`, demotes prior latest when it is not the overwritten `"null"` row, on `suspended` deletes any overwritten `"null"` row and range-deletes its parts if live, writes `tags`, writes part `(object_id, 1)` if `size > 0`, and updates all three dataset indexes via the shared dataset-write path | `NoSuchBucket`, `NoSuchKey`, `KeyTooLongError`, `InvalidRequest`, `EntityTooLarge`, `MetadataTooLarge`, `InvalidTag`, `BadDigest`, `PreconditionFailed`, `ConditionalRequestConflict`, `NotImplemented` |
| `GetObject`, `HeadObject` | `Point read` | None (evaluates `If-Match`, `If-Unmodified-Since`, `If-None-Match` and `If-Modified-Since` at the snapshot) | None | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `MethodNotAllowed`, `InvalidRequest`, `InvalidArgument`, `InvalidRange`, `InvalidPartNumber`, `PreconditionFailed`, `304 Not Modified` |
| `GetPart` | `Point read` | None (point-reads upload row or completed `(upload_id)` index matching `key`, then part row and blob range) | None | `NoSuchBucket`, `NoSuchUpload`, `NoSuchPart`, `InvalidRequest`, `InvalidArgument`, `InvalidRange` |
| `GetObjectAttributes` | `Range read` | None (reads target object row at snapshot and, for multipart objects when `ObjectParts` is requested and `part_number_marker < len(part_numbers)`, scans `[(object_id, part_numbers[part_number_marker]), (object_id, 10001))`) | None | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `MethodNotAllowed`, `InvalidArgument` |
| `GetObjectTagging` | `Point read` | None | None | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `MethodNotAllowed` |
| `PutObjectTagging` | `Read-dependent write` | Target live object row `(key, seq)` (and `latest_key` or `(key, versionId)` index) at the version read | Replaces `tags` map on `(key, seq)` without changing `etag` or `last_modified` | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `MethodNotAllowed`, `InvalidTag`, `MalformedXML`, `BadDigest` |
| `DeleteObjectTagging` | `Read-dependent write` | Target live object row `(key, seq)` (and `latest_key` or `(key, versionId)` index) at the version read | Clears `tags` map on `(key, seq)` without changing `etag` or `last_modified` | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `MethodNotAllowed` |
| `ListObjects`, `ListObjectsV2` | `Range read` | None | None | `NoSuchBucket`, `InvalidArgument` |
| `ListObjectVersions` | `Range read` | None | None | `NoSuchBucket`, `InvalidArgument` |
| `DeleteObject` (unversioned bucket) | `Delete` | `(key, 0)` at the version read, absent included. With `If-Match`, matched live `(key, 0)` unchanged at the version read | If `(key, 0)` existed, deletes `(key, 0)`, removes all three of its index entries via the shared dataset-write path, and range-deletes `[(old_object_id, 1), (old_object_id, 10001))` | `NoSuchBucket`, `NoSuchKey`, `PreconditionFailed`, `ConditionalRequestConflict` |
| `DeleteObject` (versioned or suspended bucket, or by `versionId`) | `Read-dependent write` | Without `versionId`: key version range (and `(key, "null")` index and any matched `"null"` row `(key, null_seq)` at the versions read, absent included, on `suspended`) unchanged, plus matched live row unchanged when `If-Match` is set. With `versionId`: `(key, versionId)` index and any matched `(key, seq)` at versions read, absent included (enforcing `If-Match` if set), plus `[(key, seq), (key, next_seq + 1))` unchanged since the snapshot if `(key, seq)` exists with `is_latest` and a prior version exists | Without `versionId`: inserts delete marker `(key, new_seq)`, demotes prior latest when it is not the overwritten `"null"` row, deletes any overwritten `"null"` row and range-deletes its parts on `suspended`, and updates all three dataset indexes via the shared dataset-write path. With `versionId`: if `(key, seq)` existed, deletes `(key, seq)`, range-deletes its parts if live, promotes `(key, next_seq)` if `is_latest` and a prior version exists, and updates all three dataset indexes via the shared dataset-write path (writing nothing and returning `204 No Content` when absent without `If-Match`) | `NoSuchBucket`, `NoSuchKey`, `InvalidArgument`, `PreconditionFailed`, `ConditionalRequestConflict` |
| `DeleteObjects` | `Read-dependent write` | Runs each `(key, versionId?, ETag?)` entry in request order as one `DeleteObject` transaction | Per-entry writes as `DeleteObject` | `NoSuchBucket`, `MalformedXML`, `BadDigest`, plus per-entry `NoSuchKey`, `InvalidArgument`, `PreconditionFailed`, `ConditionalRequestConflict` in XML `<Error>` |
| `CopyObject` | `Read-dependent write` | Source row (and version index) unchanged at the version read after evaluating `x-amz-copy-source-if-*`, source parts range `[(src_object_id, 1), (src_object_id, 10001))` unchanged since snapshot, plus destination compares as `PutObject` (including `If-Match` or `If-None-Match: *`) | New extent rows `(dst_object_id, p)` reusing source `Bytes` blobs when the destination `objects_parts` range shares the blob's key-encryption key (re-sealing under the destination range's key-encryption key otherwise), plus destination version row (`upload_id` omitted, single-part MD5 `etag` and `FULL_OBJECT` checksum), all three dataset indexes, metadata, tags and cleanup as `PutObject` | `NoSuchBucket`, `NoSuchKey`, `NoSuchVersion`, `KeyTooLongError`, `InvalidRequest`, `EntityTooLarge`, `MetadataTooLarge`, `InvalidTag`, `PreconditionFailed`, `ConditionalRequestConflict`, `NotImplemented` |
| `CreateMultipartUpload` | `Create` | Upload row `(tenant, 2, uploads_id, 0, key, upload_id)` is absent | Upload row `(key, upload_id)` with metadata, `tags` and checksum configuration | `NoSuchBucket`, `KeyTooLongError`, `MetadataTooLarge`, `InvalidTag`, `InvalidRequest` |
| `UploadPart` | `Read-dependent write` | Upload row `(key, upload_id)` exists and is unchanged, and part row `(upload_id, part_number)` at the version read, absent included | Part row `(upload_id, part_number)` in `objects_parts.<bucket>` with `key`, `upload_id`, size, new `etag`, checksum and blob pointer | `NoSuchBucket`, `NoSuchUpload`, `InvalidArgument`, `InvalidRequest`, `EntityTooLarge`, `BadDigest` |
| `UploadPartCopy` | `Read-dependent write` | Upload row `(key, upload_id)` unchanged, part row `(upload_id, part_number)` at the version read, absent included, source row (and version index) unchanged after evaluating `x-amz-copy-source-if-*`, and source parts range covering `x-amz-copy-source-range` unchanged since snapshot | Part row `(upload_id, part_number)` in `objects_parts.<bucket>` reusing the source blob for a whole single-extent copy when the destination `objects_parts` range shares its key-encryption key, or storing a newly sealed blob otherwise | `NoSuchBucket`, `NoSuchUpload`, `NoSuchKey`, `NoSuchVersion`, `InvalidArgument`, `InvalidRange`, `EntityTooLarge`, `PreconditionFailed`, `InvalidRequest` |
| `CompleteMultipartUpload` | `Read-dependent write` | Upload row unchanged, staged parts range `[(upload_id, 1), (upload_id, 10001))` unchanged since snapshot, plus destination compares as `PutObject` (including `If-Match` or `If-None-Match: *`) | Version row `(key, new_seq)` with `object_id = upload_id`, `upload_id = upload_id`, `part_numbers`, `part_sizes`, `tags` and checksum, all three dataset indexes, prior-version demotion and overwritten row and parts cleanup as `PutObject`, plus deletes upload row and any omitted staged parts | `NoSuchBucket`, `NoSuchUpload`, `NoSuchKey`, `InvalidPart`, `InvalidPartOrder`, `EntityTooSmall`, `EntityTooLarge`, `BadDigest`, `MalformedXML`, `PreconditionFailed`, `ConditionalRequestConflict`, `InvalidRequest`, `NotImplemented` |
| `AbortMultipartUpload` | `Delete` | Upload row `(key, upload_id)` exists and is unchanged | Deletes upload row and range-deletes `[(upload_id, 1), (upload_id, 10001))` in `objects_parts.<bucket>` | `NoSuchBucket`, `NoSuchUpload` |
| `ListParts` | `Range read` | None (verifies upload row `(key, upload_id)` exists at snapshot and scans parts) | None | `NoSuchBucket`, `NoSuchUpload`, `InvalidArgument` |
| `ListMultipartUploads` | `Range read` | None | None | `NoSuchBucket`, `InvalidArgument` |

On `disabled` buckets, unconditional `PutObject` and `DeleteObject` pin
`(key, 0)` at the version read, absent included, and `PutObject` replaces
`(key, 0)` in place so no branch writes `(key, 0)` twice. On `enabled` and
`suspended` buckets, version-creating writes compare
`[(key, i64::MIN), (key, old_seq + 1))` (or `[(key, i64::MIN), (key, 1))` when
absent) unchanged since the snapshot and `(key, new_seq)` absent, so racing
writes serialize onto distinct sequence numbers. On `suspended` buckets, they
also compare index 2 `(tenant, 2, objects_id, 2, key, "null")` and any matched
`"null"` row `(key, null_seq)` at the versions read (absent included), and
always delete any matched `"null"` row, skipping prior-latest demotion when
`null_seq` equals `old_seq`.

### Conditional Requests

Every conditional write, delete and read lowers its precondition to the object
row at the version read:

- **Conditional writes (`PutObject`, `CompleteMultipartUpload`, `CopyObject`
  destination).** Conditional writes evaluate only against live objects and
  ignore in-progress multipart uploads in `objects_uploads.<bucket>`.
  - `If-None-Match: *` succeeds when no current object exists or when the
    current version is a delete marker. If a live object exists at the
    snapshot, the request returns `412 PreconditionFailed`. Otherwise the
    transaction compares the `latest_key` index entry for `key` absent alongside
    the target key's version compares in [Operations](#operations), and its
    failure branch reads the compared non-destination keys and ranges and the
    target key state at the commit timestamp ([Transactions](#transactions)). If
    a concurrent object write or delete on `key` caused the failure, the request
    returns `409 ConditionalRequestConflict`. Sending an ETag instead of `*` in
    write `If-None-Match` returns `501 NotImplemented`.
  - `If-Match: <ETag>` succeeds only when a live current object exists and its
    ETag matches. If no current object exists or the current version is a
    delete marker at the snapshot, the request returns `404 NoSuchKey`. If the
    ETag differs at the snapshot, it returns `412 PreconditionFailed`.
    Otherwise the transaction compares the matched object row `(key, old_seq)`
    at the version read, and its failure branch reads the compared
    non-destination keys and ranges and the target key state at the commit
    timestamp ([Transactions](#transactions)). When a concurrent object write or
    delete on `key` caused the failure, the request returns
    `409 ConditionalRequestConflict` if a live current object exists at the
    commit timestamp and `404 NoSuchKey` otherwise.
- **Conditional deletes (`DeleteObject` and `DeleteObjects`).** `DeleteObject`
  accepts `If-Match: <ETag>` and `If-Match: *`. `DeleteObjects` accepts the
  matching `<ETag>` element per `<Object>` entry and records each outcome in
  `<Deleted>` or `<Error>` inside `200 OK`.
  - With `If-Match: <ETag>`, an absent object or a current delete marker
    returns `404 NoSuchKey`, and an ETag mismatch returns
    `412 PreconditionFailed`. With `If-Match: *`, an absent object returns
    `404 NoSuchKey` and a current delete marker returns
    `412 PreconditionFailed`.
  - When the condition holds at the snapshot, the transaction compares the
    matched object row `(key, seq)` at the version read, and its failure branch
    reads the compared non-destination keys and ranges and the target key state
    at the commit timestamp ([Transactions](#transactions)). When a concurrent
    object write or delete on `key` caused the failure, the request returns
    `409 ConditionalRequestConflict`.
- **Conditional reads (`GetObject`, `HeadObject`, and source conditions on
  `CopyObject` and `UploadPartCopy`).** `GetObject` and `HeadObject` evaluate
  `If-Match`, `If-Unmodified-Since`, `If-None-Match` and `If-Modified-Since` at
  the read snapshot. `CopyObject` and `UploadPartCopy` evaluate
  `x-amz-copy-source-if-match`, `x-amz-copy-source-if-unmodified-since`,
  `x-amz-copy-source-if-none-match` and `x-amz-copy-source-if-modified-since`
  and compare the source object row at the version read in the commit
  transaction. HTTP-date checks truncate `last_modified` to whole seconds.
  `If-Match` takes precedence over `If-Unmodified-Since`, and `If-None-Match`
  takes precedence over `If-Modified-Since`. A failed `If-Match` or
  `If-Unmodified-Since` returns `412 PreconditionFailed`. A failed
  `If-None-Match` or `If-Modified-Since` returns `304 Not Modified` with no
  body on `GetObject` and `HeadObject`, and `412 PreconditionFailed` on
  `CopyObject` and `UploadPartCopy`.

Payloads over 32 KiB upload as immutable content-addressed blobs before commit
([14-storage.md](14-storage.md)), and the cluster sweeper reclaims unreferenced
blobs from failed commits or replaced parts after the grace period.
`last_modified` and `initiated` take the coordinator's `now().latest` before
proposal so apply is deterministic. A `CopyObject` or omitted-part cleanup past
the 1,024-operation limit ([14-storage.md](14-storage.md#limits)) returns
`NotImplemented` until intents ([08-transactions.md](08-transactions.md#intents))
land.

### Error Codes

| Outcome | S3 error code and HTTP status |
|---|---|
| Bucket absent from the tenant catalog | `NoSuchBucket` (404) |
| Bucket or dataset name already taken in the tenant | `BucketAlreadyOwnedByYou` (409) |
| Bucket name fails S3 naming rules | `InvalidBucketName` (400) |
| `DeleteBucket` finds objects, old versions, delete markers or open uploads | `BucketNotEmpty` (409) |
| Object absent, latest version is a delete marker, or write `If-Match` finds no live current object at commit | `NoSuchKey` (404) |
| Requested `versionId` absent on `GetObject`, `HeadObject`, `GetObjectAttributes`, `CopyObject`, `UploadPartCopy` or tagging call | `NoSuchVersion` (404) |
| `GetObject`, `HeadObject`, `GetObjectAttributes` or tagging call targets a delete marker by `versionId` | `MethodNotAllowed` (405) |
| Multipart upload absent, aborted, or completed object deleted | `NoSuchUpload` (404) |
| Requested part absent or past the completed upload's part count on `GetPart` | `NoSuchPart` (404) |
| `GetPart` targets a completed upload with non-consecutive part numbers, `GetObject` or `HeadObject` combines `Range` and `partNumber`, or invalid request state | `InvalidRequest` (400) |
| Malformed query parameter or `versionId`, part number outside 1 to 10,000, or invalid `max-keys` | `InvalidArgument` (400) |
| `GetObject` or `HeadObject` `partNumber` exceeds the object's part count | `InvalidPartNumber` (416) |
| Key exceeds 1,024 UTF-8 bytes or 1,221 encoded `Str` key bytes | `KeyTooLongError` (400) |
| `PutObject`, `CopyObject`, `UploadPart` or `UploadPartCopy` exceeds 5 GiB, or `CompleteMultipartUpload` exceeds 5 TiB | `EntityTooLarge` (400) |
| Non-final multipart part is smaller than 5 MiB | `EntityTooSmall` (400) |
| Part missing or ETag mismatches on `CompleteMultipartUpload` | `InvalidPart` (400) |
| Part numbers unsorted or duplicated on `CompleteMultipartUpload` | `InvalidPartOrder` (400) |
| User metadata exceeds 2 KiB total | `MetadataTooLarge` (400) |
| Tag count exceeds 10, duplicate tag keys, or tag key or value violates S3 rules | `InvalidTag` (400) |
| Malformed XML request body | `MalformedXML` (400) |
| Invalid versioning status in `PutBucketVersioning` | `IllegalVersioningConfigurationException` (400) |
| `Content-MD5`, `CRC32`, `CRC32C`, `SHA1`, `SHA256` or `CRC64NVME` digest mismatches | `BadDigest` (400) |
| `Range` or `x-amz-copy-source-range` header is unsatisfiable | `InvalidRange` (416) |
| Precondition fails (`If-Match`, `If-Unmodified-Since`, write `If-None-Match`, copy source condition, or delete `If-Match: *` on a delete marker) | `PreconditionFailed` (412) |
| Read `If-None-Match` or `If-Modified-Since` fails on `GetObject` or `HeadObject` | `304 Not Modified` (no body) |
| Concurrent write or delete conflicts with a conditional write (while a live current object remains on `If-Match`) or a conditional delete | `ConditionalRequestConflict` (409) |
| Snapshot falls below watermark or node is unavailable | `ServiceUnavailable` (503) |
| Commit outcome is unknown | `InternalError` (500) |
| Invalid signature or expired presigned URL | `SignatureDoesNotMatch` or `AccessDenied` (403) |
| Request timestamp exceeds the SigV4 skew window | `RequestTimeTooSkewed` (403) |
| Out-of-scope AWS account feature, unsupported header or cross-dialect write | `NotImplemented` (501) |

## Plans

Reads run at one snapshot without acquiring locks:

- **Point reads (`GetObject`, `HeadObject`, `GetObjectAttributes`,
  `GetObjectTagging`).** Without `versionId`, seek the first row in
  `[(key, i64::MIN), (key, 1))`. With `versionId`, look up `(key, versionId)` in
  index 2. A delete marker returns `404 NoSuchKey` without `versionId`, or
  `405 MethodNotAllowed` when addressed by `versionId`, with
  `x-amz-delete-marker: true`. `GetObject` and `HeadObject` return
  `x-amz-tagging-count` when `tags` is non-empty. `GetObjectAttributes` returns
  requested fields from the version row and, for multipart objects (`upload_id`
  present) when `ObjectParts` is requested and `part_number_marker` is below
  `len(part_numbers)`, scans
  `[(object_id, part_numbers[part_number_marker]), (object_id, 10001))` in
  `objects_parts.<bucket>` up to `max-parts` and numbers returned `<Part>`
  elements consecutively from `part_number_marker + 1` (returning zero parts
  when `part_number_marker >= len(part_numbers)`).
- **Part reads (`GetPart`) and `s3:MultipartUpload:PartUploaded`.** `GetPart`
  reads a full part or a single byte range of one part, both while the
  multipart upload is in progress and after it completes. At one snapshot, it
  point-reads `(tenant, 2, uploads_id, 0, key, upload_id)` in
  `objects_uploads.<bucket>`. If found, status is `IN_PROGRESS` and it
  point-reads `(tenant, 2, parts_id, 0, upload_id, part_number)` in
  `objects_parts.<bucket>` (returning `404 NoSuchPart` if absent). If the
  upload row is absent, it point-reads index 3
  `(tenant, 2, objects_id, 3, upload_id)`, verifies the indexed primary key's
  `key` matches the request key, and point-reads the completed version row in
  `objects.<bucket>`, returning `404 NoSuchUpload` if absent or mismatched. For a
  `COMPLETED` upload, if `part_numbers` is not consecutive from 1 through the
  part count, `GetPart` rejects the request with `400 InvalidRequest`, matching
  S3's limit. If `partNumber` exceeds the completed part count, it returns
  `404 NoSuchPart`. Otherwise it point-reads `(upload_id, part_number)` in
  `objects_parts.<bucket>` and performs a blob range read, decrypting only the
  AES-256-GCM frames covering the requested bytes
  ([14-storage.md](14-storage.md#encryption-at-rest)). `GetPart` returns
  `200 OK` for a full part or `206 Partial Content` with `Content-Range` for a
  byte range, `x-amz-multipart-upload-status: IN_PROGRESS` or `COMPLETED`, the
  part's `ETag`, optional `x-amz-version-id` on completed versioned objects,
  and part checksum headers when `x-amz-checksum-mode: ENABLED`. Multi-range
  `Range` headers are rejected on `GetPart`. Replacing a part with another
  `UploadPart` or `UploadPartCopy` before completion writes a new immutable
  blob and updates the part row with a new `ETag`, while in-flight `GetPart`
  reads at earlier snapshots continue reading the prior blob. The
  `s3:MultipartUpload:PartUploaded` event is the MVCC change stream
  ([01-mvcc.md](01-mvcc.md#change-streams)) on `objects_parts.<bucket>`
  filtered to rows carrying `upload_id`. Each committed part upload emits its
  `key`, `upload_id`, `part_number`, `size` and `etag` in resolved timestamp
  order with no extra lookups, and `CompleteMultipartUpload` leaves retained
  part rows untouched so completion emits no duplicate part events.
- **Byte-range and `partNumber` reads (`GetObject`, `HeadObject`).** Single
  ranges (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`) map `[start, end]`
  across `part_sizes` in memory, point-read only overlapping
  `(object_id, part_number)` rows at the same snapshot and slice their inline
  bytes or blobs, returning `206 Partial Content` with `Content-Range`.
  Multi-range headers on `GetObject` follow S3 by returning the full object
  with `200 OK`. Sending both `Range` and `partNumber` returns
  `400 InvalidRequest`. For a multipart object (`upload_id` present),
  `partNumber=k` reads only the `k`-th listed part and returns
  `206 Partial Content` with `Content-Range` when the part is non-empty, or
  `200 OK` without `Content-Range` when it is 0 bytes, plus
  `x-amz-mp-parts-count`. For a
  single-part object (`upload_id` omitted, including a `CopyObject` of a
  multipart source), `partNumber=1` returns the full object across all stored
  extent rows (`206 Partial Content` with `Content-Range` when `size > 0`,
  `200 OK` when `size = 0`) without `x-amz-mp-parts-count`, and `partNumber > 1`
  returns `416 InvalidPartNumber`.
- **Listings (`ListObjects`, `ListObjectsV2`, `ListObjectVersions`, `ListParts`,
  `ListMultipartUploads`).** `ListObjects` and `ListObjectsV2` scan the
  `latest_key` index in UTF-8 byte order, bounded by `prefix` (after `marker` or
  `start-after` / `continuation-token`) and before the `FF` (`Null`) tag so old
  versions and delete markers are skipped. `ListObjectVersions` scans primary
  keys `(key, seq)` in UTF-8 key order and newest-first version order.
  `ListParts` verifies `(key, upload_id)` in `objects_uploads.<bucket>` and
  scans `[(upload_id, part_number_marker + 1), (upload_id, 10001))`.
  `ListMultipartUploads` scans `objects_uploads.<bucket>` by `(key, upload_id)`.
  With `delimiter`, emitting a common prefix seeks directly past that prefix so
  each virtual directory costs one seek. `max-keys`, `max-parts` and
  `max-uploads` default to and cap at 1,000.
- **Zero-copy copies and zero-rewrite multipart assembly.** `CopyObject`
  produces a single-part object (`upload_id` omitted, single-part MD5 `ETag`
  and `FULL_OBJECT` checksum) while reusing source part `Bytes` values as extent
  rows whenever the destination `objects_parts` range shares the source blob's
  key-encryption key, so same-key copies write zero new payload bytes. When the
  destination range uses a different key-encryption key, it re-seals the copied
  blobs under the destination range's key-encryption key
  ([14-storage.md](14-storage.md#encryption-at-rest)). When the source was
  multipart, it linearizes CRC part checksums and streams source blobs only to
  compute the single-part MD5 `ETag` and any `SHA1` or `SHA256` `FULL_OBJECT`
  checksum. `UploadPartCopy` reuses the source blob when copying a whole single
  extent onto a range with the same key-encryption key, and writes a newly
  framed content-addressed blob under the destination range's key-encryption key
  when slicing a byte range, concatenating multiple source extents or crossing
  key-encryption keys. `CompleteMultipartUpload`
  keeps part rows under `object_id = upload_id`, records `upload_id`, `part_numbers`
  and `part_sizes` on the version row, and validates all staged parts with one
  range compare. `AbortMultipartUpload` and version deletes reclaim parts with
  one range delete ([14-storage.md](14-storage.md#range-tombstones)), and the
  cluster sweeper frees unreferenced blobs
  ([14-storage.md](14-storage.md#garbage-collection)).

## Transactions

Every S3 request is serializable
([08-transactions.md](08-transactions.md#guarantees)) and externally consistent
under bounded time ([03-external-consistency.md](03-external-consistency.md)).
S3 guarantees strong read-after-write consistency while leaving concurrent
writes to one key unordered and `DeleteObjects` non-atomic across keys. BasisDB
runs every read and write serializable, which S3 allows.

If an unconditional write fails a compare because a concurrent write landed,
the coordinator reruns it at a fresh snapshot until the request's deadline,
matching single statements in [16-sql.md](16-sql.md#transactions). Conditional
writes (`If-Match`, `If-None-Match`) and conditional deletes (`If-Match`) do
not hide a racing write: if the precondition fails at the snapshot, the request
returns `412 PreconditionFailed` or `404 NoSuchKey` immediately. Because a
transaction chooses one branch from the conjunction of all compares
([08-transactions.md](08-transactions.md#transaction-shapes)), every conditional
write and conditional delete places `range read` operations in its failure
branch covering its touched catalog entries and descriptions, any upload row and
staged parts range, any distinct copy-source row and parts range, the target
`key`'s compared rows and range, and (for `If-Match` writes) the `latest_key`
index entry `(tenant, 2, objects_id, 1, key)` at the commit timestamp. If any
non-destination compare failed, the coordinator reruns at a fresh snapshot and
returns `NoSuchBucket`, `NoSuchUpload`, `InvalidPart` or the copy-source error
when applicable. It also reruns if no row was added or removed across the
target `key`'s compared rows and range, at least one compared target row's mod
timestamp advanced, and every such row kept the same `object_id`, `version_id`,
`is_latest` and `etag`, meaning only `tags` changed. Otherwise a concurrent
object write or delete on `key` caused the failure at commit. Conditional
deletes and `If-None-Match: *` writes return `409 ConditionalRequestConflict`,
and `If-Match` writes return `409 ConditionalRequestConflict` when
`(tenant, 2, objects_id, 1, key)` is present at the commit timestamp or
`404 NoSuchKey` when it is absent.
`DeleteObjects` commits each entry as its own serializable transaction in
request order. Read-only requests read at one closed snapshot
([01-mvcc.md](01-mvcc.md#reads)) and may use a follower that has closed that
timestamp
([06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)).
Any request for stale or unverified reads returns `NotImplemented` (501).

## Protocol

BasisDB serves the S3 REST XML API over HTTP/1.1 and HTTP/2, with path-style
(`/<bucket>/<key>`) and virtual-hosted-style (`<bucket>.<host>/<key>`)
addressing. Authenticated deployments require TLS and verify AWS Signature
Version 4 (`AWS4-HMAC-SHA256`) in `Authorization` headers (including
`UNSIGNED-PAYLOAD`, streaming chunk signatures and trailing checksum streams
`STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER` and
`STREAMING-UNSIGNED-PAYLOAD-TRAILER`) and query-string presigned URLs (`GET`,
`HEAD`, `PUT`, `DELETE`, `X-Amz-Expires` in 1 to 604,800 seconds). Presigned
URL expiry uses bounded time ([02-timestamps.md](02-timestamps.md)): a URL is
expired once `now().earliest` passes `signed_at + expires`. Local mode on
loopback needs neither TLS nor signatures.

`PutObject` and `UploadPart` honor `Expect: 100-continue` so authentication,
bucket and precondition errors fail before the client streams the body.
Checksums support `CRC32`, `CRC32C`, `SHA1`, `SHA256` and `CRC64NVME`, plus
legacy `Content-MD5`. Single-part and multipart uploads both default to
`CRC64NVME` (`FULL_OBJECT`) when no checksum algorithm is specified, computing
part `CRC64NVME` digests server-side on `UploadPart` and `UploadPartCopy` even
when omitted from `<Part>` in `CompleteMultipartUpload`. Single-part uploads
store `FULL_OBJECT` checksums for all five algorithms. Multipart uploads support
`FULL_OBJECT` checksums for `CRC64NVME`, `CRC32` and `CRC32C` (linearized
algebraically from part checksums and sizes, checked against optional
`x-amz-checksum-*` and `x-amz-mp-object-size` headers on
`CompleteMultipartUpload`), and `COMPOSITE` checksums for `CRC32`, `CRC32C`,
`SHA1` and `SHA256`. `CRC64NVME` supports `FULL_OBJECT` only. Stored checksums
and checksum types return on `GetObject`, `HeadObject`, `GetObjectAttributes`
and `GetPart` when `x-amz-checksum-mode: ENABLED` is sent (or `Checksum` is
requested on `GetObjectAttributes`).

User metadata (`x-amz-meta-*`, case-insensitive names normalized to lowercase,
2 KiB total cap) and object tags (`x-amz-tagging` on `PutObject`, `CopyObject`
and `CreateMultipartUpload`, `x-amz-tagging-directive` on `CopyObject`, and the
`?tagging` subresource operations) follow S3 validation rules. Errors return
S3's XML `<Error>` document, or status and headers alone on `HEAD`.

## Out of Scope

Only AWS account infrastructure is out of scope, never storage semantics. Each
feature below is refused with `NotImplemented` (HTTP 501):

- IAM and bucket policies beyond the tenant token model (`PutBucketPolicy`,
  `GetBucketPolicy`, `DeleteBucketPolicy`, `GetBucketPolicyStatus`, Public
  Access Block, Access Points and account-owner checks)
- ACLs (`GetBucketAcl`, `PutBucketAcl`, `GetObjectAcl`, `PutObjectAcl`,
  `x-amz-acl`, `x-amz-grant-*` headers and object ownership controls)
- Storage classes and archival restore (`x-amz-storage-class` transitions,
  Intelligent-Tiering configuration and `RestoreObject`)
- Replication (`PutBucketReplication`, `GetBucketReplication`,
  `DeleteBucketReplication`)
- Inventory (`PutBucketInventoryConfiguration`,
  `GetBucketInventoryConfiguration`, `ListBucketInventoryConfigurations`,
  `DeleteBucketInventoryConfiguration`)
- Analytics and metrics (`PutBucketAnalyticsConfiguration`,
  `GetBucketAnalyticsConfiguration`, `ListBucketAnalyticsConfigurations`,
  `DeleteBucketAnalyticsConfiguration`, `PutBucketMetricsConfiguration` and S3
  Select)
- Lifecycle transitions and expiration (`PutBucketLifecycleConfiguration`,
  `GetBucketLifecycleConfiguration`, `DeleteBucketLifecycle`)
- Object Lock (`PutObjectLockConfiguration`, `GetObjectLockConfiguration`,
  `PutObjectRetention`, `GetObjectRetention`, `PutObjectLegalHold`,
  `GetObjectLegalHold`) and MFA Delete
- Static website hosting (`PutBucketWebsite`, `GetBucketWebsite`,
  `DeleteBucketWebsite`)
- CORS configuration (`PutBucketCors`, `GetBucketCors`, `DeleteBucketCors`)
- Event notifications other than the `s3:MultipartUpload:PartUploaded` change
  feed on `objects_parts.<bucket>`: `PutBucketNotificationConfiguration`,
  `GetBucketNotificationConfiguration`, EventBridge, SNS, SQS and Lambda
  delivery targets, and the `s3:ObjectCreated:*`, `s3:ObjectRemoved:*`,
  `s3:ObjectRestore:*`, `s3:ObjectTagging:*`, `s3:ObjectAcl:*`,
  `s3:Replication:*`, `s3:LifecycleExpiration:*`, `s3:LifecycleTransition:*`,
  `s3:IntelligentTiering` and `s3:ReducedRedundancyLostObject` event types
- Account-managed encryption configuration and headers (`SSE-S3`, `SSE-KMS`,
  `DSSE-KMS`, `SSE-C` and bucket encryption rules), since BasisDB encrypts all
  storage at rest by default, wrapping each file's data key under the range's
  tenant or cluster key-encryption key
  ([14-storage.md](14-storage.md#encryption-at-rest))
- Access logging, Requester Pays, Transfer Acceleration, bucket tagging,
  directory-bucket-only conditional delete headers
  (`x-amz-if-match-last-modified-time`, `x-amz-if-match-size`), browser `POST`
  policy uploads and Signature Version 2

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | The ceph s3-tests object suite passes | `tests/objects/s3-tests.sh` | pending |
| Conformance 2 | Objects answers match AWS S3 or MinIO | `tests/objects/diff.sh` | pending |
| Contract 1 | Objects stores metadata, tags and parts as typed rows | `basisdb-objtest` property | pending |
| Contract 3 | An unsupported S3 request returns NotImplemented and writes nothing | `basisdb-objtest` property | pending |
| Contract 4 | Concurrent conditional object writes and deletes serialize | cluster driver | pending |
| Contract 6 | Writes from another dialect or raw key-value to an objects dataset are refused | cluster driver | pending |
| Multipart | CompleteMultipartUpload and AbortMultipartUpload never produce a torn object | cluster driver | pending |
| GetPart | GetPart reads in-progress and completed parts and rejects non-consecutive completed uploads | `basisdb-objtest` property | pending |
| PartUploaded | The parts change feed emits one event per committed part upload | cluster driver | pending |
| Versioning | Deleting a latest version promotes the previous version | `basisdb-objtest` property | pending |
| Cross-dialect | An object written through S3 reads the same through SQL | cluster driver | pending |

## References

- Amazon Web Services, "Add preconditions to S3 operations with conditional
  requests", Amazon S3 User Guide,
  <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-requests.html>.
- Amazon Web Services, "How to prevent object overwrites with conditional
  writes", Amazon S3 User Guide,
  <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html>.
- Amazon Web Services, "How to perform conditional deletes", Amazon S3 User
  Guide,
  <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-deletes.html>.
- Amazon Web Services, "GetPart", Amazon S3 API Reference,
  <https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetPart.html>.
- Amazon Web Services, "Amazon S3 now supports reading parts of multipart
  uploads in progress", AWS What's New, November 2026,
  <https://aws.amazon.com/about-aws/whats-new/2026/11/amazon-s3-supports-reading-parts-multipart-uploads/>.
- Amazon Web Services, "Checking object integrity in Amazon S3", Amazon S3 User
  Guide,
  <https://docs.aws.amazon.com/AmazonS3/latest/userguide/checking-object-integrity.html>.
