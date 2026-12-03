//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Dialect type embeddings from specification 07 and the SQL, Key-Value,
//! Objects and Documents specifications, with machine-checked injectivity,
//! key-order preservation and counterexample theorems.

use crate::keys::{
    decimal_is_canonical, encode_component_spec, encode_tuple_spec, key_decimal_to_decimal,
    key_value_lt, key_value_valid, lemma_canonical_decimal_unique_rational,
    lemma_encode_tuple_injective, lemma_encode_tuple_strictly_monotone, lemma_key_value_trichotomy,
    tuple_lt, tuple_valid, KeyDecimalSpec, KeyValueSpec,
};
use crate::value::{
    bytes_lt, canonical_float_bits, decimal_to_rational, ext_real_cmp, float_is_canonical,
    float_is_nan, float_to_extended_real, lemma_bytes_lt_irreflexive, lemma_bytes_lt_transitive,
    lemma_bytes_lt_trichotomy, lemma_float_sort_key_matches_extended_real, map_keys_sorted,
    rat_cmp, values_order, CmpOrder, Decimal, FloatBits, Value,
};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. SQL Dialect Embeddings (spec/07-sql-kv-unification.md and spec/16-sql.md)
// ============================================================================

/// Embed a SQL BIGINT into a core Value.
pub open spec fn embed_sql_bigint(x: i64) -> Value {
    Value::Int(x)
}

/// Embed a SQL INTEGER into a core Value.
pub open spec fn embed_sql_integer(x: i32) -> Value {
    Value::Int(x as i64)
}

/// Embed a SQL SMALLINT into a core Value.
pub open spec fn embed_sql_smallint(x: i16) -> Value {
    Value::Int(x as i64)
}

/// Embed a SQL TIMESTAMPTZ or TIMESTAMP (microseconds since Unix epoch) into a core Value.
pub open spec fn embed_sql_timestamp(us: i64) -> Value {
    Value::Int(us)
}

/// Embed a SQL DATE (days since Unix epoch) into a core Value.
pub open spec fn embed_sql_date(days: i32) -> Value {
    Value::Int(days as i64)
}

/// Embed a SQL TIME (microseconds since midnight) into a core Value.
pub open spec fn embed_sql_time(us: i64) -> Value {
    Value::Int(us)
}

/// Embed a SQL NUMERIC (finite decimal) into a core Value.
pub open spec fn embed_sql_numeric(d: Decimal) -> Value {
    Value::Decimal(d)
}

/// Embed a SQL DOUBLE PRECISION (IEEE 754 binary64 bits) into a core Value.
pub open spec fn embed_sql_double(bits: u64) -> Value {
    Value::Float(FloatBits { bits })
}

/// Embed a SQL TEXT or VARCHAR into a core Value.
pub open spec fn embed_sql_text(s: Seq<u8>) -> Value {
    Value::Str(s)
}

/// Embed a SQL BOOLEAN into a core Value.
pub open spec fn embed_sql_bool(b: bool) -> Value {
    Value::Bool(b)
}

/// Embed a SQL BYTEA into a core Value.
pub open spec fn embed_sql_bytea(b: Seq<u8>) -> Value {
    Value::Bytes(b)
}

/// Embed a SQL 16-byte UUID as core Bytes (specification 07 and docs/uuid-bytes).
pub open spec fn embed_sql_uuid_bytes(u: Seq<u8>) -> Value {
    Value::Bytes(u)
}

/// Lowercase ASCII hex digit for a 4-bit nibble `0..16`.
pub open spec fn lower_hex_nibble(n: u8) -> u8 {
    if n < 10u8 {
        (b'0' + n) as u8
    } else {
        (b'a' + (n - 10u8)) as u8
    }
}

/// Two-character lowercase ASCII hex encoding of one byte.
pub open spec fn byte_to_hex(b: u8) -> Seq<u8> {
    seq![lower_hex_nibble((b >> 4u8) & 0x0Fu8), lower_hex_nibble(b & 0x0Fu8)]
}

/// Lowercase hex encoding of a slice of bytes.
pub open spec fn bytes_to_hex(s: Seq<u8>) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        byte_to_hex(s[0]) + bytes_to_hex(s.subrange(1, s.len() as int))
    }
}

/// Canonical 36-character lowercase hyphenated UUID string encoding (specification 16).
pub open spec fn uuid_to_hex36(u: Seq<u8>) -> Seq<u8> {
    bytes_to_hex(u.subrange(0, 4)) + seq![b'-'] + bytes_to_hex(u.subrange(4, 6)) + seq![b'-']
        + bytes_to_hex(u.subrange(6, 8)) + seq![b'-'] + bytes_to_hex(u.subrange(8, 10))
        + seq![b'-'] + bytes_to_hex(u.subrange(10, 16))
}

/// Embed a SQL 16-byte UUID as a normalized 36-char lowercase Str (specification 16).
pub open spec fn embed_sql_uuid_str(u: Seq<u8>) -> Value {
    Value::Str(uuid_to_hex36(u))
}

/// SQL INTERVAL value holding months, days and microseconds.
pub struct SqlInterval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

/// Embed a SQL INTERVAL as a sorted core Map with keys "days", "micros" and "months".
pub open spec fn embed_sql_interval(iv: SqlInterval) -> Value {
    Value::Map(
        seq![
            (seq![b'd', b'a', b'y', b's'], Value::Int(iv.days as i64)),
            (seq![b'm', b'i', b'c', b'r', b'o', b's'], Value::Int(iv.micros)),
            (seq![b'm', b'o', b'n', b't', b'h', b's'], Value::Int(iv.months as i64)),
        ],
    )
}

/// Embed a one-dimensional SQL array (None represents SQL NULL) into a core List.
pub open spec fn embed_sql_array(xs: Seq<Option<Value>>) -> Value {
    Value::List(
        Seq::new(
            xs.len(),
            |i: int| match xs[i] {
                Some(v) => v,
                None => Value::Null,
            },
        ),
    )
}

/// Lowercase ASCII hex nibble encoding is strictly monotone and injective on `0..16`.
proof fn lemma_lower_hex_nibble_monotone(a: u8, b: u8)
    requires
        a < 16u8,
        b < 16u8,
    ensures
        (a < b) <==> (lower_hex_nibble(a) < lower_hex_nibble(b)),
        (a == b) <==> (lower_hex_nibble(a) == lower_hex_nibble(b)),
{
}

