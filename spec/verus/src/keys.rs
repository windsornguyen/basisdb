//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Executable typed tuple key encoding with ordered variable-length integers
//! and machine-checked injectivity, round-trip, monotonicity and prefix proofs.

use crate::value::{
    bytes_lt, canonical_float_bits, decimal_to_rational, ext_real_cmp, float_exp, float_frac,
    float_is_canonical, float_is_nan, float_is_zero, float_sign, float_sort_key,
    float_to_extended_real, lemma_bytes_lt_asymmetric, lemma_bytes_lt_irreflexive,
    lemma_bytes_lt_transitive, lemma_bytes_lt_trichotomy, lemma_ext_real_cmp_antisymmetric,
    lemma_float_sort_key_matches_extended_real, lemma_pow10_add, lemma_pow10_positive, pow10,
    rat_cmp, CmpOrder, Decimal, FloatBits, Value, CANONICAL_NAN_BITS, POS_ZERO_BITS,
};
use vstd::prelude::*;

verus! {

/// Component tag byte for signed 64-bit integers.
pub const TAG_INT: u8 = 0x01;

/// Component tag byte for UTF-8 strings.
pub const TAG_STR: u8 = 0x02;

/// Component tag byte for booleans.
pub const TAG_BOOL: u8 = 0x03;

/// Component tag byte for raw byte strings.
pub const TAG_BYTES: u8 = 0x04;

/// Component tag byte for IEEE 754 binary64 floats.
pub const TAG_FLOAT: u8 = 0x05;

/// Component tag byte for arbitrary-precision decimals.
pub const TAG_DECIMAL: u8 = 0x06;

/// Component tag byte for null values, sorting last.
pub const TAG_NULL: u8 = 0xFF;

/// Ordered varint header byte for zero (0 to 109 occupy 0x88 through 0xF5).
pub const VARINT_ZERO: u8 = 0x88;

/// Largest integer encoded in the single varint header byte alone.
pub const VARINT_SMALL_MAX: i64 = 109;

/// Sign byte for negative decimals.
pub const DEC_NEG: u8 = 0x00;

/// Sign byte for zero decimal.
pub const DEC_ZERO: u8 = 0x01;

/// Sign byte for positive decimals.
pub const DEC_POS: u8 = 0x02;

/// Executable canonical decimal in normalized scientific form.
#[derive(Clone, PartialEq, Eq)]
pub enum KeyDecimal {
    Zero,
    NonZero { neg: bool, exp: i64, digits: Vec<u8> },
}

/// Executable keyable core value component.
#[derive(Clone, PartialEq, Eq)]
pub enum KeyValue {
    Int(i64),
    Str(Vec<u8>),
    Bool(bool),
    Bytes(Vec<u8>),
    Float(u64),
    Decimal(KeyDecimal),
    Null,
}

/// Abstract view of a keyable decimal in spec code.
pub enum KeyDecimalSpec {
    Zero,
    NonZero { neg: bool, exp: i64, digits: Seq<u8> },
}

/// Abstract view of a keyable value component in spec code.
pub enum KeyValueSpec {
    Int(i64),
    Str(Seq<u8>),
    Bool(bool),
    Bytes(Seq<u8>),
    Float(u64),
    Decimal(KeyDecimalSpec),
    Null,
}

/// Typed error returned when decoding malformed key bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    InvalidTag,
    InvalidBool,
    InvalidVarint,
    InvalidEscape,
    InvalidFloat,
    InvalidDecimal,
}

impl View for KeyDecimal {
    type V = KeyDecimalSpec;

    open spec fn view(&self) -> KeyDecimalSpec {
        match self {
            KeyDecimal::Zero => KeyDecimalSpec::Zero,
            KeyDecimal::NonZero { neg, exp, digits } => KeyDecimalSpec::NonZero {
                neg: *neg,
                exp: *exp,
                digits: digits@,
            },
        }
    }
}

impl View for KeyValue {
    type V = KeyValueSpec;

    open spec fn view(&self) -> KeyValueSpec {
        match self {
            KeyValue::Int(n) => KeyValueSpec::Int(*n),
            KeyValue::Str(s) => KeyValueSpec::Str(s@),
            KeyValue::Bool(b) => KeyValueSpec::Bool(*b),
            KeyValue::Bytes(b) => KeyValueSpec::Bytes(b@),
            KeyValue::Float(bits) => KeyValueSpec::Float(*bits),
            KeyValue::Decimal(d) => KeyValueSpec::Decimal(d@),
            KeyValue::Null => KeyValueSpec::Null,
        }
    }
}

/// Map a sequence of executable key values to their abstract spec tuple.
pub open spec fn tuple_view(xs: Seq<KeyValue>) -> Seq<KeyValueSpec> {
    Seq::new(xs.len(), |i: int| xs[i]@)
}

/// Exact base-10 integer value of a sequence of decimal digits `0..=9`.
pub open spec fn digits_to_nat(ds: Seq<u8>) -> int
    decreases ds.len(),
{
    if ds.len() == 0 {
        0int
    } else {
        digits_to_nat(ds.drop_last()) * 10int + ds.last() as int
    }
}

/// Whether a decimal is in canonical scientific form with no leading or trailing zeros.
pub open spec fn decimal_is_canonical(d: KeyDecimalSpec) -> bool {
    match d {
        KeyDecimalSpec::Zero => true,
        KeyDecimalSpec::NonZero { neg: _, exp: _, digits } => {
            digits.len() >= 1 && (forall|i: int| 0 <= i < digits.len() ==> digits[i] <= 9u8)
                && digits[0] >= 1u8 && digits[digits.len() - 1] >= 1u8
        }
    }
}

/// Exact core Decimal value denoted by a key decimal.
pub open spec fn key_decimal_to_decimal(d: KeyDecimalSpec) -> Decimal {
    match d {
        KeyDecimalSpec::Zero => Decimal { coeff: 0, exp: 0 },
        KeyDecimalSpec::NonZero { neg, exp, digits } => {
            let mag = digits_to_nat(digits);
            Decimal {
                coeff: if neg { -mag } else { mag },
                exp: exp as int - (digits.len() as int - 1),
            }
        }
    }
}

/// Exact core Value denoted by a key component.
pub open spec fn key_value_to_value(k: KeyValueSpec) -> Value {
    match k {
        KeyValueSpec::Int(n) => Value::Int(n),
        KeyValueSpec::Str(s) => Value::Str(s),
        KeyValueSpec::Bool(b) => Value::Bool(b),
        KeyValueSpec::Bytes(b) => Value::Bytes(b),
        KeyValueSpec::Float(bits) => Value::Float(FloatBits { bits }),
        KeyValueSpec::Decimal(d) => Value::Decimal(key_decimal_to_decimal(d)),
        KeyValueSpec::Null => Value::Null,
    }
}

/// Component tag byte for a key value.
pub open spec fn key_tag(k: KeyValueSpec) -> u8 {
    match k {
        KeyValueSpec::Int(_) => TAG_INT,
        KeyValueSpec::Str(_) => TAG_STR,
        KeyValueSpec::Bool(_) => TAG_BOOL,
        KeyValueSpec::Bytes(_) => TAG_BYTES,
        KeyValueSpec::Float(_) => TAG_FLOAT,
        KeyValueSpec::Decimal(_) => TAG_DECIMAL,
        KeyValueSpec::Null => TAG_NULL,
    }
}

/// Canonical form of a key component (floats normalized, decimals required canonical).
pub open spec fn canonicalize_key_value(k: KeyValueSpec) -> KeyValueSpec {
    match k {
        KeyValueSpec::Float(bits) => KeyValueSpec::Float(canonical_float_bits(bits)),
        other => other,
    }
}

/// Whether a key component is valid for encoding (decimals are canonical).
pub open spec fn key_value_valid(k: KeyValueSpec) -> bool {
    match k {
        KeyValueSpec::Decimal(d) => decimal_is_canonical(d),
        _ => true,
    }
}

/// Whether a key component is strictly canonical (so decode(encode(k)) == k literally).
pub open spec fn key_value_canonical(k: KeyValueSpec) -> bool {
    match k {
        KeyValueSpec::Float(bits) => float_is_canonical(bits),
        KeyValueSpec::Decimal(d) => decimal_is_canonical(d),
        _ => true,
    }
}

/// Whether every component of a tuple is valid for encoding.
pub open spec fn tuple_valid(t: Seq<KeyValueSpec>) -> bool {
    forall|i: int| 0 <= i < t.len() ==> #[trigger] key_value_valid(t[i])
}

/// Whether every component of a tuple is strictly canonical.
pub open spec fn tuple_canonical(t: Seq<KeyValueSpec>) -> bool {
    forall|i: int| 0 <= i < t.len() ==> #[trigger] key_value_canonical(t[i])
}

/// Value equivalence on key components (identical tag and equal value within tag).
pub open spec fn key_value_equiv(a: KeyValueSpec, b: KeyValueSpec) -> bool {
    canonicalize_key_value(a) == canonicalize_key_value(b)
}

/// Strict component order: by tag across tags, by exact value order within a tag.
pub open spec fn key_value_lt(a: KeyValueSpec, b: KeyValueSpec) -> bool {
    if key_tag(a) != key_tag(b) {
        key_tag(a) < key_tag(b)
    } else {
        match (a, b) {
            (KeyValueSpec::Int(x), KeyValueSpec::Int(y)) => x < y,
            (KeyValueSpec::Str(x), KeyValueSpec::Str(y)) => bytes_lt(x, y),
            (KeyValueSpec::Bool(x), KeyValueSpec::Bool(y)) => !x && y,
            (KeyValueSpec::Bytes(x), KeyValueSpec::Bytes(y)) => bytes_lt(x, y),
            (KeyValueSpec::Float(x), KeyValueSpec::Float(y)) => ext_real_cmp(
                float_to_extended_real(x),
                float_to_extended_real(y),
            ) == CmpOrder::Less,
            (KeyValueSpec::Decimal(x), KeyValueSpec::Decimal(y)) => rat_cmp(
                decimal_to_rational(key_decimal_to_decimal(x)),
                decimal_to_rational(key_decimal_to_decimal(y)),
            ) == CmpOrder::Less,
            _ => false,
        }
    }
}

/// Componentwise value equivalence on tuples.
pub open spec fn tuple_equiv(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>) -> bool {
    a.len() == b.len() && forall|i: int| 0 <= i < a.len() ==> key_value_equiv(a[i], b[i])
}

/// Whether tuple `p` is a prefix of tuple `t` up to component value equivalence.
pub open spec fn tuple_prefix_equiv(p: Seq<KeyValueSpec>, t: Seq<KeyValueSpec>) -> bool {
    p.len() <= t.len() && forall|i: int| 0 <= i < p.len() ==> key_value_equiv(p[i], t[i])
}

/// Strict lexicographical order on typed tuples of mixed kinds.
pub open spec fn tuple_lt(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>) -> bool
    decreases a.len(),
{
    if a.len() == 0 {
        b.len() > 0
    } else if b.len() == 0 {
        false
    } else if !key_value_equiv(a[0], b[0]) {
        key_value_lt(a[0], b[0])
    } else {
        tuple_lt(a.subrange(1, a.len() as int), b.subrange(1, b.len() as int))
    }
}

/// Whether byte sequence `p` is a prefix of byte sequence `b`.
pub open spec fn bytes_prefix(p: Seq<u8>, b: Seq<u8>) -> bool {
    p.len() <= b.len() && b.subrange(0, p.len() as int) == p
}

/// Whether `a` is strictly less than `b` at an index strictly before both lengths end.
pub open spec fn bytes_strictly_diverge_lt(a: Seq<u8>, b: Seq<u8>) -> bool {
    exists|i: int|
        0 <= i < a.len() && i < b.len() && a.subrange(0, i) == b.subrange(0, i) && a[i] < b[i]
}

/// Bitwise complement of every byte in a sequence.
pub open spec fn invert_bytes(s: Seq<u8>) -> Seq<u8> {
    Seq::new(s.len(), |i: int| (s[i] ^ 0xFFu8))
}

