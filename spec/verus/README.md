# BasisDB Verus Reduction Proofs

`spec/verus` is a standalone Verus crate (excluded from the root Cargo
workspace, mirroring `spec/tla`) that machine-checks that BasisDB's two core
primitives, `Value` and the compare-and-branch transaction, suffice to express
its ordered key codec, derived indexes, schema-bound dataset writes and
dialect lowerings (`spec/07-sql-kv-unification.md`, `spec/08-transactions.md`,
`spec/18-documents.md`, `spec/19-objects.md` and `spec/21-key-value.md`).

Every theorem in this crate verifies with zero `axiom`, `assume`, `admit` or
`external_body` declarations. Where a claim in a draft specification is false
or contradictory across branches, the counterexample is machine-checked as a
theorem and recorded in [FINDINGS.md](FINDINGS.md) without weakening any lemma.

Start at [GUIDE.md](GUIDE.md) and [`src/statements.rs`](src/statements.rs).
`src/statements.rs` states every top-level claim in one file, with each proof
body delegating to a single lemma call.

## Modules

| File | Scope | Key Proved Theorems |
| --- | --- | --- |
| `src/statements.rs` | Single-file audit surface for `spec/07` and dialect refinements | 89 `theorem_*` wrappers covering compare rules 1 through 5, ordered tuple keys and tenant isolation, SQL/DynamoDB/S3/MongoDB embeddings, three-way transaction semantics and determinism, optimistic completeness and the seven operation classes, catalog keyspaces, derived index views, Lowering Invariant 6, and DynamoDB, S3 and MongoDB refinements |
| `src/value.rs` | Nine-variant core `Value` (`Null`, `Bool`, `Int`, `Float`, `Str`, `Bytes`, `Decimal`, `List`, `Map`), exact rational and extended-real arithmetic, path lookup and compare rules 1 through 5 | Total preorder across `Int`, `Float` and `Decimal` (`lemma_numeric_order_total_preorder`), `-0.0 == +0.0`, `NaN == NaN > +Infinity`, `i64` above `2^53` never rounded through `f64`, scale-preserving `Decimal` equivalence (`1.00 == 1`), `Equal` equivalence relation on recursive `List` and `Map`, `NotEqual` negation, cross-type non-numeric inequality and ordering refusal, absent path fails every compare and differs from `Null`, and exact equivalence between IEEE 754 binary64 sort-key bits and extended-real order (`lemma_float_sort_key_matches_extended_real`) |
| `src/keys.rs` | Executable typed tuple encoder and decoder (`encode_tuple`, `decode_tuple`, `encode_component`, `decode_component`, `encode_varint`, `decode_varint`, `encode_escaped`, `decode_escaped`, `encode_float`, `decode_float`, `encode_decimal`, `decode_decimal`) across all seven keyable tags (`01` Int varint, `02` Str, `03` Bool, `04` Bytes, `05` Float, `06` Decimal, `FF` Null) | Varint length bounds (1 byte for `0..=109`, at most 9 bytes for any `i64`), executable round-trip (`decode_tuple(&encode_tuple(t))` recovers `t` up to canonical form and literally for canonical tuples), tuple injectivity (`lemma_encode_tuple_injective`), bidirectional strict monotonicity for mixed-kind tuples (`lemma_encode_tuple_strictly_monotone`), prefix-relation equivalence for range-scan soundness (`lemma_encode_tuple_prefix_iff`), and tenant-to-tenant and tenant-to-cluster key isolation (`lemma_tenant_key_before_cluster_key`, `lemma_tenant_and_cluster_key_isolation`) |
| `src/embeddings.rs` | Dialect type embeddings for SQL (`spec/07`, `spec/16-sql.md`), DynamoDB (`spec/07`, `spec/21-key-value.md`), S3 (`spec/07`, `spec/19-objects.md`) and MongoDB (`spec/07`, `spec/18-documents.md`) | Injectivity and key-order preservation for SQL scalars, both SQL UUID representations (16-byte `Bytes` and 36-char lowercase `Str`), SQL `INTERVAL` and arrays, DynamoDB key types (`S`, `N`, `B`), DynamoDB full ten-type embedding under `spec/21`'s `Set` variant, S3 metadata and composite object/version/part keys, MongoDB `$`-wrapper embedding (with unified integer width) and MongoDB `(rank, value)` BSON key order, plus counterexamples for `spec/07` and `spec/18` collisions |
| `src/txn.rs` | MVCC log store (`Store`, `StoreEvent`, `watermark`), visibility with tombstones and range tombstones, sorted range scans, compares (`Point`, `Range`, `UnchangedSince`), branch operations (`Put`, `DeleteKey`, `DeleteRange`, `AtomicBytes`, `MutateMap`, `RangeRead`) and three-way transaction semantics `eval_txn` | Branch-apply and transaction determinism (`lemma_apply_ops_deterministic`, `lemma_eval_txn_deterministic`), zero-write guarantee on refusal (`lemma_refused_txn_leaves_store_unchanged`), agreement with `spec/07`'s two-branch formula when unrefused (`lemma_eval_txn_matches_spec07_when_unrefused`) and counterexample when a compare refuses (`lemma_spec07_two_way_formula_writes_on_refused_compare`), range-scan soundness, completeness and extensionality (`lemma_scan_range_sound_and_complete`, `lemma_sorted_scan_entries_extensional`), preservation of store well-formedness and historical snapshots across commits (`lemma_commit_preserves_wf_and_past_snapshots`), compare dependence solely on state at or below `commit_ts` (`lemma_compares_depend_only_on_state_at_or_below_commit_ts`, `lemma_compares_depend_only_on_state_below_commit_ts`), and `AppendIfFits` non-associativity (`lemma_append_if_fits_not_associative_counterexample`) |
| `src/completeness.rs` | Backward-validated optimistic concurrency (`UnchangedSince` over point and range read sets), the seven operation classes and the lowering functor laws | Non-adaptive and multi-round adaptive optimistic completeness (`lemma_optimistic_completeness`, `lemma_adaptive_optimistic_completeness`), absent-delete neutrality (`lemma_delete_absent_key_not_a_change`), `ModVersion` record preservation (`lemma_pinned_mod_version_preserves_record`) and `VersionCount` ABA counterexample (`lemma_version_count_compare_aba_counterexample`), one meaning theorem for each of the seven operation classes (`lemma_class_point_read`, `lemma_class_range_read`, `lemma_class_create`, `lemma_class_replace`, `lemma_class_mutate`, `lemma_class_delete`, `lemma_class_read_dependent_write`), and functor identity and interactive buffered point-write overlay equivalence (`lemma_functor_identity`, `lemma_buffered_point_write_overlay_value_equivalence`) |
| `src/indexes.rs` | Catalog, description, row and secondary-index keyspace layout, derived non-unique and unique index views (including SQL `NULL` multiplicity) and Invariant 6 ("A description binds every writer") | Keyspace disjointness across catalog, descriptions, rows and indexes (`lemma_dataset_key_disjointness`), canonical index-column extraction and primary-key value injectivity (`lemma_extract_index_cols_canonical`, `lemma_pk_to_value_injective`), non-unique index view preservation (`lemma_non_unique_index_view_preserved`), unique index duplicate rejection (`lemma_unique_index_refuses_duplicate`), unique index view preservation across inserts, deletes, same-PK updates, PK-changing updates and `NULL` keys (`lemma_unique_index_view_preserved`) plus PK-change counterexample for `spec/07`'s diff formula (`lemma_spec07_unique_index_pk_change_counterexample`), schema-bound dataset writes (`lemma_description_binds_dataset_write`) and raw-KV prefix protection (`lemma_raw_kv_guard_protects_catalog_and_datasets`) |
| `src/dynamodb.rs` | Formal reference semantics and lowering refinement for DynamoDB core item operations (`GetItem`, `PutItem`, `UpdateItem`, `DeleteItem`, `TransactWriteItems`) with `ConditionExpression` and `UpdateExpression` (`spec/21-key-value.md`) | Non-set item embedding injectivity (`lemma_embed_ddb_item_injective`), validated partition/sort key canonicality (`lemma_validated_ddb_key_canonical`), and refinement of `GetItem` (`lemma_ddb_get_item_refines`), blind `PutItem` (`lemma_ddb_put_item_blind_refines`), conditional `PutItem` (`lemma_ddb_put_item_refines`), `UpdateItem` (`lemma_ddb_update_item_refines`), `DeleteItem` (`lemma_ddb_delete_item_refines`) and atomic multi-action `TransactWriteItems` (`lemma_ddb_transact_write_items_refines`) |
| `src/s3.rs` | Formal reference semantics and lowering refinement for S3 three-dataset object storage (`objects`, `objects_parts`, `objects_uploads`), conditional headers (`If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since`) and the multipart upload state machine (`spec/19-objects.md`) | Three-dataset and index key disjointness (`lemma_s3_three_dataset_keys_disjoint`), `objects_parts` prefix-range exactness (`lemma_s3_part_in_parts_range_iff`), refinement of `GetObject` (`lemma_s3_get_object_refines`), `PutObject` with failure-branch `409`/`404` classification (`lemma_s3_put_object_refines`), `DeleteObject` (`lemma_s3_delete_object_refines`), `CreateMultipartUpload` (`lemma_s3_create_multipart_refines`), `UploadPart` (`lemma_s3_upload_part_refines`), `AbortMultipartUpload` wiping racing parts (`lemma_s3_abort_multipart_refines_and_wipes_racing_parts`), `CompleteMultipartUpload` manifest validation and atomic publication (`lemma_validate_complete_manifest_rules`, `lemma_s3_complete_multipart_refines`), `Abort`/`Complete` mutual exclusion (`lemma_s3_abort_and_complete_mutually_exclusive`) and `GetPart` (`lemma_s3_get_part_refines`) |
| `src/mongodb.rs` | Formal reference semantics and lowering refinement for MongoDB CRUD (`insertOne`, `find`, `findOne`, `replaceOne`, `updateOne`, `updateMany`, `deleteOne`, `deleteMany`) with `$match` and BSON type bracketing over flat documents (`spec/18-documents.md`) | Collection `_id` range membership (`lemma_mongo_doc_key_in_collection_range`), Planner Rule 1 equivalence between `_id` point seek and collection scan (`lemma_mongo_find_by_id_matches_collection_scan`), refinement of `insertOne` (`lemma_mongo_insert_one_refines`), `updateOne`/`updateMany` with `$set`/`$unset` and `ImmutableField` checks (`lemma_mongo_update_refines`), `deleteOne`/`deleteMany` (`lemma_mongo_delete_refines`) and `replaceOne` (`lemma_mongo_replace_one_refines`), plus counterexamples showing `spec/07`'s MongoDB field-compare derivation fails on `NaN` and cross-type fields (`lemma_spec07_mongodb_field_compare_mismatch_counterexample`) |

