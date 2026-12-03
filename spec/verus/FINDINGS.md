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
  injectivity across all 14 remaining BSON types once `Int32` and `Int64` are
  unified and reserved `$`-wrapper shapes are excluded from user documents)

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
