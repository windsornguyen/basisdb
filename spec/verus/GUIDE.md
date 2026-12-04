# Reading Guide for `spec/verus`

`spec/verus` machine-checks that BasisDB's nine-variant `Value` type and
compare-and-branch transaction (`spec/07-sql-kv-unification.md` and
`spec/08-transactions.md`) suffice to express its ordered tuple key codec,
catalog keyspaces, derived secondary indexes, description-bound dataset writes,
and dialect lowerings (`spec/16-sql.md`, `spec/18-documents.md`,
`spec/19-objects.md`, and `spec/21-key-value.md`).

## 1. Where to start

To audit what this crate proves without reading proof bodies:

1. Read [`src/statements.rs`](src/statements.rs). Every top-level claim of
   `spec/07-sql-kv-unification.md` and every dialect refinement theorem appears
   there as one `pub proof fn theorem_*`, preceded by a one-line comment naming
   its specification section. Each theorem's `requires` and `ensures` clauses
   state the full claim in specification terms, and its body is a single call to
   the lemma that proves it.
2. Read the `pub` types and `pub open spec fn` definitions imported at the top
   of `src/statements.rs`. Those definitions fix the meaning of `Value`,
   `KeyValueSpec`, `Store`, `Txn`, `eval_txn`, `StoreOp`, `IndexSpec`,
   `TableDescription`, and each dialect's reference semantics (`*_spec`) and
   lowering (`lower_*`). All private functions and helper lemmas exist only to
   discharge `src/statements.rs`.
3. Run `bash ci/check-proofs.sh` from the repository root and `cargo verus
   verify` on a machine with Verus installed. Together they check that every
   `theorem_*` in `src/statements.rs` is proved with zero trusted assumptions.
4. Read [`FINDINGS.md`](FINDINGS.md) for draft-specification claims where a
   machine-checked counterexample required qualifying or repairing a formula.

## 2. Module map

The modules follow the dependency order of `spec/07-sql-kv-unification.md`,
from core values and keys up through transactions, operation classes, derived
indexes, and individual dialects:

| Module | Role in the reduction | Main definitions and theorems |
| --- | --- | --- |
| [`src/statements.rs`](src/statements.rs) | Single-file audit surface | One `theorem_*` wrapper per top-level claim across sections 1 through 9, delegating each proof to a single lemma call |
| [`src/value.rs`](src/value.rs) | Core `Value`, paths, and compare rules 1 through 5 | `Value`, `Decimal`, `FloatBits`, `resolve_path`, `compare_values`, `compare_at_path`, exact rational and extended-real numeric order, and IEEE 754 `float_sort_key` equivalence |
| [`src/keys.rs`](src/keys.rs) | Ordered tuple key codec (spec and executable Rust) | `KeyValueSpec`, `encode_component_spec`, `encode_tuple_spec`, generic self-delimiting codec theorem `lemma_self_delimiting_tuple_codec`, tuple monotonicity, injectivity, prefix equivalence, tenant/cluster isolation, and executable `encode_tuple`, `decode_tuple`, and `verify_roundtrip_exec` |
| [`src/embeddings.rs`](src/embeddings.rs) | Dialect value and key embeddings | Injective and key-order-preserving embeddings for SQL (`spec/07`, `spec/16`), DynamoDB (`spec/07`, `spec/21`), S3 (`spec/07`, `spec/19`), and MongoDB (`spec/07`, `spec/18`), plus collision witnesses recorded in `FINDINGS.md` |
| [`src/txn.rs`](src/txn.rs) | Logical MVCC store and compare-and-branch `Txn` | `Store`, `StoreEvent`, `Compare`, `Op`, `Txn`, `eval_txn`, extensional determinism, zero-write guarantee on refusal, agreement with `spec/07`'s two-branch equation when unrefused, range-scan soundness and completeness, and snapshot preservation |
| [`src/completeness.rs`](src/completeness.rs) | Optimistic completeness, operation classes, and functor laws | `StoreOp`, `lower_optimistic_op`, non-adaptive and adaptive optimistic completeness, `ModVersion` record preservation, `schema_*` and `lemma_class_*` for all seven operation classes, `lemma_guarded_txn_refines`, `lemma_functor_identity`, and interactive buffered write-overlay equivalence |
| [`src/indexes.rs`](src/indexes.rs) | Catalog layout, derived index views, and Lowering Invariant 6 | `catalog_key`, `description_key`, `row_key`, `index_key`, keyspace disjointness, `non_unique_index_matches_rows` and `unique_index_matches_rows` preservation across inserts, deletes, and PK-changing updates, `lower_bound_dataset_write` schema binding, and `raw_kv_ops_disjoint_from_protected` |
| [`src/dynamodb.rs`](src/dynamodb.rs) | Key-Value dialect (`spec/21-key-value.md`) | Reference specs and lowerings for `GetItem`, blind and conditional `PutItem`, `UpdateItem`, `DeleteItem`, and `TransactWriteItems` with `ConditionExpression` and `UpdateExpression` |
| [`src/s3.rs`](src/s3.rs) | Objects dialect (`spec/19-objects.md`) | Three-dataset bucket layout (`objects`, `objects_parts`, `objects_uploads`), `GetObject`, `PutObject`, `DeleteObject` with `409`/`404` race classification, multipart upload lifecycle (`Create`, `UploadPart`, `Abort`, `Complete`, `GetPart`), and `Abort`/`Complete` mutual exclusion |
| [`src/mongodb.rs`](src/mongodb.rs) | Documents dialect (`spec/18-documents.md`) | Flat BSON documents, `$match` with BSON type bracketing, Planner Rule 1 `_id` seek equivalence, and `insertOne`, `updateOne`/`updateMany`, `deleteOne`/`deleteMany`, and `replaceOne` refinements |