## Running Verification

Run the repository proof audit from the repository root (audits `spec/verus` for
`assume`, `admit`, `external_body`, `axiom`, `uninterp`, `unsafe` and
uncommented `verifier::rlimit` attributes, and runs `cargo verus verify` when
Verus is installed):

```bash
bash ci/check-proofs.sh
```

Install a Linux Verus release binary (verified with Verus `0.2026.11.29.f823b28`
and Rust `1.100.0`) and run from `spec/verus`:

```bash
cargo verus verify
```

To re-verify only `basisdb-verus` after `vstd` is cached:

```bash
cargo verus focus
```

To verify and compile the executable Rust library (including `keys.rs`):

```bash
cargo verus build
```

## Assumptions and Remaining Scope

- **Trusted axioms and assumptions:** `0` (`axiom`, `assume`, `admit` and
  `external_body` do not appear anywhere in `spec/verus/src`). Verification
  relies only on Verus, `vstd` and Z3.
- **Model parameterizations:**
  - `src/txn.rs` models the logical single-log MVCC store (`StoreEvent`
    sequence ordered by commit timestamp with a compaction `watermark`).
    Distributed consensus, range splits, admission lead and clock uncertainty
    from `spec/08-transactions.md` live at the protocol layer (`spec/tla`).
  - `src/dynamodb.rs`, `src/s3.rs` and `src/mongodb.rs` parameterize row,
    part, upload and metadata serialization via abstract `spec_fn` codecs
    (`encode_*` / `decode_*`), while `src/embeddings.rs` separately proves
    concrete injective embeddings for SQL, DynamoDB and MongoDB values and for
    S3 key tuples and user-metadata maps. In `src/dynamodb.rs`, stored items
    use the seven non-set `DdbValue` variants representable in the nine-variant
    core `Value` (while `src/embeddings.rs` proves the ten-variant `Set`
    extension from `spec/21`), while `ConditionExpression` retains all ten
    attribute types (`attribute_type`, `contains`, `size`) and
    `UpdateExpression` models `SET`, `REMOVE` and string-set `ADD` / `DELETE`.
  - `src/indexes.rs` models arbitrary SQL `CHECK` predicates as a pure function
    `spec_fn(Value) -> bool` on the candidate row `Map`.