/// Strictly diverging byte sequences satisfy bytewise less-than.
pub proof fn lemma_strictly_diverge_implies_bytes_lt(a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_strictly_diverge_lt(a, b),
    ensures
        bytes_lt(a, b),
    decreases a.len(),
{
    let i = choose|i: int|
        0 <= i < a.len() && i < b.len() && a.subrange(0, i) == b.subrange(0, i) && a[i] < b[i];
    if i == 0 {
        assert(a[0] < b[0]);
    } else {
        assert(a[0] == a.subrange(0, i)[0]);
        assert(b[0] == b.subrange(0, i)[0]);
        let a1 = a.subrange(1, a.len() as int);
        let b1 = b.subrange(1, b.len() as int);
        let j = i - 1;
        assert forall|t: int| 0 <= t < j implies a1.subrange(0, j)[t] == b1.subrange(0, j)[t] by {
            assert(a1.subrange(0, j)[t] == a.subrange(0, i)[t + 1]);
            assert(b1.subrange(0, j)[t] == b.subrange(0, i)[t + 1]);
        }
        assert(a1.subrange(0, j) =~= b1.subrange(0, j));
        assert(a1[j] == a[i]);
        assert(b1[j] == b[i]);
        assert(bytes_strictly_diverge_lt(a1, b1));
        lemma_strictly_diverge_implies_bytes_lt(a1, b1);
    }
}

/// Strictly diverging byte sequences remain strictly diverging after appending any suffixes.
pub proof fn lemma_strictly_diverge_concat(
    a: Seq<u8>,
    b: Seq<u8>,
    sa: Seq<u8>,
    sb: Seq<u8>,
)
    requires
        bytes_strictly_diverge_lt(a, b),
    ensures
        bytes_strictly_diverge_lt(a + sa, b + sb),
        bytes_lt(a + sa, b + sb),
{
    let i = choose|i: int|
        0 <= i < a.len() && i < b.len() && a.subrange(0, i) == b.subrange(0, i) && a[i] < b[i];
    let pa = a + sa;
    let pb = b + sb;
    assert(pa.subrange(0, i) =~= a.subrange(0, i));
    assert(pb.subrange(0, i) =~= b.subrange(0, i));
    assert(pa[i] == a[i]);
    assert(pb[i] == b[i]);
    assert(bytes_strictly_diverge_lt(pa, pb));
    lemma_strictly_diverge_implies_bytes_lt(pa, pb);
}

/// Strictly diverging byte sequences remain strictly diverging after prepending an equal prefix.
pub proof fn lemma_strictly_diverge_prepend(p: Seq<u8>, a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_strictly_diverge_lt(a, b),
    ensures
        bytes_strictly_diverge_lt(p + a, p + b),
{
    let i = choose|i: int|
        0 <= i < a.len() && i < b.len() && a.subrange(0, i) == b.subrange(0, i) && a[i] < b[i];
    let pa = p + a;
    let pb = p + b;
    let idx = p.len() + i;
    assert forall|t: int| 0 <= t < idx implies pa.subrange(0, idx)[t] == pb.subrange(0, idx)[t] by {
        if t < p.len() {
            assert(pa[t] == p[t] && pb[t] == p[t]);
        } else {
            assert(pa[t] == a.subrange(0, i)[t - p.len()]);
            assert(pb[t] == b.subrange(0, i)[t - p.len()]);
        }
    }
    assert(pa.subrange(0, idx) =~= pb.subrange(0, idx));
    assert(pa[idx] == a[i]);
    assert(pb[idx] == b[i]);
    assert(bytes_strictly_diverge_lt(pa, pb));
}

/// Prepending an equal prefix preserves bytewise less-than.
pub proof fn lemma_bytes_lt_prepend(p: Seq<u8>, a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_lt(a, b),
    ensures
        bytes_lt(p + a, p + b),
    decreases p.len(),
{
    if p.len() == 0 {
        assert(p + a =~= a);
        assert(p + b =~= b);
    } else {
        let pt = p.subrange(1, p.len() as int);
        assert((p + a).subrange(1, (p + a).len() as int) =~= pt + a);
        assert((p + b).subrange(1, (p + b).len() as int) =~= pt + b);
        lemma_bytes_lt_prepend(pt, a, b);
    }
}

/// Two strictly diverging byte sequences cannot both match prefixes of `bytes` starting at `pos`.
pub proof fn lemma_strictly_diverge_disjoint_at(
    bytes: Seq<u8>,
    pos: int,
    ea: Seq<u8>,
    eb: Seq<u8>,
)
    requires
        0 <= pos,
        pos + ea.len() <= bytes.len(),
        pos + eb.len() <= bytes.len(),
        bytes.subrange(pos, pos + ea.len() as int) == ea,
        bytes.subrange(pos, pos + eb.len() as int) == eb,
        bytes_strictly_diverge_lt(ea, eb) || bytes_strictly_diverge_lt(eb, ea),
    ensures
        false,
{
    if bytes_strictly_diverge_lt(ea, eb) {
        let i = choose|i: int|
            0 <= i < ea.len() && i < eb.len() && ea.subrange(0, i) == eb.subrange(0, i)
                && ea[i] < eb[i];
        assert(ea[i] == bytes[pos + i]);
        assert(eb[i] == bytes[pos + i]);
    } else {
        let i = choose|i: int|
            0 <= i < eb.len() && i < ea.len() && eb.subrange(0, i) == ea.subrange(0, i)
                && eb[i] < ea[i];
        assert(eb[i] == bytes[pos + i]);
        assert(ea[i] == bytes[pos + i]);
    }
}

/// Concatenating two self-delimiting parts preserves strict byte divergence.
pub proof fn lemma_pair_strictly_diverge_lt(
    p1: Seq<u8>,
    q1: Seq<u8>,
    p2: Seq<u8>,
    q2: Seq<u8>,
)
    requires
        bytes_strictly_diverge_lt(p1, p2) || (p1 == p2 && bytes_strictly_diverge_lt(q1, q2)),
    ensures
        bytes_strictly_diverge_lt(p1 + q1, p2 + q2),
{
    if bytes_strictly_diverge_lt(p1, p2) {
        lemma_strictly_diverge_concat(p1, p2, q1, q2);
    } else {
        lemma_strictly_diverge_prepend(p1, q1, q2);
    }
}

/// Equal-length byte prefixes compare and cancel lexicographically when concatenated with suffixes.
pub proof fn lemma_bytes_equal_len_concat_iff(
    p1: Seq<u8>,
    q1: Seq<u8>,
    p2: Seq<u8>,
    q2: Seq<u8>,
)
    requires
        p1.len() == p2.len(),
    ensures
        bytes_lt(p1 + q1, p2 + q2) <==> (bytes_lt(p1, p2) || (p1 == p2 && bytes_lt(q1, q2))),
        ((p1 + q1) == (p2 + q2)) <==> (p1 == p2 && q1 == q2),
        bytes_lt(p1, p2) <==> bytes_strictly_diverge_lt(p1, p2),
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
        lemma_bytes_equal_len_concat_iff(p1t, q1, p2t, q2);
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
        if bytes_lt(p1, p2) {
            if p1[0] < p2[0] {
                assert(p1.subrange(0, 0) =~= p2.subrange(0, 0));
                assert(bytes_strictly_diverge_lt(p1, p2));
            } else {
                assert(p1 =~= seq![p1[0]] + p1t);
                assert(p2 =~= seq![p2[0]] + p2t);
                lemma_strictly_diverge_prepend(seq![p1[0]], p1t, p2t);
            }
        }
        if bytes_strictly_diverge_lt(p1, p2) {
            lemma_strictly_diverge_implies_bytes_lt(p1, p2);
        }
    }
}

/// Appending a non-empty suffix produces a strictly greater byte sequence.
pub proof fn lemma_bytes_lt_proper_prefix(p: Seq<u8>, s: Seq<u8>)
    requires
        s.len() > 0,
    ensures
        bytes_lt(p, p + s),
    decreases p.len(),
{
    if p.len() == 0 {
        assert(p + s =~= s);
    } else {
        let pt = p.subrange(1, p.len() as int);
        assert((p + s).subrange(1, (p + s).len() as int) =~= pt + s);
        lemma_bytes_lt_proper_prefix(pt, s);
    }
}

/// Bitwise inversion reverses strictly diverging byte order while preserving prefix-freeness.
pub proof fn lemma_invert_reverses_strictly_diverge(a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_strictly_diverge_lt(a, b),
    ensures
        bytes_strictly_diverge_lt(invert_bytes(b), invert_bytes(a)),
{
    let i = choose|i: int|
        0 <= i < a.len() && i < b.len() && a.subrange(0, i) == b.subrange(0, i) && a[i] < b[i];
    let ia = invert_bytes(a);
    let ib = invert_bytes(b);
    assert forall|t: int| 0 <= t < i implies ib.subrange(0, i)[t] == ia.subrange(0, i)[t] by {
        assert(a.subrange(0, i)[t] == b.subrange(0, i)[t]);
    }
    assert(ib.subrange(0, i) =~= ia.subrange(0, i));
    let xa = a[i];
    let xb = b[i];
    assert((xb ^ 0xFFu8) < (xa ^ 0xFFu8)) by (bit_vector)
        requires
            xa < xb,
    ;
    assert(ib[i] < ia[i]);
    assert(bytes_strictly_diverge_lt(ib, ia));
}

/// Fixed-width big-endian low `k` bytes of an unsigned 64-bit integer.
pub open spec fn be_low_bytes(u: u64, k: nat) -> Seq<u8> {
    Seq::new(
        k,
        |i: int| ((u >> (((k - 1 - i) * 8) as u64)) & 0xFFu64) as u8,
    )
}

/// Two unsigned integers with identical upper bytes above `k` bytes order identically to their big-endian low `k` bytes.
pub proof fn lemma_be_low_bytes_monotone(u1: u64, u2: u64, k: nat)
    requires
        1 <= k <= 8,
        u1 < u2,
        k < 8 ==> (u1 >> ((k * 8) as u64)) == (u2 >> ((k * 8) as u64)),
    ensures
        bytes_strictly_diverge_lt(be_low_bytes(u1, k), be_low_bytes(u2, k)),
    decreases k,
{
    let b1 = be_low_bytes(u1, k);
    let b2 = be_low_bytes(u2, k);
    let top_shift: u64 = ((k - 1) * 8) as u64;
    let hi1: u8 = ((u1 >> top_shift) & 0xFFu64) as u8;
    let hi2: u8 = ((u2 >> top_shift) & 0xFFu64) as u8;
    assert(b1[0] == hi1);
    assert(b2[0] == hi2);
    if hi1 < hi2 {
        assert(b1.subrange(0, 0) =~= b2.subrange(0, 0));
        assert(bytes_strictly_diverge_lt(b1, b2));
    } else {
        let ku: u64 = k as u64;
        let k_shift: u64 = (ku * 8u64) as u64;
        assert(hi1 == hi2) by (bit_vector)
            requires
                1u64 <= ku <= 8u64,
                u1 < u2,
                k_shift == mul(ku, 8u64),
                ku < 8u64 ==> (u1 >> k_shift) == (u2 >> k_shift),
                top_shift == mul(sub(ku, 1u64), 8u64),
                hi1 == ((u1 >> top_shift) & 0xFFu64) as u8,
                hi2 == ((u2 >> top_shift) & 0xFFu64) as u8,
                !(hi1 < hi2),
        ;
        assert(ku > 1u64) by (bit_vector)
            requires
                1u64 <= ku <= 8u64,
                u1 < u2,
                k_shift == mul(ku, 8u64),
                ku < 8u64 ==> (u1 >> k_shift) == (u2 >> k_shift),
                top_shift == mul(sub(ku, 1u64), 8u64),
                hi1 == ((u1 >> top_shift) & 0xFFu64) as u8,
                hi2 == ((u2 >> top_shift) & 0xFFu64) as u8,
                hi1 == hi2,
        ;
        let k1 = (k - 1) as nat;
        let k1u: u64 = k1 as u64;
        let k1_shift: u64 = (k1u * 8u64) as u64;
        assert((u1 >> k1_shift) == (u2 >> k1_shift)) by (bit_vector)
            requires
                2u64 <= ku <= 8u64,
                k1u == sub(ku, 1u64),
                k_shift == mul(ku, 8u64),
                k1_shift == mul(k1u, 8u64),
                ku < 8u64 ==> (u1 >> k_shift) == (u2 >> k_shift),
                top_shift == mul(sub(ku, 1u64), 8u64),
                hi1 == ((u1 >> top_shift) & 0xFFu64) as u8,
                hi2 == ((u2 >> top_shift) & 0xFFu64) as u8,
                hi1 == hi2,
        ;
        lemma_be_low_bytes_monotone(u1, u2, k1);
        assert(b1 =~= seq![hi1] + be_low_bytes(u1, k1));
        assert(b2 =~= seq![hi2] + be_low_bytes(u2, k1));
        lemma_strictly_diverge_prepend(seq![hi1], be_low_bytes(u1, k1), be_low_bytes(u2, k1));
    }
}

/// Number of big-endian payload bytes required for a signed integer in the ordered varint encoding.
pub open spec fn varint_payload_len(n: i64) -> nat {
    if n >= 0 && n <= VARINT_SMALL_MAX {
        0
    } else if n > VARINT_SMALL_MAX {
        if n < 0x100i64 {
            1
        } else if n < 0x1_0000i64 {
            2
        } else if n < 0x100_0000i64 {
            3
        } else if n < 0x1_0000_0000i64 {
            4
        } else if n < 0x100_0000_0000i64 {
            5
        } else if n < 0x1_0000_0000_0000i64 {
            6
        } else if n < 0x100_0000_0000_0000i64 {
            7
        } else {
            8
        }
    } else {
        if n >= -0x100i64 {
            1
        } else if n >= -0x1_0000i64 {
            2
        } else if n >= -0x100_0000i64 {
            3
        } else if n >= -0x1_0000_0000i64 {
            4
        } else if n >= -0x100_0000_0000i64 {
            5
        } else if n >= -0x1_0000_0000_0000i64 {
            6
        } else if n >= -0x100_0000_0000_0000i64 {
            7
        } else {
            8
        }
    }
}

/// Header byte of the ordered variable-length integer encoding.
pub open spec fn varint_header(n: i64) -> u8 {
    if n >= 0 && n <= VARINT_SMALL_MAX {
        (VARINT_ZERO + n as u8) as u8
    } else if n > VARINT_SMALL_MAX {
        (VARINT_ZERO + VARINT_SMALL_MAX as u8 + varint_payload_len(n) as u8) as u8
    } else {
        (VARINT_ZERO - varint_payload_len(n) as u8) as u8
    }
}

/// Specification of the ordered variable-length signed 64-bit integer encoding (1 to 9 bytes).
pub open spec fn encode_varint_spec(n: i64) -> Seq<u8> {
    seq![varint_header(n)] + be_low_bytes(n as u64, varint_payload_len(n))
}

/// The ordered variable-length integer encoding takes 1 byte for 0..=109 and at most 9 bytes for any i64.
pub proof fn lemma_varint_length_bounds(n: i64)
    ensures
        1 <= encode_varint_spec(n).len() <= 9,
        (0 <= n <= 109) ==> encode_varint_spec(n).len() == 1,
{
}

/// Upper bits of a positive multi-byte varint above its `k` payload bytes are zero.
proof fn lemma_varint_pos_upper_zero(n: i64, k: nat)
    requires
        n > VARINT_SMALL_MAX,
        varint_payload_len(n) == k,
        1 <= k <= 7,
    ensures
        ((n as u64) >> ((k * 8) as u64)) == 0u64,
        ((n as u64) >> ((k * 8) as u64)) == (0u64 >> ((k * 8) as u64)),
{
    let ku: u64 = k as u64;
    let sh: u64 = (ku * 8u64) as u64;
    let u: u64 = n as u64;
    assert((u >> sh) == 0u64 && (0u64 >> sh) == 0u64) by (bit_vector)
        requires
            n > 109i64,
            u == n as u64,
            1u64 <= ku <= 7u64,
            sh == mul(ku, 8u64),
            ku == 1u64 ==> n < 0x100i64,
            ku == 2u64 ==> n < 0x1_0000i64,
            ku == 3u64 ==> n < 0x100_0000i64,
            ku == 4u64 ==> n < 0x1_0000_0000i64,
            ku == 5u64 ==> n < 0x100_0000_0000i64,
            ku == 6u64 ==> n < 0x1_0000_0000_0000i64,
            ku == 7u64 ==> n < 0x100_0000_0000_0000i64,
    ;
}

/// Upper bits of a negative multi-byte varint above its `k` payload bytes are all ones.
proof fn lemma_varint_neg_upper_ones(n: i64, k: nat)
    requires
        n < 0,
        varint_payload_len(n) == k,
        1 <= k <= 7,
    ensures
        ((n as u64) >> ((k * 8) as u64)) == (0xFFFF_FFFF_FFFF_FFFFu64 >> ((k * 8) as u64)),
{
    let ku: u64 = k as u64;
    let sh: u64 = (ku * 8u64) as u64;
    let u: u64 = n as u64;
    assert((u >> sh) == (0xFFFF_FFFF_FFFF_FFFFu64 >> sh)) by (bit_vector)
        requires
            n < 0i64,
            u == n as u64,
            1u64 <= ku <= 7u64,
            sh == mul(ku, 8u64),
            ku == 1u64 ==> n >= -0x100i64,
            ku == 2u64 ==> n >= -0x1_0000i64,
            ku == 3u64 ==> n >= -0x100_0000i64,
            ku == 4u64 ==> n >= -0x1_0000_0000i64,
            ku == 5u64 ==> n >= -0x100_0000_0000i64,
            ku == 6u64 ==> n >= -0x1_0000_0000_0000i64,
            ku == 7u64 ==> n >= -0x100_0000_0000_0000i64,
    ;
}

/// Ordered varint encoding is strictly monotone and prefix-free across all i64 values.
pub proof fn lemma_varint_strictly_diverge_lt(a: i64, b: i64)
    requires
        a < b,
    ensures
        bytes_strictly_diverge_lt(encode_varint_spec(a), encode_varint_spec(b)),
{
    let ha = varint_header(a);
    let hb = varint_header(b);
    let pa = be_low_bytes(a as u64, varint_payload_len(a));
    let pb = be_low_bytes(b as u64, varint_payload_len(b));
    if ha < hb {
        assert(seq![ha].subrange(0, 0) =~= seq![hb].subrange(0, 0));
        assert(bytes_strictly_diverge_lt(seq![ha], seq![hb]));
    } else {
        assert(ha == hb);
        let k = varint_payload_len(a);
        assert(k == varint_payload_len(b) && 1 <= k <= 8);
        let ua = a as u64;
        let ub = b as u64;
        assert(ua < ub) by (bit_vector)
            requires
                a < b,
                (a < 0i64 && b < 0i64) || (a > 109i64 && b > 109i64),
                ua == a as u64,
                ub == b as u64,
        ;
        if k < 8 {
            if a > 109 {
                lemma_varint_pos_upper_zero(a, k);
                lemma_varint_pos_upper_zero(b, k);
            } else {
                lemma_varint_neg_upper_ones(a, k);
                lemma_varint_neg_upper_ones(b, k);
            }
        }
        lemma_be_low_bytes_monotone(ua, ub, k);
    }
    lemma_pair_strictly_diverge_lt(seq![ha], pa, seq![hb], pb);
}

/// Executable computation of the minimal big-endian payload byte count for an i64.
pub fn varint_payload_len_exec(n: i64) -> (len: usize)
    ensures
        len as nat == varint_payload_len(n),
{
    if n >= 0 && n <= VARINT_SMALL_MAX {
        0
    } else if n > VARINT_SMALL_MAX {
        if n < 0x100i64 {
            1
        } else if n < 0x1_0000i64 {
            2
        } else if n < 0x100_0000i64 {
            3
        } else if n < 0x1_0000_0000i64 {
            4
        } else if n < 0x100_0000_0000i64 {
            5
        } else if n < 0x1_0000_0000_0000i64 {
            6
        } else if n < 0x100_0000_0000_0000i64 {
            7
        } else {
            8
        }
    } else {
        if n >= -0x100i64 {
            1
        } else if n >= -0x1_0000i64 {
            2
        } else if n >= -0x100_0000i64 {
            3
        } else if n >= -0x1_0000_0000i64 {
            4
        } else if n >= -0x100_0000_0000i64 {
            5
        } else if n >= -0x1_0000_0000_0000i64 {
            6
        } else if n >= -0x100_0000_0000_0000i64 {
            7
        } else {
            8
        }
    }
}

/// Executable ordered variable-length integer encoder appending to `out`.
pub fn encode_varint(n: i64, out: &mut Vec<u8>)
    ensures
        final(out)@ == old(out)@ + encode_varint_spec(n),
{
    let ghost orig = out@;
    if n >= 0 && n <= VARINT_SMALL_MAX {
        out.push(VARINT_ZERO + n as u8);
        assert(out@ =~= orig + encode_varint_spec(n));
        return;
    }
    let k: usize = varint_payload_len_exec(n);
    let hdr: u8 = if n > VARINT_SMALL_MAX {
        VARINT_ZERO + (VARINT_SMALL_MAX as u8) + (k as u8)
    } else {
        VARINT_ZERO - (k as u8)
    };
    out.push(hdr);
    let u = n as u64;
    let mut i: usize = 0;
    while i < k
        invariant
            0 <= i <= k,
            1 <= k <= 8,
            k as nat == varint_payload_len(n),
            hdr == varint_header(n),
            u == n as u64,
            out@ == orig + seq![hdr] + be_low_bytes(u, k as nat).subrange(0, i as int),
        decreases k - i,
    {
        let shift: u64 = ((k - 1 - i) * 8) as u64;
        let byte: u8 = ((u >> shift) & 0xFFu64) as u8;
        out.push(byte);
        assert(be_low_bytes(u, k as nat).subrange(0, (i + 1) as int) =~= be_low_bytes(
            u,
            k as nat,
        ).subrange(0, i as int).push(byte));
        assert(out@ =~= orig + seq![hdr] + be_low_bytes(u, k as nat).subrange(0, (i + 1) as int));
        i += 1;
    }
    assert(be_low_bytes(u, k as nat).subrange(0, k as int) =~= be_low_bytes(u, k as nat));
    assert(out@ =~= orig + encode_varint_spec(n));
}

/// Reconstructs a u64 from its top fill (0 or !0) and big-endian low bytes.
proof fn lemma_reconstruct_from_be_low_bytes(u: u64, k: nat, fill: u64)
    requires
        1 <= k <= 8,
        fill == 0u64 || fill == 0xFFFF_FFFF_FFFF_FFFFu64,
        k < 8 ==> (u >> ((k * 8) as u64)) == (fill >> ((k * 8) as u64)),
    ensures
        reconstruct_be(fill, be_low_bytes(u, k), k) == u,
{
    lemma_reconstruct_be_step(u, k, fill, k);
}

/// Spec fold matching the decoder's shift-and-or accumulation loop.
pub open spec fn reconstruct_be(acc: u64, bytes: Seq<u8>, count: nat) -> u64
    decreases count,
{
    if count == 0 {
        acc
    } else {
        let prev = reconstruct_be(acc, bytes, (count - 1) as nat);
        (prev << 8u64) | (bytes[(count - 1) as int] as u64)
    }
}

/// Inductive invariant showing shift-and-or rebuilds the upper `j` payload bytes of `u`.
proof fn lemma_reconstruct_be_step(u: u64, k: nat, fill: u64, j: nat)
    requires
        1 <= k <= 8,
        0 <= j <= k,
        fill == 0u64 || fill == 0xFFFF_FFFF_FFFF_FFFFu64,
        k < 8 ==> (u >> ((k * 8) as u64)) == (fill >> ((k * 8) as u64)),
    ensures
        j == 0 ==> reconstruct_be(fill, be_low_bytes(u, k), 0) == fill,
        j > 0 ==> (reconstruct_be(fill, be_low_bytes(u, k), j) == (
            if j == k {
                u
            } else {
                (fill << ((j * 8) as u64))
                    | ((u >> (((k - j) * 8) as u64)) & (0xFFFF_FFFF_FFFF_FFFFu64 >> (((8 - j) * 8) as u64)))
            }
        )),
    decreases j,
{
    if j == 0 {
    } else if j == 1 {
        let ku: u64 = k as u64;
        let sh_k: u64 = (ku * 8u64) as u64;
        let sh_m1: u64 = ((ku - 1u64) * 8u64) as u64;
        let b0 = be_low_bytes(u, k)[0];
        let r1 = (fill << 8u64) | (b0 as u64);
        assert(r1 == (if ku == 1u64 {
            u
        } else {
            (fill << 8u64) | ((u >> sh_m1) & (0xFFFF_FFFF_FFFF_FFFFu64 >> 56u64))
        })) by (bit_vector)
            requires
                1u64 <= ku <= 8u64,
                fill == 0u64 || fill == 0xFFFF_FFFF_FFFF_FFFFu64,
                sh_k == mul(ku, 8u64),
                sh_m1 == mul(sub(ku, 1u64), 8u64),
                ku < 8u64 ==> (u >> sh_k) == (fill >> sh_k),
                b0 == ((u >> sh_m1) & 0xFFu64) as u8,
                r1 == (fill << 8u64) | (b0 as u64),
        ;
        reveal_with_fuel(reconstruct_be, 2);
        assert(reconstruct_be(fill, be_low_bytes(u, k), 1) == r1);
        assert(((j * 8) as u64) == 8u64);
        assert((((8 - j) * 8) as u64) == 56u64);
        assert((((k - j) * 8) as u64) == sh_m1);
    } else {
        lemma_reconstruct_be_step(u, k, fill, (j - 1) as nat);
        let ku: u64 = k as u64;
        let ju: u64 = j as u64;
        let sh_k: u64 = (ku * 8u64) as u64;
        let sh_prev: u64 = ((ku - ju + 1u64) * 8u64) as u64;
        let sh_cur: u64 = ((ku - ju) * 8u64) as u64;
        let sh_fprev: u64 = ((ju - 1u64) * 8u64) as u64;
        let sh_fcur: u64 = (ju * 8u64) as u64;
        let sh_mprev: u64 = ((8u64 - (ju - 1u64)) * 8u64) as u64;
        let sh_mcur: u64 = ((8u64 - ju) * 8u64) as u64;
        let prev = reconstruct_be(fill, be_low_bytes(u, k), (j - 1) as nat);
        let bj = be_low_bytes(u, k)[(j - 1) as int];
        let rj = (prev << 8u64) | (bj as u64);
        assert(rj == (if ju == ku {
            u
        } else {
            (fill << sh_fcur) | ((u >> sh_cur) & (0xFFFF_FFFF_FFFF_FFFFu64 >> sh_mcur))
        })) by (bit_vector)
            requires
                2u64 <= ku <= 8u64,
                2u64 <= ju <= ku,
                fill == 0u64 || fill == 0xFFFF_FFFF_FFFF_FFFFu64,
                sh_k == mul(ku, 8u64),
                sh_prev == mul(add(sub(ku, ju), 1u64), 8u64),
                sh_cur == mul(sub(ku, ju), 8u64),
                sh_fprev == mul(sub(ju, 1u64), 8u64),
                sh_fcur == mul(ju, 8u64),
                sh_mprev == mul(sub(8u64, sub(ju, 1u64)), 8u64),
                sh_mcur == mul(sub(8u64, ju), 8u64),
                ku < 8u64 ==> (u >> sh_k) == (fill >> sh_k),
                prev == ((fill << sh_fprev)
                    | ((u >> sh_prev) & (0xFFFF_FFFF_FFFF_FFFFu64 >> sh_mprev))),
                bj == ((u >> sh_cur) & 0xFFu64) as u8,
                rj == (prev << 8u64) | (bj as u64),
        ;
        assert(reconstruct_be(fill, be_low_bytes(u, k), j) == rj);
        assert(((j * 8) as u64) == sh_fcur);
        assert((((k - j) * 8) as u64) == sh_cur);
        assert((((8 - j) * 8) as u64) == sh_mcur);
    }
}

/// Helper proving that if a multi-byte varint matches at `pos`, `reconstruct_be` recovers its exact bits.
proof fn lemma_varint_match_equals_acc(
    bytes: Seq<u8>,
    pos: int,
    k: nat,
    hdr: u8,
    fill: u64,
    n: i64,
)
    requires
        0 <= pos,
        1 <= k <= 8,
        pos + 1 + k <= bytes.len(),
        bytes[pos] == hdr,
        (fill == 0xFFFF_FFFF_FFFF_FFFFu64 && hdr == (VARINT_ZERO - k as u8))
            || (fill == 0u64 && hdr == (VARINT_ZERO + VARINT_SMALL_MAX as u8 + k as u8)),
        pos + encode_varint_spec(n).len() <= bytes.len(),
        bytes.subrange(pos, pos + encode_varint_spec(n).len() as int) == encode_varint_spec(n),
    ensures
        encode_varint_spec(n).len() == 1 + k,
        reconstruct_be(fill, bytes.subrange(pos + 1, pos + 1 + k as int), k) == (n as u64),
{
    assert(encode_varint_spec(n)[0] == hdr);
    assert(varint_payload_len(n) == k);
    let slice = bytes.subrange(pos + 1, pos + 1 + k as int);
    assert forall|t: int| 0 <= t < k implies slice[t] == be_low_bytes(n as u64, k)[t] by {
        assert(bytes.subrange(pos, pos + encode_varint_spec(n).len() as int)[t + 1]
            == encode_varint_spec(n)[t + 1]);
    }
    assert(slice =~= be_low_bytes(n as u64, k));
    if fill == 0xFFFF_FFFF_FFFF_FFFFu64 {
        assert(n < 0);
        if k < 8 {
            lemma_varint_neg_upper_ones(n, k);
        }
    } else {
        assert(n > VARINT_SMALL_MAX);
        if k < 8 {
            lemma_varint_pos_upper_zero(n, k);
        }
    }
    lemma_reconstruct_from_be_low_bytes(n as u64, k, fill);
}

/// Executable negative multi-byte varint decoder helper.
fn decode_varint_neg(bytes: &[u8], pos: usize, hdr: u8) -> (res: Result<(i64, usize), DecodeError>)
    requires
        pos < bytes@.len(),
        bytes@[pos as int] == hdr,
        0x80u8 <= hdr < VARINT_ZERO,
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len()
                    && bytes@.subrange(pos as int, next as int) == encode_varint_spec(val)
            }
            Err(_) => true,
        },
        forall|n: i64|
            #![trigger encode_varint_spec(n)]
            (pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) ==> res == Ok::<(i64, usize), DecodeError>(
                (n, (pos + encode_varint_spec(n).len()) as usize),
            ),
{
    let k: usize = (VARINT_ZERO - hdr) as usize;
    if bytes.len() - pos - 1 < k {
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                !(pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) by {
                if pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)
                {
                    assert(encode_varint_spec(n)[0] == hdr);
                    assert(varint_payload_len(n) == k as nat);
                }
            }
        }
        return Err(DecodeError::Truncated);
    }
    let mut acc: u64 = 0xFFFF_FFFF_FFFF_FFFFu64;
    let mut i: usize = 0;
    let ghost slice = bytes@.subrange((pos + 1) as int, (pos + 1 + k) as int);
    while i < k
        invariant
            0 <= i <= k,
            1 <= k <= 8,
            pos < bytes.len(),
            k <= bytes.len() - pos - 1,
            slice == bytes@.subrange((pos + 1) as int, (pos + 1 + k) as int),
            acc == reconstruct_be(0xFFFF_FFFF_FFFF_FFFFu64, slice, i as nat),
        decreases k - i,
    {
        let idx: usize = pos + 1 + i;
        let b = bytes[idx];
        assert(slice[i as int] == b);
        acc = (acc << 8u64) | (b as u64);
        i += 1;
    }
    #[verifier::truncate]
    let val = acc as i64;
    if val >= 0 || varint_payload_len_exec(val) != k {
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                !(pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) by {
                if pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)
                {
                    assert(encode_varint_spec(n)[0] == hdr);
                    assert(n < 0 && varint_payload_len(n) == k as nat);
                    lemma_varint_match_equals_acc(
                        bytes@,
                        pos as int,
                        k as nat,
                        hdr,
                        0xFFFF_FFFF_FFFF_FFFFu64,
                        n,
                    );
                    assert(val == n) by (bit_vector)
                        requires
                            acc == n as u64,
                            val == acc as i64,
                    ;
                }
            }
        }
        return Err(DecodeError::InvalidVarint);
    }
    proof {
        lemma_reconstruct_be_matches_slice(0xFFFF_FFFF_FFFF_FFFFu64, slice, k as nat);
        assert(slice =~= be_low_bytes(acc, k as nat));
        assert(acc == val as u64) by (bit_vector)
            requires
                val == acc as i64,
        ;
        assert(bytes@.subrange(pos as int, (pos + 1 + k) as int) =~= encode_varint_spec(val));
        assert forall|n: i64|
            #![trigger encode_varint_spec(n)]
            (pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) implies n == val && encode_varint_spec(n).len() == 1 + k
        by {
            lemma_varint_match_equals_acc(
                bytes@,
                pos as int,
                k as nat,
                hdr,
                0xFFFF_FFFF_FFFF_FFFFu64,
                n,
            );
            assert(val == n) by (bit_vector)
                requires
                    acc == n as u64,
                    val == acc as i64,
            ;
        }
    }
    Ok((val, pos + 1 + k))
}