/// Helper reducing single-component key monotonicity to tuple monotonicity.
proof fn lemma_single_component_monotone(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_valid(a),
        key_value_valid(b),
    ensures
        key_value_lt(a, b) <==> bytes_lt(encode_component_spec(a), encode_component_spec(b)),
{
    reveal_with_fuel(encode_tuple_spec, 2);
    reveal_with_fuel(tuple_lt, 2);
    let ta = seq![a];
    let tb = seq![b];
    assert(ta.subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(tb.subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(encode_tuple_spec(ta) =~= encode_component_spec(a));
    assert(encode_tuple_spec(tb) =~= encode_component_spec(b));
    lemma_key_value_trichotomy(a, b);
    lemma_encode_tuple_strictly_monotone(ta, tb);
}

/// Lowercase hex encoding of a byte preserves unsigned byte order and is injective.
proof fn lemma_byte_to_hex_monotone(a: u8, b: u8)
    ensures
        (a < b) <==> bytes_lt(byte_to_hex(a), byte_to_hex(b)),
        (a == b) <==> (byte_to_hex(a) == byte_to_hex(b)),
{
    reveal_with_fuel(bytes_lt, 3);
    let ah: u8 = (a >> 4u8) & 0x0Fu8;
    let al: u8 = a & 0x0Fu8;
    let bh: u8 = (b >> 4u8) & 0x0Fu8;
    let bl: u8 = b & 0x0Fu8;
    assert(ah < 16u8 && al < 16u8 && bh < 16u8 && bl < 16u8) by (bit_vector)
        requires
            ah == (a >> 4u8) & 0x0Fu8,
            al == a & 0x0Fu8,
            bh == (b >> 4u8) & 0x0Fu8,
            bl == b & 0x0Fu8,
    ;
    assert((a < b) <==> (ah < bh || (ah == bh && al < bl))) by (bit_vector)
        requires
            ah == (a >> 4u8) & 0x0Fu8,
            al == a & 0x0Fu8,
            bh == (b >> 4u8) & 0x0Fu8,
            bl == b & 0x0Fu8,
    ;
    assert((a == b) <==> (ah == bh && al == bl)) by (bit_vector)
        requires
            ah == (a >> 4u8) & 0x0Fu8,
            al == a & 0x0Fu8,
            bh == (b >> 4u8) & 0x0Fu8,
            bl == b & 0x0Fu8,
    ;
    lemma_lower_hex_nibble_monotone(ah, bh);
    lemma_lower_hex_nibble_monotone(al, bl);
    let ha = byte_to_hex(a);
    let hb = byte_to_hex(b);
    assert(ha.subrange(1, 2) =~= seq![lower_hex_nibble(al)]);
    assert(hb.subrange(1, 2) =~= seq![lower_hex_nibble(bl)]);
    assert(ha.subrange(1, 2).subrange(1, 1) =~= Seq::<u8>::empty());
    assert(hb.subrange(1, 2).subrange(1, 1) =~= Seq::<u8>::empty());
    if ha == hb {
        assert(ha[0] == hb[0] && ha[1] == hb[1]);
    }
}

/// Fixed-length `bytes_to_hex` doubles length, is injective and preserves unsigned bytewise order.
proof fn lemma_bytes_to_hex_monotone(a: Seq<u8>, b: Seq<u8>)
    requires
        a.len() == b.len(),
    ensures
        bytes_to_hex(a).len() == 2 * a.len(),
        bytes_to_hex(b).len() == 2 * b.len(),
        bytes_lt(a, b) <==> bytes_lt(bytes_to_hex(a), bytes_to_hex(b)),
        (a == b) <==> (bytes_to_hex(a) == bytes_to_hex(b)),
    decreases a.len(),
{
    reveal_with_fuel(bytes_lt, 3);
    if a.len() == 0 {
        assert(a =~= b);
    } else {
        let at = a.subrange(1, a.len() as int);
        let bt = b.subrange(1, b.len() as int);
        lemma_bytes_to_hex_monotone(at, bt);
        lemma_byte_to_hex_monotone(a[0], b[0]);
        let ha = bytes_to_hex(a);
        let hb = bytes_to_hex(b);
        let h0a = byte_to_hex(a[0]);
        let h0b = byte_to_hex(b[0]);
        assert(ha =~= h0a + bytes_to_hex(at));
        assert(hb =~= h0b + bytes_to_hex(bt));
        lemma_bytes_lt_equal_len_concat(h0a, bytes_to_hex(at), h0b, bytes_to_hex(bt));
        if h0a == h0b {
            assert(a[0] == b[0]);
            if ha == hb {
                assert(at == bt);
                assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
                    if i > 0 {
                        assert(a[i] == at[i - 1] && b[i] == bt[i - 1]);
                    }
                }
                assert(a =~= b);
            }
        } else {
            assert(a[0] != b[0]);
            assert(ha != hb);
        }
    }
}

/// Helper linking `bytes_lt(p1 + q1, p2 + q2)` to lexicographical order of equal-length prefixes and suffixes.
proof fn lemma_bytes_lt_equal_len_concat(p1: Seq<u8>, q1: Seq<u8>, p2: Seq<u8>, q2: Seq<u8>)
    requires
        p1.len() == p2.len(),
    ensures
        bytes_lt(p1 + q1, p2 + q2) <==> (bytes_lt(p1, p2) || (p1 == p2 && bytes_lt(q1, q2))),
        ((p1 + q1) == (p2 + q2)) <==> (p1 == p2 && q1 == q2),
    decreases p1.len(),
{
    if p1.len() == 0 {
        assert(p1 =~= p2);
        assert(p1 + q1 =~= q1);
        assert(p2 + q2 =~= q2);
    } else {
        let p1t = p1.subrange(1, p1.len() as int);
        let p2t = p2.subrange(1, p2.len() as int);
        assert((p1 + q1).subrange(1, (p1 + q1).len() as int) =~= p1t + q1);
        assert((p2 + q2).subrange(1, (p2 + q2).len() as int) =~= p2t + q2);
        lemma_bytes_lt_equal_len_concat(p1t, q1, p2t, q2);
        if p1[0] == p2[0] && p1t == p2t {
            assert forall|i: int| 0 <= i < p1.len() implies p1[i] == p2[i] by {
                if i > 0 {
                    assert(p1[i] == p1t[i - 1] && p2[i] == p2t[i - 1]);
                }
            }
            assert(p1 =~= p2);
        }
        if (p1 + q1) == (p2 + q2) {
            assert((p1 + q1)[0] == (p2 + q2)[0]);
            assert((p1 + q1).subrange(1, (p1 + q1).len() as int) == (p2 + q2).subrange(
                1,
                (p2 + q2).len() as int,
            ));
        }
    }
}

/// Every scalar SQL integer, temporal, boolean, text, bytea, float and numeric embedding is injective and order-preserving.
pub proof fn lemma_sql_scalar_embeddings_injective_and_ordered(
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
        // BIGINT / TIMESTAMPTZ / TIME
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
        // INTEGER / DATE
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
        // SMALLINT
        (embed_sql_smallint(s1) == embed_sql_smallint(s2)) <==> (s1 == s2),
        (s1 < s2) <==> (values_order(embed_sql_smallint(s1), embed_sql_smallint(s2)) == Some(
            CmpOrder::Less,
        )),
        (s1 < s2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Int(s1 as i64)),
            encode_component_spec(KeyValueSpec::Int(s2 as i64)),
        ),
        // BOOLEAN
        (embed_sql_bool(b1) == embed_sql_bool(b2)) <==> (b1 == b2),
        (!b1 && b2) <==> (values_order(embed_sql_bool(b1), embed_sql_bool(b2)) == Some(
            CmpOrder::Less,
        )),
        (!b1 && b2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bool(b1)),
            encode_component_spec(KeyValueSpec::Bool(b2)),
        ),
        // TEXT and BYTEA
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
        // DOUBLE PRECISION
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
        // NUMERIC (scale-preserving exact decimal rows and canonical decimal keys)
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
    assert((i1 as int) * 1int == i1 as int && (i2 as int) * 1int == i2 as int);
    assert((j1 as int) * 1int == j1 as int && (j2 as int) * 1int == j2 as int);
    assert((s1 as int) * 1int == s1 as int && (s2 as int) * 1int == s2 as int);
    lemma_bytes_lt_irreflexive(t1);
    lemma_bytes_lt_trichotomy(t1, t2);
    lemma_single_component_monotone(KeyValueSpec::Int(i1), KeyValueSpec::Int(i2));
    lemma_single_component_monotone(KeyValueSpec::Int(j1 as i64), KeyValueSpec::Int(j2 as i64));
    lemma_single_component_monotone(KeyValueSpec::Int(s1 as i64), KeyValueSpec::Int(s2 as i64));
    lemma_single_component_monotone(KeyValueSpec::Bool(b1), KeyValueSpec::Bool(b2));
    lemma_single_component_monotone(KeyValueSpec::Str(t1), KeyValueSpec::Str(t2));
    lemma_single_component_monotone(KeyValueSpec::Bytes(t1), KeyValueSpec::Bytes(t2));
    lemma_single_component_monotone(KeyValueSpec::Float(f1), KeyValueSpec::Float(f2));
    lemma_single_component_monotone(KeyValueSpec::Decimal(d1), KeyValueSpec::Decimal(d2));
    if d1 != d2 {
        lemma_canonical_decimal_unique_rational(d1, d2);
    }
    lemma_float_sort_key_matches_extended_real(f1, f2);
}

