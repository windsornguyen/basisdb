//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Core value model and compare semantics from specification 07.

use vstd::prelude::*;

verus! {

/// Raw IEEE 754 binary64 bit pattern for a core float value.
#[derive(PartialEq, Eq)]
pub struct FloatBits {
    pub bits: u64,
}

/// Exact arbitrary-precision finite decimal representing `coeff * 10^exp`.
pub struct Decimal {
    pub coeff: int,
    pub exp: int,
}

/// The nine core value variants defined in specification 07.
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(FloatBits),
    Str(Seq<u8>),
    Bytes(Seq<u8>),
    Decimal(Decimal),
    List(Seq<Value>),
    Map(Seq<(Seq<u8>, Value)>),
}

/// Variant tag name reported by typed compare refusals.
#[derive(PartialEq, Eq)]
pub enum ValueKind {
    Null,
    Bool,
    Int,
    Float,
    Str,
    Bytes,
    Decimal,
    List,
    Map,
}

/// One step of a path inside a core value.
pub enum PathSeg {
    Key(Seq<u8>),
    Index(nat),
}

/// Comparison operators supported by a transaction compare.
#[derive(PartialEq, Eq)]
pub enum CompareOp {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

/// Outcome of evaluating a value compare against a stored value or path.
#[derive(PartialEq, Eq)]
pub enum CompareOutcome {
    True,
    False,
    Refused { left: ValueKind, right: ValueKind },
}

/// Three-way ordering result for spec comparisons.
#[derive(PartialEq, Eq)]
pub enum CmpOrder {
    Less,
    Equal,
    Greater,
}

/// Exact rational number `num / den` with positive denominator `den > 0`.
pub struct Rational {
    pub num: int,
    pub den: int,
}

/// Extended real line with NaN ordered above positive infinity.
pub enum ExtendedReal {
    NegInf,
    Finite(Rational),
    PosInf,
    NaN,
}

/// Canonical quiet positive NaN bit pattern used for float normalization.
pub spec const CANONICAL_NAN_BITS: u64 = 0x7ff8_0000_0000_0000u64;

/// Positive zero bit pattern used for float normalization.
pub spec const POS_ZERO_BITS: u64 = 0x0000_0000_0000_0000u64;

/// Negative zero bit pattern.
pub spec const NEG_ZERO_BITS: u64 = 0x8000_0000_0000_0000u64;

/// Positive infinity bit pattern.
pub spec const POS_INF_BITS: u64 = 0x7ff0_0000_0000_0000u64;

/// Negative infinity bit pattern.
pub spec const NEG_INF_BITS: u64 = 0xfff0_0000_0000_0000u64;

/// Exact power of two `2^n`.
pub open spec fn pow2(n: nat) -> int
    decreases n,
{
    if n == 0 {
        1int
    } else {
        2int * pow2((n - 1) as nat)
    }
}

/// Exact power of ten `10^n`.
pub open spec fn pow10(n: nat) -> int
    decreases n,
{
    if n == 0 {
        1int
    } else {
        10int * pow10((n - 1) as nat)
    }
}

/// Every power of two is strictly positive.
pub proof fn lemma_pow2_positive(n: nat)
    ensures
        pow2(n) > 0,
    decreases n,
{
    if n > 0 {
        lemma_pow2_positive((n - 1) as nat);
    }
}

/// Every power of ten is strictly positive.
pub proof fn lemma_pow10_positive(n: nat)
    ensures
        pow10(n) > 0,
    decreases n,
{
    if n > 0 {
        lemma_pow10_positive((n - 1) as nat);
    }
}

/// Powers of two satisfy `2^(a + b) == 2^a * 2^b`.
pub proof fn lemma_pow2_add(a: nat, b: nat)
    ensures
        pow2(a + b) == pow2(a) * pow2(b),
    decreases a,
{
    if a > 0 {
        lemma_pow2_add((a - 1) as nat, b);
        assert(((a - 1) + b) as nat == (a + b - 1) as nat);
        assert(2int * (pow2((a - 1) as nat) * pow2(b)) == (2int * pow2((a - 1) as nat)) * pow2(b))
            by (nonlinear_arith);
    }
}

/// Powers of ten satisfy `10^(a + b) == 10^a * 10^b`.
pub proof fn lemma_pow10_add(a: nat, b: nat)
    ensures
        pow10(a + b) == pow10(a) * pow10(b),
    decreases a,
{
    if a > 0 {
        lemma_pow10_add((a - 1) as nat, b);
        assert(((a - 1) + b) as nat == (a + b - 1) as nat);
        assert(10int * (pow10((a - 1) as nat) * pow10(b)) == (10int * pow10((a - 1) as nat))
            * pow10(b)) by (nonlinear_arith);
    }
}

/// Powers of two are strictly increasing in the exponent.
pub proof fn lemma_pow2_strictly_increasing(a: nat, b: nat)
    requires
        a < b,
    ensures
        pow2(a) < pow2(b),
    decreases b - a,
{
    if b == a + 1 {
        lemma_pow2_positive(a);
    } else {
        lemma_pow2_strictly_increasing(a, (b - 1) as nat);
        lemma_pow2_positive((b - 1) as nat);
    }
}

/// Powers of ten are strictly increasing in the exponent.
pub proof fn lemma_pow10_strictly_increasing(a: nat, b: nat)
    requires
        a < b,
    ensures
        pow10(a) < pow10(b),
    decreases b - a,
{
    if b == a + 1 {
        lemma_pow10_positive(a);
    } else {
        lemma_pow10_strictly_increasing(a, (b - 1) as nat);
        lemma_pow10_positive((b - 1) as nat);
    }
}

/// Concrete evaluation of `2^52` matching the IEEE 754 binary64 significand scale.
pub proof fn lemma_pow2_52()
    ensures
        pow2(52) == 4503599627370496int,
{
    reveal_with_fuel(pow2, 53);
}

/// Concrete evaluation of `2^53` matching the exact integer boundary of binary64.
pub proof fn lemma_pow2_53()
    ensures
        pow2(53) == 9007199254740992int,
{
    lemma_pow2_52();
    assert(pow2(53) == 2int * pow2(52));
}

/// Exact comparison of two rational numbers with positive denominators.
pub open spec fn rat_cmp(a: Rational, b: Rational) -> CmpOrder {
    if a.num * b.den < b.num * a.den {
        CmpOrder::Less
    } else if a.num * b.den == b.num * a.den {
        CmpOrder::Equal
    } else {
        CmpOrder::Greater
    }
}

/// Well-formedness of an extended real value (finite denominators are positive).
pub open spec fn ext_real_wf(x: ExtendedReal) -> bool {
    match x {
        ExtendedReal::Finite(r) => r.den > 0,
        _ => true,
    }
}

/// Exact total preorder on extended reals with every NaN equal and above positive infinity.
pub open spec fn ext_real_cmp(a: ExtendedReal, b: ExtendedReal) -> CmpOrder {
    match (a, b) {
        (ExtendedReal::NegInf, ExtendedReal::NegInf) => CmpOrder::Equal,
        (ExtendedReal::NegInf, _) => CmpOrder::Less,
        (_, ExtendedReal::NegInf) => CmpOrder::Greater,
        (ExtendedReal::NaN, ExtendedReal::NaN) => CmpOrder::Equal,
        (ExtendedReal::NaN, _) => CmpOrder::Greater,
        (_, ExtendedReal::NaN) => CmpOrder::Less,
        (ExtendedReal::PosInf, ExtendedReal::PosInf) => CmpOrder::Equal,
        (ExtendedReal::PosInf, ExtendedReal::Finite(_)) => CmpOrder::Greater,
        (ExtendedReal::Finite(_), ExtendedReal::PosInf) => CmpOrder::Less,
        (ExtendedReal::Finite(ra), ExtendedReal::Finite(rb)) => rat_cmp(ra, rb),
    }
}

/// Extended real comparison is reflexive.
pub proof fn lemma_ext_real_cmp_reflexive(a: ExtendedReal)
    requires
        ext_real_wf(a),
    ensures
        ext_real_cmp(a, a) == CmpOrder::Equal,
{
}

/// Extended real comparison flips order when arguments are swapped.
pub proof fn lemma_ext_real_cmp_antisymmetric(a: ExtendedReal, b: ExtendedReal)
    requires
        ext_real_wf(a),
        ext_real_wf(b),
    ensures
        ext_real_cmp(a, b) == CmpOrder::Equal <==> ext_real_cmp(b, a) == CmpOrder::Equal,
        ext_real_cmp(a, b) == CmpOrder::Less <==> ext_real_cmp(b, a) == CmpOrder::Greater,
{
}

/// Extended real comparison is transitive for both strict order and equality.
pub proof fn lemma_ext_real_cmp_transitive(a: ExtendedReal, b: ExtendedReal, c: ExtendedReal)
    requires
        ext_real_wf(a),
        ext_real_wf(b),
        ext_real_wf(c),
    ensures
        (ext_real_cmp(a, b) == CmpOrder::Less && ext_real_cmp(b, c) == CmpOrder::Less)
            ==> ext_real_cmp(a, c) == CmpOrder::Less,
        (ext_real_cmp(a, b) == CmpOrder::Equal && ext_real_cmp(b, c) == CmpOrder::Equal)
            ==> ext_real_cmp(a, c) == CmpOrder::Equal,
        (ext_real_cmp(a, b) == CmpOrder::Less && ext_real_cmp(b, c) == CmpOrder::Equal)
            ==> ext_real_cmp(a, c) == CmpOrder::Less,
        (ext_real_cmp(a, b) == CmpOrder::Equal && ext_real_cmp(b, c) == CmpOrder::Less)
            ==> ext_real_cmp(a, c) == CmpOrder::Less,
{
    match (a, b, c) {
        (ExtendedReal::Finite(ra), ExtendedReal::Finite(rb), ExtendedReal::Finite(rc)) => {
            if ra.num * rb.den < rb.num * ra.den && rb.num * rc.den < rc.num * rb.den {
                assert(ra.num * rb.den * rc.den < rb.num * ra.den * rc.den) by (nonlinear_arith)
                    requires
                        ra.num * rb.den < rb.num * ra.den,
                        rc.den > 0,
                ;
                assert(rb.num * rc.den * ra.den < rc.num * rb.den * ra.den) by (nonlinear_arith)
                    requires
                        rb.num * rc.den < rc.num * rb.den,
                        ra.den > 0,
                ;
                assert(ra.num * rc.den * rb.den < rc.num * ra.den * rb.den) by (nonlinear_arith)
                    requires
                        ra.num * rb.den * rc.den < rb.num * ra.den * rc.den,
                        rb.num * rc.den * ra.den < rc.num * rb.den * ra.den,
                ;
                assert(ra.num * rc.den < rc.num * ra.den) by (nonlinear_arith)
                    requires
                        ra.num * rc.den * rb.den < rc.num * ra.den * rb.den,
                        rb.den > 0,
                ;
            }
            if ra.num * rb.den == rb.num * ra.den && rb.num * rc.den == rc.num * rb.den {
                assert(ra.num * rc.den * rb.den == rc.num * ra.den * rb.den) by (nonlinear_arith)
                    requires
                        ra.num * rb.den == rb.num * ra.den,
                        rb.num * rc.den == rc.num * rb.den,
                ;
                assert(ra.num * rc.den == rc.num * ra.den) by (nonlinear_arith)
                    requires
                        ra.num * rc.den * rb.den == rc.num * ra.den * rb.den,
                        rb.den > 0,
                ;
            }
            if ra.num * rb.den < rb.num * ra.den && rb.num * rc.den == rc.num * rb.den {
                assert(ra.num * rc.den * rb.den < rc.num * ra.den * rb.den) by (nonlinear_arith)
                    requires
                        ra.num * rb.den < rb.num * ra.den,
                        rb.num * rc.den == rc.num * rb.den,
                        rc.den > 0,
                        ra.den > 0,
                ;
                assert(ra.num * rc.den < rc.num * ra.den) by (nonlinear_arith)
                    requires
                        ra.num * rc.den * rb.den < rc.num * ra.den * rb.den,
                        rb.den > 0,
                ;
            }
            if ra.num * rb.den == rb.num * ra.den && rb.num * rc.den < rc.num * rb.den {
                assert(ra.num * rc.den * rb.den < rc.num * ra.den * rb.den) by (nonlinear_arith)
                    requires
                        ra.num * rb.den == rb.num * ra.den,
                        rb.num * rc.den < rc.num * rb.den,
                        rc.den > 0,
                        ra.den > 0,
                ;
                assert(ra.num * rc.den < rc.num * ra.den) by (nonlinear_arith)
                    requires
                        ra.num * rc.den * rb.den < rc.num * ra.den * rb.den,
                        rb.den > 0,
                ;
            }
        }
        _ => {}
    }
}

/// Sign bit of an IEEE 754 binary64 word (0 for non-negative, 1 for negative).
pub open spec fn float_sign(bits: u64) -> u64 {
    (bits >> 63u64) & 1u64
}

/// Biased 11-bit exponent field of an IEEE 754 binary64 word.
pub open spec fn float_exp(bits: u64) -> u64 {
    (bits >> 52u64) & 0x7ffu64
}

/// 52-bit significand fraction field of an IEEE 754 binary64 word.
pub open spec fn float_frac(bits: u64) -> u64 {
    bits & 0x000f_ffff_ffff_ffffu64
}

/// Magnitude bits (exponent and fraction) of an IEEE 754 binary64 word.
pub open spec fn float_mag(bits: u64) -> u64 {
    bits & 0x7fff_ffff_ffff_ffffu64
}

/// Whether an IEEE 754 binary64 word encodes any NaN payload.
pub open spec fn float_is_nan(bits: u64) -> bool {
    float_exp(bits) == 0x7ffu64 && float_frac(bits) != 0u64
}

/// Whether an IEEE 754 binary64 word encodes positive infinity.
pub open spec fn float_is_pos_inf(bits: u64) -> bool {
    float_sign(bits) == 0u64 && float_exp(bits) == 0x7ffu64 && float_frac(bits) == 0u64
}

/// Whether an IEEE 754 binary64 word encodes negative infinity.
pub open spec fn float_is_neg_inf(bits: u64) -> bool {
    float_sign(bits) == 1u64 && float_exp(bits) == 0x7ffu64 && float_frac(bits) == 0u64
}

/// Whether an IEEE 754 binary64 word encodes positive or negative zero.
pub open spec fn float_is_zero(bits: u64) -> bool {
    float_exp(bits) == 0u64 && float_frac(bits) == 0u64
}

/// Whether an IEEE 754 binary64 word encodes a finite number.
pub open spec fn float_is_finite(bits: u64) -> bool {
    float_exp(bits) < 0x7ffu64
}

/// Canonical float bit pattern mapping negative zero to positive zero and every NaN to one positive NaN.
pub open spec fn canonical_float_bits(bits: u64) -> u64 {
    if float_is_nan(bits) {
        CANONICAL_NAN_BITS
    } else if float_is_zero(bits) {
        POS_ZERO_BITS
    } else {
        bits
    }
}

/// Whether a float bit pattern is already canonical.
pub open spec fn float_is_canonical(bits: u64) -> bool {
    canonical_float_bits(bits) == bits
}

/// Unsigned 64-bit sort key produced by specification 07's float key encoding.
pub open spec fn float_sort_key(bits: u64) -> u64 {
    let c = canonical_float_bits(bits);
    if (c >> 63u64) == 1u64 {
        !c
    } else {
        c ^ 0x8000_0000_0000_0000u64
    }
}

/// Exact positive magnitude of a finite binary64 word as a rational number.
pub open spec fn float_pos_magnitude(exp: u64, frac: u64) -> Rational {
    if exp == 0u64 {
        Rational { num: frac as int, den: pow2(1074) }
    } else if exp <= 1075u64 {
        Rational {
            num: pow2(52) + frac as int,
            den: pow2((1075 - exp) as nat),
        }
    } else {
        Rational {
            num: (pow2(52) + frac as int) * pow2((exp - 1075) as nat),
            den: 1int,
        }
    }
}

/// Exact extended real value of any IEEE 754 binary64 bit pattern.
pub open spec fn float_to_extended_real(bits: u64) -> ExtendedReal {
    let sign = float_sign(bits);
    let exp = float_exp(bits);
    let frac = float_frac(bits);
    if exp == 0x7ffu64 {
        if frac != 0u64 {
            ExtendedReal::NaN
        } else if sign == 0u64 {
            ExtendedReal::PosInf
        } else {
            ExtendedReal::NegInf
        }
    } else {
        let mag = float_pos_magnitude(exp, frac);
        if sign == 0u64 {
            ExtendedReal::Finite(mag)
        } else {
            ExtendedReal::Finite(Rational { num: -mag.num, den: mag.den })
        }
    }
}

/// Every float translates to a well-formed extended real.
pub proof fn lemma_float_to_extended_real_wf(bits: u64)
    ensures
        ext_real_wf(float_to_extended_real(bits)),
{
    let exp = float_exp(bits);
    if exp == 0u64 {
        lemma_pow2_positive(1074);
    } else if exp <= 1075u64 {
        lemma_pow2_positive((1075 - exp) as nat);
    }
}

/// Exact rational value of a finite decimal `coeff * 10^exp`.
pub open spec fn decimal_to_rational(d: Decimal) -> Rational {
    if d.exp >= 0 {
        Rational { num: d.coeff * pow10(d.exp as nat), den: 1int }
    } else {
        Rational { num: d.coeff, den: pow10((-d.exp) as nat) }
    }
}

/// Exact extended real value of a finite decimal.
pub open spec fn decimal_to_extended_real(d: Decimal) -> ExtendedReal {
    ExtendedReal::Finite(decimal_to_rational(d))
}

/// Every decimal translates to a well-formed extended real.
pub proof fn lemma_decimal_to_extended_real_wf(d: Decimal)
    ensures
        ext_real_wf(decimal_to_extended_real(d)),
{
    if d.exp < 0 {
        lemma_pow10_positive((-d.exp) as nat);
    }
}

/// Exact extended real value of a numeric core value, or none for non-numeric variants.
pub open spec fn value_to_extended_real(v: Value) -> Option<ExtendedReal> {
    match v {
        Value::Int(n) => Some(ExtendedReal::Finite(Rational { num: n as int, den: 1int })),
        Value::Float(f) => Some(float_to_extended_real(f.bits)),
        Value::Decimal(d) => Some(decimal_to_extended_real(d)),
        _ => None,
    }
}

/// Every numeric core value maps to a well-formed extended real.
pub proof fn lemma_value_to_extended_real_wf(v: Value)
    ensures
        match value_to_extended_real(v) {
            Some(r) => ext_real_wf(r),
            None => true,
        },
{
    match v {
        Value::Float(f) => lemma_float_to_extended_real_wf(f.bits),
        Value::Decimal(d) => lemma_decimal_to_extended_real_wf(d),
        _ => {}
    }
}

/// Variant tag of a core value.
pub open spec fn value_kind(v: Value) -> ValueKind {
    match v {
        Value::Null => ValueKind::Null,
        Value::Bool(_) => ValueKind::Bool,
        Value::Int(_) => ValueKind::Int,
        Value::Float(_) => ValueKind::Float,
        Value::Str(_) => ValueKind::Str,
        Value::Bytes(_) => ValueKind::Bytes,
        Value::Decimal(_) => ValueKind::Decimal,
        Value::List(_) => ValueKind::List,
        Value::Map(_) => ValueKind::Map,
    }
}

/// Whether a core value belongs to one of the three numeric variants.
pub open spec fn is_numeric(v: Value) -> bool {
    match v {
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => true,
        _ => false,
    }
}

/// Strict unsigned bytewise lexicographical order on byte sequences.
pub open spec fn bytes_lt(a: Seq<u8>, b: Seq<u8>) -> bool
    decreases a.len(),
{
    if a.len() == 0 {
        b.len() > 0
    } else if b.len() == 0 {
        false
    } else if a[0] != b[0] {
        a[0] < b[0]
    } else {
        bytes_lt(a.subrange(1, a.len() as int), b.subrange(1, b.len() as int))
    }
}

/// Three-way unsigned bytewise comparison on byte sequences.
pub open spec fn bytes_cmp(a: Seq<u8>, b: Seq<u8>) -> CmpOrder {
    if bytes_lt(a, b) {
        CmpOrder::Less
    } else if a == b {
        CmpOrder::Equal
    } else {
        CmpOrder::Greater
    }
}

/// Bytewise less-than is irreflexive.
pub proof fn lemma_bytes_lt_irreflexive(a: Seq<u8>)
    ensures
        !bytes_lt(a, a),
    decreases a.len(),
{
    if a.len() > 0 {
        lemma_bytes_lt_irreflexive(a.subrange(1, a.len() as int));
    }
}

/// Bytewise less-than is asymmetric.
pub proof fn lemma_bytes_lt_asymmetric(a: Seq<u8>, b: Seq<u8>)
    requires
        bytes_lt(a, b),
    ensures
        !bytes_lt(b, a),
    decreases a.len(),
{
    if a.len() > 0 && b.len() > 0 && a[0] == b[0] {
        lemma_bytes_lt_asymmetric(
            a.subrange(1, a.len() as int),
            b.subrange(1, b.len() as int),
        );
    }
}

/// Bytewise less-than is transitive.
pub proof fn lemma_bytes_lt_transitive(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>)
    requires
        bytes_lt(a, b),
        bytes_lt(b, c),
    ensures
        bytes_lt(a, c),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(c.len() > 0);
    } else if b.len() > 0 && c.len() > 0 {
        if a[0] == b[0] && b[0] == c[0] {
            lemma_bytes_lt_transitive(
                a.subrange(1, a.len() as int),
                b.subrange(1, b.len() as int),
                c.subrange(1, c.len() as int),
            );
        }
    }
}