/// Executable positive multi-byte varint decoder helper.
fn decode_varint_pos(bytes: &[u8], pos: usize, hdr: u8) -> (res: Result<(i64, usize), DecodeError>)
    requires
        pos < bytes@.len(),
        bytes@[pos as int] == hdr,
        (VARINT_ZERO + VARINT_SMALL_MAX as u8) < hdr <= 0xFDu8,
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len()
                    && bytes@.subrange(pos as int, next as int) == encode_varint_spec(val)
            }
            Err(_) => true,
        },
        forall|n: i64|
            #![trigger encode_varint_spec(n)]
            (pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) ==> res == Ok::<(i64, usize), DecodeError>(
                (n, (pos + encode_varint_spec(n).len()) as usize),
            ),
{
    let k: usize = (hdr - (VARINT_ZERO + VARINT_SMALL_MAX as u8)) as usize;
    if bytes.len() - pos - 1 < k {
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                !(pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) by {
                if pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)
                {
                    assert(encode_varint_spec(n)[0] == hdr);
                    assert(varint_payload_len(n) == k as nat);
                }
            }
        }
        return Err(DecodeError::Truncated);
    }
    let mut acc: u64 = 0u64;
    let mut i: usize = 0;
    let ghost slice = bytes@.subrange((pos + 1) as int, (pos + 1 + k) as int);
    while i < k
        invariant
            0 <= i <= k,
            1 <= k <= 8,
            pos < bytes.len(),
            k <= bytes.len() - pos - 1,
            slice == bytes@.subrange((pos + 1) as int, (pos + 1 + k) as int),
            acc == reconstruct_be(0u64, slice, i as nat),
        decreases k - i,
    {
        let idx: usize = pos + 1 + i;
        let b = bytes[idx];
        assert(slice[i as int] == b);
        acc = (acc << 8u64) | (b as u64);
        i += 1;
    }
    if acc > (i64::MAX as u64) {
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                !(pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) by {
                if pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)
                {
                    assert(encode_varint_spec(n)[0] == hdr);
                    assert(n > VARINT_SMALL_MAX && varint_payload_len(n) == k as nat);
                    lemma_varint_match_equals_acc(bytes@, pos as int, k as nat, hdr, 0u64, n);
                    assert(acc == n as u64);
                }
            }
        }
        return Err(DecodeError::InvalidVarint);
    }
    let val = acc as i64;
    if val <= VARINT_SMALL_MAX || varint_payload_len_exec(val) != k {
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                !(pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) by {
                if pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)
                {
                    assert(encode_varint_spec(n)[0] == hdr);
                    assert(n > VARINT_SMALL_MAX && varint_payload_len(n) == k as nat);
                    lemma_varint_match_equals_acc(bytes@, pos as int, k as nat, hdr, 0u64, n);
                    assert(val == n);
                }
            }
        }
        return Err(DecodeError::InvalidVarint);
    }
    proof {
        lemma_reconstruct_be_matches_slice(0u64, slice, k as nat);
        assert(slice =~= be_low_bytes(acc, k as nat));
        assert(acc == val as u64);
        assert(bytes@.subrange(pos as int, (pos + 1 + k) as int) =~= encode_varint_spec(val));
        assert forall|n: i64|
            #![trigger encode_varint_spec(n)]
            (pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) implies n == val && encode_varint_spec(n).len() == 1 + k
        by {
            assert(encode_varint_spec(n)[0] == hdr);
            assert(n > VARINT_SMALL_MAX);
            lemma_varint_match_equals_acc(bytes@, pos as int, k as nat, hdr, 0u64, n);
            assert(acc == n as u64);
            assert(val == n);
        }
    }
    Ok((val, pos + 1 + k))
}

/// Executable ordered variable-length integer decoder starting at `pos`.
pub fn decode_varint(bytes: &[u8], pos: usize) -> (res: Result<(i64, usize), DecodeError>)
    requires
        pos <= bytes@.len(),
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len()
                    && bytes@.subrange(pos as int, next as int) == encode_varint_spec(val)
            }
            Err(_) => true,
        },
        forall|n: i64|
            #![trigger encode_varint_spec(n)]
            (pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) ==> res == Ok::<(i64, usize), DecodeError>(
                (n, (pos + encode_varint_spec(n).len()) as usize),
            ),
{
    if pos >= bytes.len() {
        return Err(DecodeError::Truncated);
    }
    let hdr = bytes[pos];
    if hdr >= VARINT_ZERO && hdr <= (VARINT_ZERO + VARINT_SMALL_MAX as u8) {
        let val = (hdr - VARINT_ZERO) as i64;
        assert(encode_varint_spec(val) =~= seq![hdr]);
        assert(bytes@.subrange(pos as int, (pos + 1) as int) =~= seq![hdr]);
        proof {
            assert forall|n: i64|
                #![trigger encode_varint_spec(n)]
                (pos + encode_varint_spec(n).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                    == encode_varint_spec(n)) implies n == val && encode_varint_spec(n).len() == 1 by {
                assert(encode_varint_spec(n)[0] == bytes@[pos as int]);
                assert(varint_header(n) == hdr);
            }
        }
        return Ok((val, pos + 1));
    }
    if hdr >= 0x80u8 && hdr < VARINT_ZERO {
        return decode_varint_neg(bytes, pos, hdr);
    }
    if hdr > (VARINT_ZERO + VARINT_SMALL_MAX as u8) && hdr <= 0xFDu8 {
        return decode_varint_pos(bytes, pos, hdr);
    }
    proof {
        assert forall|n: i64|
            #![trigger encode_varint_spec(n)]
            !(pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)) by {
            if pos + encode_varint_spec(n).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_varint_spec(n).len())
                == encode_varint_spec(n)
            {
                assert(encode_varint_spec(n)[0] == hdr);
            }
        }
    }
    Err(DecodeError::InvalidVarint)
}

/// Extracting the low `k` bytes of a `reconstruct_be` accumulator recovers the original slice.
proof fn lemma_reconstruct_be_matches_slice(fill: u64, slice: Seq<u8>, k: nat)
    requires
        1 <= k <= 8,
        slice.len() == k,
    ensures
        be_low_bytes(reconstruct_be(fill, slice, k), k) == slice,
{
    assert forall|idx: int| 0 <= idx < k implies be_low_bytes(reconstruct_be(fill, slice, k), k)[idx]
        == slice[idx] by {
        lemma_reconstruct_be_extract_byte(fill, slice, k, idx as nat);
    }
    assert(be_low_bytes(reconstruct_be(fill, slice, k), k) =~= slice);
}

/// Inductive extraction of byte `idx` from the `reconstruct_be` accumulator after `count` steps.
proof fn lemma_reconstruct_be_extract_byte(fill: u64, slice: Seq<u8>, count: nat, idx: nat)
    requires
        1 <= count <= 8,
        idx < count,
        count <= slice.len(),
    ensures
        ((reconstruct_be(fill, slice, count) >> (((count - 1 - idx) * 8) as u64)) & 0xFFu64) as u8
            == slice[idx as int],
    decreases count,
{
    let prev = reconstruct_be(fill, slice, (count - 1) as nat);
    let last_b = slice[(count - 1) as int];
    let cur = (prev << 8u64) | (last_b as u64);
    if idx == count - 1 {
        assert(((cur >> 0u64) & 0xFFu64) as u8 == last_b) by (bit_vector)
            requires
                cur == (prev << 8u64) | (last_b as u64),
        ;
    } else {
        lemma_reconstruct_be_extract_byte(fill, slice, (count - 1) as nat, idx);
        let cu: u64 = count as u64;
        let iu: u64 = idx as u64;
        let sh_prev: u64 = ((cu - 2u64 - iu) * 8u64) as u64;
        let sh_cur: u64 = ((cu - 1u64 - iu) * 8u64) as u64;
        assert(((cur >> sh_cur) & 0xFFu64) == ((prev >> sh_prev) & 0xFFu64)) by (bit_vector)
            requires
                2u64 <= cu <= 8u64,
                iu < cu - 1u64,
                sh_prev == mul(sub(sub(cu, 2u64), iu), 8u64),
                sh_cur == mul(sub(sub(cu, 1u64), iu), 8u64),
                cur == (prev << 8u64) | (last_b as u64),
        ;
    }
}

/// Specification of NUL-escaped byte encoding (`00 -> 00 FF`, terminated by `00 01`).
pub open spec fn escape_body_spec(s: Seq<u8>) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        let head = if s[0] == 0x00u8 {
            seq![0x00u8, 0xFFu8]
        } else {
            seq![s[0]]
        };
        head + escape_body_spec(s.subrange(1, s.len() as int))
    }
}

/// Full escaped encoding of a string or byte slice including its `00 01` terminator.
pub open spec fn encode_escaped_spec(s: Seq<u8>) -> Seq<u8> {
    escape_body_spec(s) + seq![0x00u8, 0x01u8]
}

/// Escaping a single byte appended to a prefix equals appending the escaped byte to the body.
proof fn lemma_escape_body_push(s: Seq<u8>, b: u8)
    ensures
        escape_body_spec(s.push(b)) == escape_body_spec(s) + (if b == 0x00u8 {
            seq![0x00u8, 0xFFu8]
        } else {
            seq![b]
        }),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(s.push(b).len() == 1 && s.push(b)[0] == b);
        assert(s.push(b).subrange(1, 1) =~= Seq::<u8>::empty());
        assert(escape_body_spec(Seq::<u8>::empty()) =~= Seq::<u8>::empty());
        assert(escape_body_spec(s) =~= Seq::<u8>::empty());
        assert(escape_body_spec(s.push(b)) =~= (if b == 0x00u8 {
            seq![0x00u8, 0xFFu8]
        } else {
            seq![b]
        }));
    } else {
        let tail = s.subrange(1, s.len() as int);
        assert(s.push(b)[0] == s[0]);
        assert(s.push(b).subrange(1, s.push(b).len() as int) =~= tail.push(b));
        lemma_escape_body_push(tail, b);
        assert(escape_body_spec(s.push(b)) =~= escape_body_spec(s) + (if b == 0x00u8 {
            seq![0x00u8, 0xFFu8]
        } else {
            seq![b]
        }));
    }
}

/// NUL-escaped byte encoding is strictly monotone and prefix-free.
pub proof fn lemma_escaped_strictly_diverge_lt(a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_lt(a, b),
    ensures
        bytes_strictly_diverge_lt(encode_escaped_spec(a), encode_escaped_spec(b)),
    decreases a.len(),
{
    let ea = encode_escaped_spec(a);
    let eb = encode_escaped_spec(b);
    if a.len() == 0 {
        assert(b.len() > 0);
        assert(ea =~= seq![0x00u8, 0x01u8]);
        let b_tail = b.subrange(1, b.len() as int);
        if b[0] == 0x00u8 {
            assert(eb =~= seq![0x00u8, 0xFFu8] + encode_escaped_spec(b_tail));
            assert(ea[0] == 0x00u8 && eb[0] == 0x00u8);
            assert(ea[1] == 0x01u8 && eb[1] == 0xFFu8);
            assert(ea.subrange(0, 1) =~= eb.subrange(0, 1));
            assert(bytes_strictly_diverge_lt(ea, eb));
        } else {
            assert(eb =~= seq![b[0]] + encode_escaped_spec(b_tail));
            assert(ea[0] == 0x00u8 && eb[0] == b[0] && b[0] > 0x00u8);
            assert(ea.subrange(0, 0) =~= eb.subrange(0, 0));
            assert(bytes_strictly_diverge_lt(ea, eb));
        }
    } else if a[0] != b[0] {
        assert(a[0] < b[0]);
        assert(b[0] > 0x00u8);
        let a_tail = a.subrange(1, a.len() as int);
        let b_tail = b.subrange(1, b.len() as int);
        assert(eb =~= seq![b[0]] + encode_escaped_spec(b_tail));
        if a[0] == 0x00u8 {
            assert(ea =~= seq![0x00u8, 0xFFu8] + encode_escaped_spec(a_tail));
            assert(ea[0] == 0x00u8 && eb[0] == b[0]);
            assert(ea.subrange(0, 0) =~= eb.subrange(0, 0));
            assert(bytes_strictly_diverge_lt(ea, eb));
        } else {
            assert(ea =~= seq![a[0]] + encode_escaped_spec(a_tail));
            assert(ea[0] == a[0] && eb[0] == b[0]);
            assert(ea.subrange(0, 0) =~= eb.subrange(0, 0));
            assert(bytes_strictly_diverge_lt(ea, eb));
        }
    } else {
        let a_tail = a.subrange(1, a.len() as int);
        let b_tail = b.subrange(1, b.len() as int);
        lemma_escaped_strictly_diverge_lt(a_tail, b_tail);
        let head = if a[0] == 0x00u8 {
            seq![0x00u8, 0xFFu8]
        } else {
            seq![a[0]]
        };
        assert(ea =~= head + encode_escaped_spec(a_tail));
        assert(eb =~= head + encode_escaped_spec(b_tail));
        lemma_strictly_diverge_prepend(head, encode_escaped_spec(a_tail), encode_escaped_spec(b_tail));
    }
}

/// Executable NUL-escaped byte encoder appending to `out`.
pub fn encode_escaped(src: &[u8], out: &mut Vec<u8>)
    ensures
        final(out)@ == old(out)@ + encode_escaped_spec(src@),
{
    let ghost orig = out@;
    let mut i: usize = 0;
    while i < src.len()
        invariant
            0 <= i <= src@.len(),
            out@ == orig + escape_body_spec(src@.subrange(0, i as int)),
        decreases src@.len() - i,
    {
        let b = src[i];
        let ghost prev = src@.subrange(0, i as int);
        proof {
            assert(src@.subrange(0, (i + 1) as int) =~= prev.push(b));
            lemma_escape_body_push(prev, b);
        }
        out.push(b);
        if b == 0x00u8 {
            out.push(0xFFu8);
        }
        assert(out@ =~= orig + escape_body_spec(src@.subrange(0, (i + 1) as int)));
        i += 1;
    }
    out.push(0x00u8);
    out.push(0x01u8);
    assert(src@.subrange(0, src@.len() as int) =~= src@);
    assert(out@ =~= orig + encode_escaped_spec(src@));
}

/// Executable NUL-escaped byte decoder starting at `pos`.
pub fn decode_escaped(bytes: &[u8], pos: usize) -> (res: Result<(Vec<u8>, usize), DecodeError>)
    requires
        pos <= bytes@.len(),
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len()
                    && bytes@.subrange(pos as int, next as int) == encode_escaped_spec(val@)
            }
            Err(_) => true,
        },
        forall|s: Seq<u8>|
            (pos + encode_escaped_spec(s).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_escaped_spec(s).len())
                == encode_escaped_spec(s)) ==> match res {
                Ok((val, next)) => val@ == s && next == pos + encode_escaped_spec(s).len(),
                Err(_) => false,
            },
{
    let mut out: Vec<u8> = Vec::new();
    let mut cur: usize = pos;
    while cur < bytes.len()
        invariant
            pos <= cur <= bytes@.len(),
            bytes@.subrange(pos as int, cur as int) == escape_body_spec(out@),
        decreases bytes@.len() - cur,
    {
        let b = bytes[cur];
        if b == 0x00u8 {
            if cur + 1 >= bytes.len() {
                proof {
                    lemma_escaped_prefix_unique(bytes@, pos as int, cur as int, out@);
                }
                return Err(DecodeError::Truncated);
            }
            let next_b = bytes[cur + 1];
            if next_b == 0x01u8 {
                let end = cur + 2;
                assert(bytes@.subrange(pos as int, end as int) =~= encode_escaped_spec(out@));
                proof {
                    lemma_escaped_unique_match(bytes@, pos as int, out@);
                }
                return Ok((out, end));
            } else if next_b == 0xFFu8 {
                let ghost prev_out = out@;
                out.push(0x00u8);
                proof {
                    lemma_escape_body_push(prev_out, 0x00u8);
                    assert(bytes@.subrange(pos as int, (cur + 2) as int) =~= escape_body_spec(out@));
                }
                cur += 2;
            } else {
                proof {
                    lemma_escaped_prefix_unique(bytes@, pos as int, cur as int, out@);
                }
                return Err(DecodeError::InvalidEscape);
            }
        } else {
            let ghost prev_out = out@;
            out.push(b);
            proof {
                lemma_escape_body_push(prev_out, b);
                assert(bytes@.subrange(pos as int, (cur + 1) as int) =~= escape_body_spec(out@));
            }
            cur += 1;
        }
    }
    proof {
        lemma_escaped_prefix_unique(bytes@, pos as int, cur as int, out@);
    }
    Err(DecodeError::Truncated)
}

/// If `encode_escaped_spec(out)` matches at `pos`, no distinct byte sequence can also match there.
proof fn lemma_escaped_unique_match(bytes: Seq<u8>, pos: int, out: Seq<u8>)
    requires
        0 <= pos,
        pos + encode_escaped_spec(out).len() <= bytes.len(),
        bytes.subrange(pos, pos + encode_escaped_spec(out).len() as int) == encode_escaped_spec(out),
    ensures
        forall|s: Seq<u8>|
            (pos + encode_escaped_spec(s).len() <= bytes.len()
                && bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int)
                == encode_escaped_spec(s)) ==> s == out,
{
    assert forall|s: Seq<u8>|
        (pos + encode_escaped_spec(s).len() <= bytes.len()
            && bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int)
            == encode_escaped_spec(s)) implies s == out by {
        lemma_bytes_lt_trichotomy(s, out);
        if bytes_lt(s, out) {
            lemma_escaped_strictly_diverge_lt(s, out);
            lemma_strictly_diverge_disjoint_at(bytes, pos, encode_escaped_spec(s), encode_escaped_spec(out));
        } else if bytes_lt(out, s) {
            lemma_escaped_strictly_diverge_lt(out, s);
            lemma_strictly_diverge_disjoint_at(bytes, pos, encode_escaped_spec(out), encode_escaped_spec(s));
        }
    }
}

/// If the decoder consumed `escape_body_spec(out)` up to `cur` and hit an invalid byte or EOF, no escaped encoding starts at `pos`.
proof fn lemma_escaped_prefix_unique(bytes: Seq<u8>, pos: int, cur: int, out: Seq<u8>)
    requires
        0 <= pos <= cur <= bytes.len(),
        bytes.subrange(pos, cur) == escape_body_spec(out),
        cur == bytes.len() || (bytes[cur] == 0x00u8 && (cur + 1 == bytes.len()
            || (bytes[cur + 1] != 0x01u8 && bytes[cur + 1] != 0xFFu8))),
    ensures
        forall|s: Seq<u8>|
            !(pos + encode_escaped_spec(s).len() <= bytes.len()
                && bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int)
                == encode_escaped_spec(s)),
{
    assert forall|s: Seq<u8>|
        !(pos + encode_escaped_spec(s).len() <= bytes.len()
            && bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int)
            == encode_escaped_spec(s)) by {
        if pos + encode_escaped_spec(s).len() <= bytes.len()
            && bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int)
            == encode_escaped_spec(s)
        {
            lemma_escaped_prefix_contradiction(bytes, pos, cur, out, s);
        }
    }
}

/// Inductive helper showing a matching `escape_body_spec(out)` forces `s` to have `out` as a prefix.
proof fn lemma_escaped_prefix_contradiction(
    bytes: Seq<u8>,
    pos: int,
    cur: int,
    out: Seq<u8>,
    s: Seq<u8>,
)
    requires
        0 <= pos <= cur <= bytes.len(),
        bytes.subrange(pos, cur) == escape_body_spec(out),
        cur == bytes.len() || (bytes[cur] == 0x00u8 && (cur + 1 == bytes.len()
            || (bytes[cur + 1] != 0x01u8 && bytes[cur + 1] != 0xFFu8))),
        pos + encode_escaped_spec(s).len() <= bytes.len(),
        bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int) == encode_escaped_spec(s),
    ensures
        false,
    decreases out.len(),
{
    if out.len() == 0 {
        assert(cur == pos);
        if s.len() == 0 {
            assert(encode_escaped_spec(s) =~= seq![0x00u8, 0x01u8]);
            assert(bytes[cur] == 0x00u8);
            assert(bytes[cur + 1] == 0x01u8);
        } else if s[0] == 0x00u8 {
            assert(encode_escaped_spec(s)[0] == 0x00u8);
            assert(encode_escaped_spec(s)[1] == 0xFFu8);
            assert(bytes[cur] == 0x00u8);
            assert(bytes[cur + 1] == 0xFFu8);
        } else {
            assert(encode_escaped_spec(s)[0] == s[0]);
            assert(bytes[cur] == s[0]);
        }
    } else {
        let out_tail = out.subrange(1, out.len() as int);
        if out[0] == 0x00u8 {
            assert(escape_body_spec(out) =~= seq![0x00u8, 0xFFu8] + escape_body_spec(out_tail));
            assert(bytes.subrange(pos, cur)[0] == 0x00u8 && bytes.subrange(pos, cur)[1] == 0xFFu8);
            assert(bytes[pos] == 0x00u8 && bytes[pos + 1] == 0xFFu8);
            assert(s.len() > 0 && s[0] == 0x00u8);
            let s_tail = s.subrange(1, s.len() as int);
            assert(escape_body_spec(out).subrange(2, escape_body_spec(out).len() as int)
                =~= escape_body_spec(out_tail));
            assert(bytes.subrange(pos, cur).subrange(2, cur - pos) =~= bytes.subrange(pos + 2, cur));
            assert(bytes.subrange(pos + 2, cur) =~= escape_body_spec(out_tail));
            assert(encode_escaped_spec(s) =~= seq![0x00u8, 0xFFu8] + encode_escaped_spec(s_tail));
            assert(bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int).subrange(
                2,
                encode_escaped_spec(s).len() as int,
            ) =~= encode_escaped_spec(s_tail));
            assert(bytes.subrange(pos + 2, pos + 2 + encode_escaped_spec(s_tail).len() as int)
                =~= encode_escaped_spec(s_tail));
            lemma_escaped_prefix_contradiction(bytes, pos + 2, cur, out_tail, s_tail);
        } else {
            assert(escape_body_spec(out) =~= seq![out[0]] + escape_body_spec(out_tail));
            assert(bytes.subrange(pos, cur)[0] == out[0]);
            assert(bytes[pos] == out[0]);
            assert(s.len() > 0 && s[0] == out[0]);
            let s_tail = s.subrange(1, s.len() as int);
            assert(escape_body_spec(out).subrange(1, escape_body_spec(out).len() as int)
                =~= escape_body_spec(out_tail));
            assert(bytes.subrange(pos, cur).subrange(1, cur - pos) =~= bytes.subrange(pos + 1, cur));
            assert(bytes.subrange(pos + 1, cur) =~= escape_body_spec(out_tail));
            assert(encode_escaped_spec(s) =~= seq![out[0]] + encode_escaped_spec(s_tail));
            assert(bytes.subrange(pos, pos + encode_escaped_spec(s).len() as int).subrange(
                1,
                encode_escaped_spec(s).len() as int,
            ) =~= encode_escaped_spec(s_tail));
            assert(bytes.subrange(pos + 1, pos + 1 + encode_escaped_spec(s_tail).len() as int)
                =~= encode_escaped_spec(s_tail));
            lemma_escaped_prefix_contradiction(bytes, pos + 1, cur, out_tail, s_tail);
        }
    }
}

/// Specification of float payload encoding (8 big-endian bytes of `float_sort_key`).
pub open spec fn encode_float_spec(bits: u64) -> Seq<u8> {
    be_low_bytes(float_sort_key(bits), 8)
}

/// Float payload encoding is strictly monotone and prefix-free with respect to extended real order.
pub proof fn lemma_float_strictly_diverge_lt(a: u64, b: u64)
    requires
        ext_real_cmp(float_to_extended_real(a), float_to_extended_real(b)) == CmpOrder::Less,
    ensures
        bytes_strictly_diverge_lt(encode_float_spec(a), encode_float_spec(b)),
{
    lemma_float_sort_key_matches_extended_real(a, b);
    lemma_be_low_bytes_monotone(float_sort_key(a), float_sort_key(b), 8);
}

/// Executable float payload encoder appending 8 big-endian bytes to `out`.
pub fn encode_float(bits: u64, out: &mut Vec<u8>)
    ensures
        final(out)@ == old(out)@ + encode_float_spec(bits),
{
    let ghost orig = out@;
    let exp = (bits >> 52u64) & 0x7ffu64;
    let frac = bits & 0x000f_ffff_ffff_ffffu64;
    let c: u64 = if exp == 0x7ffu64 && frac != 0u64 {
        0x7ff8_0000_0000_0000u64
    } else if exp == 0u64 && frac == 0u64 {
        0x0000_0000_0000_0000u64
    } else {
        bits
    };
    let key: u64 = if (c >> 63u64) == 1u64 { !c } else { c ^ 0x8000_0000_0000_0000u64 };
    assert(c == canonical_float_bits(bits));
    assert(key == float_sort_key(bits));
    let mut i: usize = 0;
    while i < 8
        invariant
            0 <= i <= 8,
            key == float_sort_key(bits),
            out@ == orig + be_low_bytes(key, 8).subrange(0, i as int),
        decreases 8 - i,
    {
        let shift: u64 = ((7 - i) * 8) as u64;
        let b: u8 = ((key >> shift) & 0xFFu64) as u8;
        out.push(b);
        assert(be_low_bytes(key, 8).subrange(0, (i + 1) as int) =~= be_low_bytes(key, 8).subrange(
            0,
            i as int,
        ).push(b));
        assert(out@ =~= orig + be_low_bytes(key, 8).subrange(0, (i + 1) as int));
        i += 1;
    }
    assert(be_low_bytes(key, 8).subrange(0, 8) =~= be_low_bytes(key, 8));
    assert(out@ =~= orig + encode_float_spec(bits));
}