/// Helper proving `uuid_to_hex36` preserves order and is injective on 16-byte UUIDs.
proof fn lemma_uuid_to_hex36_monotone(u1: Seq<u8>, u2: Seq<u8>)
    requires
        u1.len() == 16,
        u2.len() == 16,
    ensures
        (uuid_to_hex36(u1) == uuid_to_hex36(u2)) <==> (u1 == u2),
        bytes_lt(u1, u2) <==> bytes_lt(uuid_to_hex36(u1), uuid_to_hex36(u2)),
{
    let a0 = u1.subrange(0, 4);
    let a1 = u1.subrange(4, 6);
    let a2 = u1.subrange(6, 8);
    let a3 = u1.subrange(8, 10);
    let a4 = u1.subrange(10, 16);
    let b0 = u2.subrange(0, 4);
    let b1 = u2.subrange(4, 6);
    let b2 = u2.subrange(6, 8);
    let b3 = u2.subrange(8, 10);
    let b4 = u2.subrange(10, 16);
    assert(u1 =~= a0 + (a1 + (a2 + (a3 + a4))));
    assert(u2 =~= b0 + (b1 + (b2 + (b3 + b4))));
    lemma_bytes_to_hex_monotone(a0, b0);
    lemma_bytes_to_hex_monotone(a1, b1);
    lemma_bytes_to_hex_monotone(a2, b2);
    lemma_bytes_to_hex_monotone(a3, b3);
    lemma_bytes_to_hex_monotone(a4, b4);
    let h = seq![b'-'];
    lemma_bytes_lt_equal_len_concat(a3, a4, b3, b4);
    lemma_bytes_lt_equal_len_concat(a2, a3 + a4, b2, b3 + b4);
    lemma_bytes_lt_equal_len_concat(a1, a2 + (a3 + a4), b1, b2 + (b3 + b4));
    lemma_bytes_lt_equal_len_concat(a0, a1 + (a2 + (a3 + a4)), b0, b1 + (b2 + (b3 + b4)));
    let s1_4 = bytes_to_hex(a4);
    let s2_4 = bytes_to_hex(b4);
    let s1_3 = bytes_to_hex(a3) + h + s1_4;
    let s2_3 = bytes_to_hex(b3) + h + s2_4;
    let s1_2 = bytes_to_hex(a2) + h + s1_3;
    let s2_2 = bytes_to_hex(b2) + h + s2_3;
    let s1_1 = bytes_to_hex(a1) + h + s1_2;
    let s2_1 = bytes_to_hex(b1) + h + s2_2;
    assert(uuid_to_hex36(u1) =~= bytes_to_hex(a0) + h + s1_1);
    assert(uuid_to_hex36(u2) =~= bytes_to_hex(b0) + h + s2_1);
    lemma_bytes_lt_irreflexive(h);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a3) + h, s1_4, bytes_to_hex(b3) + h, s2_4);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a3), h, bytes_to_hex(b3), h);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a2) + h, s1_3, bytes_to_hex(b2) + h, s2_3);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a2), h, bytes_to_hex(b2), h);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a1) + h, s1_2, bytes_to_hex(b1) + h, s2_2);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a1), h, bytes_to_hex(b1), h);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a0) + h, s1_1, bytes_to_hex(b0) + h, s2_1);
    lemma_bytes_lt_equal_len_concat(bytes_to_hex(a0), h, bytes_to_hex(b0), h);
}

/// Both SQL UUID embeddings (16-byte Bytes per spec 07 and 36-char lowercase Str per spec 16) are injective and order-preserving.
pub proof fn lemma_sql_uuid_embeddings_injective_and_ordered(u1: Seq<u8>, u2: Seq<u8>)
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
    lemma_uuid_to_hex36_monotone(u1, u2);
    lemma_single_component_monotone(KeyValueSpec::Bytes(u1), KeyValueSpec::Bytes(u2));
    lemma_single_component_monotone(
        KeyValueSpec::Str(uuid_to_hex36(u1)),
        KeyValueSpec::Str(uuid_to_hex36(u2)),
    );
}

/// SQL INTERVAL embedding into a sorted core Map is injective and produces sorted map keys.
pub proof fn lemma_sql_interval_embedding_injective(a: SqlInterval, b: SqlInterval)
    ensures
        (embed_sql_interval(a) == embed_sql_interval(b)) <==> (a == b),
        match embed_sql_interval(a) {
            Value::Map(entries) => map_keys_sorted(entries),
            _ => false,
        },
{
    if embed_sql_interval(a) == embed_sql_interval(b) {
        if let (Value::Map(ea), Value::Map(eb)) = (embed_sql_interval(a), embed_sql_interval(b)) {
            assert(ea[0] == eb[0] && ea[1] == eb[1] && ea[2] == eb[2]);
        }
    }
    reveal_with_fuel(bytes_lt, 2);
    let k0 = seq![b'd', b'a', b'y', b's'];
    let k1 = seq![b'm', b'i', b'c', b'r', b'o', b's'];
    let k2 = seq![b'm', b'o', b'n', b't', b'h', b's'];
    assert(bytes_lt(k0, k1));
    assert(bytes_lt(k0, k2));
    assert(k1.subrange(1, 6)[0] == b'i' && k2.subrange(1, 6)[0] == b'o');
    assert(bytes_lt(k1, k2));
}

/// SQL one-dimensional array embedding is injective when non-null elements never map to core Null.
pub proof fn lemma_sql_array_embedding_injective(
    xs: Seq<Option<Value>>,
    ys: Seq<Option<Value>>,
)
    requires
        forall|i: int| 0 <= i < xs.len() ==> xs[i] != Some(Value::Null),
        forall|i: int| 0 <= i < ys.len() ==> ys[i] != Some(Value::Null),
    ensures
        (embed_sql_array(xs) == embed_sql_array(ys)) <==> (xs == ys),
{
    if embed_sql_array(xs) == embed_sql_array(ys) {
        let lx = match embed_sql_array(xs) { Value::List(l) => l, _ => Seq::empty() };
        let ly = match embed_sql_array(ys) { Value::List(l) => l, _ => Seq::empty() };
        assert(lx == ly);
        assert(xs.len() == lx.len() && ys.len() == ly.len());
        assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
            assert(lx[i] == ly[i]);
        }
        assert(xs =~= ys);
    }
}

/// Counterexample: embedding SQL ENUM as Str is injective but NOT order-preserving for declaration order.
pub proof fn lemma_sql_enum_str_embedding_not_order_preserving()
    ensures
        // Enum declaration order has 'sad' (0) < 'happy' (2), yet core Str order reverses them.
        0int < 2int,
        bytes_lt(seq![b'h', b'a', b'p', b'p', b'y'], seq![b's', b'a', b'd']),
        !bytes_lt(seq![b's', b'a', b'd'], seq![b'h', b'a', b'p', b'p', b'y']),
{
}

// ============================================================================
// 2. DynamoDB / Key-Value Dialect Embeddings (spec/07 and spec/21-key-value.md)
// ============================================================================

/// DynamoDB attribute value covering all ten DynamoDB attribute types.
pub enum DdbValue {
    S(Seq<u8>),
    N(KeyDecimalSpec),
    B(Seq<u8>),
    Bool(bool),
    Null,
    L(Seq<DdbValue>),
    M(Seq<(Seq<u8>, DdbValue)>),
    SS(Seq<Seq<u8>>),
    NS(Seq<KeyDecimalSpec>),
    BS(Seq<Seq<u8>>),
}