/// Bytewise less-than satisfies trichotomy on all byte sequences.
pub proof fn lemma_bytes_lt_trichotomy(a: Seq<u8>, b: Seq<u8>)
    ensures
        bytes_lt(a, b) || a == b || bytes_lt(b, a),
    decreases a.len(),
{
    if a.len() == 0 && b.len() == 0 {
        assert(a =~= b);
    } else if a.len() > 0 && b.len() > 0 && a[0] == b[0] {
        let a_tail = a.subrange(1, a.len() as int);
        let b_tail = b.subrange(1, b.len() as int);
        lemma_bytes_lt_trichotomy(a_tail, b_tail);
        if a_tail == b_tail {
            assert(a.len() == b.len());
            assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
                if i > 0 {
                    assert(a[i] == a_tail[i - 1]);
                    assert(b[i] == b_tail[i - 1]);
                }
            }
            assert(a =~= b);
        }
    }
}

/// Whether map entries have strictly ascending string keys.
pub open spec fn map_keys_sorted(entries: Seq<(Seq<u8>, Value)>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < entries.len() ==> bytes_lt(entries[i].0, entries[j].0)
}

/// Structural well-formedness of a core value (every map keeps its keys strictly sorted).
pub open spec fn value_wf(v: Value) -> bool
    decreases v,
{
    match v {
        Value::List(items) => forall|i: int|
            0 <= i < items.len() ==> #[trigger] value_wf(items[i]),
        Value::Map(entries) => map_keys_sorted(entries) && forall|i: int|
            0 <= i < entries.len() ==> #[trigger] value_wf(entries[i].1),
        _ => true,
    }
}

