# Specification Findings from Verus Verification

This file records claims in the BasisDB specifications that are false,
incomplete or mutually contradictory as revealed while machine-checking
`spec/verus/`. Each finding quotes the affected specification text, gives an
explicit counterexample and names the Verus lemma that checks it.

## 1. Specification 07 DynamoDB Embedding Into `List` Is Not Injective

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`,
embedding table and Properties table:

> | `List` | arrays | array | none | `L`, and `SS`, `NS`, `BS` sorted and deduplicated |
>
> | Embedding | Each dialect's type embedding is injective, and order-preserving for key types |

**Counterexample:** DynamoDB items are schemaless maps of tagged attribute
values (`M`), so no per-column catalog type distinguishes an `L` attribute from
an `SS`, `NS` or `BS` attribute. Take:

- `a = DdbValue::L([DdbValue::S("a")])`
- `b = DdbValue::SS(["a"])`

Both `a` and `b` are well-formed distinct DynamoDB attribute values, yet both
embed to `Value::List([Value::Str("a")])`. The same collision occurs for
`L([N(1)])` vs `NS([1])` and `L([B([0])])` vs `BS([[0]])`.

**Verus witness:** `embeddings::lemma_spec07_dynamodb_embedding_not_injective`.

**Resolution:** `origin/docs/dialect-key-value:spec/21-key-value.md` resolves
this by appending a tenth `Set` variant to core `Value` and disallowing empty
sets. `embeddings::lemma_spec21_dynamodb_embedding_injective` proves that the
extended ten-variant embedding is injective across all ten DynamoDB attribute
types. Update `spec/07-sql-kv-unification.md`'s `Value` grammar and embedding
table to match `spec/21-key-value.md` if `Set` is adopted.

## 2. MongoDB Scalar Type Collisions in Specification 07 and Specification 18

**Contradicted spec text (spec 07):** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`,
embedding table and Properties table:

> | `Int` | `BIGINT`, `INTEGER`, `TIMESTAMPTZ` as microseconds | `int32`, `int64`, `date` as milliseconds | size, part number | none |
> | `Bytes` | `BYTEA`, `UUID` | `binData`, `objectId` | object bytes | `B` |

**Counterexamples (spec 07):** MongoDB collections are schemaless documents, so
all BSON values share one untyped value domain:

1. `BsonValue::Int32(0)`, `BsonValue::Int64(0)` and `BsonValue::UtcDatetime(0)`
   all embed to `Value::Int(0)`.
2. `BsonValue::BinGeneric([0; 12])` and `BsonValue::ObjectId([0; 12])` both
   embed to `Value::Bytes([0; 12])`.

**Verus witness:** `embeddings::lemma_spec07_mongodb_embedding_not_injective`.

**Contradicted spec text (spec 18):** `origin/docs/dialect-documents:spec/18-documents.md`,
Types table:

> | `Int32`, `Int64` | `Int` | `Int32` range checked on input, stored as `i64`, returned as `Int32` when in `i32` range |

**Counterexample (spec 18):** `spec/18-documents.md` resolves `UTC Datetime`,
`ObjectId` and non-zero `Binary` subtypes by wrapping them in reserved
`$`-wrapper `Map`s and forbidding matching user documents with `BadValue`.
However, `Int32(0)` and `Int64(0)` still both embed to `Value::Int(0)`, so an
`Int64(0)` round-trips as `Int32(0)` and loses MongoDB's `$type` distinction
between BSON type 16 (`int`) and BSON type 18 (`long`).

In addition, `spec/18-documents.md` notes that embedded BSON document field
order is normalized to core `Map` key order (`{a: 1, b: 2}` and `{b: 2, a: 1}`
map to the same `Value::Map`), so document embedding is injective only up to
field-order normalization.

**Verus witnesses:**
- `embeddings::lemma_spec18_mongodb_int32_int64_collision`
- `embeddings::lemma_spec18_mongodb_embedding_injective_unified_int` (proves
  injectivity across all 15 remaining BSON types once `Int32` and `Int64` are
  unified, `-0` `Decimal128` is normalized to unsigned-zero `Decimal` or carries
  a sign bit, and reserved `$`-wrapper shapes are excluded from user documents)