/// Well-formedness of a DynamoDB attribute value (canonical numbers, non-empty sorted unique sets).
pub open spec fn ddb_wf(v: DdbValue) -> bool
    decreases v,
{
    match v {
        DdbValue::N(d) => decimal_is_canonical(d),
        DdbValue::L(xs) => forall|i: int| #![auto] 0 <= i < xs.len() ==> ddb_wf(xs[i]),
        DdbValue::M(entries) => map_keys_sorted(
            Seq::new(entries.len(), |i: int| (entries[i].0, Value::Null)),
        ) && forall|i: int| #![auto] 0 <= i < entries.len() ==> ddb_wf(entries[i].1),
        DdbValue::SS(xs) => xs.len() >= 1 && forall|i: int, j: int|
            0 <= i < j < xs.len() ==> bytes_lt(xs[i], xs[j]),
        DdbValue::NS(xs) => xs.len() >= 1
            && (forall|i: int| 0 <= i < xs.len() ==> #[trigger] decimal_is_canonical(xs[i]))
            && (forall|i: int, j: int|
            0 <= i < j < xs.len() ==> rat_cmp(
                decimal_to_rational(key_decimal_to_decimal(xs[i])),
                decimal_to_rational(key_decimal_to_decimal(xs[j])),
            ) == CmpOrder::Less),
        DdbValue::BS(xs) => xs.len() >= 1 && forall|i: int, j: int|
            0 <= i < j < xs.len() ==> bytes_lt(xs[i], xs[j]),
        _ => true,
    }
}

/// Specification 07 embedding table for DynamoDB, mapping SS, NS and BS into core List.
pub open spec fn embed_ddb_spec07(v: DdbValue) -> Value
    decreases v,
{
    match v {
        DdbValue::S(s) => Value::Str(s),
        DdbValue::N(d) => Value::Decimal(key_decimal_to_decimal(d)),
        DdbValue::B(b) => Value::Bytes(b),
        DdbValue::Bool(b) => Value::Bool(b),
        DdbValue::Null => Value::Null,
        DdbValue::L(xs) => Value::List(
            Seq::new(
                xs.len(),
                |i: int| if 0 <= i < xs.len() { embed_ddb_spec07(xs[i]) } else { arbitrary() },
            ),
        ),
        DdbValue::M(entries) => Value::Map(
            Seq::new(
                entries.len(),
                |i: int|
                    if 0 <= i < entries.len() {
                        (entries[i].0, embed_ddb_spec07(entries[i].1))
                    } else {
                        arbitrary()
                    },
            ),
        ),
        DdbValue::SS(xs) => Value::List(Seq::new(xs.len(), |i: int| Value::Str(xs[i]))),
        DdbValue::NS(xs) => Value::List(
            Seq::new(xs.len(), |i: int| Value::Decimal(key_decimal_to_decimal(xs[i]))),
        ),
        DdbValue::BS(xs) => Value::List(Seq::new(xs.len(), |i: int| Value::Bytes(xs[i]))),
    }
}

/// Counterexample (Finding 1): specification 07's DynamoDB embedding into 9-variant Value is NOT injective.
pub proof fn lemma_spec07_dynamodb_embedding_not_injective()
    ensures
        exists|a: DdbValue, b: DdbValue|
            ddb_wf(a) && ddb_wf(b) && a != b && embed_ddb_spec07(a) == embed_ddb_spec07(b),
{
    reveal_with_fuel(ddb_wf, 2);
    reveal_with_fuel(embed_ddb_spec07, 2);
    let s = seq![b'a'];
    let a = DdbValue::L(seq![DdbValue::S(s)]);
    let b = DdbValue::SS(seq![s]);
    assert(ddb_wf(DdbValue::S(s)));
    assert(ddb_wf(a));
    assert(ddb_wf(b));
    assert(a != b);
    let la = match embed_ddb_spec07(a) { Value::List(l) => l, _ => Seq::empty() };
    let lb = match embed_ddb_spec07(b) { Value::List(l) => l, _ => Seq::empty() };
    assert(la =~= seq![Value::Str(s)]);
    assert(lb =~= seq![Value::Str(s)]);
    assert(embed_ddb_spec07(a) == embed_ddb_spec07(b));
}

/// Extended core value adding the `Set` variant proposed by specification 21.
pub enum ValueWithSet {
    Null,
    Bool(bool),
    Int(i64),
    Float(FloatBits),
    Str(Seq<u8>),
    Bytes(Seq<u8>),
    Decimal(Decimal),
    List(Seq<ValueWithSet>),
    Map(Seq<(Seq<u8>, ValueWithSet)>),
    Set(Seq<ValueWithSet>),
}

/// Specification 21 embedding for DynamoDB using the appended `Set` variant for SS, NS and BS.
pub open spec fn embed_ddb_spec21(v: DdbValue) -> ValueWithSet
    decreases v,
{
    match v {
        DdbValue::S(s) => ValueWithSet::Str(s),
        DdbValue::N(d) => ValueWithSet::Decimal(key_decimal_to_decimal(d)),
        DdbValue::B(b) => ValueWithSet::Bytes(b),
        DdbValue::Bool(b) => ValueWithSet::Bool(b),
        DdbValue::Null => ValueWithSet::Null,
        DdbValue::L(xs) => ValueWithSet::List(
            Seq::new(
                xs.len(),
                |i: int| if 0 <= i < xs.len() { embed_ddb_spec21(xs[i]) } else { arbitrary() },
            ),
        ),
        DdbValue::M(entries) => ValueWithSet::Map(
            Seq::new(
                entries.len(),
                |i: int|
                    if 0 <= i < entries.len() {
                        (entries[i].0, embed_ddb_spec21(entries[i].1))
                    } else {
                        arbitrary()
                    },
            ),
        ),
        DdbValue::SS(xs) => ValueWithSet::Set(Seq::new(xs.len(), |i: int| ValueWithSet::Str(xs[i]))),
        DdbValue::NS(xs) => ValueWithSet::Set(
            Seq::new(xs.len(), |i: int| ValueWithSet::Decimal(key_decimal_to_decimal(xs[i]))),
        ),
        DdbValue::BS(xs) => ValueWithSet::Set(
            Seq::new(xs.len(), |i: int| ValueWithSet::Bytes(xs[i])),
        ),
    }
}

/// With specification 21's `Set` variant and non-empty sets, DynamoDB's embedding is injective across all ten types.
pub proof fn lemma_spec21_dynamodb_embedding_injective(a: DdbValue, b: DdbValue)
    requires
        ddb_wf(a),
        ddb_wf(b),
        embed_ddb_spec21(a) == embed_ddb_spec21(b),
    ensures
        a == b,
    decreases a, b,
{
    match (a, b) {
        (DdbValue::N(da), DdbValue::N(db)) => {
            if da != db {
                lemma_canonical_decimal_unique_rational(da, db);
            }
        }
        (DdbValue::L(xs), DdbValue::L(ys)) => {
            let ea = embed_ddb_spec21(DdbValue::L(xs));
            let eb = embed_ddb_spec21(DdbValue::L(ys));
            let lx = match ea { ValueWithSet::List(l) => l, _ => Seq::empty() };
            let ly = match eb { ValueWithSet::List(l) => l, _ => Seq::empty() };
            assert(lx == ly);
            assert(lx.len() == xs.len() && ly.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(lx[i] == embed_ddb_spec21(xs[i]));
                assert(ly[i] == embed_ddb_spec21(ys[i]));
                assert(ddb_wf(xs[i]) && ddb_wf(ys[i]));
                lemma_spec21_dynamodb_embedding_injective(xs[i], ys[i]);
            }
            assert(xs =~= ys);
        }
        (DdbValue::M(xs), DdbValue::M(ys)) => {
            let ea = embed_ddb_spec21(DdbValue::M(xs));
            let eb = embed_ddb_spec21(DdbValue::M(ys));
            let mx = match ea { ValueWithSet::Map(m) => m, _ => Seq::empty() };
            let my = match eb { ValueWithSet::Map(m) => m, _ => Seq::empty() };
            assert(mx == my);
            assert(mx.len() == xs.len() && my.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(mx[i] == (xs[i].0, embed_ddb_spec21(xs[i].1)));
                assert(my[i] == (ys[i].0, embed_ddb_spec21(ys[i].1)));
                assert(xs[i].0 == ys[i].0);
                assert(ddb_wf(xs[i].1) && ddb_wf(ys[i].1));
                lemma_spec21_dynamodb_embedding_injective(xs[i].1, ys[i].1);
            }
            assert(xs =~= ys);
        }
        (DdbValue::SS(xs), DdbValue::SS(ys)) => {
            let ea = embed_ddb_spec21(DdbValue::SS(xs));
            let eb = embed_ddb_spec21(DdbValue::SS(ys));
            let sx = match ea { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match eb { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx == sy);
            assert(sx.len() == xs.len() && sy.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(sx[i] == ValueWithSet::Str(xs[i]));
                assert(sy[i] == ValueWithSet::Str(ys[i]));
            }
            assert(xs =~= ys);
        }
        (DdbValue::NS(xs), DdbValue::NS(ys)) => {
            let ea = embed_ddb_spec21(DdbValue::NS(xs));
            let eb = embed_ddb_spec21(DdbValue::NS(ys));
            let sx = match ea { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match eb { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx == sy);
            assert(sx.len() == xs.len() && sy.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(sx[i] == ValueWithSet::Decimal(key_decimal_to_decimal(xs[i])));
                assert(sy[i] == ValueWithSet::Decimal(key_decimal_to_decimal(ys[i])));
                if xs[i] != ys[i] {
                    lemma_canonical_decimal_unique_rational(xs[i], ys[i]);
                }
            }
            assert(xs =~= ys);
        }
        (DdbValue::BS(xs), DdbValue::BS(ys)) => {
            let ea = embed_ddb_spec21(DdbValue::BS(xs));
            let eb = embed_ddb_spec21(DdbValue::BS(ys));
            let sx = match ea { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match eb { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx == sy);
            assert(sx.len() == xs.len() && sy.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(sx[i] == ValueWithSet::Bytes(xs[i]));
                assert(sy[i] == ValueWithSet::Bytes(ys[i]));
            }
            assert(xs =~= ys);
        }
        (DdbValue::SS(xs), DdbValue::NS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::SS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::NS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Str(xs[0]) && sy[0] == ValueWithSet::Decimal(key_decimal_to_decimal(ys[0])));
        }
        (DdbValue::SS(xs), DdbValue::BS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::SS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::BS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Str(xs[0]) && sy[0] == ValueWithSet::Bytes(ys[0]));
        }
        (DdbValue::NS(xs), DdbValue::SS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::NS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::SS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Decimal(key_decimal_to_decimal(xs[0])) && sy[0] == ValueWithSet::Str(ys[0]));
        }
        (DdbValue::NS(xs), DdbValue::BS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::NS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::BS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Decimal(key_decimal_to_decimal(xs[0])) && sy[0] == ValueWithSet::Bytes(ys[0]));
        }
        (DdbValue::BS(xs), DdbValue::SS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::BS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::SS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Bytes(xs[0]) && sy[0] == ValueWithSet::Str(ys[0]));
        }
        (DdbValue::BS(xs), DdbValue::NS(ys)) => {
            let sx = match embed_ddb_spec21(DdbValue::BS(xs)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            let sy = match embed_ddb_spec21(DdbValue::NS(ys)) { ValueWithSet::Set(s) => s, _ => Seq::empty() };
            assert(sx[0] == ValueWithSet::Bytes(xs[0]) && sy[0] == ValueWithSet::Decimal(key_decimal_to_decimal(ys[0])));
        }
        _ => {}
    }
}