/// Lookup a single key inside a map's entry sequence.
pub open spec fn map_lookup(entries: Seq<(Seq<u8>, Value)>, key: Seq<u8>) -> Option<Value>
    decreases entries.len(),
{
    if entries.len() == 0 {
        None
    } else if entries[0].0 == key {
        Some(entries[0].1)
    } else {
        map_lookup(entries.subrange(1, entries.len() as int), key)
    }
}

/// Resolve a path of map keys and list indexes inside a core value.
pub open spec fn resolve_path(v: Value, path: Seq<PathSeg>) -> Option<Value>
    decreases path.len(),
{
    if path.len() == 0 {
        Some(v)
    } else {
        let rest = path.subrange(1, path.len() as int);
        match (v, path[0]) {
            (Value::Map(entries), PathSeg::Key(k)) => match map_lookup(entries, k) {
                Some(child) => resolve_path(child, rest),
                None => None,
            },
            (Value::List(items), PathSeg::Index(idx)) => {
                if idx < items.len() {
                    resolve_path(items[idx as int], rest)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Value equality under specification 07 compare rules 1, 2 and 3.
pub open spec fn values_equal(a: Value, b: Value) -> bool
    decreases a, b,
{
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        (Value::List(xs), Value::List(ys)) => xs.len() == ys.len() && forall|i: int|
            #![auto]
            0 <= i < xs.len() ==> values_equal(xs[i], ys[i]),
        (Value::Map(xs), Value::Map(ys)) => xs.len() == ys.len() && forall|i: int|
            #![auto]
            0 <= i < xs.len() ==> (xs[i].0 == ys[i].0 && values_equal(xs[i].1, ys[i].1)),
        _ => match (value_to_extended_real(a), value_to_extended_real(b)) {
            (Some(ra), Some(rb)) => ext_real_cmp(ra, rb) == CmpOrder::Equal,
            _ => false,
        },
    }
}

/// Value ordering under specification 07 compare rules 1, 2 and 4, returning None when refused.
pub open spec fn values_order(a: Value, b: Value) -> Option<CmpOrder> {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => Some(
            if !x && y {
                CmpOrder::Less
            } else if x == y {
                CmpOrder::Equal
            } else {
                CmpOrder::Greater
            },
        ),
        (Value::Str(x), Value::Str(y)) => Some(bytes_cmp(x, y)),
        (Value::Bytes(x), Value::Bytes(y)) => Some(bytes_cmp(x, y)),
        _ => match (value_to_extended_real(a), value_to_extended_real(b)) {
            (Some(ra), Some(rb)) => Some(ext_real_cmp(ra, rb)),
            _ => None,
        },
    }
}

/// Evaluate `stored <op> target` on two present values under rules 1 through 4.
pub open spec fn compare_values(stored: Value, op: CompareOp, target: Value) -> CompareOutcome {
    match op {
        CompareOp::Equal => {
            if values_equal(stored, target) {
                CompareOutcome::True
            } else {
                CompareOutcome::False
            }
        }
        CompareOp::NotEqual => {
            if values_equal(stored, target) {
                CompareOutcome::False
            } else {
                CompareOutcome::True
            }
        }
        CompareOp::Less => match values_order(stored, target) {
            Some(CmpOrder::Less) => CompareOutcome::True,
            Some(_) => CompareOutcome::False,
            None => CompareOutcome::Refused {
                left: value_kind(stored),
                right: value_kind(target),
            },
        },
        CompareOp::LessEqual => match values_order(stored, target) {
            Some(CmpOrder::Less) | Some(CmpOrder::Equal) => CompareOutcome::True,
            Some(CmpOrder::Greater) => CompareOutcome::False,
            None => CompareOutcome::Refused {
                left: value_kind(stored),
                right: value_kind(target),
            },
        },
        CompareOp::Greater => match values_order(stored, target) {
            Some(CmpOrder::Greater) => CompareOutcome::True,
            Some(_) => CompareOutcome::False,
            None => CompareOutcome::Refused {
                left: value_kind(stored),
                right: value_kind(target),
            },
        },
        CompareOp::GreaterEqual => match values_order(stored, target) {
            Some(CmpOrder::Greater) | Some(CmpOrder::Equal) => CompareOutcome::True,
            Some(CmpOrder::Less) => CompareOutcome::False,
            None => CompareOutcome::Refused {
                left: value_kind(stored),
                right: value_kind(target),
            },
        },
    }
}

/// Evaluate `stored[path] <op> target` under rules 1 through 5 (absent fails every compare).
pub open spec fn compare_at_path(
    stored: Value,
    path: Seq<PathSeg>,
    op: CompareOp,
    target: Value,
) -> CompareOutcome {
    match resolve_path(stored, path) {
        Some(found) => compare_values(found, op, target),
        None => CompareOutcome::False,
    }
}

/// Negative zero compares equal to positive zero under compare rule 1.
pub proof fn lemma_neg_zero_equals_pos_zero()
    ensures
        compare_values(
            Value::Float(FloatBits { bits: NEG_ZERO_BITS }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: POS_ZERO_BITS }),
        ) == CompareOutcome::True,
{
    assert(float_sign(NEG_ZERO_BITS) == 1u64) by (bit_vector);
    assert(float_exp(NEG_ZERO_BITS) == 0u64) by (bit_vector);
    assert(float_frac(NEG_ZERO_BITS) == 0u64) by (bit_vector);
    assert(float_sign(POS_ZERO_BITS) == 0u64) by (bit_vector);
    assert(float_exp(POS_ZERO_BITS) == 0u64) by (bit_vector);
    assert(float_frac(POS_ZERO_BITS) == 0u64) by (bit_vector);
    lemma_pow2_positive(1074);
}

/// Every NaN compares equal to every other NaN under compare rule 1.
pub proof fn lemma_every_nan_equals_every_nan(a: u64, b: u64)
    requires
        float_is_nan(a),
        float_is_nan(b),
    ensures
        compare_values(
            Value::Float(FloatBits { bits: a }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: b }),
        ) == CompareOutcome::True,
{
}

/// Every NaN orders strictly above positive infinity under compare rule 1.
pub proof fn lemma_nan_greater_than_pos_inf(a: u64)
    requires
        float_is_nan(a),
    ensures
        compare_values(
            Value::Float(FloatBits { bits: a }),
            CompareOp::Greater,
            Value::Float(FloatBits { bits: POS_INF_BITS }),
        ) == CompareOutcome::True,
{
    assert(float_sign(POS_INF_BITS) == 0u64) by (bit_vector);
    assert(float_exp(POS_INF_BITS) == 0x7ffu64) by (bit_vector);
    assert(float_frac(POS_INF_BITS) == 0u64) by (bit_vector);
}

/// Every NaN orders strictly above every finite numeric value (Int, Decimal or finite Float).
pub proof fn lemma_nan_greater_than_finite(nan_bits: u64, v: Value)
    requires
        float_is_nan(nan_bits),
        match v {
            Value::Int(_) | Value::Decimal(_) => true,
            Value::Float(f) => float_is_finite(f.bits),
            _ => false,
        },
    ensures
        compare_values(Value::Float(FloatBits { bits: nan_bits }), CompareOp::Greater, v)
            == CompareOutcome::True,
{
}

/// An i64 above 2^53 is never rounded through f64 when compared against a float.
pub proof fn lemma_large_int_not_rounded_through_float()
    ensures
        compare_values(
            Value::Int(9007199254740993i64),
            CompareOp::Greater,
            Value::Float(FloatBits { bits: 0x4340_0000_0000_0000u64 }),
        ) == CompareOutcome::True,
{
    assert(float_sign(0x4340_0000_0000_0000u64) == 0u64) by (bit_vector);
    assert(float_exp(0x4340_0000_0000_0000u64) == 1076u64) by (bit_vector);
    assert(float_frac(0x4340_0000_0000_0000u64) == 0u64) by (bit_vector);
    lemma_pow2_52();
    assert(pow2(1) == 2int) by {
        reveal_with_fuel(pow2, 2);
    }
    assert(float_pos_magnitude(1076u64, 0u64) == Rational { num: 9007199254740992int, den: 1int });
}

/// Decimal 1.00 compares equal to Decimal 1, Int 1 and Float 1.0 while keeping its scale.
pub proof fn lemma_decimal_scale_equivalence()
    ensures
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Decimal(Decimal { coeff: 1, exp: 0 }),
        ) == CompareOutcome::True,
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Int(1),
        ) == CompareOutcome::True,
        compare_values(
            Value::Decimal(Decimal { coeff: 100, exp: -2 }),
            CompareOp::Equal,
            Value::Float(FloatBits { bits: 0x3ff0_0000_0000_0000u64 }),
        ) == CompareOutcome::True,
        (Decimal { coeff: 100, exp: -2 }).exp != (Decimal { coeff: 1, exp: 0 }).exp,
{
    assert(pow10(2) == 100int) by {
        reveal_with_fuel(pow10, 3);
    }
    assert(float_sign(0x3ff0_0000_0000_0000u64) == 0u64) by (bit_vector);
    assert(float_exp(0x3ff0_0000_0000_0000u64) == 1023u64) by (bit_vector);
    assert(float_frac(0x3ff0_0000_0000_0000u64) == 0u64) by (bit_vector);
    assert(1075 - 1023 == 52);
    lemma_pow2_52();
}