## 3. SQL `ENUM` Key Embedding Preserves Injectivity But Not Declaration Order

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
(Properties table) combined with `spec/16-sql.md` (Types table):

> | Embedding | Each dialect's type embedding is injective, and order-preserving for key types |
> | `TEXT`, `VARCHAR`, `VARCHAR(n)`, enums | `Str`, `n` counted in characters, enum labels checked at write | `text` |

**Counterexample:** In PostgreSQL, an `ENUM` orders labels by declaration
position rather than lexicographical text order. For
`CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')`, `'sad' < 'happy'`
(ordinals `0 < 2`), while `Value::Str` bytewise order gives `"happy" < "sad"`.

**Verus witness:** `embeddings::lemma_sql_enum_str_embedding_not_order_preserving`.

**Note:** `spec/16-sql.md` already works around this by stating that "a range
filter on an enum key stays in SQL's logical level, since labels sort as text
there". Specification 07's embedding property should qualify that enum keys
either embed as their ordinal `Int` or are excluded from key-order
preservation.

## 4. Cross-Specification Drift on SQL `UUID` and S3 Embedding Table

1. **SQL `UUID` variant mismatch:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
   and `origin/docs/uuid-bytes:spec/07-sql-kv-unification.md` embed SQL `UUID`
   as 16-byte `Value::Bytes`, whereas `spec/16-sql.md` embeds SQL `UUID` as a
   36-character lowercase `Value::Str`. Both encodings are proved injective and
   order-preserving (`embeddings::lemma_sql_uuid_embeddings_injective_and_ordered`),
   so either choice is sound once the two specifications agree.
2. **S3 embedding table omission:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
   lists `none` for S3 under `Bool` and `List`, whereas
   `origin/docs/dialect-objects:spec/19-objects.md` uses `Bool` (`is_latest`,
   `is_delete_marker`) and `List` (`part_numbers`, `part_sizes`).

## 5. Key Canonicalization Scope and Cluster-Key Prefix Tag Overlap

1. **Injectivity and round-trip on `Float` and `Decimal` keys:** In
   `origin/docs/tenant-keys:spec/07-sql-kv-unification.md`, float keys rewrite
   `-0.0` to `+0.0` and collapse every `NaN` payload to one positive `NaN`, and
   decimal keys drop trailing zeros and rewrite `-0` to `0`. Therefore
   `encode(Float(-0.0)) == encode(Float(+0.0))`,
   `encode(Float(NaN_1)) == encode(Float(NaN_2))` and
   `encode(Decimal("1.00")) == encode(Decimal("1"))`. Key encoding is strictly
   injective and satisfies `decode(encode(x)) == x` on canonical keys (and up
   to value equivalence across all valid keys), matching compare rule 1 and SQL
   primary-key equality rather than raw bit or scale identity.
2. **Cluster-key leading byte `0xFF` equals `TAG_NULL`:** `origin/docs/tenant-keys:spec/07-sql-kv-unification.md`
   starts cluster keys with `0xFF` (e.g. `sys/tenants/next` = `FF` then `(0)` =
   `FF 01 88`) and also assigns `TAG_NULL = 0xFF` with an empty payload. Because
   every tenant key begins with a tenant `Int` (`TAG_INT = 0x01`), no tenant
   key can collide with any cluster key (`keys::lemma_tenant_and_cluster_key_isolation`),
   as the spec claims. However, calling a generic tuple decoder on `FF 01 88`
   parses it as the valid tuple `(Null, Int(0))`. Decoders should distinguish
   cluster keys from tenant keys by inspecting the leading byte before invoking
   tuple decoding.

## 6. Two-Branch Transaction Formula in Specification 07 Executes `F` on Refused Compares

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
("Meaning of a transaction", lines 125-128), versus Compare rule 4 (`spec/07`
lines 81-84) and `spec/08-transactions.md` Invariant 4 (lines 44-47):