/// Every DynamoDB key type (`S`, `N`, `B`) embeds injectively and preserves DynamoDB sort-key order.
pub proof fn lemma_dynamodb_key_types_injective_and_ordered(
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
        // S (String)
        (embed_ddb_spec07(DdbValue::S(s1)) == embed_ddb_spec07(DdbValue::S(s2))) <==> (s1 == s2),
        bytes_lt(s1, s2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Str(s1)),
            encode_component_spec(KeyValueSpec::Str(s2)),
        ),
        // N (Number)
        (embed_ddb_spec07(DdbValue::N(n1)) == embed_ddb_spec07(DdbValue::N(n2))) <==> (n1 == n2),
        (rat_cmp(
            decimal_to_rational(key_decimal_to_decimal(n1)),
            decimal_to_rational(key_decimal_to_decimal(n2)),
        ) == CmpOrder::Less) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Decimal(n1)),
            encode_component_spec(KeyValueSpec::Decimal(n2)),
        ),
        // B (Binary)
        (embed_ddb_spec07(DdbValue::B(b1)) == embed_ddb_spec07(DdbValue::B(b2))) <==> (b1 == b2),
        bytes_lt(b1, b2) <==> bytes_lt(
            encode_component_spec(KeyValueSpec::Bytes(b1)),
            encode_component_spec(KeyValueSpec::Bytes(b2)),
        ),
{
    lemma_single_component_monotone(KeyValueSpec::Str(s1), KeyValueSpec::Str(s2));
    lemma_single_component_monotone(KeyValueSpec::Decimal(n1), KeyValueSpec::Decimal(n2));
    lemma_single_component_monotone(KeyValueSpec::Bytes(b1), KeyValueSpec::Bytes(b2));
    if n1 != n2 {
        lemma_canonical_decimal_unique_rational(n1, n2);
    }
}

// ============================================================================
// 3. S3 / Objects Dialect Embeddings (spec/07 and spec/19-objects.md)
// ============================================================================

/// Embed S3 user metadata (`x-amz-meta-*`, sorted lowercase Str to Str pairs) into a core Map.
pub open spec fn embed_s3_metadata(entries: Seq<(Seq<u8>, Seq<u8>)>) -> Value {
    Value::Map(Seq::new(entries.len(), |i: int| (entries[i].0, Value::Str(entries[i].1))))
}

/// Embed an S3 object version primary key `(key, seq)` where `seq` decreases (`0, -1, -2, ...`) so newest sorts first.
pub open spec fn embed_s3_object_version_key(key: Seq<u8>, seq_num: i64) -> Seq<KeyValueSpec> {
    seq![KeyValueSpec::Str(key), KeyValueSpec::Int(seq_num)]
}

/// Embed an S3 multipart part primary key `(object_id, part_number)`.
pub open spec fn embed_s3_part_key(object_id: Seq<u8>, part_number: i64) -> Seq<KeyValueSpec> {
    seq![KeyValueSpec::Str(object_id), KeyValueSpec::Int(part_number)]
}

/// Embed an S3 multipart upload primary key `(key, upload_id)`.
pub open spec fn embed_s3_upload_key(key: Seq<u8>, upload_id: Seq<u8>) -> Seq<KeyValueSpec> {
    seq![KeyValueSpec::Str(key), KeyValueSpec::Str(upload_id)]
}

/// Helper: S3 user metadata map embedding is injective.
proof fn lemma_embed_s3_metadata_injective(
    m1: Seq<(Seq<u8>, Seq<u8>)>,
    m2: Seq<(Seq<u8>, Seq<u8>)>,
)
    requires
        embed_s3_metadata(m1) == embed_s3_metadata(m2),
    ensures
        m1 == m2,
{
    let em1 = Seq::new(m1.len(), |i: int| (m1[i].0, Value::Str(m1[i].1)));
    let em2 = Seq::new(m2.len(), |i: int| (m2[i].0, Value::Str(m2[i].1)));
    assert(embed_s3_metadata(m1) == Value::Map(em1));
    assert(embed_s3_metadata(m2) == Value::Map(em2));
    assert(em1 == em2);
    assert(em1.len() == m1.len() && em2.len() == m2.len());
    assert forall|i: int| 0 <= i < m1.len() implies m1[i] == m2[i] by {
        assert(em1[i] == em2[i]);
    }
    assert(m1 =~= m2);
}