/// Executable float payload decoder returning canonical IEEE 754 bits.
pub fn decode_float(bytes: &[u8], pos: usize) -> (res: Result<(u64, usize), DecodeError>)
    requires
        pos <= bytes@.len(),
    ensures
        match res {
            Ok((bits, next)) => {
                next == pos + 8 && next <= bytes@.len() && float_is_canonical(bits)
                    && bytes@.subrange(pos as int, next as int) == encode_float_spec(bits)
            }
            Err(_) => true,
        },
        forall|bits: u64|
            (pos + 8 <= bytes@.len() && bytes@.subrange(pos as int, (pos + 8) as int)
                == encode_float_spec(bits)) ==> res == Ok::<(u64, usize), DecodeError>(
                (canonical_float_bits(bits), (pos + 8) as usize),
            ),
{
    if bytes.len() - pos < 8 {
        return Err(DecodeError::Truncated);
    }
    let ghost slice = bytes@.subrange(pos as int, (pos + 8) as int);
    let mut key: u64 = 0u64;
    let mut i: usize = 0;
    while i < 8
        invariant
            0 <= i <= 8,
            pos <= bytes.len(),
            8 <= bytes.len() - pos,
            slice == bytes@.subrange(pos as int, (pos + 8) as int),
            key == reconstruct_be(0u64, slice, i as nat),
        decreases 8 - i,
    {
        let b = bytes[pos + i];
        assert(slice[i as int] == b);
        key = (key << 8u64) | (b as u64);
        i += 1;
    }
    let raw: u64 = if (key >> 63u64) == 1u64 {
        key ^ 0x8000_0000_0000_0000u64
    } else {
        !key
    };
    let exp = (raw >> 52u64) & 0x7ffu64;
    let frac = raw & 0x000f_ffff_ffff_ffffu64;
    let is_canon: bool = if exp == 0x7ffu64 && frac != 0u64 {
        raw == 0x7ff8_0000_0000_0000u64
    } else if exp == 0u64 && frac == 0u64 {
        raw == 0x0000_0000_0000_0000u64
    } else {
        true
    };
    if !is_canon {
        proof {
            assert forall|bits: u64|
                !(pos + 8 <= bytes@.len() && bytes@.subrange(pos as int, (pos + 8) as int)
                    == encode_float_spec(bits)) by {
                if pos + 8 <= bytes@.len() && bytes@.subrange(pos as int, (pos + 8) as int)
                    == encode_float_spec(bits)
                {
                    assert(slice =~= be_low_bytes(float_sort_key(bits), 8));
                    lemma_reconstruct_from_be_low_bytes(float_sort_key(bits), 8, 0u64);
                    assert(key == float_sort_key(bits));
                    let cb = canonical_float_bits(bits);
                    assert(raw == cb) by (bit_vector)
                        requires
                            cb == canonical_float_bits(bits),
                            key == float_sort_key(bits),
                            raw == (if (key >> 63u64) == 1u64 {
                                key ^ 0x8000_0000_0000_0000u64
                            } else {
                                !key
                            }),
                    ;
                    assert(canonical_float_bits(cb) == cb) by (bit_vector)
                        requires
                            cb == canonical_float_bits(bits),
                    ;
                }
            }
        }
        return Err(DecodeError::InvalidFloat);
    }
    proof {
        assert(canonical_float_bits(raw) == raw) by (bit_vector)
            requires
                exp == ((raw >> 52u64) & 0x7ffu64),
                frac == (raw & 0x000f_ffff_ffff_ffffu64),
                is_canon,
                is_canon == (if exp == 0x7ffu64 && frac != 0u64 {
                    raw == 0x7ff8_0000_0000_0000u64
                } else if exp == 0u64 && frac == 0u64 {
                    raw == 0x0000_0000_0000_0000u64
                } else {
                    true
                }),
        ;
        assert(float_sort_key(raw) == key) by (bit_vector)
            requires
                canonical_float_bits(raw) == raw,
                raw == (if (key >> 63u64) == 1u64 {
                    key ^ 0x8000_0000_0000_0000u64
                } else {
                    !key
                }),
        ;
        lemma_reconstruct_be_matches_slice(0u64, slice, 8);
        assert(slice =~= encode_float_spec(raw));
        assert forall|bits: u64|
            #![trigger encode_float_spec(bits)]
            (pos + 8 <= bytes@.len() && bytes@.subrange(pos as int, (pos + 8) as int)
                == encode_float_spec(bits)) implies raw == canonical_float_bits(bits) by {
            assert(slice =~= be_low_bytes(float_sort_key(bits), 8));
            lemma_reconstruct_from_be_low_bytes(float_sort_key(bits), 8, 0u64);
            assert(key == float_sort_key(bits));
            lemma_float_sort_key_matches_extended_real(raw, bits);
        }
    }
    Ok((raw, pos + 8))
}

/// Helper splitting `s.subrange(pos, pos + p.len() + q.len()) == p + q` into prefix and suffix subranges.
proof fn lemma_subrange_split(s: Seq<u8>, pos: int, p: Seq<u8>, q: Seq<u8>)
    requires
        0 <= pos,
        pos + p.len() + q.len() <= s.len(),
        s.subrange(pos, pos + p.len() + q.len() as int) == p + q,
    ensures
        s.subrange(pos, pos + p.len() as int) == p,
        s.subrange(pos + p.len() as int, pos + p.len() + q.len() as int) == q,
{
    assert forall|i: int| 0 <= i < p.len() implies s.subrange(pos, pos + p.len() as int)[i] == p[i] by {
        assert(s.subrange(pos, pos + p.len() + q.len() as int)[i] == (p + q)[i]);
    }
    assert(s.subrange(pos, pos + p.len() as int) =~= p);
    assert forall|i: int|
        0 <= i < q.len() implies s.subrange(pos + p.len() as int, pos + p.len() + q.len() as int)[i]
        == q[i] by {
        assert(s.subrange(pos + p.len() as int, pos + p.len() + q.len() as int)[i] == s[pos
            + p.len() + i]);
        assert(s.subrange(pos, pos + p.len() + q.len() as int)[p.len() + i] == s[pos + p.len()
            + i]);
        assert((p + q)[p.len() + i] == q[i]);
    }
    assert(s.subrange(pos + p.len() as int, pos + p.len() + q.len() as int) =~= q);
}

/// Digits-to-nat is bounded by `0 <= digits_to_nat(ds) < 10^len`, and `>= 10^(len-1)` when first digit is nonzero.
proof fn lemma_digits_to_nat_bounds(ds: Seq<u8>)
    requires
        forall|i: int| 0 <= i < ds.len() ==> ds[i] <= 9u8,
    ensures
        0 <= digits_to_nat(ds) < pow10(ds.len()),
        (ds.len() >= 1 && ds[0] >= 1u8) ==> digits_to_nat(ds) >= pow10((ds.len() - 1) as nat),
        (ds.len() >= 1 && ds[ds.len() - 1] >= 1u8) ==> digits_to_nat(ds) >= 1,
    decreases ds.len(),
{
    if ds.len() == 0 {
    } else if ds.len() == 1 {
        reveal_with_fuel(digits_to_nat, 2);
        assert(ds.drop_last() =~= Seq::<u8>::empty());
        assert(digits_to_nat(ds) == ds[0] as int);
        assert(pow10(1) == 10int) by {
            reveal_with_fuel(pow10, 2);
        }
    } else {
        let p = ds.drop_last();
        lemma_digits_to_nat_bounds(p);
        lemma_pow10_positive((ds.len() - 1) as nat);
        assert(p[0] == ds[0]);
        assert(pow10(ds.len()) == 10int * pow10(p.len()));
        if ds[0] >= 1u8 {
            assert(pow10((ds.len() - 1) as nat) == 10int * pow10((p.len() - 1) as nat));
        }
    }
}

/// Splitting a digit sequence decomposes its base-10 value as `high * 10^low.len() + low`.
proof fn lemma_digits_to_nat_concat(a: Seq<u8>, b: Seq<u8>)
    ensures
        digits_to_nat(a + b) == digits_to_nat(a) * pow10(b.len()) + digits_to_nat(b),
    decreases b.len(),
{
    if b.len() == 0 {
        assert(a + b =~= a);
        assert(pow10(0) == 1int && digits_to_nat(b) == 0int);
        assert(digits_to_nat(a) * 1int + 0int == digits_to_nat(a));
    } else {
        let b_init = b.drop_last();
        assert((a + b).len() == a.len() + b.len() && (a + b).len() > 0);
        assert((a + b).drop_last() =~= a + b_init);
        assert((a + b).last() == b.last());
        lemma_digits_to_nat_concat(a, b_init);
        assert(pow10(b.len()) == 10int * pow10(b_init.len()));
        assert(digits_to_nat(a + b) == digits_to_nat(a + b_init) * 10int + b.last() as int);
        assert(digits_to_nat(b) == digits_to_nat(b_init) * 10int + b.last() as int);
        assert(digits_to_nat(a + b) == digits_to_nat(a) * pow10(b.len()) + digits_to_nat(b))
            by (nonlinear_arith)
            requires
                digits_to_nat(a + b) == digits_to_nat(a + b_init) * 10int + b.last() as int,
                digits_to_nat(a + b_init) == digits_to_nat(a) * pow10(b_init.len())
                    + digits_to_nat(b_init),
                pow10(b.len()) == 10int * pow10(b_init.len()),
                digits_to_nat(b) == digits_to_nat(b_init) * 10int + b.last() as int,
        ;
    }
}

/// Positive digit payload encoding: each digit `d` becomes `d + 1`, terminated by `0x00`.
pub open spec fn encode_pos_digits_spec(ds: Seq<u8>) -> Seq<u8> {
    Seq::new(ds.len(), |i: int| (ds[i] + 1u8) as u8) + seq![0x00u8]
}

/// Positive digit payload encoding is strictly monotone and prefix-free on canonical digit sequences.
proof fn lemma_pos_digits_strictly_diverge_lt(d1: Seq<u8>, d2: Seq<u8>)
    requires
        forall|i: int| 0 <= i < d1.len() ==> d1[i] <= 9u8,
        forall|i: int| 0 <= i < d2.len() ==> d2[i] <= 9u8,
        bytes_lt(d1, d2),
    ensures
        bytes_strictly_diverge_lt(encode_pos_digits_spec(d1), encode_pos_digits_spec(d2)),
    decreases d1.len(),
{
    let e1 = encode_pos_digits_spec(d1);
    let e2 = encode_pos_digits_spec(d2);
    if d1.len() == 0 {
        assert(d2.len() > 0);
        assert(e1[0] == 0x00u8 && e2[0] == d2[0] + 1u8);
        assert(e1.subrange(0, 0) =~= e2.subrange(0, 0));
        assert(bytes_strictly_diverge_lt(e1, e2));
    } else if d1[0] != d2[0] {
        assert(d1[0] < d2[0]);
        assert(e1[0] == d1[0] + 1u8 && e2[0] == d2[0] + 1u8);
        assert(e1.subrange(0, 0) =~= e2.subrange(0, 0));
        assert(bytes_strictly_diverge_lt(e1, e2));
    } else {
        let t1 = d1.subrange(1, d1.len() as int);
        let t2 = d2.subrange(1, d2.len() as int);
        lemma_pos_digits_strictly_diverge_lt(t1, t2);
        assert(e1 =~= seq![(d1[0] + 1u8) as u8] + encode_pos_digits_spec(t1));
        assert(e2 =~= seq![(d2[0] + 1u8) as u8] + encode_pos_digits_spec(t2));
        lemma_strictly_diverge_prepend(
            seq![(d1[0] + 1u8) as u8],
            encode_pos_digits_spec(t1),
            encode_pos_digits_spec(t2),
        );
    }
}

/// Comparing two positive canonical decimals by `(exp, digits)` matches exact rational order.
proof fn lemma_pos_decimal_order_matches_rational(
    e1: i64,
    d1: Seq<u8>,
    e2: i64,
    d2: Seq<u8>,
)
    requires
        decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 }),
        decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 }),
        e1 < e2 || (e1 == e2 && bytes_lt(d1, d2)),
    ensures
        rat_cmp(
            decimal_to_rational(
                key_decimal_to_decimal(
                    KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 },
                ),
            ),
            decimal_to_rational(
                key_decimal_to_decimal(
                    KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 },
                ),
            ),
        ) == CmpOrder::Less,
{
    let dec1 = key_decimal_to_decimal(KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 });
    let dec2 = key_decimal_to_decimal(KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 });
    let m1 = digits_to_nat(d1);
    let m2 = digits_to_nat(d2);
    let k1 = d1.len();
    let k2 = d2.len();
    lemma_digits_to_nat_bounds(d1);
    lemma_digits_to_nat_bounds(d2);
    let r1 = decimal_to_rational(dec1);
    let r2 = decimal_to_rational(dec2);

    // Reduce rational comparison to `m1 * 10^(s1) < m2 * 10^(s2)` by scaling both to a common exponent.
    if e1 < e2 {
        // m1 < 10^k1 and m2 >= 10^(k2 - 1), while e2 >= e1 + 1.
        let base_exp = if dec1.exp <= dec2.exp { dec1.exp } else { dec2.exp };
        let sh1: nat = (dec1.exp - base_exp) as nat;
        let sh2: nat = (dec2.exp - base_exp) as nat;
        // Show m1 * 10^sh1 < m2 * 10^sh2.
        assert(k1 + sh1 <= (k2 - 1) + sh2);
        let a_exp: nat = (k1 + sh1) as nat;
        let b_exp: nat = ((k2 - 1) + sh2) as nat;
        let gap: nat = (b_exp - a_exp) as nat;
        assert(gap + a_exp == b_exp);
        lemma_pow10_add(k1, sh1);
        lemma_pow10_add((k2 - 1) as nat, sh2);
        lemma_pow10_add(gap, a_exp);
        lemma_pow10_positive(k1);
        lemma_pow10_positive((k2 - 1) as nat);
        lemma_pow10_positive(sh1);
        lemma_pow10_positive(sh2);
        lemma_pow10_positive(gap);
        assert(pow10(b_exp) == pow10(gap + a_exp));
        assert(m1 * pow10(sh1) < m2 * pow10(sh2)) by (nonlinear_arith)
            requires
                0 <= m1 < pow10(k1),
                m2 >= pow10((k2 - 1) as nat),
                pow10(a_exp) == pow10(k1) * pow10(sh1),
                pow10(b_exp) == pow10((k2 - 1) as nat) * pow10(sh2),
                pow10(b_exp) == pow10(gap) * pow10(a_exp),
                pow10(k1) > 0,
                pow10((k2 - 1) as nat) > 0,
                pow10(sh1) > 0,
                pow10(sh2) > 0,
                pow10(gap) >= 1,
        ;
        lemma_scaled_decimal_cmp_implies_rat_lt(dec1, dec2, base_exp);
    } else {
        // Equal exponent `e1 == e2` and `bytes_lt(d1, d2)`.
        lemma_pos_digits_lt_implies_scaled_lt(d1, d2);
        // `m1 * 10^k2 < m2 * 10^k1`.
        let base_exp = if dec1.exp <= dec2.exp { dec1.exp } else { dec2.exp };
        let sh1: nat = (dec1.exp - base_exp) as nat;
        let sh2: nat = (dec2.exp - base_exp) as nat;
        assert(k1 + sh1 == k2 + sh2);
        if k1 <= k2 {
            let diff: nat = (k2 - k1) as nat;
            assert(sh1 == diff && sh2 == 0);
            lemma_pow10_add(k1, diff);
            lemma_pow10_positive(k1);
            assert(m1 * pow10(sh1) < m2 * pow10(sh2)) by (nonlinear_arith)
                requires
                    m1 * pow10(k2) < m2 * pow10(k1),
                    pow10(k2) == pow10(k1) * pow10(diff),
                    pow10(k1) > 0,
                    sh1 == diff,
                    pow10(0) == 1,
                    sh2 == 0,
            ;
        } else {
            let diff: nat = (k1 - k2) as nat;
            assert(sh2 == diff && sh1 == 0);
            lemma_pow10_add(k2, diff);
            lemma_pow10_positive(k2);
            assert(m1 * pow10(sh1) < m2 * pow10(sh2)) by (nonlinear_arith)
                requires
                    m1 * pow10(k2) < m2 * pow10(k1),
                    pow10(k1) == pow10(k2) * pow10(diff),
                    pow10(k2) > 0,
                    sh2 == diff,
                    pow10(0) == 1,
                    sh1 == 0,
            ;
        }
        lemma_scaled_decimal_cmp_implies_rat_lt(dec1, dec2, base_exp);
    }
}

/// Helper linking common-exponent scaled decimal inequality to `rat_cmp == Less`.
proof fn lemma_scaled_decimal_cmp_implies_rat_lt(dec1: Decimal, dec2: Decimal, base_exp: int)
    requires
        base_exp <= dec1.exp,
        base_exp <= dec2.exp,
        dec1.coeff * pow10((dec1.exp - base_exp) as nat)
            < dec2.coeff * pow10((dec2.exp - base_exp) as nat),
    ensures
        rat_cmp(decimal_to_rational(dec1), decimal_to_rational(dec2)) == CmpOrder::Less,
{
    let r1 = decimal_to_rational(dec1);
    let r2 = decimal_to_rational(dec2);
    let sh1: nat = (dec1.exp - base_exp) as nat;
    let sh2: nat = (dec2.exp - base_exp) as nat;
    if base_exp >= 0 {
        let b: nat = base_exp as nat;
        lemma_pow10_add(b, sh1);
        lemma_pow10_add(b, sh2);
        lemma_pow10_positive(b);
        assert(r1.num == dec1.coeff * pow10(dec1.exp as nat));
        assert(r2.num == dec2.coeff * pow10(dec2.exp as nat));
        assert(r1.den == 1 && r2.den == 1);
        assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
            requires
                dec1.coeff * pow10(sh1) < dec2.coeff * pow10(sh2),
                pow10(dec1.exp as nat) == pow10(b) * pow10(sh1),
                pow10(dec2.exp as nat) == pow10(b) * pow10(sh2),
                pow10(b) > 0,
                r1.num == dec1.coeff * pow10(dec1.exp as nat),
                r2.num == dec2.coeff * pow10(dec2.exp as nat),
                r1.den == 1,
                r2.den == 1,
        ;
    } else {
        let nb: nat = (-base_exp) as nat;
        lemma_pow10_positive(nb);
        // For each decimal, r.num * 10^nb == coeff * 10^sh * r.den.
        lemma_decimal_rat_scale_identity(dec1, nb, sh1);
        lemma_decimal_rat_scale_identity(dec2, nb, sh2);
        assert(r1.den > 0) by {
            if dec1.exp < 0 {
                lemma_pow10_positive((-dec1.exp) as nat);
            }
        }
        assert(r2.den > 0) by {
            if dec2.exp < 0 {
                lemma_pow10_positive((-dec2.exp) as nat);
            }
        }
        assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
            requires
                dec1.coeff * pow10(sh1) < dec2.coeff * pow10(sh2),
                r1.num * pow10(nb) == dec1.coeff * pow10(sh1) * r1.den,
                r2.num * pow10(nb) == dec2.coeff * pow10(sh2) * r2.den,
                pow10(nb) > 0,
                r1.den > 0,
                r2.den > 0,
        ;
    }
}

/// Identity relating `decimal_to_rational(d)` to scaling by `10^nb` with `sh == d.exp + nb`.
proof fn lemma_decimal_rat_scale_identity(d: Decimal, nb: nat, sh: nat)
    requires
        sh as int == d.exp + nb as int,
    ensures
        decimal_to_rational(d).num * pow10(nb) == d.coeff * pow10(sh) * decimal_to_rational(d).den,
{
    let r = decimal_to_rational(d);
    if d.exp >= 0 {
        let e: nat = d.exp as nat;
        lemma_pow10_add(e, nb);
        assert(r.num == d.coeff * pow10(e) && r.den == 1);
        assert(r.num * pow10(nb) == d.coeff * pow10(sh) * r.den) by (nonlinear_arith)
            requires
                pow10(sh) == pow10(e) * pow10(nb),
                r.num == d.coeff * pow10(e),
                r.den == 1,
        ;
    } else {
        let ne: nat = (-d.exp) as nat;
        lemma_pow10_add(sh, ne);
        assert(r.num == d.coeff && r.den == pow10(ne));
        assert(r.num * pow10(nb) == d.coeff * pow10(sh) * r.den) by (nonlinear_arith)
            requires
                pow10(nb) == pow10(sh) * pow10(ne),
                r.num == d.coeff,
                r.den == pow10(ne),
        ;
    }
}