Dialect and index write proofs factor through `src/completeness.rs`: each
lowering combines its catalog/description or upload `ModVersion` guards with one
of the seven `schema_*` operation classes via `lemma_guarded_txn_refines` and
the corresponding `lemma_class_*` theorem.

## 3. How to build and check

`spec/verus` is excluded from the root Cargo workspace because it compiles under
Verus's custom driver rather than plain `cargo test`.

### Pinned toolchain

- **Verus:** `0.2026.11.29.f823b28` (`linux_x86_64` release)
- **Rust toolchain:** `1.100.0-x86_64-unknown-linux-gnu`
- **`vstd` crate:** `=0.0.0-2026-11-29-0413` (pinned in [`Cargo.toml`](Cargo.toml))

### Proof audit and verification script

From the repository root, run:

```bash
bash ci/check-proofs.sh
```

`ci/check-proofs.sh` performs two steps:

1. **Source audit:** scans every `.rs` file under `spec/verus` and fails if any
   non-comment code contains `assume`, `admit`, `external_body`, `axiom`,
   `uninterp`, or `unsafe`, or if any `verifier::rlimit` attribute lacks a `//`
   comment on the line immediately above explaining why the solver limit was
   raised.
2. **Mechanical verification:** runs `cargo verus verify` inside `spec/verus`
   when `cargo` and `cargo-verus` are on `PATH`, and prints a skip notice
   otherwise. Hosted CI runners do not install Verus, so `ci/check-proofs.sh`
   is run by contributors and on verification hosts rather than in GitHub
   Actions.

### Direct Verus commands

With Verus and `cargo-verus` on `PATH`, run from `spec/verus/`:

```bash
cargo verus verify
```

To re-verify `basisdb-verus` alone once `vstd` has been built:

```bash
cargo verus focus
```

To verify and compile the executable Rust library (including the tuple key
encoder and decoder in `src/keys.rs`):

```bash
cargo verus build
```

## 4. What is covered

- **Core values and compare rules (`spec/07` "The Core Model"):** exact numeric
  total preorder across `Int`, `Float`, and `Decimal` (`-0.0 == +0.0`,
  `NaN == NaN > +Infinity`, exact `i64` above `2^53`, scale-preserving
  `Decimal`), recursive `List` and `Map` equality, `NotEqual` negation, typed
  ordering refusals across incomparable kinds, and absent-path semantics.
- **Ordered tuple key codec (`spec/07` "The Catalog"):** varint length bounds
  (`1` byte for `0..=109`, at most `9` bytes for `i64`), IEEE 754 float sort
  keys, canonical scientific decimal keys, NUL-escaped strings and bytes,
  bidirectional strict monotonicity, canonical injectivity, prefix-scan
  equivalence, tenant-to-tenant and tenant-to-cluster isolation, and a verified
  executable Rust encoder and decoder (`encode_tuple`, `decode_tuple`,
  `verify_roundtrip_exec`).