/// Value equality is reflexive on all core values.
pub proof fn lemma_values_equal_reflexive(a: Value)
    ensures
        values_equal(a, a),
    decreases a,
{
    match a {
        Value::List(xs) => {
            assert forall|i: int| #![auto] 0 <= i < xs.len() implies values_equal(xs[i], xs[i]) by {
                lemma_values_equal_reflexive(xs[i]);
            }
        }
        Value::Map(xs) => {
            assert forall|i: int| #![auto] 0 <= i < xs.len() implies values_equal(xs[i].1, xs[i].1) by {
                lemma_values_equal_reflexive(xs[i].1);
            }
        }
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => {
            lemma_value_to_extended_real_wf(a);
            lemma_ext_real_cmp_reflexive(value_to_extended_real(a).unwrap());
        }
        _ => {}
    }
}

/// Value equality is symmetric on all core values.
pub proof fn lemma_values_equal_symmetric(a: Value, b: Value)
    requires
        values_equal(a, b),
    ensures
        values_equal(b, a),
    decreases a, b,
{
    match (a, b) {
        (Value::List(xs), Value::List(ys)) => {
            assert forall|i: int| #![auto] 0 <= i < ys.len() implies values_equal(ys[i], xs[i]) by {
                lemma_values_equal_symmetric(xs[i], ys[i]);
            }
        }
        (Value::Map(xs), Value::Map(ys)) => {
            assert forall|i: int| #![auto] 0 <= i < ys.len() implies (ys[i].0 == xs[i].0 && values_equal(
                ys[i].1,
                xs[i].1,
            )) by {
                lemma_values_equal_symmetric(xs[i].1, ys[i].1);
            }
        }
        _ => {
            if is_numeric(a) && is_numeric(b) {
                lemma_value_to_extended_real_wf(a);
                lemma_value_to_extended_real_wf(b);
                lemma_ext_real_cmp_antisymmetric(
                    value_to_extended_real(a).unwrap(),
                    value_to_extended_real(b).unwrap(),
                );
            }
        }
    }
}