/// Lexicographical order on canonical digit sequences implies `digits_to_nat(d1) * 10^k2 < digits_to_nat(d2) * 10^k1`.
proof fn lemma_pos_digits_lt_implies_scaled_lt(d1: Seq<u8>, d2: Seq<u8>)
    requires
        d1.len() >= 1,
        d2.len() >= 1,
        forall|i: int| 0 <= i < d1.len() ==> d1[i] <= 9u8,
        forall|i: int| 0 <= i < d2.len() ==> d2[i] <= 9u8,
        d1[d1.len() - 1] >= 1u8,
        d2[d2.len() - 1] >= 1u8,
        bytes_lt(d1, d2),
    ensures
        digits_to_nat(d1) * pow10(d2.len()) < digits_to_nat(d2) * pow10(d1.len()),
    decreases d1.len(),
{
    let k1 = d1.len();
    let k2 = d2.len();
    if d1[0] != d2[0] {
        assert(d1[0] < d2[0]);
        let t1 = d1.subrange(1, k1 as int);
        let t2 = d2.subrange(1, k2 as int);
        assert(d1 =~= seq![d1[0]] + t1);
        assert(d2 =~= seq![d2[0]] + t2);
        lemma_digits_to_nat_concat(seq![d1[0]], t1);
        lemma_digits_to_nat_concat(seq![d2[0]], t2);
        reveal_with_fuel(digits_to_nat, 2);
        assert(seq![d1[0]].drop_last() =~= Seq::<u8>::empty());
        assert(seq![d2[0]].drop_last() =~= Seq::<u8>::empty());
        assert(digits_to_nat(seq![d1[0]]) == d1[0] as int);
        assert(digits_to_nat(seq![d2[0]]) == d2[0] as int);
        lemma_digits_to_nat_bounds(t1);
        lemma_digits_to_nat_bounds(t2);
        lemma_pow10_positive(t1.len());
        lemma_pow10_positive(t2.len());
        assert(pow10(k1) == 10int * pow10(t1.len()));
        assert(pow10(k2) == 10int * pow10(t2.len()));
        assert(digits_to_nat(d1) * pow10(k2) < digits_to_nat(d2) * pow10(k1)) by (nonlinear_arith)
            requires
                digits_to_nat(d1) == (d1[0] as int) * pow10(t1.len()) + digits_to_nat(t1),
                digits_to_nat(d2) == (d2[0] as int) * pow10(t2.len()) + digits_to_nat(t2),
                0 <= digits_to_nat(t1) < pow10(t1.len()),
                0 <= digits_to_nat(t2),
                (d1[0] as int) + 1 <= (d2[0] as int),
                pow10(k1) == 10int * pow10(t1.len()),
                pow10(k2) == 10int * pow10(t2.len()),
                pow10(t1.len()) > 0,
                pow10(t2.len()) > 0,
        ;
    } else if k1 == 1 {
        // d1 is a 1-digit proper prefix of d2.
        let t1 = d1.subrange(1, k1 as int);
        let t2 = d2.subrange(1, k2 as int);
        assert(bytes_lt(t1, t2));
        assert(k2 > 1);
        assert(d2 =~= d1 + t2);
        lemma_digits_to_nat_concat(d1, t2);
        lemma_digits_to_nat_bounds(t2);
        assert(t2[t2.len() - 1] == d2[k2 - 1] && d2[k2 - 1] >= 1u8);
        assert(digits_to_nat(t2) >= 1);
        lemma_pow10_positive(1);
        lemma_pow10_add(1, t2.len());
        assert(pow10(k2) == pow10(1) * pow10(t2.len()));
        assert(digits_to_nat(d1) * pow10(k2) < digits_to_nat(d2) * pow10(1)) by (nonlinear_arith)
            requires
                digits_to_nat(d2) == digits_to_nat(d1) * pow10(t2.len()) + digits_to_nat(t2),
                digits_to_nat(t2) >= 1,
                pow10(k2) == pow10(1) * pow10(t2.len()),
                pow10(1) > 0,
        ;
    } else {
        let t1 = d1.subrange(1, k1 as int);
        let t2 = d2.subrange(1, k2 as int);
        assert(bytes_lt(t1, t2));
        assert(t2.len() >= 1);
        assert(d1 =~= seq![d1[0]] + t1);
        assert(d2 =~= seq![d2[0]] + t2);
        lemma_digits_to_nat_concat(seq![d1[0]], t1);
        lemma_digits_to_nat_concat(seq![d2[0]], t2);
        reveal_with_fuel(digits_to_nat, 2);
        assert(seq![d1[0]].drop_last() =~= Seq::<u8>::empty());
        assert(seq![d2[0]].drop_last() =~= Seq::<u8>::empty());
        assert(digits_to_nat(seq![d1[0]]) == d1[0] as int);
        assert(digits_to_nat(seq![d2[0]]) == d2[0] as int);
        lemma_pos_digits_lt_implies_scaled_lt(t1, t2);
        assert(pow10(k1) == 10int * pow10(t1.len()));
        assert(pow10(k2) == 10int * pow10(t2.len()));
        assert(digits_to_nat(d1) * pow10(k2) < digits_to_nat(d2) * pow10(k1)) by (nonlinear_arith)
            requires
                d1[0] == d2[0],
                digits_to_nat(d1) == (d1[0] as int) * pow10(t1.len()) + digits_to_nat(t1),
                digits_to_nat(d2) == (d2[0] as int) * pow10(t2.len()) + digits_to_nat(t2),
                digits_to_nat(t1) * pow10(t2.len()) < digits_to_nat(t2) * pow10(t1.len()),
                pow10(k1) == 10int * pow10(t1.len()),
                pow10(k2) == 10int * pow10(t2.len()),
        ;
    }
}

/// Specification of canonical decimal payload encoding (sign byte, self-delimiting exponent and digits).
pub open spec fn encode_decimal_spec(d: KeyDecimalSpec) -> Seq<u8> {
    match d {
        KeyDecimalSpec::Zero => seq![DEC_ZERO],
        KeyDecimalSpec::NonZero { neg, exp, digits } => {
            let body = encode_varint_spec(exp) + encode_pos_digits_spec(digits);
            if neg {
                seq![DEC_NEG] + invert_bytes(body)
            } else {
                seq![DEC_POS] + body
            }
        }
    }
}

/// Sign byte and exact rational sign facts for a canonical decimal, plus rational negation for negative decimals.
proof fn lemma_decimal_sign_facts(d: KeyDecimalSpec)
    requires
        decimal_is_canonical(d),
    ensures
        decimal_to_rational(key_decimal_to_decimal(d)).den > 0,
        encode_decimal_spec(d)[0] == match d {
            KeyDecimalSpec::Zero => DEC_ZERO,
            KeyDecimalSpec::NonZero { neg, .. } => if neg { DEC_NEG } else { DEC_POS },
        },
        encode_decimal_spec(d)[0] == DEC_NEG ==> decimal_to_rational(key_decimal_to_decimal(d)).num < 0,
        encode_decimal_spec(d)[0] == DEC_ZERO ==> decimal_to_rational(key_decimal_to_decimal(d)).num == 0,
        encode_decimal_spec(d)[0] == DEC_POS ==> decimal_to_rational(key_decimal_to_decimal(d)).num > 0,
        match d {
            KeyDecimalSpec::NonZero { neg: true, exp, digits } => {
                let pos = KeyDecimalSpec::NonZero { neg: false, exp, digits };
                decimal_to_rational(key_decimal_to_decimal(d)).num
                    == -decimal_to_rational(key_decimal_to_decimal(pos)).num
                    && decimal_to_rational(key_decimal_to_decimal(d)).den
                    == decimal_to_rational(key_decimal_to_decimal(pos)).den
            }
            _ => true,
        },
{
    let r = decimal_to_rational(key_decimal_to_decimal(d));
    let dec = key_decimal_to_decimal(d);
    if dec.exp < 0 {
        lemma_pow10_positive((-dec.exp) as nat);
    } else {
        lemma_pow10_positive(dec.exp as nat);
    }
    match d {
        KeyDecimalSpec::Zero => {
            assert(pow10(0) == 1int);
            assert(dec == Decimal { coeff: 0, exp: 0 });
            assert(0int * 1int == 0int);
            assert(r.num == 0int);
        }
        KeyDecimalSpec::NonZero { neg, exp, digits } => {
            lemma_digits_to_nat_bounds(digits);
            assert(if neg { r.num < 0 } else { r.num > 0 }) by (nonlinear_arith)
                requires
                    digits_to_nat(digits) >= 1,
                    dec.coeff == (if neg { -digits_to_nat(digits) } else { digits_to_nat(digits) }),
                    r.num == (if dec.exp >= 0 { dec.coeff * pow10(dec.exp as nat) } else { dec.coeff }),
                    dec.exp >= 0 ==> pow10(dec.exp as nat) > 0,
            ;
            if neg {
                let pos = KeyDecimalSpec::NonZero { neg: false, exp, digits };
                let dec_p = key_decimal_to_decimal(pos);
                if dec_p.exp >= 0 {
                    assert((-dec_p.coeff) * pow10(dec_p.exp as nat) == -(dec_p.coeff * pow10(
                        dec_p.exp as nat,
                    ))) by (nonlinear_arith);
                }
            }
        }
    }
}

/// Positive decimal body (`varint(exp) + pos_digits(digits)`) strictly diverges on `(exp, digits)` order.
proof fn lemma_pos_decimal_body_strictly_diverge_lt(
    e1: i64,
    d1: Seq<u8>,
    e2: i64,
    d2: Seq<u8>,
)
    requires
        decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 }),
        decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 }),
        e1 < e2 || (e1 == e2 && bytes_lt(d1, d2)),
    ensures
        bytes_strictly_diverge_lt(
            encode_varint_spec(e1) + encode_pos_digits_spec(d1),
            encode_varint_spec(e2) + encode_pos_digits_spec(d2),
        ),
{
    if e1 < e2 {
        lemma_varint_strictly_diverge_lt(e1, e2);
    } else {
        lemma_pos_digits_strictly_diverge_lt(d1, d2);
    }
    lemma_pair_strictly_diverge_lt(
        encode_varint_spec(e1),
        encode_pos_digits_spec(d1),
        encode_varint_spec(e2),
        encode_pos_digits_spec(d2),
    );
}

/// Canonical decimal encoding is strictly monotone and prefix-free with respect to exact rational order.
pub proof fn lemma_decimal_strictly_diverge_lt(a: KeyDecimalSpec, b: KeyDecimalSpec)
    requires
        decimal_is_canonical(a),
        decimal_is_canonical(b),
        rat_cmp(
            decimal_to_rational(key_decimal_to_decimal(a)),
            decimal_to_rational(key_decimal_to_decimal(b)),
        ) == CmpOrder::Less,
    ensures
        bytes_strictly_diverge_lt(encode_decimal_spec(a), encode_decimal_spec(b)),
{
    let ea = encode_decimal_spec(a);
    let eb = encode_decimal_spec(b);
    let ra = decimal_to_rational(key_decimal_to_decimal(a));
    let rb = decimal_to_rational(key_decimal_to_decimal(b));
    lemma_decimal_sign_facts(a);
    lemma_decimal_sign_facts(b);
    match (a, b) {
        (
            KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 },
            KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 },
        ) => {
            lemma_bytes_lt_trichotomy(d1, d2);
            if e1 > e2 || (e1 == e2 && bytes_lt(d2, d1)) {
                lemma_pos_decimal_order_matches_rational(e2, d2, e1, d1);
            } else if e1 == e2 && d1 == d2 {
                assert(ra == rb);
            } else {
                lemma_pos_decimal_body_strictly_diverge_lt(e1, d1, e2, d2);
                lemma_strictly_diverge_prepend(
                    seq![DEC_POS],
                    encode_varint_spec(e1) + encode_pos_digits_spec(d1),
                    encode_varint_spec(e2) + encode_pos_digits_spec(d2),
                );
            }
        }
        (
            KeyDecimalSpec::NonZero { neg: true, exp: e1, digits: d1 },
            KeyDecimalSpec::NonZero { neg: true, exp: e2, digits: d2 },
        ) => {
            lemma_bytes_lt_trichotomy(d1, d2);
            let pa = KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 };
            let pb = KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 };
            let rpa = decimal_to_rational(key_decimal_to_decimal(pa));
            let rpb = decimal_to_rational(key_decimal_to_decimal(pb));
            assert(rpb.num * rpa.den < rpa.num * rpb.den) by (nonlinear_arith)
                requires
                    ra.num * rb.den < rb.num * ra.den,
                    ra.num == -rpa.num,
                    rb.num == -rpb.num,
                    ra.den == rpa.den,
                    rb.den == rpb.den,
            ;
            if e1 < e2 || (e1 == e2 && bytes_lt(d1, d2)) {
                lemma_pos_decimal_order_matches_rational(e1, d1, e2, d2);
            } else if e1 == e2 && d1 == d2 {
                assert(ra == rb);
            } else {
                lemma_pos_decimal_body_strictly_diverge_lt(e2, d2, e1, d1);
                lemma_invert_reverses_strictly_diverge(
                    encode_varint_spec(e2) + encode_pos_digits_spec(d2),
                    encode_varint_spec(e1) + encode_pos_digits_spec(d1),
                );
                lemma_strictly_diverge_prepend(
                    seq![DEC_NEG],
                    invert_bytes(encode_varint_spec(e1) + encode_pos_digits_spec(d1)),
                    invert_bytes(encode_varint_spec(e2) + encode_pos_digits_spec(d2)),
                );
            }
        }
        _ => {
            let sa: int = ea[0] as int;
            let sb: int = eb[0] as int;
            assert(sa != sb);
            assert(sa < sb) by (nonlinear_arith)
                requires
                    sa != sb,
                    ra.num * rb.den < rb.num * ra.den,
                    ra.den > 0,
                    rb.den > 0,
                    sa == 0int ==> ra.num < 0,
                    sa == 1int ==> ra.num == 0,
                    sa == 2int ==> ra.num > 0,
                    sb == 0int ==> rb.num < 0,
                    sb == 1int ==> rb.num == 0,
                    sb == 2int ==> rb.num > 0,
                    sa == 0int || sa == 1int || sa == 2int,
                    sb == 0int || sb == 1int || sb == 2int,
            ;
            assert(ea.subrange(0, 0) =~= eb.subrange(0, 0));
            assert(bytes_strictly_diverge_lt(ea, eb));
        }
    }
}

/// Two distinct canonical decimals have unequal exact rational values.
pub proof fn lemma_canonical_decimal_unique_rational(a: KeyDecimalSpec, b: KeyDecimalSpec)
    requires
        decimal_is_canonical(a),
        decimal_is_canonical(b),
        a != b,
    ensures
        rat_cmp(
            decimal_to_rational(key_decimal_to_decimal(a)),
            decimal_to_rational(key_decimal_to_decimal(b)),
        ) != CmpOrder::Equal,
{
    let ra = decimal_to_rational(key_decimal_to_decimal(a));
    let rb = decimal_to_rational(key_decimal_to_decimal(b));
    lemma_decimal_sign_facts(a);
    lemma_decimal_sign_facts(b);
    match (a, b) {
        (
            KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 },
            KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 },
        ) => {
            lemma_bytes_lt_trichotomy(d1, d2);
            if e1 < e2 || (e1 == e2 && bytes_lt(d1, d2)) {
                lemma_pos_decimal_order_matches_rational(e1, d1, e2, d2);
            } else {
                lemma_pos_decimal_order_matches_rational(e2, d2, e1, d1);
            }
        }
        (
            KeyDecimalSpec::NonZero { neg: true, exp: e1, digits: d1 },
            KeyDecimalSpec::NonZero { neg: true, exp: e2, digits: d2 },
        ) => {
            lemma_bytes_lt_trichotomy(d1, d2);
            let pa = KeyDecimalSpec::NonZero { neg: false, exp: e1, digits: d1 };
            let pb = KeyDecimalSpec::NonZero { neg: false, exp: e2, digits: d2 };
            let rpa = decimal_to_rational(key_decimal_to_decimal(pa));
            let rpb = decimal_to_rational(key_decimal_to_decimal(pb));
            if e1 < e2 || (e1 == e2 && bytes_lt(d1, d2)) {
                lemma_pos_decimal_order_matches_rational(e1, d1, e2, d2);
            } else {
                lemma_pos_decimal_order_matches_rational(e2, d2, e1, d1);
            }
            assert(ra.num * rb.den != rb.num * ra.den) by (nonlinear_arith)
                requires
                    rpa.num * rpb.den != rpb.num * rpa.den,
                    ra.num == -rpa.num,
                    rb.num == -rpb.num,
                    ra.den == rpa.den,
                    rb.den == rpb.den,
            ;
        }
        _ => {
            assert(ra.num * rb.den != rb.num * ra.den) by (nonlinear_arith)
                requires
                    ra.den > 0,
                    rb.den > 0,
                    (ra.num < 0 && rb.num >= 0) || (ra.num <= 0 && rb.num > 0)
                        || (ra.num > 0 && rb.num <= 0) || (ra.num >= 0 && rb.num < 0),
            ;
        }
    }
}

/// Executable canonical decimal payload encoder appending to `out`.
pub fn encode_decimal(d: &KeyDecimal, out: &mut Vec<u8>)
    requires
        decimal_is_canonical(d@),
    ensures
        final(out)@ == old(out)@ + encode_decimal_spec(d@),
{
    let ghost orig = out@;
    match d {
        KeyDecimal::Zero => {
            out.push(DEC_ZERO);
            assert(out@ =~= orig + encode_decimal_spec(d@));
        }
        KeyDecimal::NonZero { neg, exp, digits } => {
            let mut body: Vec<u8> = Vec::new();
            encode_varint(*exp, &mut body);
            let ghost varint_bytes = body@;
            let mut i: usize = 0;
            while i < digits.len()
                invariant
                    0 <= i <= digits@.len(),
                    forall|j: int| 0 <= j < digits@.len() ==> digits@[j] <= 9u8,
                    varint_bytes == encode_varint_spec(*exp),
                    body@ == varint_bytes + Seq::new(i as nat, |j: int| (digits@[j] + 1u8) as u8),
                decreases digits@.len() - i,
            {
                let b = digits[i] + 1u8;
                body.push(b);
                assert(Seq::new((i + 1) as nat, |j: int| (digits@[j] + 1u8) as u8) =~= Seq::new(
                    i as nat,
                    |j: int| (digits@[j] + 1u8) as u8,
                ).push(b));
                assert(body@ =~= varint_bytes + Seq::new(
                    (i + 1) as nat,
                    |j: int| (digits@[j] + 1u8) as u8,
                ));
                i += 1;
            }
            body.push(0x00u8);
            assert(body@ =~= encode_varint_spec(*exp) + encode_pos_digits_spec(digits@));
            if *neg {
                out.push(DEC_NEG);
                let mut j: usize = 0;
                while j < body.len()
                    invariant
                        0 <= j <= body@.len(),
                        out@ == orig + seq![DEC_NEG] + invert_bytes(body@).subrange(0, j as int),
                    decreases body@.len() - j,
                {
                    let inv = body[j] ^ 0xFFu8;
                    out.push(inv);
                    assert(invert_bytes(body@).subrange(0, (j + 1) as int) =~= invert_bytes(
                        body@,
                    ).subrange(0, j as int).push(inv));
                    assert(out@ =~= orig + seq![DEC_NEG] + invert_bytes(body@).subrange(
                        0,
                        (j + 1) as int,
                    ));
                    j += 1;
                }
                assert(invert_bytes(body@).subrange(0, body@.len() as int) =~= invert_bytes(body@));
                assert(out@ =~= orig + encode_decimal_spec(d@));
            } else {
                out.push(DEC_POS);
                let mut j: usize = 0;
                while j < body.len()
                    invariant
                        0 <= j <= body@.len(),
                        out@ == orig + seq![DEC_POS] + body@.subrange(0, j as int),
                    decreases body@.len() - j,
                {
                    let b = body[j];
                    out.push(b);
                    assert(body@.subrange(0, (j + 1) as int) =~= body@.subrange(0, j as int).push(
                        b,
                    ));
                    assert(out@ =~= orig + seq![DEC_POS] + body@.subrange(0, (j + 1) as int));
                    j += 1;
                }
                assert(body@.subrange(0, body@.len() as int) =~= body@);
                assert(out@ =~= orig + encode_decimal_spec(d@));
            }
        }
    }
}

/// Bitwise inversion is an involution (`invert_bytes(invert_bytes(s)) == s`).
proof fn lemma_invert_bytes_involution(s: Seq<u8>)
    ensures
        invert_bytes(invert_bytes(s)) == s,
{
    assert forall|i: int| 0 <= i < s.len() implies invert_bytes(invert_bytes(s))[i] == s[i] by {
        let b = s[i];
        assert(((b ^ 0xFFu8) ^ 0xFFu8) == b) by (bit_vector);
    }
    assert(invert_bytes(invert_bytes(s)) =~= s);
}

/// Executable decoder for a positive decimal body (`varint(exp) + pos_digits(digits)`).
fn decode_decimal_body(body: &[u8], pos: usize) -> (res: Result<(i64, Vec<u8>, usize), DecodeError>)
    requires
        pos <= body@.len(),
    ensures
        match res {
            Ok((exp, digits, next)) => {
                pos < next <= body@.len()
                    && decimal_is_canonical(
                    KeyDecimalSpec::NonZero { neg: false, exp, digits: digits@ },
                ) && body@.subrange(pos as int, next as int) == encode_varint_spec(exp)
                    + encode_pos_digits_spec(digits@)
            }
            Err(_) => true,
        },
        forall|exp: i64, ds: Seq<u8>|
            #![trigger encode_varint_spec(exp), encode_pos_digits_spec(ds)]
            (decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp, digits: ds })
                && pos + encode_varint_spec(exp).len() + encode_pos_digits_spec(ds).len()
                <= body@.len() && body@.subrange(
                pos as int,
                pos + encode_varint_spec(exp).len() + encode_pos_digits_spec(ds).len(),
            ) == encode_varint_spec(exp) + encode_pos_digits_spec(ds)) ==> match res {
                Ok((rexp, rdigits, next)) => {
                    rexp == exp && rdigits@ == ds
                        && next == pos + encode_varint_spec(exp).len()
                        + encode_pos_digits_spec(ds).len()
                }
                Err(_) => false,
            },
{
    let (exp, mut cur) = match decode_varint(body, pos) {
        Ok(pair) => pair,
        Err(e) => {
            proof {
                assert forall|e0: i64, ds: Seq<u8>|
                    #![trigger encode_varint_spec(e0), encode_pos_digits_spec(ds)]
                    !(decimal_is_canonical(
                        KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds },
                    ) && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len()
                        <= body@.len() && body@.subrange(
                        pos as int,
                        pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len(),
                    ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)) by {
                    if decimal_is_canonical(
                        KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds },
                    ) && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len()
                        <= body@.len() && body@.subrange(
                        pos as int,
                        pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len(),
                    ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)
                    {
                        assert(body@.subrange(pos as int, pos + encode_varint_spec(e0).len())
                            =~= encode_varint_spec(e0));
                    }
                }
            }
            return Err(e);
        }
    };
    let ghost digit_start = cur;
    let mut digits: Vec<u8> = Vec::new();
    while cur < body.len()
        invariant
            pos < digit_start <= cur <= body@.len(),
            body@.subrange(pos as int, digit_start as int) == encode_varint_spec(exp),
            digits@.len() == cur - digit_start,
            forall|j: int| 0 <= j < digits@.len() ==> digits@[j] <= 9u8,
            forall|j: int|
                0 <= j < digits@.len() ==> body@[digit_start + j] == (digits@[j] + 1u8) as u8,
        decreases body@.len() - cur,
    {
        let b = body[cur];
        if b == 0x00u8 {
            if digits.len() == 0 || digits[0] == 0u8 || digits[digits.len() - 1] == 0u8 {
                proof {
                    lemma_decimal_body_reject(body@, pos as int, digit_start as int, cur as int, exp, digits@);
                }
                return Err(DecodeError::InvalidDecimal);
            }
            let end = cur + 1;
            proof {
                assert(body@.subrange(digit_start as int, end as int) =~= encode_pos_digits_spec(
                    digits@,
                ));
                assert(body@.subrange(pos as int, end as int) =~= encode_varint_spec(exp)
                    + encode_pos_digits_spec(digits@));
                assert forall|e0: i64, ds: Seq<u8>|
                    #![trigger encode_varint_spec(e0), encode_pos_digits_spec(ds)]
                    (decimal_is_canonical(
                        KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds },
                    ) && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len()
                        <= body@.len() && body@.subrange(
                        pos as int,
                        pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len(),
                    ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)) implies (exp == e0
                    && digits@ == ds && end == pos + encode_varint_spec(e0).len()
                    + encode_pos_digits_spec(ds).len()) by {
                    lemma_subrange_split(
                        body@,
                        pos as int,
                        encode_varint_spec(e0),
                        encode_pos_digits_spec(ds),
                    );
                    if e0 < exp {
                        lemma_varint_strictly_diverge_lt(e0, exp);
                        lemma_strictly_diverge_disjoint_at(
                            body@,
                            pos as int,
                            encode_varint_spec(e0),
                            encode_varint_spec(exp),
                        );
                    } else if exp < e0 {
                        lemma_varint_strictly_diverge_lt(exp, e0);
                        lemma_strictly_diverge_disjoint_at(
                            body@,
                            pos as int,
                            encode_varint_spec(exp),
                            encode_varint_spec(e0),
                        );
                    }
                    assert(e0 == exp && digit_start == pos + encode_varint_spec(e0).len());
                    assert(body@.subrange(
                        digit_start as int,
                        digit_start + encode_pos_digits_spec(ds).len(),
                    ) == encode_pos_digits_spec(ds));
                    lemma_bytes_lt_trichotomy(ds, digits@);
                    if bytes_lt(ds, digits@) {
                        lemma_pos_digits_strictly_diverge_lt(ds, digits@);
                        lemma_strictly_diverge_disjoint_at(
                            body@,
                            digit_start as int,
                            encode_pos_digits_spec(ds),
                            encode_pos_digits_spec(digits@),
                        );
                    } else if bytes_lt(digits@, ds) {
                        lemma_pos_digits_strictly_diverge_lt(digits@, ds);
                        lemma_strictly_diverge_disjoint_at(
                            body@,
                            digit_start as int,
                            encode_pos_digits_spec(digits@),
                            encode_pos_digits_spec(ds),
                        );
                    }
                }
            }
            return Ok((exp, digits, end));
        }
        if b > 10u8 {
            proof {
                lemma_decimal_body_reject(body@, pos as int, digit_start as int, cur as int, exp, digits@);
            }
            return Err(DecodeError::InvalidDecimal);
        }
        digits.push(b - 1u8);
        cur += 1;
    }
    proof {
        lemma_decimal_body_reject(body@, pos as int, digit_start as int, cur as int, exp, digits@);
    }
    Err(DecodeError::Truncated)
}