> ```text
> ⟦t⟧(σ) = (apply(S, σ), true)    if every compare in C holds in σ at τ
>           (apply(F, σ), false)   otherwise
> ```
>
> 4. **Ordering across types is refused.** Any ordering operator between two
>    variants that are not both numeric, or on `Null`, lists or maps, refuses
>    the whole transaction with a typed error naming both types. Every replica
>    evaluates the same refusal at apply, and the transaction writes nothing.
>
> 4. **One branch.** Every participant applies the same branch, chosen by the
>    conjunction of every participant's compares evaluated at `t`. A compare
>    that refuses makes the outcome a refusal, and no participant writes
>    anything.

**Counterexample:** Take store `σ` holding `k_cmp = Value::Str("a")` and a
transaction `t = (C, S, F)` with `C = [k_cmp < Value::Int(5)]`, `S = []` and
`F = [Put(k_out, Value::Int(99))]`. Under Compare rule 4, `k_cmp < 5` refuses
with `UnorderedCompare { left: Str, right: Int }` rather than holding, so the
two-branch formula's "otherwise" clause applies `F` and writes `k_out = 99` into
`σ`, contradicting Compare rule 4 and `spec/08` Invariant 4. The same mismatch
arises when `UnchangedSince` refuses with `Compacted` (`s < watermark`).