/// Value equality is transitive on all core values.
pub proof fn lemma_values_equal_transitive(a: Value, b: Value, c: Value)
    requires
        values_equal(a, b),
        values_equal(b, c),
    ensures
        values_equal(a, c),
    decreases a, b, c,
{
    match (a, b, c) {
        (Value::List(xs), Value::List(ys), Value::List(zs)) => {
            assert forall|i: int| #![auto] 0 <= i < xs.len() implies values_equal(xs[i], zs[i]) by {
                lemma_values_equal_transitive(xs[i], ys[i], zs[i]);
            }
        }
        (Value::Map(xs), Value::Map(ys), Value::Map(zs)) => {
            assert forall|i: int| #![auto] 0 <= i < xs.len() implies (xs[i].0 == zs[i].0 && values_equal(
                xs[i].1,
                zs[i].1,
            )) by {
                lemma_values_equal_transitive(xs[i].1, ys[i].1, zs[i].1);
            }
        }
        _ => {
            if is_numeric(a) && is_numeric(b) && is_numeric(c) {
                lemma_value_to_extended_real_wf(a);
                lemma_value_to_extended_real_wf(b);
                lemma_value_to_extended_real_wf(c);
                lemma_ext_real_cmp_transitive(
                    value_to_extended_real(a).unwrap(),
                    value_to_extended_real(b).unwrap(),
                    value_to_extended_real(c).unwrap(),
                );
            }
        }
    }
}

/// NotEqual never refuses and is the exact boolean negation of Equal.
pub proof fn lemma_not_equal_is_negation_of_equal(a: Value, b: Value)
    ensures
        compare_values(a, CompareOp::NotEqual, b) == if compare_values(a, CompareOp::Equal, b)
            == CompareOutcome::True
        {
            CompareOutcome::False
        } else {
            CompareOutcome::True
        },
{
}

/// Values of distinct variants that are not both numeric never compare equal.
pub proof fn lemma_cross_type_non_numeric_unequal(a: Value, b: Value)
    requires
        value_kind(a) != value_kind(b),
        !(is_numeric(a) && is_numeric(b)),
    ensures
        compare_values(a, CompareOp::Equal, b) == CompareOutcome::False,
        compare_values(a, CompareOp::NotEqual, b) == CompareOutcome::True,
{
}