/// Helper proving no canonical decimal body starts at `pos` when digit scanning fails at `cur`.
proof fn lemma_decimal_body_reject(
    body: Seq<u8>,
    pos: int,
    digit_start: int,
    cur: int,
    exp: i64,
    digits: Seq<u8>,
)
    requires
        0 <= pos < digit_start <= cur <= body.len(),
        body.subrange(pos, digit_start) == encode_varint_spec(exp),
        digits.len() == cur - digit_start,
        forall|j: int| 0 <= j < digits.len() ==> digits[j] <= 9u8,
        forall|j: int| 0 <= j < digits.len() ==> body[digit_start + j] == (digits[j] + 1u8) as u8,
        cur == body.len() || body[cur] > 10u8 || (body[cur] == 0x00u8 && (digits.len() == 0
            || digits[0] == 0u8 || digits[digits.len() - 1] == 0u8)),
    ensures
        forall|e0: i64, ds: Seq<u8>|
            #![trigger encode_varint_spec(e0), encode_pos_digits_spec(ds)]
            !(decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds })
                && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len()
                <= body.len() && body.subrange(
                pos,
                pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() as int,
            ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)),
{
    assert forall|e0: i64, ds: Seq<u8>|
        #![trigger encode_varint_spec(e0), encode_pos_digits_spec(ds)]
        !(decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds })
            && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() <= body.len()
            && body.subrange(
            pos,
            pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() as int,
        ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)) by {
        if decimal_is_canonical(KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds })
            && pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() <= body.len()
            && body.subrange(
            pos,
            pos + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() as int,
        ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds)
        {
            lemma_subrange_split(
                body,
                pos,
                encode_varint_spec(e0),
                encode_pos_digits_spec(ds),
            );
            if e0 < exp {
                lemma_varint_strictly_diverge_lt(e0, exp);
                lemma_strictly_diverge_disjoint_at(
                    body,
                    pos,
                    encode_varint_spec(e0),
                    encode_varint_spec(exp),
                );
            } else if exp < e0 {
                lemma_varint_strictly_diverge_lt(exp, e0);
                lemma_strictly_diverge_disjoint_at(
                    body,
                    pos,
                    encode_varint_spec(exp),
                    encode_varint_spec(e0),
                );
            }
            assert(e0 == exp && digit_start == pos + encode_varint_spec(e0).len());
            let dslice = body.subrange(digit_start, digit_start + encode_pos_digits_spec(ds).len() as int);
            assert(dslice == encode_pos_digits_spec(ds));
            if ds.len() < digits.len() {
                assert(dslice[ds.len() as int] == 0x00u8);
                assert(body[digit_start + ds.len()] == 0x00u8);
                assert(body[digit_start + ds.len()] == (digits[ds.len() as int] + 1u8) as u8);
            } else if ds.len() == digits.len() {
                assert forall|j: int| 0 <= j < ds.len() implies ds[j] == digits[j] by {
                    assert(dslice[j] == (ds[j] + 1u8) as u8);
                    assert(body[digit_start + j] == (ds[j] + 1u8) as u8);
                }
                assert(ds =~= digits);
                assert(dslice[ds.len() as int] == 0x00u8);
                assert(body[cur] == 0x00u8);
            } else {
                assert(cur < digit_start + ds.len());
                assert(dslice[digits.len() as int] == (ds[digits.len() as int] + 1u8) as u8);
                assert(body[cur] == (ds[digits.len() as int] + 1u8) as u8);
            }
        }
    }
}

/// Helper proving that inverting `bytes[pos+1..]` recovers `body0` when a negative decimal matches at `pos`.
proof fn lemma_inv_buf_matches_body(
    bytes: Seq<u8>,
    inv_buf: Seq<u8>,
    pos: int,
    e0: i64,
    ds: Seq<u8>,
)
    requires
        0 <= pos < bytes.len(),
        bytes[pos] == DEC_NEG,
        inv_buf == invert_bytes(bytes.subrange(pos + 1, bytes.len() as int)),
        pos + 1 + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() <= bytes.len(),
        bytes.subrange(
            pos,
            pos + 1 + encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() as int,
        ) == seq![DEC_NEG] + invert_bytes(encode_varint_spec(e0) + encode_pos_digits_spec(ds)),
    ensures
        encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() <= inv_buf.len(),
        inv_buf.subrange(
            0,
            encode_varint_spec(e0).len() + encode_pos_digits_spec(ds).len() as int,
        ) == encode_varint_spec(e0) + encode_pos_digits_spec(ds),
{
    let body0 = encode_varint_spec(e0) + encode_pos_digits_spec(ds);
    lemma_subrange_split(bytes, pos, seq![DEC_NEG], invert_bytes(body0));
    lemma_invert_bytes_involution(body0);
    assert forall|t: int| 0 <= t < body0.len() implies inv_buf[t] == body0[t] by {
        assert(inv_buf[t] == (bytes[pos + 1 + t] ^ 0xFFu8));
        assert(bytes.subrange(pos + 1, pos + 1 + body0.len() as int)[t] == invert_bytes(body0)[t]);
        assert(invert_bytes(invert_bytes(body0))[t] == body0[t]);
    }
    assert(inv_buf.subrange(0, body0.len() as int) =~= body0);
}

/// Executable decoder helper for a negative canonical decimal starting at `pos` with `bytes[pos] == DEC_NEG`.
fn decode_decimal_neg(bytes: &[u8], pos: usize) -> (res: Result<(KeyDecimal, usize), DecodeError>)
    requires
        pos < bytes@.len(),
        bytes@[pos as int] == DEC_NEG,
    ensures
        match res {
            Ok((d, next)) => {
                pos < next <= bytes@.len() && decimal_is_canonical(d@)
                    && bytes@.subrange(pos as int, next as int) == encode_decimal_spec(d@)
            }
            Err(_) => true,
        },
        forall|d: KeyDecimalSpec|
            #![trigger encode_decimal_spec(d)]
            (decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                == encode_decimal_spec(d)) ==> match res {
                Ok((rd, next)) => rd@ == d && next == pos + encode_decimal_spec(d).len(),
                Err(_) => false,
            },
{
    let mut inv_buf: Vec<u8> = Vec::new();
    let mut i: usize = pos + 1;
    while i < bytes.len()
        invariant
            pos + 1 <= i <= bytes@.len(),
            inv_buf@ == invert_bytes(bytes@.subrange((pos + 1) as int, i as int)),
        decreases bytes@.len() - i,
    {
        let b = bytes[i] ^ 0xFFu8;
        inv_buf.push(b);
        assert(invert_bytes(bytes@.subrange((pos + 1) as int, (i + 1) as int)) =~= invert_bytes(
            bytes@.subrange((pos + 1) as int, i as int),
        ).push(b));
        i += 1;
    }
    let (exp, digits, rel_next) = match decode_decimal_body(&inv_buf, 0) {
        Ok(v) => v,
        Err(e) => {
            proof {
                assert forall|d: KeyDecimalSpec|
                    #![trigger encode_decimal_spec(d)]
                    !(decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                        == encode_decimal_spec(d)) by {
                    if decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                        == encode_decimal_spec(d)
                    {
                        assert(encode_decimal_spec(d)[0] == DEC_NEG);
                        if let KeyDecimalSpec::NonZero { neg: true, exp: e0, digits: ds } = d {
                            lemma_inv_buf_matches_body(bytes@, inv_buf@, pos as int, e0, ds);
                        }
                    }
                }
            }
            return Err(e);
        }
    };
    let next = pos + 1 + rel_next;
    let d = KeyDecimal::NonZero { neg: true, exp, digits };
    proof {
        let body_dec = encode_varint_spec(exp) + encode_pos_digits_spec(digits@);
        let raw_slice = bytes@.subrange((pos + 1) as int, next as int);
        lemma_invert_bytes_involution(raw_slice);
        assert(inv_buf@.subrange(0, rel_next as int) =~= invert_bytes(raw_slice));
        assert(raw_slice =~= invert_bytes(body_dec));
        assert(bytes@.subrange(pos as int, next as int) =~= encode_decimal_spec(d@));
        assert forall|d0: KeyDecimalSpec|
            #![trigger encode_decimal_spec(d0)]
            (decimal_is_canonical(d0) && pos + encode_decimal_spec(d0).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_decimal_spec(d0).len())
                == encode_decimal_spec(d0)) implies d@ == d0
            && next == pos + encode_decimal_spec(d0).len() by {
            assert(encode_decimal_spec(d0)[0] == DEC_NEG);
            if let KeyDecimalSpec::NonZero { neg: true, exp: e0, digits: ds } = d0 {
                lemma_inv_buf_matches_body(bytes@, inv_buf@, pos as int, e0, ds);
            }
        }
    }
    Ok((d, next))
}

/// Executable canonical decimal payload decoder starting at `pos`.
pub fn decode_decimal(bytes: &[u8], pos: usize) -> (res: Result<(KeyDecimal, usize), DecodeError>)
    requires
        pos <= bytes@.len(),
    ensures
        match res {
            Ok((d, next)) => {
                pos < next <= bytes@.len() && decimal_is_canonical(d@)
                    && bytes@.subrange(pos as int, next as int) == encode_decimal_spec(d@)
            }
            Err(_) => true,
        },
        forall|d: KeyDecimalSpec|
            #![trigger encode_decimal_spec(d)]
            (decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                == encode_decimal_spec(d)) ==> match res {
                Ok((rd, next)) => rd@ == d && next == pos + encode_decimal_spec(d).len(),
                Err(_) => false,
            },
{
    if pos >= bytes.len() {
        return Err(DecodeError::Truncated);
    }
    let sign = bytes[pos];
    if sign == DEC_ZERO {
        assert(bytes@.subrange(pos as int, (pos + 1) as int) =~= encode_decimal_spec(
            KeyDecimalSpec::Zero,
        ));
        proof {
            assert forall|d: KeyDecimalSpec|
                #![trigger encode_decimal_spec(d)]
                (decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                    == encode_decimal_spec(d)) implies d == KeyDecimalSpec::Zero by {
                assert(encode_decimal_spec(d)[0] == sign);
            }
        }
        return Ok((KeyDecimal::Zero, pos + 1));
    }
    if sign == DEC_POS {
        let (exp, digits, next) = match decode_decimal_body(bytes, pos + 1) {
            Ok(v) => v,
            Err(e) => {
                proof {
                    assert forall|d: KeyDecimalSpec|
                        #![trigger encode_decimal_spec(d)]
                        !(decimal_is_canonical(d)
                            && pos + encode_decimal_spec(d).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                            == encode_decimal_spec(d)) by {
                        if decimal_is_canonical(d)
                            && pos + encode_decimal_spec(d).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                            == encode_decimal_spec(d)
                        {
                            assert(encode_decimal_spec(d)[0] == DEC_POS);
                            if let KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds } = d {
                                lemma_subrange_split(
                                    bytes@,
                                    pos as int,
                                    seq![DEC_POS],
                                    encode_varint_spec(e0) + encode_pos_digits_spec(ds),
                                );
                            }
                        }
                    }
                }
                return Err(e);
            }
        };
        let d = KeyDecimal::NonZero { neg: false, exp, digits };
        proof {
            assert(bytes@.subrange(pos as int, next as int) =~= encode_decimal_spec(d@));
            assert forall|d0: KeyDecimalSpec|
                #![trigger encode_decimal_spec(d0)]
                (decimal_is_canonical(d0) && pos + encode_decimal_spec(d0).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_decimal_spec(d0).len())
                    == encode_decimal_spec(d0)) implies d@ == d0
                && next == pos + encode_decimal_spec(d0).len() by {
                assert(encode_decimal_spec(d0)[0] == DEC_POS);
                if let KeyDecimalSpec::NonZero { neg: false, exp: e0, digits: ds } = d0 {
                    lemma_subrange_split(
                        bytes@,
                        pos as int,
                        seq![DEC_POS],
                        encode_varint_spec(e0) + encode_pos_digits_spec(ds),
                    );
                }
            }
        }
        return Ok((d, next));
    }
    if sign == DEC_NEG {
        return decode_decimal_neg(bytes, pos);
    }
    proof {
        assert forall|d: KeyDecimalSpec|
            #![trigger encode_decimal_spec(d)]
            !(decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                == encode_decimal_spec(d)) by {
            if decimal_is_canonical(d) && pos + encode_decimal_spec(d).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_decimal_spec(d).len())
                == encode_decimal_spec(d)
            {
                assert(encode_decimal_spec(d)[0] == sign);
            }
        }
    }
    Err(DecodeError::InvalidDecimal)
}

/// Specification of a single tagged key component encoding.
pub open spec fn encode_component_spec(k: KeyValueSpec) -> Seq<u8> {
    match k {
        KeyValueSpec::Int(n) => seq![TAG_INT] + encode_varint_spec(n),
        KeyValueSpec::Str(s) => seq![TAG_STR] + encode_escaped_spec(s),
        KeyValueSpec::Bool(b) => seq![TAG_BOOL, if b { 1u8 } else { 0u8 }],
        KeyValueSpec::Bytes(b) => seq![TAG_BYTES] + encode_escaped_spec(b),
        KeyValueSpec::Float(bits) => seq![TAG_FLOAT] + encode_float_spec(bits),
        KeyValueSpec::Decimal(d) => seq![TAG_DECIMAL] + encode_decimal_spec(d),
        KeyValueSpec::Null => seq![TAG_NULL],
    }
}

/// Specification of a typed tuple key encoding as the concatenation of its components.
pub open spec fn encode_tuple_spec(t: Seq<KeyValueSpec>) -> Seq<u8>
    decreases t.len(),
{
    if t.len() == 0 {
        Seq::empty()
    } else {
        encode_component_spec(t[0]) + encode_tuple_spec(t.subrange(1, t.len() as int))
    }
}

/// Every component encoding starts with its tag byte and is non-empty.
pub proof fn lemma_encode_component_nonempty(k: KeyValueSpec)
    ensures
        encode_component_spec(k).len() >= 1,
        encode_component_spec(k)[0] == key_tag(k),
{
}

