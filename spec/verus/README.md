# BasisDB Verus Reduction Proofs

`spec/verus` is a standalone Verus crate (excluded from the root Cargo
workspace, mirroring `spec/tla`) that machine-checks the core value model, the
executable ordered tuple key codec and the dialect type embeddings of
`spec/07-sql-kv-unification.md` and the SQL, Key-Value, Objects and Documents
specifications.

Every theorem in this crate verifies with zero `axiom`, `assume`, `admit` or
`external_body` declarations. Where a claim in a draft specification is false
or contradictory across branches, the counterexample is machine-checked as a
theorem and recorded in [FINDINGS.md](FINDINGS.md) without weakening any lemma.

## Modules

| File | Scope | Key Proved Theorems |
| --- | --- | --- |
| `src/value.rs` | Nine-variant core `Value` (`Null`, `Bool`, `Int`, `Float`, `Str`, `Bytes`, `Decimal`, `List`, `Map`), exact rational and extended-real arithmetic, path lookup and compare rules 1 through 5 | Total preorder across `Int`, `Float` and `Decimal` (`lemma_numeric_order_total_preorder`), `-0.0 == +0.0`, `NaN == NaN > +Infinity`, `i64` above `2^53` never rounded through `f64`, scale-preserving `Decimal` equivalence (`1.00 == 1`), `Equal` equivalence relation on recursive `List` and `Map`, `NotEqual` negation, cross-type non-numeric inequality and ordering refusal, absent path fails every compare and differs from `Null`, and exact equivalence between IEEE 754 binary64 sort-key bits and extended-real order (`lemma_float_sort_key_matches_extended_real`) |
| `src/keys.rs` | Executable typed tuple encoder and decoder (`encode_tuple`, `decode_tuple`, `encode_component`, `decode_component`, `encode_varint`, `decode_varint`, `encode_escaped`, `decode_escaped`, `encode_float`, `decode_float`, `encode_decimal`, `decode_decimal`) across all seven keyable tags (`01` Int varint, `02` Str, `03` Bool, `04` Bytes, `05` Float, `06` Decimal, `FF` Null) | Varint length bounds (1 byte for `0..=109`, at most 9 bytes for any `i64`), executable round-trip (`decode_tuple(&encode_tuple(t))` recovers `t` up to canonical form and literally for canonical tuples), tuple injectivity (`lemma_encode_tuple_injective`), bidirectional strict monotonicity for mixed-kind tuples (`lemma_encode_tuple_strictly_monotone`), prefix-relation equivalence for range-scan soundness (`lemma_encode_tuple_prefix_iff`), and tenant-to-tenant and tenant-to-cluster key isolation (`lemma_tenant_and_cluster_key_isolation`) |
| `src/embeddings.rs` | Dialect type embeddings for SQL (`spec/07`, `spec/16-sql.md`), DynamoDB (`spec/07`, `spec/21-key-value.md`), S3 (`spec/07`, `spec/19-objects.md`) and MongoDB (`spec/07`, `spec/18-documents.md`) | Injectivity and key-order preservation for SQL scalars, both SQL UUID representations (16-byte `Bytes` and 36-char lowercase `Str`), SQL `INTERVAL` and arrays, DynamoDB key types (`S`, `N`, `B`), DynamoDB full ten-type embedding under `spec/21`'s `Set` variant, S3 metadata and composite object/version/part keys, MongoDB `$`-wrapper embedding (with unified integer width) and MongoDB `(rank, value)` BSON key order. Machine-checked counterexamples for `spec/07`'s DynamoDB `List`/set collision, `spec/07`'s MongoDB `Int`/`Date` and `BinData`/`ObjectId` collisions, `spec/18`'s `Int32`/`Int64` collision and SQL `ENUM` declaration order |

## Running Verification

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
- **Scope left for follow-on modules:** Transaction execution semantics
  (`⟦t⟧(σ)`), backward-validated optimistic concurrency completeness, the seven
  operation lowering schemas, derived index-view commutation, the functor laws
  and invariant 6 (dataset-write enforcement) build on `value`, `keys` and
  `embeddings`.
- **Other dialect edges left unformalized here:** SQL `REAL` (`f32` widening to
  `f64`), SQL `JSONB` numeric canonicalization, MongoDB recursive `Document`
  key tuples (rank `7`) and empty `Array` multikey entries (rank `8`).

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
- Amazon Web Services, *Amazon DynamoDB Developer Guide: Supported Data Types
  and Naming Rules* (`S`, `N`, `B`, `BOOL`, `NULL`, `L`, `M`, `SS`, `NS`, `BS`
  and sort-key ordering).
- Amazon Web Services, *Amazon Simple Storage Service API Reference*
  (`ListObjectsV2` UTF-8 binary key order, `ListObjectVersions` and
  `ListParts`).
- MongoDB, Inc., *MongoDB Manual: BSON Types and Comparison/Sort Order* and
  *BSON Specification 1.1* (`bsonspec.org`).
- Cockroach Labs, *CockroachDB Ordered Key Encoding* (`pkg/util/encoding`),
  referenced by `spec/07-sql-kv-unification.md` for ordered variable-length
  integers and NUL-escaped byte strings.