/// Ordering operators between non-numeric distinct variants or on Null, List or Map always refuse.
pub proof fn lemma_ordering_refused_on_incomparable(a: Value, b: Value, op: CompareOp)
    requires
        op == CompareOp::Less || op == CompareOp::LessEqual || op == CompareOp::Greater
            || op == CompareOp::GreaterEqual,
        (value_kind(a) != value_kind(b) && !(is_numeric(a) && is_numeric(b)))
            || value_kind(a) == ValueKind::Null
            || value_kind(a) == ValueKind::List
            || value_kind(a) == ValueKind::Map
            || value_kind(b) == ValueKind::Null
            || value_kind(b) == ValueKind::List
            || value_kind(b) == ValueKind::Map,
    ensures
        compare_values(a, op, b) == (CompareOutcome::Refused {
            left: value_kind(a),
            right: value_kind(b),
        }),
{
}

/// Numeric comparison across any pairing of Int, Float and Decimal is a total preorder.
pub proof fn lemma_numeric_order_total_preorder(a: Value, b: Value, c: Value)
    requires
        is_numeric(a),
        is_numeric(b),
        is_numeric(c),
    ensures
        values_order(a, b).is_some(),
        values_order(a, a) == Some(CmpOrder::Equal),
        (values_order(a, b) == Some(CmpOrder::Less) && values_order(b, c) == Some(CmpOrder::Less))
            ==> values_order(a, c) == Some(CmpOrder::Less),
        values_order(a, b) == Some(CmpOrder::Less) <==> values_order(b, a) == Some(
            CmpOrder::Greater,
        ),
        values_order(a, b) == Some(CmpOrder::Equal) <==> values_equal(a, b),
{
    lemma_value_to_extended_real_wf(a);
    lemma_value_to_extended_real_wf(b);
    lemma_value_to_extended_real_wf(c);
    let ra = value_to_extended_real(a).unwrap();
    let rb = value_to_extended_real(b).unwrap();
    let rc = value_to_extended_real(c).unwrap();
    lemma_ext_real_cmp_reflexive(ra);
    lemma_ext_real_cmp_antisymmetric(ra, rb);
    lemma_ext_real_cmp_transitive(ra, rb, rc);
}

/// A path that finds nothing makes every compare evaluate to False, whatever the operator.
pub proof fn lemma_absent_fails_every_compare(
    stored: Value,
    path: Seq<PathSeg>,
    op: CompareOp,
    target: Value,
)
    requires
        resolve_path(stored, path).is_none(),
    ensures
        compare_at_path(stored, path, op, target) == CompareOutcome::False,
{
}

/// Absent is distinct from a present Null field.
pub proof fn lemma_absent_distinct_from_null(key: Seq<u8>)
    ensures
        resolve_path(Value::Map(Seq::empty()), seq![PathSeg::Key(key)]).is_none(),
        compare_at_path(
            Value::Map(Seq::empty()),
            seq![PathSeg::Key(key)],
            CompareOp::Equal,
            Value::Null,
        ) == CompareOutcome::False,
        resolve_path(Value::Map(seq![(key, Value::Null)]), seq![PathSeg::Key(key)]) == Some(
            Value::Null,
        ),
        compare_at_path(
            Value::Map(seq![(key, Value::Null)]),
            seq![PathSeg::Key(key)],
            CompareOp::Equal,
            Value::Null,
        ) == CompareOutcome::True,
{
    let empty_map = Value::Map(Seq::empty());
    let null_map = Value::Map(seq![(key, Value::Null)]);
    let path = seq![PathSeg::Key(key)];
    assert(path.subrange(1, path.len() as int) =~= Seq::<PathSeg>::empty());
    assert(map_lookup(Seq::<(Seq<u8>, Value)>::empty(), key).is_none());
    assert(map_lookup(seq![(key, Value::Null)], key) == Some(Value::Null));
    assert(resolve_path(Value::Null, Seq::<PathSeg>::empty()) == Some(Value::Null));
    assert(resolve_path(null_map, path) == Some(Value::Null));
}

/// Positive finite binary64 bit order matches exact positive rational magnitude order.
proof fn lemma_pos_finite_float_bits_monotone(exp1: u64, frac1: u64, exp2: u64, frac2: u64)
    requires
        exp1 < 0x7ffu64,
        exp2 < 0x7ffu64,
        frac1 <= 0x000f_ffff_ffff_ffffu64,
        frac2 <= 0x000f_ffff_ffff_ffffu64,
        exp1 < exp2 || (exp1 == exp2 && frac1 < frac2),
    ensures
        rat_cmp(float_pos_magnitude(exp1, frac1), float_pos_magnitude(exp2, frac2))
            == CmpOrder::Less,
{
    lemma_pow2_52();
    let r1 = float_pos_magnitude(exp1, frac1);
    let r2 = float_pos_magnitude(exp2, frac2);
    assert(frac1 < pow2(52));
    assert(frac2 < pow2(52));
    if exp1 == exp2 {
        if exp1 == 0u64 {
            lemma_pow2_positive(1074);
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    frac1 < frac2,
                    r1.num == frac1 as int,
                    r2.num == frac2 as int,
                    r1.den == r2.den,
                    r1.den > 0,
            ;
        } else if exp1 <= 1075u64 {
            lemma_pow2_positive((1075 - exp1) as nat);
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    frac1 < frac2,
                    r1.num == pow2(52) + frac1 as int,
                    r2.num == pow2(52) + frac2 as int,
                    r1.den == r2.den,
                    r1.den > 0,
            ;
        } else {
            lemma_pow2_positive((exp1 - 1075) as nat);
            assert(r1.den == 1 && r2.den == 1);
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    frac1 < frac2,
                    r1.num == (pow2(52) + frac1 as int) * pow2((exp1 - 1075) as nat),
                    r2.num == (pow2(52) + frac2 as int) * pow2((exp1 - 1075) as nat),
                    r1.den == 1,
                    r2.den == 1,
                    pow2((exp1 - 1075) as nat) > 0,
            ;
        }
    } else {
        // Case exp1 < exp2.
        if exp1 == 0u64 {
            lemma_pow2_positive(1074);
            if exp2 <= 1075u64 {
                let d2: nat = (1075 - exp2) as nat;
                let gap: nat = (exp2 - 1) as nat;
                lemma_pow2_add(gap, d2);
                assert(gap + d2 == 1074);
                lemma_pow2_positive(gap);
                lemma_pow2_positive(d2);
                assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                    requires
                        r1.num == frac1 as int,
                        (frac1 as int) < pow2(52),
                        r2.num == pow2(52) + frac2 as int,
                        r2.den == pow2(d2),
                        r1.den == pow2(1074),
                        pow2(1074) == pow2(gap) * pow2(d2),
                        pow2(gap) >= 1,
                        pow2(d2) > 0,
                        pow2(52) > 0,
                        (frac2 as int) >= 0,
                ;
            } else {
                let k2: nat = (exp2 - 1075) as nat;
                lemma_pow2_positive(k2);
                assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                    requires
                        r1.num == frac1 as int,
                        (frac1 as int) < pow2(52),
                        r2.num == (pow2(52) + frac2 as int) * pow2(k2),
                        r2.den == 1,
                        r1.den == pow2(1074),
                        pow2(1074) >= 1,
                        pow2(k2) >= 1,
                        pow2(52) > 0,
                        (frac2 as int) >= 0,
                ;
            }
        } else if exp2 <= 1075u64 {
            let d1: nat = (1075 - exp1) as nat;
            let d2: nat = (1075 - exp2) as nat;
            let diff: nat = (exp2 - exp1) as nat;
            assert(diff >= 1);
            assert(diff + d2 == d1);
            lemma_pow2_add(diff, d2);
            lemma_pow2_positive(d2);
            lemma_pow2_positive((diff - 1) as nat);
            assert(pow2(diff) >= 2int) by {
                assert(pow2(diff) == 2int * pow2((diff - 1) as nat));
            }
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    r1.num == pow2(52) + frac1 as int,
                    (frac1 as int) < pow2(52),
                    r2.num == pow2(52) + frac2 as int,
                    (frac2 as int) >= 0,
                    r1.den == pow2(d1),
                    r2.den == pow2(d2),
                    pow2(d1) == pow2(diff) * pow2(d2),
                    pow2(diff) >= 2,
                    pow2(d2) > 0,
                    pow2(52) > 0,
            ;
        } else if exp1 <= 1075u64 {
            let d1: nat = (1075 - exp1) as nat;
            let k2: nat = (exp2 - 1075) as nat;
            assert(k2 >= 1);
            lemma_pow2_positive(d1);
            lemma_pow2_positive((k2 - 1) as nat);
            assert(pow2(k2) >= 2int) by {
                assert(pow2(k2) == 2int * pow2((k2 - 1) as nat));
            }
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    r1.num == pow2(52) + frac1 as int,
                    (frac1 as int) < pow2(52),
                    r2.num == (pow2(52) + frac2 as int) * pow2(k2),
                    (frac2 as int) >= 0,
                    r1.den == pow2(d1),
                    r2.den == 1,
                    pow2(d1) >= 1,
                    pow2(k2) >= 2,
                    pow2(52) > 0,
            ;
        } else {
            let k1: nat = (exp1 - 1075) as nat;
            let k2: nat = (exp2 - 1075) as nat;
            let diff: nat = (exp2 - exp1) as nat;
            assert(diff >= 1);
            assert(diff + k1 == k2);
            lemma_pow2_add(diff, k1);
            lemma_pow2_positive(k1);
            lemma_pow2_positive((diff - 1) as nat);
            assert(pow2(diff) >= 2int) by {
                assert(pow2(diff) == 2int * pow2((diff - 1) as nat));
            }
            assert(r1.num * r2.den < r2.num * r1.den) by (nonlinear_arith)
                requires
                    r1.num == (pow2(52) + frac1 as int) * pow2(k1),
                    (frac1 as int) < pow2(52),
                    r2.num == (pow2(52) + frac2 as int) * pow2(k2),
                    (frac2 as int) >= 0,
                    r1.den == 1,
                    r2.den == 1,
                    pow2(k2) == pow2(diff) * pow2(k1),
                    pow2(diff) >= 2,
                    pow2(k1) > 0,
                    pow2(52) > 0,
            ;
        }
    }
}