- **Remaining dialect scope left unformalized:**
  - **SQL (`spec/16-sql.md`):** SQL query/DML statement lowering, three-valued
    logic expression evaluation, foreign-key referential checks, `REAL` (`f32`
    to `f64` widening) and `JSONB` numeric canonicalization.
  - **DynamoDB (`spec/21-key-value.md`):** `Query`, `Scan`, `BatchGetItem`,
    `BatchWriteItem`, `TransactGetItems`, secondary indexes (LSI/GSI), nested
    document paths (`a.b[0]`) in expressions and `ReturnValues`.
  - **S3 (`spec/19-objects.md`):** Bucket-versioned writes (`seq_num > 0`,
    delete markers, `ListObjectVersions`), `ListObjectsV2` prefix/delimiter
    rollups, `CopyObject` and multi-part byte concatenation on `GetObject`
    (`GetObject` models single-blob body retrieval while
    `CompleteMultipartUpload` and `GetPart` prove manifest validation and
    per-part retrieval).
  - **MongoDB (`spec/18-documents.md`):** Nested dot-path lookup, array
    element/multikey matching, recursive `Document` key tuples (rank `7`),
    empty `Array` index keys (rank `8`), secondary index scan plans (Rule 2),
    aggregation stages beyond `$match` and multi-document transactions.