**Verus witnesses:**
- `txn::lemma_spec07_two_way_formula_writes_on_refused_compare`
- `txn::lemma_refused_txn_leaves_store_unchanged`
- `txn::lemma_eval_txn_matches_spec07_when_unrefused` (proves `spec/07`'s
  two-branch equation holds whenever no compare and neither branch's validation refuses)

**Resolution:** State `⟦t⟧(σ, τ)` with three outcomes: `(apply(S, σ, τ), Committed(true))`
when every compare holds, `(apply(F, σ, τ), Committed(false))` when no compare
refuses and at least one evaluates to `false`, and `(σ, Refused(err))` when any
compare or chosen-branch validation refuses.

## 7. `version(k) = v₀` (`version_count`) Compare in `Replace` and `Delete` Suffers an ABA Race Across Tombstones

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
("Derivations" and "Classification", lines 162, 198, 200) combined with
`spec/01-mvcc.md` (lines 58-60, 89-91):

> `lower:      C = [version(k) = v, version(desc) = w]`
>
> | Replace | `C = [version(k) = v₀]`, `S = [put(k, v)]` |
> | Delete | `C = [version(k) = v₀]`, `S = [delete(k)]` |
>
> - its **version count**, the number of puts since that creation, 1 for the
>   creating put
> - its **mod timestamp**, which is the version's own timestamp
>
> A range tombstone resets the create timestamp and version count of every key
> it covers, as a tombstone does, so the next write to a covered key is its
> creating write.

**Counterexample:** In `basisdb-mvcc/src/txn.rs`, `Target::Version` compares
`version_count` while `Target::Mod` compares `mod_timestamp`. Suppose `k` is
created at `t = 1` with `Value::Int(100)` (`version_count = 1`, `mod_ts = 1`)
and a transaction reads `k` at snapshot `s = 1`. Before commit at `τ = 4`,
concurrent transactions delete `k` at `t = 2` (resetting `version_count`) and
recreate `k` at `t = 3` with `Value::Int(5000)` (`version_count = 1`,
`mod_ts = 3`). At `τ = 4`, `Compare(VersionCount(k) == 1)` holds even though
`k`'s value changed from `100` to `5000`, silently overwriting the concurrent
recreation.

**Verus witnesses:**
- `completeness::lemma_version_count_compare_aba_counterexample`
- `completeness::lemma_pinned_mod_version_preserves_record` (proves that
  pinning `ModVersion(k) == r.mod_ts` with `r.mod_ts > 0` guarantees the exact
  live record `r` read at `s` is unchanged at `τ`)

**Resolution:** Pin `mod_version(k) = m₀` (`Target::Mod`) rather than
`version(k) = v₀` (`version_count`) in `spec/07`'s `Replace`, `Delete` and
primary-key `UPDATE` schemas.

## 8. Specification 07 Unique Index Set-Difference Formula Leaves Stale Primary Keys on Primary-Key Updates

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
("Indexes are a derived view", lines 231-235, and "The Catalog", lines
332-333):

> ```text
> S += [delete(e) for e in idx(r) - idx(r')]
>    + [put(e, pk) for e in idx(r') - idx(r)]
> C += [absent(e) for e in idx(r') - idx(r)]     for a unique index
> ```
>
> A unique index key without `NULL` holds the primary key as its value, so a
> second row with the same key finds it taken.

**Counterexample:** SQL `UPDATE` and
`origin/docs/description-binds:spec/07-sql-kv-unification.md` (line 117) allow
changing a row's primary key from `pk₁ = (7)` to `pk₂ = (8)`. Suppose
`email = "a@x"` is covered by a non-`NULL` unique index and is unchanged by the
update (`r = {id: 7, email: "a@x"} -> r' = {id: 8, email: "a@x"}`). Because a
non-`NULL` unique index key omits the primary key, `idx(r) = {e} = idx(r')`, so
both `idx(r) - idx(r')` and `idx(r') - idx(r)` are empty. Specification 07's
formula emits no index write, leaving `Index(σ')[e] = (7)` pointing to the
vacated primary key instead of `(8)`. Moreover, adding `absent(e)` on such an
in-place value update would falsely fail because `e` is live before commit.

**Verus witnesses:**
- `indexes::lemma_spec07_unique_index_pk_change_counterexample`
- `indexes::lemma_unique_index_view_preserved` (proves
  `indexes::general_unique_index_diff` preserves the exact unique-index view
  across inserts, deletes, same-PK updates, PK-changing updates and SQL
  `NULL`-containing tuples, and agrees with `spec07_unique_index_diff` whenever
  `opk == npk`)

**Resolution:** Diff unique-index `(key, pk_value)` pairs for writes
(`put(e, pk')` whenever `e` is unchanged in key but `pk != pk'`), while adding
`absent(e)` to `C` only when the index key `e` itself is newly claimed
(`e in idx(r') - idx(r)`).

## 9. Specification 07 MongoDB Field-Compare Derivation Disagrees with BSON Ordering on `NaN` and Cross-Type Fields

**Contradicted spec text:** `origin/docs/core-sufficiency:spec/07-sql-kv-unification.md`
("Derivations", lines 170-174), versus Compare rules 1 and 4 (`spec/07` lines
69-74, 81-84) and `origin/docs/dialect-documents:spec/18-documents.md` (lines
176-178):

> ```text
> updateOne({_id: 7, qty: {$gte: 5}}, {$inc: {qty: -5}})
>   lower:  C = [field(k, .qty) >= 5]
>           S = [add(k, .qty, -5)]
>           F = []                      matched 0 when C fails
> ```
>
> Document predicates and BSON type matching run in the documents logical level
> and do not lower to core compares.

**Counterexamples:** In a schemaless MongoDB collection, `qty` in document
`_id = 7` need not be a finite number:

1. **`qty = Double(NaN)`:** Under Compare rule 1 (`NaN == NaN > +Infinity`),
   core `field(k, .qty) >= 5` evaluates to `True` and executes the `$inc`
   branch. Under MongoDB query predicates, ordering comparisons (`$lt`, `$lte`,
   `$gt`, `$gte`) against a non-`NaN` operand always evaluate to `false` on
   `NaN` (and in BSON sort order `NaN < -Infinity < 5`), so `{qty: {$gte: 5}}`
   evaluates to `false` (`matched 0`).
2. **`qty = "a"` (`Str`):** Under Compare rule 4, core `field(k, .qty) >= 5`
   refuses the transaction with `UnorderedCompare { left: Str, right: Int }`.
   Under MongoDB BSON type bracketing, `$gte: 5` compares only within the
   numeric bracket and cleanly returns `false` (`matched 0`, no error).

**Verus witness:** `mongodb::lemma_spec07_mongodb_field_compare_mismatch_counterexample`.

**Resolution:** Follow `spec/18-documents.md` line 177 by evaluating document
`$match` predicates in the documents logical level (`mongodb::lower_mongo_update`),
and qualify or replace the schemaless MongoDB field-compare derivation in
`spec/07-sql-kv-unification.md` lines 166-174.