/// Value-equivalent key components produce identical byte encodings.
pub proof fn lemma_component_equiv_same_encoding(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_equiv(a, b),
    ensures
        encode_component_spec(a) == encode_component_spec(b),
{
    match (a, b) {
        (KeyValueSpec::Float(x), KeyValueSpec::Float(y)) => {
            lemma_float_sort_key_matches_extended_real(x, y);
            assert(encode_component_spec(a) =~= encode_component_spec(b));
        }
        _ => {
            assert(a == b);
        }
    }
}

/// Component order is strictly trichotomous on valid key components.
pub proof fn lemma_key_value_trichotomy(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_valid(a),
        key_value_valid(b),
    ensures
        key_value_lt(a, b) || key_value_equiv(a, b) || key_value_lt(b, a),
        !(key_value_lt(a, b) && key_value_lt(b, a)),
        !(key_value_lt(a, b) && key_value_equiv(a, b)),
{
    if key_tag(a) == key_tag(b) {
        match (a, b) {
            (KeyValueSpec::Str(x), KeyValueSpec::Str(y)) => {
                lemma_bytes_lt_trichotomy(x, y);
                if bytes_lt(x, y) {
                    lemma_bytes_lt_asymmetric(x, y);
                }
            }
            (KeyValueSpec::Bytes(x), KeyValueSpec::Bytes(y)) => {
                lemma_bytes_lt_trichotomy(x, y);
                if bytes_lt(x, y) {
                    lemma_bytes_lt_asymmetric(x, y);
                }
            }
            (KeyValueSpec::Float(x), KeyValueSpec::Float(y)) => {
                lemma_float_sort_key_matches_extended_real(x, y);
                lemma_float_sort_key_matches_extended_real(y, x);
            }
            (KeyValueSpec::Decimal(x), KeyValueSpec::Decimal(y)) => {
                if x != y {
                    lemma_canonical_decimal_unique_rational(x, y);
                }
            }
            _ => {}
        }
    }
}

/// Payload bytes following the leading tag byte in `encode_component_spec(k)`.
pub open spec fn component_payload_spec(k: KeyValueSpec) -> Seq<u8> {
    match k {
        KeyValueSpec::Int(n) => encode_varint_spec(n),
        KeyValueSpec::Str(s) => encode_escaped_spec(s),
        KeyValueSpec::Bool(b) => seq![if b { 1u8 } else { 0u8 }],
        KeyValueSpec::Bytes(b) => encode_escaped_spec(b),
        KeyValueSpec::Float(bits) => encode_float_spec(bits),
        KeyValueSpec::Decimal(d) => encode_decimal_spec(d),
        KeyValueSpec::Null => Seq::empty(),
    }
}

/// Component encoding is strictly monotone and prefix-free across all seven keyable value kinds.
pub proof fn lemma_component_strictly_diverge_lt(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_valid(a),
        key_value_valid(b),
        key_value_lt(a, b),
    ensures
        bytes_strictly_diverge_lt(encode_component_spec(a), encode_component_spec(b)),
{
    let ta = seq![key_tag(a)];
    let tb = seq![key_tag(b)];
    let pa = component_payload_spec(a);
    let pb = component_payload_spec(b);
    assert(encode_component_spec(a) =~= ta + pa);
    assert(encode_component_spec(b) =~= tb + pb);
    if key_tag(a) != key_tag(b) {
        assert(ta.subrange(0, 0) =~= tb.subrange(0, 0));
        assert(bytes_strictly_diverge_lt(ta, tb));
    } else {
        match (a, b) {
            (KeyValueSpec::Int(x), KeyValueSpec::Int(y)) => lemma_varint_strictly_diverge_lt(x, y),
            (KeyValueSpec::Str(x), KeyValueSpec::Str(y)) => lemma_escaped_strictly_diverge_lt(x, y),
            (KeyValueSpec::Bool(_), KeyValueSpec::Bool(_)) => {
                assert(pa.subrange(0, 0) =~= pb.subrange(0, 0) && pa[0] < pb[0]);
            }
            (KeyValueSpec::Bytes(x), KeyValueSpec::Bytes(y)) => {
                lemma_escaped_strictly_diverge_lt(x, y)
            }
            (KeyValueSpec::Float(x), KeyValueSpec::Float(y)) => {
                lemma_float_strictly_diverge_lt(x, y)
            }
            (KeyValueSpec::Decimal(x), KeyValueSpec::Decimal(y)) => {
                lemma_decimal_strictly_diverge_lt(x, y)
            }
            _ => {}
        }
    }
    lemma_pair_strictly_diverge_lt(ta, pa, tb, pb);
}

/// Single-component encoding is strictly order-preserving and injective up to component value equivalence.
pub proof fn lemma_encode_component_strictly_monotone(a: KeyValueSpec, b: KeyValueSpec)
    requires
        key_value_valid(a),
        key_value_valid(b),
    ensures
        key_value_lt(a, b) <==> bytes_lt(encode_component_spec(a), encode_component_spec(b)),
        (encode_component_spec(a) == encode_component_spec(b)) <==> key_value_equiv(a, b),
{
    lemma_key_value_trichotomy(a, b);
    if key_value_lt(a, b) {
        lemma_component_strictly_diverge_lt(a, b);
        lemma_strictly_diverge_implies_bytes_lt(encode_component_spec(a), encode_component_spec(b));
        lemma_bytes_lt_irreflexive(encode_component_spec(a));
    } else if key_value_equiv(a, b) {
        lemma_component_equiv_same_encoding(a, b);
        lemma_bytes_lt_irreflexive(encode_component_spec(a));
    } else {
        lemma_component_strictly_diverge_lt(b, a);
        lemma_strictly_diverge_implies_bytes_lt(encode_component_spec(b), encode_component_spec(a));
        lemma_bytes_lt_asymmetric(encode_component_spec(b), encode_component_spec(a));
        lemma_bytes_lt_irreflexive(encode_component_spec(b));
    }
}

/// Predicate stating that `encode` is a non-empty, self-delimiting, order-preserving component codec on `valid` values.
#[verifier::opaque]
pub open spec fn self_delimiting_ord_codec<T>(
    valid: spec_fn(T) -> bool,
    equiv: spec_fn(T, T) -> bool,
    lt: spec_fn(T, T) -> bool,
    encode: spec_fn(T) -> Seq<u8>,
) -> bool {
    (forall|x: T| #[trigger] valid(x) ==> encode(x).len() >= 1)
        && (forall|x: T, y: T|
            #![trigger valid(x), valid(y)]
            valid(x) && valid(y) ==> (
                (lt(x, y) || equiv(x, y) || lt(y, x))
                && !(lt(x, y) && lt(y, x))
                && !(lt(x, y) && equiv(x, y))
            ))
        && (forall|x: T, y: T|
            valid(x) && valid(y) && #[trigger] equiv(x, y) ==> encode(x) == encode(y))
        && (forall|x: T, y: T|
            valid(x) && valid(y) && #[trigger] lt(x, y)
                ==> bytes_strictly_diverge_lt(encode(x), encode(y)))
}

/// Whether every element of `s` satisfies component validity predicate `valid`.
pub open spec fn seq_all_valid<T>(s: Seq<T>, valid: spec_fn(T) -> bool) -> bool {
    forall|i: int| 0 <= i < s.len() ==> #[trigger] valid(s[i])
}

/// Componentwise equivalence of two sequences under `equiv`.
pub open spec fn seq_component_equiv<T>(
    a: Seq<T>,
    b: Seq<T>,
    equiv: spec_fn(T, T) -> bool,
) -> bool {
    a.len() == b.len() && forall|i: int| 0 <= i < a.len() ==> #[trigger] equiv(a[i], b[i])
}

/// Whether `p` is a componentwise-equivalent prefix of `t` under `equiv`.
pub open spec fn seq_component_prefix<T>(
    p: Seq<T>,
    t: Seq<T>,
    equiv: spec_fn(T, T) -> bool,
) -> bool {
    p.len() <= t.len() && forall|i: int| 0 <= i < p.len() ==> #[trigger] equiv(p[i], t[i])
}

/// Lexicographical strict order on sequences induced by component equivalence `equiv` and strict order `lt`.
pub open spec fn seq_lex_lt<T>(
    a: Seq<T>,
    b: Seq<T>,
    equiv: spec_fn(T, T) -> bool,
    lt: spec_fn(T, T) -> bool,
) -> bool
    decreases a.len(),
{
    if a.len() == 0 {
        b.len() > 0
    } else if b.len() == 0 {
        false
    } else if !equiv(a[0], b[0]) {
        lt(a[0], b[0])
    } else {
        seq_lex_lt(a.subrange(1, a.len() as int), b.subrange(1, b.len() as int), equiv, lt)
    }
}

/// Concatenation of component codes across sequence `s`.
pub open spec fn encode_seq_with<T>(s: Seq<T>, encode: spec_fn(T) -> Seq<u8>) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        encode(s[0]) + encode_seq_with(s.subrange(1, s.len() as int), encode)
    }
}

/// Prepending an identical byte prefix preserves and reflects `bytes_prefix`.
proof fn lemma_bytes_prefix_prepend_iff(c: Seq<u8>, a: Seq<u8>, b: Seq<u8>)
    ensures
        bytes_prefix(c + a, c + b) <==> bytes_prefix(a, b),
{
    let ca = c + a;
    let cb = c + b;
    if bytes_prefix(ca, cb) {
        assert(cb.subrange(0, ca.len() as int) == ca);
        lemma_subrange_split(cb, 0, c, a);
        assert forall|i: int| 0 <= i < a.len() implies b.subrange(0, a.len() as int)[i] == a[i] by {
            assert(cb.subrange(c.len() as int, (c.len() + a.len()) as int)[i] == a[i]);
            assert(cb[c.len() + i] == b[i]);
        }
        assert(b.subrange(0, a.len() as int) =~= a);
    }
    if bytes_prefix(a, b) {
        assert forall|i: int| 0 <= i < ca.len() implies cb.subrange(0, ca.len() as int)[i] == ca[i] by {
            if i >= c.len() {
                assert(cb[i] == b.subrange(0, a.len() as int)[i - c.len()]);
            }
        }
        assert(cb.subrange(0, ca.len() as int) =~= ca);
    }
}

/// General tuple-codec theorem: concatenating any self-delimiting, order-preserving component codec yields a trichotomous, strictly monotone, injective, prefix-preserving tuple codec.
pub proof fn lemma_self_delimiting_tuple_codec<T>(
    valid: spec_fn(T) -> bool,
    equiv: spec_fn(T, T) -> bool,
    lt: spec_fn(T, T) -> bool,
    encode: spec_fn(T) -> Seq<u8>,
    a: Seq<T>,
    b: Seq<T>,
)
    requires
        self_delimiting_ord_codec(valid, equiv, lt, encode),
        seq_all_valid(a, valid),
        seq_all_valid(b, valid),
    ensures
        seq_lex_lt(a, b, equiv, lt) || seq_component_equiv(a, b, equiv)
            || seq_lex_lt(b, a, equiv, lt),
        seq_component_equiv(a, b, equiv) <==> (encode_seq_with(a, encode)
            == encode_seq_with(b, encode)),
        seq_lex_lt(a, b, equiv, lt) <==> bytes_lt(
            encode_seq_with(a, encode),
            encode_seq_with(b, encode),
        ),
        seq_lex_lt(b, a, equiv, lt) <==> bytes_lt(
            encode_seq_with(b, encode),
            encode_seq_with(a, encode),
        ),
        (a.len() == b.len() && seq_lex_lt(a, b, equiv, lt)) ==> bytes_strictly_diverge_lt(
            encode_seq_with(a, encode),
            encode_seq_with(b, encode),
        ),
        bytes_prefix(encode_seq_with(a, encode), encode_seq_with(b, encode))
            <==> seq_component_prefix(a, b, equiv),
    decreases a.len(),
{
    reveal(self_delimiting_ord_codec);
    let ea = encode_seq_with(a, encode);
    let eb = encode_seq_with(b, encode);
    if a.len() == 0 {
        assert(ea =~= Seq::<u8>::empty());
        assert(eb.subrange(0, 0) =~= Seq::<u8>::empty());
        if b.len() > 0 {
            assert(valid(b[0]));
            assert(encode(b[0]).len() >= 1);
            assert(eb.len() >= 1);
        } else {
            assert(eb =~= Seq::<u8>::empty());
        }
    } else if b.len() == 0 {
        assert(valid(a[0]));
        assert(encode(a[0]).len() >= 1);
        assert(ea.len() >= 1);
        assert(eb =~= Seq::<u8>::empty());
    } else {
        let a0 = a[0];
        let b0 = b[0];
        assert(valid(a0) && valid(b0));
        let at = a.subrange(1, a.len() as int);
        let bt = b.subrange(1, b.len() as int);
        assert forall|i: int| 0 <= i < at.len() implies #[trigger] valid(at[i]) by {
            assert(at[i] == a[i + 1]);
        }
        assert forall|i: int| 0 <= i < bt.len() implies #[trigger] valid(bt[i]) by {
            assert(bt[i] == b[i + 1]);
        }
        if equiv(a0, b0) {
            let c = encode(a0);
            assert(encode(b0) == c);
            if lt(b0, a0) {
                lemma_strictly_diverge_implies_bytes_lt(encode(b0), encode(a0));
                lemma_bytes_lt_irreflexive(c);
            }
            assert(equiv(b0, a0));
            lemma_self_delimiting_tuple_codec(valid, equiv, lt, encode, at, bt);
            let eat = encode_seq_with(at, encode);
            let ebt = encode_seq_with(bt, encode);
            assert(ea == c + eat);
            assert(eb == c + ebt);
            lemma_bytes_equal_len_concat_iff(c, eat, c, ebt);
            lemma_bytes_equal_len_concat_iff(c, ebt, c, eat);
            lemma_bytes_lt_irreflexive(c);
            lemma_bytes_prefix_prepend_iff(c, eat, ebt);
            if a.len() == b.len() && seq_lex_lt(a, b, equiv, lt) {
                lemma_strictly_diverge_prepend(c, eat, ebt);
            }
            if seq_component_equiv(at, bt, equiv) {
                assert forall|i: int| 0 <= i < a.len() implies #[trigger] equiv(a[i], b[i]) by {
                    if i > 0 {
                        assert(a[i] == at[i - 1] && b[i] == bt[i - 1]);
                        assert(equiv(at[i - 1], bt[i - 1]));
                    }
                }
            }
            if seq_component_equiv(a, b, equiv) {
                assert forall|i: int| 0 <= i < at.len() implies #[trigger] equiv(at[i], bt[i]) by {
                    assert(at[i] == a[i + 1] && bt[i] == b[i + 1]);
                    assert(equiv(a[i + 1], b[i + 1]));
                }
            }
            if seq_component_prefix(at, bt, equiv) {
                assert forall|i: int| 0 <= i < a.len() implies #[trigger] equiv(a[i], b[i]) by {
                    if i > 0 {
                        assert(a[i] == at[i - 1] && b[i] == bt[i - 1]);
                        assert(equiv(at[i - 1], bt[i - 1]));
                    }
                }
            }
            if seq_component_prefix(a, b, equiv) {
                assert forall|i: int| 0 <= i < at.len() implies #[trigger] equiv(at[i], bt[i]) by {
                    assert(at[i] == a[i + 1] && bt[i] == b[i + 1]);
                    assert(equiv(a[i + 1], b[i + 1]));
                }
            }
        } else {
            if equiv(b0, a0) {
                let c = encode(b0);
                assert(encode(a0) == c);
                if lt(a0, b0) {
                    lemma_strictly_diverge_implies_bytes_lt(encode(a0), encode(b0));
                    lemma_bytes_lt_irreflexive(c);
                }
            }
            assert(!equiv(b0, a0));
            let eat = encode_seq_with(at, encode);
            let ebt = encode_seq_with(bt, encode);
            if lt(a0, b0) {
                lemma_strictly_diverge_concat(encode(a0), encode(b0), eat, ebt);
                lemma_bytes_lt_irreflexive(ea);
                lemma_bytes_lt_asymmetric(ea, eb);
                if bytes_prefix(ea, eb) {
                    assert(eb.subrange(0, eb.len() as int) =~= eb);
                    lemma_strictly_diverge_disjoint_at(eb, 0, ea, eb);
                }
            } else {
                assert(lt(b0, a0));
                lemma_strictly_diverge_concat(encode(b0), encode(a0), ebt, eat);
                lemma_bytes_lt_irreflexive(eb);
                lemma_bytes_lt_asymmetric(eb, ea);
                if bytes_prefix(ea, eb) {
                    assert(eb.subrange(0, eb.len() as int) =~= eb);
                    lemma_strictly_diverge_disjoint_at(eb, 0, ea, eb);
                }
            }
        }
    }
}

/// Bridge proving `KeyValueSpec`'s component codec satisfies `self_delimiting_ord_codec` and agrees with `encode_tuple_spec` and `tuple_lt`.
proof fn lemma_key_value_tuple_codec_bridge(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    ensures
        self_delimiting_ord_codec(
            |k: KeyValueSpec| key_value_valid(k),
            |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
            |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
            |k: KeyValueSpec| encode_component_spec(k),
        ),
        tuple_valid(a) == seq_all_valid(a, |k: KeyValueSpec| key_value_valid(k)),
        tuple_equiv(a, b) == seq_component_equiv(
            a,
            b,
            |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        ),
        tuple_prefix_equiv(a, b) == seq_component_prefix(
            a,
            b,
            |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        ),
        encode_tuple_spec(a) == encode_seq_with(a, |k: KeyValueSpec| encode_component_spec(k)),
        encode_tuple_spec(b) == encode_seq_with(b, |k: KeyValueSpec| encode_component_spec(k)),
        tuple_lt(a, b) == seq_lex_lt(
            a,
            b,
            |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
            |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        ),
    decreases a.len() + b.len(),
{
    reveal(self_delimiting_ord_codec);
    let valid = |k: KeyValueSpec| key_value_valid(k);
    let equiv = |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y);
    let lt = |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y);
    let encode = |k: KeyValueSpec| encode_component_spec(k);
    assert forall|x: KeyValueSpec| #[trigger] valid(x) implies encode(x).len() >= 1 by {
        lemma_encode_component_nonempty(x);
    }
    assert forall|x: KeyValueSpec, y: KeyValueSpec|
        #![trigger valid(x), valid(y)]
        valid(x) && valid(y) implies (
        (lt(x, y) || equiv(x, y) || lt(y, x))
        && !(lt(x, y) && lt(y, x))
        && !(lt(x, y) && equiv(x, y))
    ) by {
        lemma_key_value_trichotomy(x, y);
    }
    assert forall|x: KeyValueSpec, y: KeyValueSpec|
        valid(x) && valid(y) && #[trigger] equiv(x, y) implies encode(x) == encode(y) by {
        lemma_component_equiv_same_encoding(x, y);
    }
    assert forall|x: KeyValueSpec, y: KeyValueSpec|
        valid(x) && valid(y) && #[trigger] lt(x, y) implies bytes_strictly_diverge_lt(
        encode(x),
        encode(y),
    ) by {
        lemma_component_strictly_diverge_lt(x, y);
    }
    if a.len() > 0 && b.len() > 0 {
        lemma_key_value_tuple_codec_bridge(
            a.subrange(1, a.len() as int),
            b.subrange(1, b.len() as int),
        );
    } else if a.len() > 0 {
        lemma_key_value_tuple_codec_bridge(a.subrange(1, a.len() as int), b);
    } else if b.len() > 0 {
        lemma_key_value_tuple_codec_bridge(a, b.subrange(1, b.len() as int));
    }
    assert(tuple_valid(a) <==> seq_all_valid(a, valid)) by {
        if tuple_valid(a) {
            assert forall|i: int| 0 <= i < a.len() implies #[trigger] valid(a[i]) by {
                assert(key_value_valid(a[i]));
            }
        }
        if seq_all_valid(a, valid) {
            assert forall|i: int| 0 <= i < a.len() implies #[trigger] key_value_valid(a[i]) by {
                assert(valid(a[i]));
            }
        }
    }
    assert(tuple_equiv(a, b) <==> seq_component_equiv(a, b, equiv)) by {
        if tuple_equiv(a, b) {
            assert forall|i: int| 0 <= i < a.len() implies #[trigger] equiv(a[i], b[i]) by {
                assert(key_value_equiv(a[i], b[i]));
            }
        }
        if seq_component_equiv(a, b, equiv) {
            assert forall|i: int| 0 <= i < a.len() implies key_value_equiv(a[i], b[i]) by {
                assert(equiv(a[i], b[i]));
            }
        }
    }
    assert(tuple_prefix_equiv(a, b) <==> seq_component_prefix(a, b, equiv)) by {
        if tuple_prefix_equiv(a, b) {
            assert forall|i: int| 0 <= i < a.len() implies #[trigger] equiv(a[i], b[i]) by {
                assert(key_value_equiv(a[i], b[i]));
            }
        }
        if seq_component_prefix(a, b, equiv) {
            assert forall|i: int| 0 <= i < a.len() implies key_value_equiv(a[i], b[i]) by {
                assert(equiv(a[i], b[i]));
            }
        }
    }
}

/// Tuple encoding is a homomorphism from tuple concatenation to byte concatenation.
pub proof fn lemma_encode_tuple_concat(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    ensures
        encode_tuple_spec(a + b) == encode_tuple_spec(a) + encode_tuple_spec(b),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
        assert(encode_tuple_spec(a) + encode_tuple_spec(b) =~= encode_tuple_spec(b));
    } else {
        let a_tail = a.subrange(1, a.len() as int);
        assert((a + b)[0] == a[0]);
        assert((a + b).subrange(1, (a + b).len() as int) =~= a_tail + b);
        lemma_encode_tuple_concat(a_tail, b);
        assert(encode_tuple_spec(a + b) =~= encode_tuple_spec(a) + encode_tuple_spec(b));
    }
}

/// Appending one component to a tuple appends its component encoding.
pub proof fn lemma_encode_tuple_push(t: Seq<KeyValueSpec>, k: KeyValueSpec)
    ensures
        encode_tuple_spec(seq![k]) == encode_component_spec(k),
        encode_tuple_spec(t + seq![k]) == encode_tuple_spec(t) + encode_component_spec(k),
{
    reveal_with_fuel(encode_tuple_spec, 2);
    assert(seq![k].subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(encode_tuple_spec(seq![k]) =~= encode_component_spec(k));
    lemma_encode_tuple_concat(t, seq![k]);
}

/// Value-equivalent tuples produce identical byte encodings.
pub proof fn lemma_tuple_equiv_same_encoding(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_equiv(a, b),
    ensures
        encode_tuple_spec(a) == encode_tuple_spec(b),
    decreases a.len(),
{
    if a.len() > 0 {
        lemma_component_equiv_same_encoding(a[0], b[0]);
        lemma_tuple_equiv_same_encoding(
            a.subrange(1, a.len() as int),
            b.subrange(1, b.len() as int),
        );
    }
}

/// Forward monotonicity: `tuple_lt(a, b)` implies `bytes_lt(encode_tuple_spec(a), encode_tuple_spec(b))`.
pub proof fn lemma_encode_tuple_monotone_fwd(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
        tuple_lt(a, b),
    ensures
        bytes_lt(encode_tuple_spec(a), encode_tuple_spec(b)),
{
    lemma_key_value_tuple_codec_bridge(a, b);
    lemma_self_delimiting_tuple_codec(
        |k: KeyValueSpec| key_value_valid(k),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        |k: KeyValueSpec| encode_component_spec(k),
        a,
        b,
    );
}

/// Tuple order is trichotomous on valid tuples of mixed kinds.
pub proof fn lemma_tuple_trichotomy(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        tuple_lt(a, b) || tuple_equiv(a, b) || tuple_lt(b, a),
{
    lemma_key_value_tuple_codec_bridge(a, b);
    lemma_key_value_tuple_codec_bridge(b, a);
    lemma_self_delimiting_tuple_codec(
        |k: KeyValueSpec| key_value_valid(k),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        |k: KeyValueSpec| encode_component_spec(k),
        a,
        b,
    );
}

/// Tuple encoding is strictly monotone in both directions for all valid tuples of mixed kinds.
pub proof fn lemma_encode_tuple_strictly_monotone(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        tuple_lt(a, b) <==> bytes_lt(encode_tuple_spec(a), encode_tuple_spec(b)),
{
    lemma_key_value_tuple_codec_bridge(a, b);
    lemma_self_delimiting_tuple_codec(
        |k: KeyValueSpec| key_value_valid(k),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        |k: KeyValueSpec| encode_component_spec(k),
        a,
        b,
    );
}

/// Tuple encoding is injective up to component value equivalence, and literally injective on canonical tuples.
pub proof fn lemma_encode_tuple_injective(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    requires
        tuple_valid(a),
        tuple_valid(b),
    ensures
        encode_tuple_spec(a) == encode_tuple_spec(b) <==> tuple_equiv(a, b),
        (tuple_canonical(a) && tuple_canonical(b)) ==> (encode_tuple_spec(a) == encode_tuple_spec(b)
            <==> a == b),
{
    lemma_key_value_tuple_codec_bridge(a, b);
    lemma_self_delimiting_tuple_codec(
        |k: KeyValueSpec| key_value_valid(k),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        |k: KeyValueSpec| encode_component_spec(k),
        a,
        b,
    );
    if tuple_canonical(a) && tuple_canonical(b) && tuple_equiv(a, b) {
        assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
            assert(key_value_canonical(a[i]));
            assert(key_value_canonical(b[i]));
        }
        assert(a =~= b);
    }
}

/// Encoded byte prefixes correspond identically to tuple prefixes (range-scan soundness).
pub proof fn lemma_encode_tuple_prefix_iff(p: Seq<KeyValueSpec>, t: Seq<KeyValueSpec>)
    requires
        tuple_valid(p),
        tuple_valid(t),
    ensures
        bytes_prefix(encode_tuple_spec(p), encode_tuple_spec(t)) <==> tuple_prefix_equiv(p, t),
{
    lemma_key_value_tuple_codec_bridge(p, t);
    lemma_self_delimiting_tuple_codec(
        |k: KeyValueSpec| key_value_valid(k),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_equiv(x, y),
        |x: KeyValueSpec, y: KeyValueSpec| key_value_lt(x, y),
        |k: KeyValueSpec| encode_component_spec(k),
        p,
        t,
    );
}

/// Tuple validity and canonicality distribute over concatenation.
pub proof fn lemma_tuple_valid_concat(a: Seq<KeyValueSpec>, b: Seq<KeyValueSpec>)
    ensures
        tuple_valid(a + b) <==> (tuple_valid(a) && tuple_valid(b)),
        tuple_canonical(a + b) <==> (tuple_canonical(a) && tuple_canonical(b)),
{
    if tuple_valid(a + b) {
        assert forall|i: int| 0 <= i < a.len() implies #[trigger] key_value_valid(a[i]) by {
            assert(key_value_valid((a + b)[i]));
        }
        assert forall|i: int| 0 <= i < b.len() implies #[trigger] key_value_valid(b[i]) by {
            assert(key_value_valid((a + b)[a.len() + i]));
        }
    }
    if tuple_canonical(a + b) {
        assert forall|i: int| 0 <= i < a.len() implies #[trigger] key_value_canonical(a[i]) by {
            assert(key_value_canonical((a + b)[i]));
        }
        assert forall|i: int| 0 <= i < b.len() implies #[trigger] key_value_canonical(b[i]) by {
            assert(key_value_canonical((a + b)[a.len() + i]));
        }
    }
}

/// Equal-length tuple prefixes compare and cancel lexicographically when concatenated with suffixes.
pub proof fn lemma_tuple_lt_concat(
    p1: Seq<KeyValueSpec>,
    a: Seq<KeyValueSpec>,
    p2: Seq<KeyValueSpec>,
    b: Seq<KeyValueSpec>,
)
    requires
        p1.len() == p2.len(),
    ensures
        tuple_lt(p1 + a, p2 + b) <==> (tuple_lt(p1, p2) || (tuple_equiv(p1, p2) && tuple_lt(a, b))),
        tuple_equiv(p1 + a, p2 + b) <==> (tuple_equiv(p1, p2) && tuple_equiv(a, b)),
    decreases p1.len(),
{
    if p1.len() == 0 {
        assert(p1 =~= p2);
        assert(p1 + a =~= a);
        assert(p2 + b =~= b);
    } else {
        let p1t = p1.subrange(1, p1.len() as int);
        let p2t = p2.subrange(1, p2.len() as int);
        assert((p1 + a).subrange(1, (p1 + a).len() as int) =~= p1t + a);
        assert((p2 + b).subrange(1, (p2 + b).len() as int) =~= p2t + b);
        lemma_tuple_lt_concat(p1t, a, p2t, b);
        if key_value_equiv(p1[0], p2[0]) && tuple_equiv(p1t, p2t) {
            assert forall|i: int| 0 <= i < p1.len() implies key_value_equiv(p1[i], p2[i]) by {
                if i > 0 {
                    assert(p1[i] == p1t[i - 1] && p2[i] == p2t[i - 1]);
                }
            }
        }
        if tuple_equiv(p1 + a, p2 + b) {
            assert forall|i: int| 0 <= i < p1.len() implies key_value_equiv(p1[i], p2[i]) by {
                assert((p1 + a)[i] == p1[i] && (p2 + b)[i] == p2[i]);
            }
            assert forall|i: int| 0 <= i < a.len() implies key_value_equiv(a[i], b[i]) by {
                assert((p1 + a)[p1.len() + i] == a[i] && (p2 + b)[p2.len() + i] == b[i]);
            }
        }
        if tuple_equiv(p1, p2) && tuple_equiv(a, b) {
            assert forall|i: int| 0 <= i < (p1 + a).len() implies key_value_equiv(
                (p1 + a)[i],
                (p2 + b)[i],
            ) by {
                if i >= p1.len() {
                    assert((p1 + a)[i] == a[i - p1.len()] && (p2 + b)[i] == b[i - p2.len()]);
                }
            }
        }
    }
}

/// Prepending an identical tuple prefix preserves and reflects `tuple_lt`, and any proper extension sorts after `p`.
pub proof fn lemma_tuple_lt_prepend(
    p: Seq<KeyValueSpec>,
    a: Seq<KeyValueSpec>,
    b: Seq<KeyValueSpec>,
)
    ensures
        tuple_lt(p + a, p + b) <==> tuple_lt(a, b),
        (a.len() > 0) ==> tuple_lt(p, p + a),
    decreases p.len(),
{
    if p.len() == 0 {
        assert(p + a =~= a);
        assert(p + b =~= b);
    } else {
        let pt = p.subrange(1, p.len() as int);
        assert((p + a).subrange(1, (p + a).len() as int) =~= pt + a);
        assert((p + b).subrange(1, (p + b).len() as int) =~= pt + b);
        assert(key_value_equiv(p[0], p[0]));
        lemma_tuple_lt_prepend(pt, a, b);
    }
}

/// Closed-form `tuple_lt` characterizations for 1-, 2-, 3- and 4-component tuples without subrange unfolding.
pub proof fn lemma_tuple_lt_1(a0: KeyValueSpec, b0: KeyValueSpec)
    ensures
        tuple_lt(seq![a0], seq![b0]) <==> (!key_value_equiv(a0, b0) && key_value_lt(a0, b0)),
{
    reveal_with_fuel(tuple_lt, 2);
    assert(seq![a0].subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
    assert(seq![b0].subrange(1, 1) =~= Seq::<KeyValueSpec>::empty());
}

/// Closed-form `tuple_lt` characterization for 2-component tuples.
pub proof fn lemma_tuple_lt_2(
    a0: KeyValueSpec,
    a1: KeyValueSpec,
    b0: KeyValueSpec,
    b1: KeyValueSpec,
)
    ensures
        tuple_lt(seq![a0, a1], seq![b0, b1]) <==> (
            (!key_value_equiv(a0, b0) && key_value_lt(a0, b0))
            || (key_value_equiv(a0, b0) && !key_value_equiv(a1, b1) && key_value_lt(a1, b1))
        ),
{
    assert(seq![a0, a1] =~= seq![a0] + seq![a1]);
    assert(seq![b0, b1] =~= seq![b0] + seq![b1]);
    lemma_tuple_lt_1(a0, b0);
    lemma_tuple_lt_1(a1, b1);
    lemma_tuple_lt_concat(seq![a0], seq![a1], seq![b0], seq![b1]);
}

/// Closed-form `tuple_lt` characterization for 3-component tuples.
pub proof fn lemma_tuple_lt_3(
    a0: KeyValueSpec,
    a1: KeyValueSpec,
    a2: KeyValueSpec,
    b0: KeyValueSpec,
    b1: KeyValueSpec,
    b2: KeyValueSpec,
)
    ensures
        tuple_lt(seq![a0, a1, a2], seq![b0, b1, b2]) <==> (
            (!key_value_equiv(a0, b0) && key_value_lt(a0, b0))
            || (key_value_equiv(a0, b0) && tuple_lt(seq![a1, a2], seq![b1, b2]))
        ),
{
    assert(seq![a0, a1, a2] =~= seq![a0] + seq![a1, a2]);
    assert(seq![b0, b1, b2] =~= seq![b0] + seq![b1, b2]);
    lemma_tuple_lt_1(a0, b0);
    lemma_tuple_lt_2(a1, a2, b1, b2);
    lemma_tuple_lt_concat(seq![a0], seq![a1, a2], seq![b0], seq![b1, b2]);
}

/// Closed-form `tuple_lt` characterization for 4-component tuples.
pub proof fn lemma_tuple_lt_4(
    a0: KeyValueSpec,
    a1: KeyValueSpec,
    a2: KeyValueSpec,
    a3: KeyValueSpec,
    b0: KeyValueSpec,
    b1: KeyValueSpec,
    b2: KeyValueSpec,
    b3: KeyValueSpec,
)
    ensures
        tuple_lt(seq![a0, a1, a2, a3], seq![b0, b1, b2, b3]) <==> (
            (!key_value_equiv(a0, b0) && key_value_lt(a0, b0))
            || (key_value_equiv(a0, b0) && tuple_lt(seq![a1, a2, a3], seq![b1, b2, b3]))
        ),
{
    assert(seq![a0, a1, a2, a3] =~= seq![a0] + seq![a1, a2, a3]);
    assert(seq![b0, b1, b2, b3] =~= seq![b0] + seq![b1, b2, b3]);
    lemma_tuple_lt_1(a0, b0);
    lemma_tuple_lt_3(a1, a2, a3, b1, b2, b3);
    lemma_tuple_lt_concat(seq![a0], seq![a1, a2, a3], seq![b0], seq![b1, b2, b3]);
}

/// Every tenant key sorts strictly before every cluster key starting with `0xFF`.
pub proof fn lemma_tenant_key_before_cluster_key(
    t: i64,
    rest: Seq<KeyValueSpec>,
    cluster_rest: Seq<u8>,
)
    requires
        tuple_valid(rest),
    ensures
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t)] + rest),
            seq![0xFFu8] + cluster_rest,
        ),
{
    let k = seq![KeyValueSpec::Int(t)] + rest;
    assert(encode_tuple_spec(k)[0] == TAG_INT);
    assert((seq![0xFFu8] + cluster_rest)[0] == 0xFFu8);
}