/// S3 metadata and composite key embeddings are injective, and S3 composite keys preserve listing, version, part and upload order.
pub proof fn lemma_s3_embeddings_injective_and_ordered(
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
        // Object version key `(key, seq)`: ascending UTF-8 key, newest-first (smaller seq) within key.
        (embed_s3_object_version_key(k1, seq1) == embed_s3_object_version_key(k2, seq2)) <==> (k1
            == k2 && seq1 == seq2),
        (bytes_lt(k1, k2) || (k1 == k2 && seq1 < seq2)) <==> bytes_lt(
            encode_tuple_spec(embed_s3_object_version_key(k1, seq1)),
            encode_tuple_spec(embed_s3_object_version_key(k2, seq2)),
        ),
        // Multipart part key `(object_id, part_number)`: ascending part_number within object_id.
        (embed_s3_part_key(oid1, p1) == embed_s3_part_key(oid2, p2)) <==> (oid1 == oid2
            && p1 == p2),
        (bytes_lt(oid1, oid2) || (oid1 == oid2 && p1 < p2)) <==> bytes_lt(
            encode_tuple_spec(embed_s3_part_key(oid1, p1)),
            encode_tuple_spec(embed_s3_part_key(oid2, p2)),
        ),
        // Multipart upload key `(key, upload_id)`: ascending key then ascending upload_id.
        (embed_s3_upload_key(k1, u1) == embed_s3_upload_key(k2, u2)) <==> (k1 == k2 && u1 == u2),
        (bytes_lt(k1, k2) || (k1 == k2 && bytes_lt(u1, u2))) <==> bytes_lt(
            encode_tuple_spec(embed_s3_upload_key(k1, u1)),
            encode_tuple_spec(embed_s3_upload_key(k2, u2)),
        ),
        // User metadata map embedding is injective.
        (embed_s3_metadata(m1) == embed_s3_metadata(m2)) <==> (m1 == m2),
{
    reveal_with_fuel(tuple_lt, 3);
    lemma_bytes_lt_irreflexive(k1);
    lemma_bytes_lt_irreflexive(oid1);
    lemma_bytes_lt_irreflexive(u1);
    let ov1 = embed_s3_object_version_key(k1, seq1);
    let ov2 = embed_s3_object_version_key(k2, seq2);
    assert(tuple_valid(ov1) && tuple_valid(ov2));
    lemma_encode_tuple_strictly_monotone(ov1, ov2);
    assert(ov1.subrange(1, 2) =~= seq![KeyValueSpec::Int(seq1)]);
    assert(ov2.subrange(1, 2) =~= seq![KeyValueSpec::Int(seq2)]);
    assert(ov1.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(ov2.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());

    let pk1 = embed_s3_part_key(oid1, p1);
    let pk2 = embed_s3_part_key(oid2, p2);
    assert(tuple_valid(pk1) && tuple_valid(pk2));
    lemma_encode_tuple_strictly_monotone(pk1, pk2);
    assert(pk1.subrange(1, 2) =~= seq![KeyValueSpec::Int(p1)]);
    assert(pk2.subrange(1, 2) =~= seq![KeyValueSpec::Int(p2)]);
    assert(pk1.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(pk2.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());

    let uk1 = embed_s3_upload_key(k1, u1);
    let uk2 = embed_s3_upload_key(k2, u2);
    assert(tuple_valid(uk1) && tuple_valid(uk2));
    lemma_encode_tuple_strictly_monotone(uk1, uk2);
    assert(uk1.subrange(1, 2) =~= seq![KeyValueSpec::Str(u1)]);
    assert(uk2.subrange(1, 2) =~= seq![KeyValueSpec::Str(u2)]);
    assert(uk1.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(uk2.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());

    if embed_s3_metadata(m1) == embed_s3_metadata(m2) {
        lemma_embed_s3_metadata_injective(m1, m2);
    }
}

// ============================================================================
// 4. MongoDB / Documents Dialect Embeddings (spec/07 and spec/18-documents.md)
// ============================================================================

/// BSON value model covering all 16 supported BSON types in specification 18 (with Binary split into generic subtype 0 and typed subtypes 1..=255).
pub enum BsonValue {
    Document(Seq<(Seq<u8>, BsonValue)>),
    Array(Seq<BsonValue>),
    String(Seq<u8>),
    Bool(bool),
    Null,
    Double(u64),
    Int32(i32),
    Int64(i64),
    Decimal128(Decimal),
    BinGeneric(Seq<u8>),
    BinTyped { subtype: u8, data: Seq<u8> },
    ObjectId(Seq<u8>),
    UtcDatetime(i64),
    Timestamp { t: i64, i: i64 },
    RegExp { pattern: Seq<u8>, options: Seq<u8> },
    MinKey,
    MaxKey,
}

/// Specification 07 embedding table for MongoDB scalar types (`int32`/`int64`/`date` -> Int, `binData`/`objectId` -> Bytes).
pub open spec fn embed_bson_spec07(v: BsonValue) -> Value
    decreases v,
{
    match v {
        BsonValue::Document(entries) => Value::Map(
            Seq::new(
                entries.len(),
                |i: int|
                    if 0 <= i < entries.len() {
                        (entries[i].0, embed_bson_spec07(entries[i].1))
                    } else {
                        arbitrary()
                    },
            ),
        ),
        BsonValue::Array(xs) => Value::List(
            Seq::new(
                xs.len(),
                |i: int| if 0 <= i < xs.len() { embed_bson_spec07(xs[i]) } else { arbitrary() },
            ),
        ),
        BsonValue::String(s) => Value::Str(s),
        BsonValue::Bool(b) => Value::Bool(b),
        BsonValue::Null => Value::Null,
        BsonValue::Double(bits) => Value::Float(FloatBits { bits }),
        BsonValue::Int32(n) => Value::Int(n as i64),
        BsonValue::Int64(n) => Value::Int(n),
        BsonValue::Decimal128(d) => Value::Decimal(d),
        BsonValue::BinGeneric(b) => Value::Bytes(b),
        BsonValue::BinTyped { subtype: _, data } => Value::Bytes(data),
        BsonValue::ObjectId(oid) => Value::Bytes(oid),
        BsonValue::UtcDatetime(ms) => Value::Int(ms),
        BsonValue::Timestamp { t, i } => Value::Map(
            seq![
                (seq![b'i'], Value::Int(i)),
                (seq![b't'], Value::Int(t)),
            ],
        ),
        BsonValue::RegExp { pattern, options } => Value::Map(
            seq![
                (seq![b'$', b'o', b'p', b't', b'i', b'o', b'n', b's'], Value::Str(options)),
                (seq![b'$', b'r', b'e', b'g', b'e', b'x'], Value::Str(pattern)),
            ],
        ),
        BsonValue::MinKey => Value::Map(seq![(seq![b'$', b'm', b'i', b'n', b'K', b'e', b'y'], Value::Int(1))]),
        BsonValue::MaxKey => Value::Map(seq![(seq![b'$', b'm', b'a', b'x', b'K', b'e', b'y'], Value::Int(1))]),
    }
}

/// Counterexamples (Findings 2a and 2b): specification 07's MongoDB table collapses Int32, Int64 and Date, and collapses BinData and ObjectId.
pub proof fn lemma_spec07_mongodb_embedding_not_injective()
    ensures
        BsonValue::Int32(0) != BsonValue::Int64(0),
        BsonValue::Int64(0) != BsonValue::UtcDatetime(0),
        embed_bson_spec07(BsonValue::Int32(0)) == embed_bson_spec07(BsonValue::Int64(0)),
        embed_bson_spec07(BsonValue::Int64(0)) == embed_bson_spec07(BsonValue::UtcDatetime(0)),
        BsonValue::BinGeneric(Seq::new(12, |_i: int| 0u8)) != BsonValue::ObjectId(
            Seq::new(12, |_i: int| 0u8),
        ),
        embed_bson_spec07(BsonValue::BinGeneric(Seq::new(12, |_i: int| 0u8)))
            == embed_bson_spec07(BsonValue::ObjectId(Seq::new(12, |_i: int| 0u8))),
{
}

/// Reserved `$`-wrapper key names from specification 18.
pub open spec fn key_dollar_binary() -> Seq<u8> {
    seq![b'$', b'b', b'i', b'n', b'a', b'r', b'y']
}

pub open spec fn key_dollar_subtype() -> Seq<u8> {
    seq![b'$', b's', b'u', b'b', b'T', b'y', b'p', b'e']
}

pub open spec fn key_dollar_oid() -> Seq<u8> {
    seq![b'$', b'o', b'i', b'd']
}

pub open spec fn key_dollar_date() -> Seq<u8> {
    seq![b'$', b'd', b'a', b't', b'e']
}

pub open spec fn key_dollar_timestamp() -> Seq<u8> {
    seq![b'$', b't', b'i', b'm', b'e', b's', b't', b'a', b'm', b'p']
}

pub open spec fn key_dollar_regex() -> Seq<u8> {
    seq![b'$', b'r', b'e', b'g', b'e', b'x']
}

pub open spec fn key_dollar_options() -> Seq<u8> {
    seq![b'$', b'o', b'p', b't', b'i', b'o', b'n', b's']
}

pub open spec fn key_dollar_minkey() -> Seq<u8> {
    seq![b'$', b'm', b'i', b'n', b'K', b'e', b'y']
}

pub open spec fn key_dollar_maxkey() -> Seq<u8> {
    seq![b'$', b'm', b'a', b'x', b'K', b'e', b'y']
}

/// Whether a user document's sorted key list matches one of specification 18's reserved `$`-wrapper shapes.
pub open spec fn is_reserved_bson_wrapper_keys(entries: Seq<(Seq<u8>, BsonValue)>) -> bool {
    (entries.len() == 2 && entries[0].0 == key_dollar_binary() && entries[1].0 == key_dollar_subtype())
        || (entries.len() == 1 && entries[0].0 == key_dollar_oid())
        || (entries.len() == 1 && entries[0].0 == key_dollar_date())
        || (entries.len() == 1 && entries[0].0 == key_dollar_timestamp())
        || (entries.len() == 2 && entries[0].0 == key_dollar_options()
            && entries[1].0 == key_dollar_regex())
        || (entries.len() == 1 && entries[0].0 == key_dollar_minkey())
        || (entries.len() == 1 && entries[0].0 == key_dollar_maxkey())
}

/// Specification 18 embedding into 9-variant core Value using reserved `$`-wrapper Maps.
pub open spec fn embed_bson_spec18(v: BsonValue) -> Value
    decreases v,
{
    match v {
        BsonValue::Document(entries) => Value::Map(
            Seq::new(
                entries.len(),
                |i: int|
                    if 0 <= i < entries.len() {
                        (entries[i].0, embed_bson_spec18(entries[i].1))
                    } else {
                        arbitrary()
                    },
            ),
        ),
        BsonValue::Array(xs) => Value::List(
            Seq::new(
                xs.len(),
                |i: int| if 0 <= i < xs.len() { embed_bson_spec18(xs[i]) } else { arbitrary() },
            ),
        ),
        BsonValue::String(s) => Value::Str(s),
        BsonValue::Bool(b) => Value::Bool(b),
        BsonValue::Null => Value::Null,
        BsonValue::Double(bits) => Value::Float(FloatBits { bits }),
        BsonValue::Int32(n) => Value::Int(n as i64),
        BsonValue::Int64(n) => Value::Int(n),
        BsonValue::Decimal128(d) => Value::Decimal(d),
        BsonValue::BinGeneric(b) => Value::Bytes(b),
        BsonValue::BinTyped { subtype, data } => Value::Map(
            seq![
                (key_dollar_binary(), Value::Bytes(data)),
                (key_dollar_subtype(), Value::Int(subtype as i64)),
            ],
        ),
        BsonValue::ObjectId(oid) => Value::Map(seq![(key_dollar_oid(), Value::Str(bytes_to_hex(oid)))]),
        BsonValue::UtcDatetime(ms) => Value::Map(seq![(key_dollar_date(), Value::Int(ms))]),
        BsonValue::Timestamp { t, i } => Value::Map(
            seq![(
                key_dollar_timestamp(),
                Value::Map(seq![(seq![b'i'], Value::Int(i)), (seq![b't'], Value::Int(t))]),
            )],
        ),
        BsonValue::RegExp { pattern, options } => Value::Map(
            seq![
                (key_dollar_options(), Value::Str(options)),
                (key_dollar_regex(), Value::Str(pattern)),
            ],
        ),
        BsonValue::MinKey => Value::Map(seq![(key_dollar_minkey(), Value::Int(1))]),
        BsonValue::MaxKey => Value::Map(seq![(key_dollar_maxkey(), Value::Int(1))]),
    }
}

/// Counterexample (Finding 2c): specification 18 still collapses BSON Int32 and Int64 on values in i32 range.
pub proof fn lemma_spec18_mongodb_int32_int64_collision()
    ensures
        BsonValue::Int32(0) != BsonValue::Int64(0),
        embed_bson_spec18(BsonValue::Int32(0)) == embed_bson_spec18(BsonValue::Int64(0)),
{
}

/// Well-formedness of a BSON value under specification 18 when Int32 is normalized into Int64.
pub open spec fn bson_spec18_wf_unified_int(v: BsonValue) -> bool
    decreases v,
{
    match v {
        BsonValue::Int32(_) => false,
        BsonValue::BinTyped { subtype, data: _ } => subtype != 0u8,
        BsonValue::ObjectId(oid) => oid.len() == 12,
        BsonValue::Array(xs) => forall|i: int|
            #![auto]
            0 <= i < xs.len() ==> bson_spec18_wf_unified_int(xs[i]),
        BsonValue::Document(entries) => map_keys_sorted(
            Seq::new(entries.len(), |i: int| (entries[i].0, Value::Null)),
        ) && !is_reserved_bson_wrapper_keys(entries)
            && forall|i: int|
                #![auto]
                0 <= i < entries.len() ==> bson_spec18_wf_unified_int(entries[i].1),
        _ => true,
    }
}

/// Under specification 18's reserved `$`-wrapper restriction, once Int32 and Int64 are unified into Int64, the BSON embedding is injective across all remaining types.
pub proof fn lemma_spec18_mongodb_embedding_injective_unified_int(a: BsonValue, b: BsonValue)
    requires
        bson_spec18_wf_unified_int(a),
        bson_spec18_wf_unified_int(b),
        embed_bson_spec18(a) == embed_bson_spec18(b),
    ensures
        a == b,
    decreases a, b,
{
    match (a, b) {
        (BsonValue::Decimal128(da), BsonValue::Decimal128(db)) => {
            assert(da == db);
        }
        (BsonValue::ObjectId(oa), BsonValue::ObjectId(ob)) => {
            if let (Value::Map(ma), Value::Map(mb)) = (embed_bson_spec18(a), embed_bson_spec18(b)) {
                assert(ma[0] == mb[0]);
                lemma_bytes_to_hex_monotone(oa, ob);
            }
        }
        (BsonValue::BinTyped { subtype: sa, data: da }, BsonValue::BinTyped { subtype: sb, data: db }) => {
            if let (Value::Map(ma), Value::Map(mb)) = (embed_bson_spec18(a), embed_bson_spec18(b)) {
                assert(ma[0] == mb[0] && ma[1] == mb[1]);
            }
        }
        (BsonValue::UtcDatetime(ma), BsonValue::UtcDatetime(mb)) => {
            if let (Value::Map(ea), Value::Map(eb)) = (embed_bson_spec18(a), embed_bson_spec18(b)) {
                assert(ea[0] == eb[0]);
            }
        }
        (BsonValue::Timestamp { t: ta, i: ia }, BsonValue::Timestamp { t: tb, i: ib }) => {
            if let (Value::Map(ea), Value::Map(eb)) = (embed_bson_spec18(a), embed_bson_spec18(b)) {
                assert(ea[0] == eb[0]);
                if let (Value::Map(ina), Value::Map(inb)) = (ea[0].1, eb[0].1) {
                    assert(ina[0] == inb[0] && ina[1] == inb[1]);
                }
            }
        }
        (
            BsonValue::RegExp { pattern: pa, options: oa },
            BsonValue::RegExp { pattern: pb, options: ob },
        ) => {
            if let (Value::Map(ea), Value::Map(eb)) = (embed_bson_spec18(a), embed_bson_spec18(b)) {
                assert(ea[0] == eb[0] && ea[1] == eb[1]);
            }
        }
        (BsonValue::Array(xs), BsonValue::Array(ys)) => {
            let ea = embed_bson_spec18(BsonValue::Array(xs));
            let eb = embed_bson_spec18(BsonValue::Array(ys));
            let lx = match ea { Value::List(l) => l, _ => Seq::empty() };
            let ly = match eb { Value::List(l) => l, _ => Seq::empty() };
            assert(lx == ly);
            assert(lx.len() == xs.len() && ly.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(lx[i] == embed_bson_spec18(xs[i]));
                assert(ly[i] == embed_bson_spec18(ys[i]));
                assert(bson_spec18_wf_unified_int(xs[i]));
                assert(bson_spec18_wf_unified_int(ys[i]));
                lemma_spec18_mongodb_embedding_injective_unified_int(xs[i], ys[i]);
            }
            assert(xs =~= ys);
        }
        (BsonValue::Document(xs), BsonValue::Document(ys)) => {
            let ea = embed_bson_spec18(BsonValue::Document(xs));
            let eb = embed_bson_spec18(BsonValue::Document(ys));
            let mx = match ea { Value::Map(m) => m, _ => Seq::empty() };
            let my = match eb { Value::Map(m) => m, _ => Seq::empty() };
            assert(mx == my);
            assert(mx.len() == xs.len() && my.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                assert(mx[i] == (xs[i].0, embed_bson_spec18(xs[i].1)));
                assert(my[i] == (ys[i].0, embed_bson_spec18(ys[i].1)));
                assert(xs[i].0 == ys[i].0);
                assert(bson_spec18_wf_unified_int(xs[i].1));
                assert(bson_spec18_wf_unified_int(ys[i].1));
                lemma_spec18_mongodb_embedding_injective_unified_int(xs[i].1, ys[i].1);
            }
            assert(xs =~= ys);
        }
        _ => {
            if let Value::Map(ma) = embed_bson_spec18(a) {
                let mb = match embed_bson_spec18(b) { Value::Map(m) => m, _ => Seq::empty() };
                assert(ma == mb);
                assert(ma.len() == mb.len());
                if ma.len() >= 1 {
                    assert(ma[0].0 == mb[0].0);
                }
                if ma.len() >= 2 {
                    assert(ma[1].0 == mb[1].0);
                }
            }
        }
    }
}

/// Scalar BSON key value in MongoDB's BSON comparison order (specification 18 lines 79-89).
pub enum BsonScalarKey {
    MinKey,
    Null,
    NaN,
    NegInf,
    FiniteNum(KeyDecimalSpec),
    PosInf,
    String(Seq<u8>),
    Binary { subtype: u8, data: Seq<u8> },
    ObjectId(Seq<u8>),
    Bool(bool),
    UtcDatetime(i64),
    Timestamp { t: i64, i: i64 },
    RegExp { pattern: Seq<u8>, options: Seq<u8> },
    MaxKey,
}

/// Well-formedness of a scalar BSON key (canonical decimal for finite numbers, 12-byte ObjectId).
pub open spec fn bson_scalar_key_wf(k: BsonScalarKey) -> bool {
    match k {
        BsonScalarKey::FiniteNum(d) => decimal_is_canonical(d),
        BsonScalarKey::ObjectId(oid) => oid.len() == 12,
        BsonScalarKey::Binary { subtype: _, data } => data.len() <= i64::MAX,
        _ => true,
    }
}

/// BSON comparison type rank per specification 18 lines 81-89.
pub open spec fn bson_key_rank(k: BsonScalarKey) -> i64 {
    match k {
        BsonScalarKey::MinKey => 0,
        BsonScalarKey::Null => 1,
        BsonScalarKey::NaN => 2,
        BsonScalarKey::NegInf => 3,
        BsonScalarKey::FiniteNum(_) => 4,
        BsonScalarKey::PosInf => 5,
        BsonScalarKey::String(_) => 6,
        BsonScalarKey::Binary { .. } => 9,
        BsonScalarKey::ObjectId(_) => 10,
        BsonScalarKey::Bool(_) => 11,
        BsonScalarKey::UtcDatetime(_) => 12,
        BsonScalarKey::Timestamp { .. } => 13,
        BsonScalarKey::RegExp { .. } => 14,
        BsonScalarKey::MaxKey => 15,
    }
}

/// MongoDB's BSON scalar comparison order across ranks and within each rank.
pub open spec fn bson_scalar_key_lt(a: BsonScalarKey, b: BsonScalarKey) -> bool {
    if bson_key_rank(a) != bson_key_rank(b) {
        bson_key_rank(a) < bson_key_rank(b)
    } else {
        match (a, b) {
            (BsonScalarKey::FiniteNum(x), BsonScalarKey::FiniteNum(y)) => rat_cmp(
                decimal_to_rational(key_decimal_to_decimal(x)),
                decimal_to_rational(key_decimal_to_decimal(y)),
            ) == CmpOrder::Less,
            (BsonScalarKey::String(x), BsonScalarKey::String(y)) => bytes_lt(x, y),
            (
                BsonScalarKey::Binary { subtype: sa, data: da },
                BsonScalarKey::Binary { subtype: sb, data: db },
            ) => (da.len() < db.len()) || (da.len() == db.len() && (sa < sb || (sa == sb
                && bytes_lt(da, db)))),
            (BsonScalarKey::ObjectId(x), BsonScalarKey::ObjectId(y)) => bytes_lt(x, y),
            (BsonScalarKey::Bool(x), BsonScalarKey::Bool(y)) => !x && y,
            (BsonScalarKey::UtcDatetime(x), BsonScalarKey::UtcDatetime(y)) => x < y,
            (
                BsonScalarKey::Timestamp { t: ta, i: ia },
                BsonScalarKey::Timestamp { t: tb, i: ib },
            ) => ta < tb || (ta == tb && ia < ib),
            (
                BsonScalarKey::RegExp { pattern: pa, options: oa },
                BsonScalarKey::RegExp { pattern: pb, options: ob },
            ) => bytes_lt(pa, pb) || (pa == pb && bytes_lt(oa, ob)),
            _ => false,
        }
    }
}

/// Tuple key encoding of a scalar BSON key per specification 18 lines 79-89.
pub open spec fn embed_bson_key_tuple(k: BsonScalarKey) -> Seq<KeyValueSpec> {
    match k {
        BsonScalarKey::MinKey => seq![KeyValueSpec::Int(0)],
        BsonScalarKey::Null => seq![KeyValueSpec::Int(1)],
        BsonScalarKey::NaN => seq![KeyValueSpec::Int(2)],
        BsonScalarKey::NegInf => seq![KeyValueSpec::Int(3)],
        BsonScalarKey::FiniteNum(d) => seq![KeyValueSpec::Int(4), KeyValueSpec::Decimal(d)],
        BsonScalarKey::PosInf => seq![KeyValueSpec::Int(5)],
        BsonScalarKey::String(s) => seq![KeyValueSpec::Int(6), KeyValueSpec::Str(s)],
        BsonScalarKey::Binary { subtype, data } => seq![
            KeyValueSpec::Int(9),
            KeyValueSpec::Int(data.len() as i64),
            KeyValueSpec::Int(subtype as i64),
            KeyValueSpec::Bytes(data),
        ],
        BsonScalarKey::ObjectId(oid) => seq![KeyValueSpec::Int(10), KeyValueSpec::Bytes(oid)],
        BsonScalarKey::Bool(b) => seq![KeyValueSpec::Int(11), KeyValueSpec::Bool(b)],
        BsonScalarKey::UtcDatetime(ms) => seq![KeyValueSpec::Int(12), KeyValueSpec::Int(ms)],
        BsonScalarKey::Timestamp { t, i } => seq![
            KeyValueSpec::Int(13),
            KeyValueSpec::Int(t),
            KeyValueSpec::Int(i),
        ],
        BsonScalarKey::RegExp { pattern, options } => seq![
            KeyValueSpec::Int(14),
            KeyValueSpec::Str(pattern),
            KeyValueSpec::Str(options),
        ],
        BsonScalarKey::MaxKey => seq![KeyValueSpec::Int(15)],
    }
}

/// MongoDB's `(rank, value)` tuple key encoding is injective and preserves BSON comparison order in encoded bytes.
pub proof fn lemma_mongodb_key_encoding_injective_and_ordered(a: BsonScalarKey, b: BsonScalarKey)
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
    reveal_with_fuel(tuple_lt, 5);
    let ta = embed_bson_key_tuple(a);
    let tb = embed_bson_key_tuple(b);
    assert(tuple_valid(ta) && tuple_valid(tb));
    lemma_encode_tuple_strictly_monotone(ta, tb);
    lemma_encode_tuple_injective(ta, tb);
    if ta.len() == tb.len() && ta.len() == 1 {
        assert(ta.subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
        assert(tb.subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    }
    if ta.len() == tb.len() && ta.len() >= 2 {
        assert(ta.subrange(1, ta.len() as int)[0] == ta[1]);
        assert(tb.subrange(1, tb.len() as int)[0] == tb[1]);
    }
    if ta.len() == tb.len() && ta.len() == 2 {
        assert(ta.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
        assert(tb.subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    }
    if ta.len() == tb.len() && ta.len() >= 3 {
        assert(ta.subrange(1, ta.len() as int).subrange(1, (ta.len() - 1) as int)[0] == ta[2]);
        assert(tb.subrange(1, tb.len() as int).subrange(1, (tb.len() - 1) as int)[0] == tb[2]);
    }
    if ta.len() == tb.len() && ta.len() == 3 {
        assert(ta.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
        assert(tb.subrange(1, 3).subrange(1, 2).subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    }
    if ta.len() == tb.len() && ta.len() == 4 {
        assert(ta.subrange(1, 4).subrange(1, 3).subrange(1, 2)[0] == ta[3]);
        assert(tb.subrange(1, 4).subrange(1, 3).subrange(1, 2)[0] == tb[3]);
        assert(ta.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
            =~= Seq::<KeyValueSpec>::empty());
        assert(tb.subrange(1, 4).subrange(1, 3).subrange(1, 2).subrange(1, 1)
            =~= Seq::<KeyValueSpec>::empty());
    }
    match (a, b) {
        (BsonScalarKey::FiniteNum(x), BsonScalarKey::FiniteNum(y)) => {
            if x != y {
                lemma_canonical_decimal_unique_rational(x, y);
            }
        }
        (BsonScalarKey::String(x), BsonScalarKey::String(y)) => {
            lemma_bytes_lt_irreflexive(x);
        }
        (BsonScalarKey::Binary { data: x, .. }, BsonScalarKey::Binary { data: y, .. }) => {
            lemma_bytes_lt_irreflexive(x);
        }
        (BsonScalarKey::ObjectId(x), BsonScalarKey::ObjectId(y)) => {
            lemma_bytes_lt_irreflexive(x);
        }
        (
            BsonScalarKey::RegExp { pattern: pa, options: oa },
            BsonScalarKey::RegExp { pattern: pb, options: ob },
        ) => {
            lemma_bytes_lt_irreflexive(pa);
            lemma_bytes_lt_irreflexive(oa);
        }
        _ => {}
    }
}

} // verus!