/// Helper relating bit decomposition of a u64 to its sign, exponent, fraction and magnitude.
proof fn lemma_float_bit_parts(bits: u64)
    ensures
        float_sign(bits) <= 1u64,
        float_exp(bits) <= 0x7ffu64,
        float_frac(bits) <= 0x000f_ffff_ffff_ffffu64,
        float_mag(bits) == ((float_exp(bits) << 52u64) | float_frac(bits)),
        bits == ((float_sign(bits) << 63u64) | float_mag(bits)),
        float_is_zero(bits) <==> float_mag(bits) == 0u64,
        float_is_nan(bits) <==> float_mag(bits) > 0x7ff0_0000_0000_0000u64,
        float_is_pos_inf(bits) <==> bits == POS_INF_BITS,
        float_is_neg_inf(bits) <==> bits == NEG_INF_BITS,
        float_is_finite(bits) <==> float_mag(bits) < 0x7ff0_0000_0000_0000u64,
{
    assert(float_sign(bits) <= 1u64) by (bit_vector);
    assert(float_exp(bits) <= 0x7ffu64) by (bit_vector);
    assert(float_frac(bits) <= 0x000f_ffff_ffff_ffffu64) by (bit_vector);
    assert(float_mag(bits) == ((float_exp(bits) << 52u64) | float_frac(bits))) by (bit_vector);
    assert(bits == ((float_sign(bits) << 63u64) | float_mag(bits))) by (bit_vector);
    assert(float_is_zero(bits) <==> float_mag(bits) == 0u64) by (bit_vector);
    assert(float_is_nan(bits) <==> float_mag(bits) > 0x7ff0_0000_0000_0000u64) by (bit_vector);
    assert(float_is_pos_inf(bits) <==> bits == POS_INF_BITS) by (bit_vector);
    assert(float_is_neg_inf(bits) <==> bits == NEG_INF_BITS) by (bit_vector);
    assert(float_is_finite(bits) <==> float_mag(bits) < 0x7ff0_0000_0000_0000u64) by (bit_vector);
}

/// Comparing magnitude bits of two floats equals lexicographical comparison of exponent and fraction.
proof fn lemma_float_mag_order_iff_exp_frac(a: u64, b: u64)
    ensures
        float_mag(a) < float_mag(b) <==> (float_exp(a) < float_exp(b) || (float_exp(a)
            == float_exp(b) && float_frac(a) < float_frac(b))),
        float_mag(a) == float_mag(b) <==> (float_exp(a) == float_exp(b) && float_frac(a)
            == float_frac(b)),
{
    assert(float_mag(a) < float_mag(b) <==> (float_exp(a) < float_exp(b) || (float_exp(a)
        == float_exp(b) && float_frac(a) < float_frac(b)))) by (bit_vector);
    assert(float_mag(a) == float_mag(b) <==> (float_exp(a) == float_exp(b) && float_frac(a)
        == float_frac(b))) by (bit_vector);
}

/// A nonzero finite binary64 word has strictly positive magnitude.
proof fn lemma_nonzero_float_magnitude_positive(exp: u64, frac: u64)
    requires
        exp < 0x7ffu64,
        frac <= 0x000f_ffff_ffff_ffffu64,
        exp != 0u64 || frac != 0u64,
    ensures
        float_pos_magnitude(exp, frac).num > 0,
        float_pos_magnitude(exp, frac).den > 0,
{
    lemma_pow2_52();
    if exp == 0u64 {
        lemma_pow2_positive(1074);
    } else if exp <= 1075u64 {
        lemma_pow2_positive((1075 - exp) as nat);
    } else {
        lemma_pow2_positive((exp - 1075) as nat);
        assert((pow2(52) + frac as int) * pow2((exp - 1075) as nat) > 0) by (nonlinear_arith)
            requires
                pow2(52) > 0,
                (frac as int) >= 0,
                pow2((exp - 1075) as nat) > 0,
        ;
    }
}