/// Every key of tenant `t1` sorts strictly before every key of tenant `t2` when `t1 < t2`, and both sort strictly before every cluster key starting with `0xFF`.
pub proof fn lemma_tenant_and_cluster_key_isolation(
    t1: i64,
    t2: i64,
    rest1: Seq<KeyValueSpec>,
    rest2: Seq<KeyValueSpec>,
    cluster_rest: Seq<u8>,
)
    requires
        t1 < t2,
        tuple_valid(rest1),
        tuple_valid(rest2),
    ensures
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t1)] + rest1),
            encode_tuple_spec(seq![KeyValueSpec::Int(t2)] + rest2),
        ),
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t1)] + rest1),
            seq![0xFFu8] + cluster_rest,
        ),
        bytes_lt(
            encode_tuple_spec(seq![KeyValueSpec::Int(t2)] + rest2),
            seq![0xFFu8] + cluster_rest,
        ),
{
    let k1 = seq![KeyValueSpec::Int(t1)] + rest1;
    let k2 = seq![KeyValueSpec::Int(t2)] + rest2;
    assert(tuple_lt(k1, k2));
    lemma_encode_tuple_monotone_fwd(k1, k2);
    lemma_tenant_key_before_cluster_key(t1, rest1, cluster_rest);
    lemma_tenant_key_before_cluster_key(t2, rest2, cluster_rest);
}

/// Executable single-component encoder appending to `out`.
pub fn encode_component(v: &KeyValue, out: &mut Vec<u8>)
    requires
        key_value_valid(v@),
    ensures
        final(out)@ == old(out)@ + encode_component_spec(v@),
{
    let ghost orig = out@;
    match v {
        KeyValue::Int(n) => {
            out.push(TAG_INT);
            encode_varint(*n, out);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Str(s) => {
            out.push(TAG_STR);
            encode_escaped(s.as_slice(), out);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Bool(b) => {
            out.push(TAG_BOOL);
            out.push(if *b { 1u8 } else { 0u8 });
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Bytes(b) => {
            out.push(TAG_BYTES);
            encode_escaped(b.as_slice(), out);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Float(bits) => {
            out.push(TAG_FLOAT);
            encode_float(*bits, out);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Decimal(d) => {
            out.push(TAG_DECIMAL);
            encode_decimal(d, out);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
        KeyValue::Null => {
            out.push(TAG_NULL);
            assert(out@ =~= orig + encode_component_spec(v@));
        }
    }
}

/// Proof helper proving a decoded component uniquely matches any valid component encoded at `pos`.
proof fn lemma_component_match_unique(
    bytes: Seq<u8>,
    pos: int,
    val: KeyValueSpec,
    next: int,
)
    requires
        0 <= pos < next <= bytes.len(),
        key_value_canonical(val),
        bytes.subrange(pos, next) == encode_component_spec(val),
    ensures
        forall|k: KeyValueSpec|
            #![trigger encode_component_spec(k)]
            (key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes.len()
                && bytes.subrange(pos, pos + encode_component_spec(k).len() as int)
                == encode_component_spec(k)) ==> (val == canonicalize_key_value(k)
                && next == pos + encode_component_spec(k).len()),
{
    assert forall|k: KeyValueSpec|
        #![trigger encode_component_spec(k)]
        (key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes.len()
            && bytes.subrange(pos, pos + encode_component_spec(k).len() as int)
            == encode_component_spec(k)) implies (val == canonicalize_key_value(k)
        && next == pos + encode_component_spec(k).len()) by {
        assert(key_value_valid(val));
        lemma_key_value_trichotomy(val, k);
        if key_value_lt(val, k) {
            lemma_component_strictly_diverge_lt(val, k);
            lemma_strictly_diverge_disjoint_at(
                bytes,
                pos,
                encode_component_spec(val),
                encode_component_spec(k),
            );
        } else if key_value_lt(k, val) {
            lemma_component_strictly_diverge_lt(k, val);
            lemma_strictly_diverge_disjoint_at(
                bytes,
                pos,
                encode_component_spec(k),
                encode_component_spec(val),
            );
        } else {
            lemma_component_equiv_same_encoding(val, k);
        }
    }
}

/// Extracts the tag equality and payload slice at `pos + 1` whenever `encode_component_spec(k)` matches `bytes` at `pos`.
proof fn lemma_component_payload_at(bytes: Seq<u8>, pos: int, k: KeyValueSpec)
    requires
        0 <= pos < bytes.len(),
        pos + encode_component_spec(k).len() <= bytes.len(),
        bytes.subrange(pos, pos + encode_component_spec(k).len() as int) == encode_component_spec(k),
    ensures
        key_tag(k) == bytes[pos],
        pos + 1 + component_payload_spec(k).len() <= bytes.len(),
        bytes.subrange(pos + 1, pos + 1 + component_payload_spec(k).len() as int)
            == component_payload_spec(k),
{
    let payload = component_payload_spec(k);
    assert(encode_component_spec(k) =~= seq![key_tag(k)] + payload);
    lemma_subrange_split(bytes, pos, seq![key_tag(k)], payload);
    assert(bytes.subrange(pos, pos + 1)[0] == seq![key_tag(k)][0]);
}

/// Executable single-component decoder helper for Float, Decimal, Null and invalid tags.
fn decode_component_rest(bytes: &[u8], pos: usize, tag: u8) -> (res: Result<
    (KeyValue, usize),
    DecodeError,
>)
    requires
        pos < bytes.len(),
        bytes@[pos as int] == tag,
        tag != TAG_INT && tag != TAG_STR && tag != TAG_BOOL && tag != TAG_BYTES,
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len() && key_value_canonical(val@)
                    && bytes@.subrange(pos as int, next as int) == encode_component_spec(val@)
            }
            Err(_) => true,
        },
        forall|k: KeyValueSpec|
            #![trigger encode_component_spec(k)]
            (key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                == encode_component_spec(k)) ==> match res {
                Ok((val, next)) => {
                    val@ == canonicalize_key_value(k)
                        && next == pos + encode_component_spec(k).len()
                }
                Err(_) => false,
            },
{
    if tag == TAG_FLOAT {
        match decode_float(bytes, pos + 1) {
            Ok((bits, next)) => {
                let v = KeyValue::Float(bits);
                proof {
                    assert(bytes@.subrange(pos as int, next as int) =~= encode_component_spec(v@));
                    lemma_component_match_unique(bytes@, pos as int, v@, next as int);
                }
                Ok((v, next))
            }
            Err(e) => {
                proof {
                    assert forall|k: KeyValueSpec|
                        #![trigger encode_component_spec(k)]
                        !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)) by {
                        if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)
                        {
                            lemma_component_payload_at(bytes@, pos as int, k);
                        }
                    }
                }
                Err(e)
            }
        }
    } else if tag == TAG_DECIMAL {
        match decode_decimal(bytes, pos + 1) {
            Ok((d, next)) => {
                let v = KeyValue::Decimal(d);
                proof {
                    assert(bytes@.subrange(pos as int, next as int) =~= encode_component_spec(v@));
                    lemma_component_match_unique(bytes@, pos as int, v@, next as int);
                }
                Ok((v, next))
            }
            Err(e) => {
                proof {
                    assert forall|k: KeyValueSpec|
                        #![trigger encode_component_spec(k)]
                        !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)) by {
                        if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)
                        {
                            lemma_component_payload_at(bytes@, pos as int, k);
                        }
                    }
                }
                Err(e)
            }
        }
    } else if tag == TAG_NULL {
        let v = KeyValue::Null;
        proof {
            assert(bytes@.subrange(pos as int, (pos + 1) as int) =~= encode_component_spec(v@));
            lemma_component_match_unique(bytes@, pos as int, v@, (pos + 1) as int);
        }
        Ok((v, pos + 1))
    } else {
        proof {
            assert forall|k: KeyValueSpec|
                #![trigger encode_component_spec(k)]
                !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                    == encode_component_spec(k)) by {
                if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                    && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                    == encode_component_spec(k)
                {
                    lemma_component_payload_at(bytes@, pos as int, k);
                }
            }
        }
        Err(DecodeError::InvalidTag)
    }
}

/// Executable single-component decoder helper for Bool and Bytes tags.
fn decode_component_bool_bytes(bytes: &[u8], pos: usize, tag: u8) -> (res: Result<
    (KeyValue, usize),
    DecodeError,
>)
    requires
        pos < bytes.len(),
        bytes@[pos as int] == tag,
        tag == TAG_BOOL || tag == TAG_BYTES,
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len() && key_value_canonical(val@)
                    && bytes@.subrange(pos as int, next as int) == encode_component_spec(val@)
            }
            Err(_) => true,
        },
        forall|k: KeyValueSpec|
            #![trigger encode_component_spec(k)]
            (key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                == encode_component_spec(k)) ==> match res {
                Ok((val, next)) => {
                    val@ == canonicalize_key_value(k)
                        && next == pos + encode_component_spec(k).len()
                }
                Err(_) => false,
            },
{
    if tag == TAG_BOOL {
        if pos + 1 >= bytes.len() {
            proof {
                assert forall|k: KeyValueSpec|
                    #![trigger encode_component_spec(k)]
                    !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                        == encode_component_spec(k)) by {
                    if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                        == encode_component_spec(k)
                    {
                        lemma_component_payload_at(bytes@, pos as int, k);
                    }
                }
            }
            return Err(DecodeError::Truncated);
        }
        let b = bytes[pos + 1];
        if b == 0u8 || b == 1u8 {
            let v = KeyValue::Bool(b == 1u8);
            proof {
                assert(bytes@.subrange(pos as int, (pos + 2) as int) =~= encode_component_spec(v@));
                lemma_component_match_unique(bytes@, pos as int, v@, (pos + 2) as int);
            }
            Ok((v, pos + 2))
        } else {
            proof {
                assert forall|k: KeyValueSpec|
                    #![trigger encode_component_spec(k)]
                    !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                        == encode_component_spec(k)) by {
                    if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                        && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                        == encode_component_spec(k)
                    {
                        assert(encode_component_spec(k)[0] == TAG_BOOL);
                        assert(encode_component_spec(k)[1] == b);
                    }
                }
            }
            Err(DecodeError::InvalidBool)
        }
    } else {
        match decode_escaped(bytes, pos + 1) {
            Ok((b, next)) => {
                let v = KeyValue::Bytes(b);
                proof {
                    assert(bytes@.subrange(pos as int, next as int) =~= encode_component_spec(v@));
                    lemma_component_match_unique(bytes@, pos as int, v@, next as int);
                }
                Ok((v, next))
            }
            Err(e) => {
                proof {
                    assert forall|k: KeyValueSpec|
                        #![trigger encode_component_spec(k)]
                        !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)) by {
                        if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)
                        {
                            lemma_component_payload_at(bytes@, pos as int, k);
                        }
                    }
                }
                Err(e)
            }
        }
    }
}

/// Executable single-component decoder starting at `pos`.
pub fn decode_component(bytes: &[u8], pos: usize) -> (res: Result<(KeyValue, usize), DecodeError>)
    requires
        pos <= bytes@.len(),
    ensures
        match res {
            Ok((val, next)) => {
                pos < next <= bytes@.len() && key_value_canonical(val@)
                    && bytes@.subrange(pos as int, next as int) == encode_component_spec(val@)
            }
            Err(_) => true,
        },
        forall|k: KeyValueSpec|
            #![trigger encode_component_spec(k)]
            (key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                == encode_component_spec(k)) ==> match res {
                Ok((val, next)) => {
                    val@ == canonicalize_key_value(k)
                        && next == pos + encode_component_spec(k).len()
                }
                Err(_) => false,
            },
{
    if pos >= bytes.len() {
        return Err(DecodeError::Truncated);
    }
    let tag = bytes[pos];
    if tag == TAG_INT {
        match decode_varint(bytes, pos + 1) {
            Ok((n, next)) => {
                let v = KeyValue::Int(n);
                proof {
                    assert(bytes@.subrange(pos as int, next as int) =~= encode_component_spec(v@));
                    lemma_component_match_unique(bytes@, pos as int, v@, next as int);
                }
                Ok((v, next))
            }
            Err(e) => {
                proof {
                    assert forall|k: KeyValueSpec|
                        #![trigger encode_component_spec(k)]
                        !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)) by {
                        if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)
                        {
                            lemma_component_payload_at(bytes@, pos as int, k);
                        }
                    }
                }
                Err(e)
            }
        }
    } else if tag == TAG_STR {
        match decode_escaped(bytes, pos + 1) {
            Ok((s, next)) => {
                let v = KeyValue::Str(s);
                proof {
                    assert(bytes@.subrange(pos as int, next as int) =~= encode_component_spec(v@));
                    lemma_component_match_unique(bytes@, pos as int, v@, next as int);
                }
                Ok((v, next))
            }
            Err(e) => {
                proof {
                    assert forall|k: KeyValueSpec|
                        #![trigger encode_component_spec(k)]
                        !(key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)) by {
                        if key_value_valid(k) && pos + encode_component_spec(k).len() <= bytes@.len()
                            && bytes@.subrange(pos as int, pos + encode_component_spec(k).len())
                            == encode_component_spec(k)
                        {
                            lemma_component_payload_at(bytes@, pos as int, k);
                        }
                    }
                }
                Err(e)
            }
        }
    } else if tag == TAG_BOOL || tag == TAG_BYTES {
        decode_component_bool_bytes(bytes, pos, tag)
    } else {
        decode_component_rest(bytes, pos, tag)
    }
}

/// Executable typed tuple encoder producing the concatenated component byte vector.
pub fn encode_tuple(tuple: &[KeyValue]) -> (out: Vec<u8>)
    requires
        tuple_valid(tuple_view(tuple@)),
    ensures
        out@ == encode_tuple_spec(tuple_view(tuple@)),
{
    let mut out: Vec<u8> = Vec::new();
    let mut i: usize = 0;
    while i < tuple.len()
        invariant
            0 <= i <= tuple@.len(),
            tuple_valid(tuple_view(tuple@)),
            out@ == encode_tuple_spec(tuple_view(tuple@).subrange(0, i as int)),
        decreases tuple@.len() - i,
    {
        let ghost prev = tuple_view(tuple@).subrange(0, i as int);
        let ghost elem = tuple@[i as int]@;
        assert(tuple_view(tuple@)[i as int] == elem);
        assert(key_value_valid(elem));
        encode_component(&tuple[i], &mut out);
        proof {
            assert(tuple_view(tuple@).subrange(0, (i + 1) as int) =~= prev + seq![elem]);
            lemma_encode_tuple_push(prev, elem);
        }
        i += 1;
    }
    proof {
        assert(tuple_view(tuple@).subrange(0, tuple@.len() as int) =~= tuple_view(tuple@));
    }
    out
}

/// Executable typed tuple decoder recovering the canonical tuple from its encoded bytes.
pub fn decode_tuple(bytes: &[u8]) -> (res: Result<Vec<KeyValue>, DecodeError>)
    ensures
        match res {
            Ok(tuple) => {
                tuple_canonical(tuple_view(tuple@))
                    && encode_tuple_spec(tuple_view(tuple@)) == bytes@
            }
            Err(_) => true,
        },
        forall|t: Seq<KeyValueSpec>|
            #![trigger encode_tuple_spec(t)]
            (tuple_valid(t) && encode_tuple_spec(t) == bytes@) ==> match res {
                Ok(decoded) => {
                    tuple_equiv(tuple_view(decoded@), t)
                        && (tuple_canonical(t) ==> tuple_view(decoded@) == t)
                }
                Err(_) => false,
            },
{
    let mut out: Vec<KeyValue> = Vec::new();
    let mut pos: usize = 0;
    while pos < bytes.len()
        invariant
            0 <= pos <= bytes@.len(),
            tuple_canonical(tuple_view(out@)),
            encode_tuple_spec(tuple_view(out@)) == bytes@.subrange(0, pos as int),
        decreases bytes@.len() - pos,
    {
        match decode_component(bytes, pos) {
            Ok((val, next)) => {
                let ghost prev_tv = tuple_view(out@);
                let ghost val_v = val@;
                out.push(val);
                proof {
                    assert(tuple_view(out@) =~= prev_tv + seq![val_v]);
                    lemma_encode_tuple_push(prev_tv, val_v);
                    assert(bytes@.subrange(0, next as int) =~= bytes@.subrange(0, pos as int)
                        + bytes@.subrange(pos as int, next as int));
                }
                pos = next;
            }
            Err(e) => {
                proof {
                    assert forall|t: Seq<KeyValueSpec>|
                        #![trigger encode_tuple_spec(t)]
                        !(tuple_valid(t) && encode_tuple_spec(t) == bytes@) by {
                        if tuple_valid(t) && encode_tuple_spec(t) == bytes@ {
                            let prefix_tv = tuple_view(out@);
                            assert(tuple_valid(prefix_tv)) by {
                                assert forall|j: int|
                                    0 <= j < prefix_tv.len() implies key_value_valid(
                                    prefix_tv[j],
                                ) by {
                                    assert(key_value_canonical(prefix_tv[j]));
                                }
                            }
                            assert(bytes_prefix(encode_tuple_spec(prefix_tv), encode_tuple_spec(t)));
                            lemma_encode_tuple_prefix_iff(prefix_tv, t);
                            let n = prefix_tv.len();
                            if n == t.len() {
                                lemma_tuple_equiv_same_encoding(prefix_tv, t);
                                assert(pos == bytes@.len());
                            } else {
                                let rem = t.subrange(n as int, t.len() as int);
                                let t_pref = t.subrange(0, n as int);
                                assert(t =~= t_pref + rem);
                                lemma_encode_tuple_concat(t_pref, rem);
                                lemma_tuple_equiv_same_encoding(prefix_tv, t_pref);
                                assert(bytes@.subrange(0, bytes@.len() as int) =~= bytes@);
                                lemma_subrange_split(
                                    bytes@,
                                    0,
                                    encode_tuple_spec(t_pref),
                                    encode_tuple_spec(rem),
                                );
                                let k0 = rem[0];
                                lemma_subrange_split(
                                    bytes@,
                                    pos as int,
                                    encode_component_spec(k0),
                                    encode_tuple_spec(rem.subrange(1, rem.len() as int)),
                                );
                            }
                        }
                    }
                }
                return Err(e);
            }
        }
    }
    proof {
        assert(bytes@.subrange(0, bytes@.len() as int) =~= bytes@);
        assert(tuple_valid(tuple_view(out@))) by {
            assert forall|j: int|
                0 <= j < tuple_view(out@).len() implies key_value_valid(tuple_view(out@)[j]) by {
                assert(key_value_canonical(tuple_view(out@)[j]));
            }
        }
        assert forall|t: Seq<KeyValueSpec>|
            #![trigger encode_tuple_spec(t)]
            (tuple_valid(t) && encode_tuple_spec(t) == bytes@) implies (tuple_equiv(
            tuple_view(out@),
            t,
        ) && (tuple_canonical(t) ==> tuple_view(out@) == t)) by {
            lemma_encode_tuple_injective(tuple_view(out@), t);
        }
    }
    Ok(out)
}

/// End-to-end executable round-trip theorem: `decode_tuple(&encode_tuple(tuple))` recovers the tuple.
pub fn verify_roundtrip_exec(tuple: &[KeyValue]) -> (decoded: Vec<KeyValue>)
    requires
        tuple_valid(tuple_view(tuple@)),
    ensures
        tuple_canonical(tuple_view(decoded@)),
        tuple_equiv(tuple_view(decoded@), tuple_view(tuple@)),
        tuple_canonical(tuple_view(tuple@)) ==> tuple_view(decoded@) == tuple_view(tuple@),
{
    let encoded = encode_tuple(tuple);
    match decode_tuple(encoded.as_slice()) {
        Ok(decoded) => decoded,
        Err(_) => {
            // Unreachable because decode_tuple's postcondition proves Ok on any encoded tuple.
            assert(false);
            Vec::new()
        }
    }
}

} // verus!