- **Dialect embeddings (`spec/07`, `spec/16`, `spec/18`, `spec/19`, `spec/21`):**
  injectivity and key-order preservation for SQL scalars, both 16-byte `Bytes`
  and 36-character `Str` UUID encodings, SQL `INTERVAL` and arrays, DynamoDB
  ten-type values (with `spec/21`'s `Set` variant), non-set item maps and
  `S`/`N`/`B` keys, S3 metadata and composite version/part/upload keys, and
  MongoDB `$`-wrapped BSON values and rank-tagged scalar keys.
- **Transactions, completeness, and operation classes (`spec/07`, `spec/08`):**
  three-way transaction semantics `eval_txn`, extensional determinism, zero
  writes on refusal, range-scan soundness and completeness, historical snapshot
  preservation, compare dependence strictly below `commit_ts`, non-adaptive and
  adaptive `UnchangedSince` completeness, `ModVersion` pinning, all seven
  operation classes, functor identity, and buffered point-write overlay
  equivalence.
- **Catalog keyspaces, secondary indexes, and Invariant 6 (`spec/07`):**
  disjointness of catalog, description, row, and index prefixes, non-unique and
  unique index view preservation across inserts, deletes, same-PK updates,
  PK-changing updates, and SQL `NULL` keys, unique-index duplicate refusal,
  description-bound table writes (`NOT NULL`, column types, `CHECK`, pinned
  catalog and description versions), and raw-KV prefix protection.
- **Dialect refinements (`spec/18`, `spec/19`, `spec/21`):** atomic reference
  semantics and lowering refinement proofs for DynamoDB (`GetItem`, blind and
  conditional `PutItem`, `UpdateItem`, `DeleteItem`, `TransactWriteItems`), S3
  (`GetObject`, `PutObject`, `DeleteObject`, `CreateMultipartUpload`,
  `UploadPart`, `AbortMultipartUpload`, `CompleteMultipartUpload`, `GetPart`,
  and `Abort`/`Complete` mutual exclusion), and MongoDB (`find` by `_id`,
  `insertOne`, `updateOne`/`updateMany`, `deleteOne`/`deleteMany`, and
  `replaceOne`).

## 5. What is not covered

- **Trusted computing base:** `spec/verus` contains zero `assume`, `admit`,
  `external_body`, `axiom`, `uninterp`, `unsafe`, or `verifier::rlimit`
  occurrences. Trust rests on Verus, `vstd`, Z3, and human inspection that the
  definitions in `src/statements.rs` and its imported `spec fn`s match the prose
  specifications.
- **Distributed consensus, sharding, and storage durability:** Raft replication,
  range splits and merges, admission lead, bounded-time commit wait, and WAL
  crash recovery (`spec/02` through `spec/06`, `spec/08`, `spec/10`, `spec/14`,
  `spec/15`) are modeled at the protocol layer in TLA+ (`spec/tla` and
  `basisdb-node/tla`) and exercised by the cluster and Jepsen suites rather than
  `spec/verus`. `src/txn.rs` models the logical single-log MVCC store above a
  compaction watermark.
- **Abstract payload codecs and predicates:** `dynamodb.rs`, `s3.rs`, and
  `mongodb.rs` parameterize row, part, upload, and metadata serialization as
  `spec_fn` codecs (`encode_*` and `decode_*`), while concrete injective value
  and key embeddings are proved separately in `src/embeddings.rs`. Stored items
  in `src/dynamodb.rs` range over the seven non-set `DdbValue` kinds in the
  nine-variant core `Value` (while `src/embeddings.rs` proves the ten-variant
  `Set` extension from `spec/21-key-value.md`), and SQL `CHECK` predicates in
  `src/indexes.rs` are modeled as `spec_fn(Value) -> bool`.
- **Remaining dialect surface outside this crate:**
  - **SQL (`spec/16-sql.md`):** SQL query and DML planning, three-valued boolean
    logic, foreign-key referential integrity checks, `REAL` (`f32` to `f64`)
    widening, and `JSONB` numeric canonicalization.
  - **Key-Value (`spec/21-key-value.md`):** `Query`, `Scan`, `BatchGetItem`,
    `BatchWriteItem`, `TransactGetItems`, local and global secondary indexes,
    nested document paths in expressions, `ClientRequestToken` idempotency
    leases, TTL expiration, and DynamoDB Streams.
  - **Objects (`spec/19-objects.md`):** bucket-versioned writes (`seq < 0`,
    delete markers, `ListObjectVersions`), `ListObjectsV2` prefix/delimiter
    rollups, `CopyObject`, `UploadPartCopy`, and multi-extent byte
    concatenation on `GetObject`.
  - **Documents (`spec/18-documents.md`):** nested dot-path lookup, array
    element and multikey index matching, recursive `Document` and `Array` key
    tuples, secondary-index scan plans (Planner Rule 2), aggregation stages
    beyond `$match`, `$changeStream`, and multi-document transactions.