## Prior Work and References

- Andrea Lattuada, Travis Hance, Chanhee Cho, Matthias Brun, Isitha Subasinghe,
  Yi Zhou, Jon Howell, Bryan Parno and Chris Hawblitzel, "Verus: Verifying Rust
  Programs using Linear Ghost Types", Proceedings of the ACM on Programming
  Languages, Vol. 7, OOPSLA1, 2023.
- Andrea Lattuada, Travis Hance, Jay Bosamiya, Matthias Brun, Chanhee Cho,
  Hayley LeBlanc, Pranav Srinivasan, Reto Achermann, Tej Chajed, Chris
  Hawblitzel, Jon Howell, Jay Lorch, Oded Padon and Bryan Parno, "Verus: A
  Practical Foundation for Systems Verification", SOSP 2024.
- Xudong Sun, Wenqing Luo, Jiawei Tyler Gu, Aishwarya Ganesan, Ramnatthan
  Alagappan, Michael Gasch, Lalith Suresh and Tianyin Xu, "Anvil: Verifying
  Liveness of Cluster Management Controllers", OSDI 2024.
- H. T. Kung and John T. Robinson, "On Optimistic Methods for Concurrency
  Control", ACM Transactions on Database Systems 6(2), 1981.
- PostgreSQL Global Development Group, *PostgreSQL Documentation, Chapter 8:
  Data Types* (`NUMERIC` exact decimal semantics, `float8` ordering with `NaN`
  above `+Infinity` and `-0.0 = +0.0`, `C` collation, `ENUM` declaration order,
  `UUID` and `INTERVAL`).
- Amazon Web Services, *Amazon DynamoDB Developer Guide and API Reference*
  (attribute types `S`, `N`, `B`, `BOOL`, `NULL`, `L`, `M`, `SS`, `NS`, `BS`,
  sort-key ordering, `GetItem`, `PutItem`, `UpdateItem`, `DeleteItem`,
  `TransactWriteItems`, `ConditionExpression` and `UpdateExpression`).
- Amazon Web Services, *Amazon Simple Storage Service API Reference*
  (`GetObject`, `PutObject`, `DeleteObject`, conditional request headers,
  multipart upload lifecycle, `ListObjectsV2`, `ListObjectVersions` and
  `ListParts`).
- MongoDB, Inc., *MongoDB Manual: CRUD Operations, Query Predicates and BSON
  Comparison/Sort Order* and *BSON Specification 1.1* (`bsonspec.org`).
- Cockroach Labs, *CockroachDB Ordered Key Encoding* (`pkg/util/encoding`),
  referenced by `spec/07-sql-kv-unification.md` for ordered variable-length
  integers and NUL-escaped byte strings.