/// Specification 07's float key encoding preserves exact extended real order and equivalence.
pub proof fn lemma_float_sort_key_matches_extended_real(a: u64, b: u64)
    ensures
        float_sort_key(a) < float_sort_key(b) <==> ext_real_cmp(
            float_to_extended_real(a),
            float_to_extended_real(b),
        ) == CmpOrder::Less,
        float_sort_key(a) == float_sort_key(b) <==> ext_real_cmp(
            float_to_extended_real(a),
            float_to_extended_real(b),
        ) == CmpOrder::Equal,
        float_sort_key(a) == float_sort_key(b) <==> canonical_float_bits(a) == canonical_float_bits(
            b,
        ),
{
    lemma_float_bit_parts(a);
    lemma_float_bit_parts(b);
    lemma_float_to_extended_real_wf(a);
    lemma_float_to_extended_real_wf(b);
    lemma_float_mag_order_iff_exp_frac(a, b);

    let ca = canonical_float_bits(a);
    let cb = canonical_float_bits(b);
    let ka = float_sort_key(a);
    let kb = float_sort_key(b);

    // Exact bit-vector characterization of sort key ranges across the six float classes.
    assert(float_is_neg_inf(a) ==> ka == 0x000f_ffff_ffff_ffffu64) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;
    assert((float_sign(a) == 1u64 && float_is_finite(a) && !float_is_zero(a)) ==> (
        0x0010_0000_0000_0000u64 <= ka && ka <= 0x7fff_ffff_ffff_fffeu64 && ka == !a
    )) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;
    assert(float_is_zero(a) ==> ka == 0x8000_0000_0000_0000u64) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;
    assert((float_sign(a) == 0u64 && float_is_finite(a) && !float_is_zero(a)) ==> (
        0x8000_0000_0000_0001u64 <= ka && ka <= 0xffef_ffff_ffff_ffffu64
            && ka == (a ^ 0x8000_0000_0000_0000u64)
    )) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;
    assert(float_is_pos_inf(a) ==> ka == 0xfff0_0000_0000_0000u64) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;
    assert(float_is_nan(a) ==> ka == 0xfff8_0000_0000_0000u64) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            ka == float_sort_key(a),
    ;

    assert(float_is_neg_inf(b) ==> kb == 0x000f_ffff_ffff_ffffu64) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;
    assert((float_sign(b) == 1u64 && float_is_finite(b) && !float_is_zero(b)) ==> (
        0x0010_0000_0000_0000u64 <= kb && kb <= 0x7fff_ffff_ffff_fffeu64 && kb == !b
    )) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;
    assert(float_is_zero(b) ==> kb == 0x8000_0000_0000_0000u64) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;
    assert((float_sign(b) == 0u64 && float_is_finite(b) && !float_is_zero(b)) ==> (
        0x8000_0000_0000_0001u64 <= kb && kb <= 0xffef_ffff_ffff_ffffu64
            && kb == (b ^ 0x8000_0000_0000_0000u64)
    )) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;
    assert(float_is_pos_inf(b) ==> kb == 0xfff0_0000_0000_0000u64) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;
    assert(float_is_nan(b) ==> kb == 0xfff8_0000_0000_0000u64) by (bit_vector)
        requires
            cb == canonical_float_bits(b),
            kb == float_sort_key(b),
    ;

    // Sign of finite values determines rational comparison across negative, zero and positive.
    if float_is_finite(a) && !float_is_zero(a) {
        lemma_nonzero_float_magnitude_positive(float_exp(a), float_frac(a));
    }
    if float_is_finite(b) && !float_is_zero(b) {
        lemma_nonzero_float_magnitude_positive(float_exp(b), float_frac(b));
    }

    // Same-class finite comparisons reduce to magnitude order.
    if float_sign(a) == 0u64 && float_is_finite(a) && !float_is_zero(a)
        && float_sign(b) == 0u64 && float_is_finite(b) && !float_is_zero(b)
    {
        assert((ka < kb) <==> (float_mag(a) < float_mag(b))) by (bit_vector)
            requires
                float_sign(a) == 0u64,
                float_sign(b) == 0u64,
                ka == (a ^ 0x8000_0000_0000_0000u64),
                kb == (b ^ 0x8000_0000_0000_0000u64),
        ;
        assert((ka == kb) <==> (float_mag(a) == float_mag(b))) by (bit_vector)
            requires
                float_sign(a) == 0u64,
                float_sign(b) == 0u64,
                ka == (a ^ 0x8000_0000_0000_0000u64),
                kb == (b ^ 0x8000_0000_0000_0000u64),
        ;
        if float_mag(a) < float_mag(b) {
            lemma_pos_finite_float_bits_monotone(
                float_exp(a),
                float_frac(a),
                float_exp(b),
                float_frac(b),
            );
        } else if float_mag(b) < float_mag(a) {
            lemma_pos_finite_float_bits_monotone(
                float_exp(b),
                float_frac(b),
                float_exp(a),
                float_frac(a),
            );
            lemma_ext_real_cmp_antisymmetric(
                float_to_extended_real(b),
                float_to_extended_real(a),
            );
        }
    }

    if float_sign(a) == 1u64 && float_is_finite(a) && !float_is_zero(a)
        && float_sign(b) == 1u64 && float_is_finite(b) && !float_is_zero(b)
    {
        assert((ka < kb) <==> (float_mag(b) < float_mag(a))) by (bit_vector)
            requires
                float_sign(a) == 1u64,
                float_sign(b) == 1u64,
                ka == !a,
                kb == !b,
        ;
        assert((ka == kb) <==> (float_mag(a) == float_mag(b))) by (bit_vector)
            requires
                float_sign(a) == 1u64,
                float_sign(b) == 1u64,
                ka == !a,
                kb == !b,
        ;
        let ma = float_pos_magnitude(float_exp(a), float_frac(a));
        let mb = float_pos_magnitude(float_exp(b), float_frac(b));
        if float_mag(b) < float_mag(a) {
            lemma_pos_finite_float_bits_monotone(
                float_exp(b),
                float_frac(b),
                float_exp(a),
                float_frac(a),
            );
            assert((-ma.num) * mb.den < (-mb.num) * ma.den) by (nonlinear_arith)
                requires
                    mb.num * ma.den < ma.num * mb.den,
            ;
        } else if float_mag(a) < float_mag(b) {
            lemma_pos_finite_float_bits_monotone(
                float_exp(a),
                float_frac(a),
                float_exp(b),
                float_frac(b),
            );
            assert((-ma.num) * mb.den > (-mb.num) * ma.den) by (nonlinear_arith)
                requires
                    ma.num * mb.den < mb.num * ma.den,
            ;
        } else {
            assert(ma == mb);
            assert((-ma.num) * mb.den == (-mb.num) * ma.den);
        }
    }

    // Opposite-sign or zero finite comparisons.
    if float_is_finite(a) && float_is_finite(b) {
        let ra = match float_to_extended_real(a) {
            ExtendedReal::Finite(r) => r,
            _ => Rational { num: 0, den: 1 },
        };
        let rb = match float_to_extended_real(b) {
            ExtendedReal::Finite(r) => r,
            _ => Rational { num: 0, den: 1 },
        };
        if float_is_zero(a) {
            assert(ra.num == 0);
        }
        if float_is_zero(b) {
            assert(rb.num == 0);
        }
        if ra.num == 0 && rb.num == 0 {
            assert(ra.num * rb.den == rb.num * ra.den);
        }
        if ra.num < 0 && rb.num >= 0 {
            assert(ra.num * rb.den < rb.num * ra.den) by (nonlinear_arith)
                requires
                    ra.num < 0,
                    rb.num >= 0,
                    ra.den > 0,
                    rb.den > 0,
            ;
        }
        if ra.num <= 0 && rb.num > 0 {
            assert(ra.num * rb.den < rb.num * ra.den) by (nonlinear_arith)
                requires
                    ra.num <= 0,
                    rb.num > 0,
                    ra.den > 0,
                    rb.den > 0,
            ;
        }
        if ra.num > 0 && rb.num <= 0 {
            assert(ra.num * rb.den > rb.num * ra.den) by (nonlinear_arith)
                requires
                    ra.num > 0,
                    rb.num <= 0,
                    ra.den > 0,
                    rb.den > 0,
            ;
        }
        if ra.num >= 0 && rb.num < 0 {
            assert(ra.num * rb.den > rb.num * ra.den) by (nonlinear_arith)
                requires
                    ra.num >= 0,
                    rb.num < 0,
                    ra.den > 0,
                    rb.den > 0,
            ;
        }
    }

    assert((ka == kb) <==> (ca == cb)) by (bit_vector)
        requires
            ca == canonical_float_bits(a),
            cb == canonical_float_bits(b),
            ka == float_sort_key(a),
            kb == float_sort_key(b),
    ;
}

} // verus!
