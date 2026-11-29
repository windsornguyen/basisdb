//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The columnar executor returns exactly what the reference interpreter
//! returns, value for value with no float tolerance.
//!
//! The corpus is shredded into segments of 70,000 rows, so the first spans
//! two morsels and the segments have different dictionaries. Besides the five
//! `JSONBench` plans, the cases cover what those plans do not reach: a path
//! with values of four types read untyped, typed and cast; comparisons with
//! integer, float and boolean literals; `In` with mixed items; and grouping by
//! a computed boolean.

#![allow(clippy::expect_used, reason = "a failed expectation is a failed test")]

mod common;

use basisdb_columnar::exec;
use basisdb_columnar::jsonbench::jsonbench_plans;
use basisdb_columnar::plan::{Agg, Expr, Out, Plan, Scalar};
use basisdb_columnar::reference;
use basisdb_columnar::segment::{InvalidLines, Segment};

const SEGMENT_LINES: usize = 70_000;

fn path(keys: &[&str]) -> Expr {
    Expr::Path(keys.iter().map(ToString::to_string).collect())
}

fn value() -> Expr {
    path(&["commit", "record", "value"])
}

fn eq(a: Expr, b: Scalar) -> Expr {
    Expr::Eq(Box::new(a), Box::new(Expr::Lit(b)))
}

fn grouped(group_by: Vec<Expr>, aggs: Vec<Agg>, filter: Option<Expr>) -> Plan {
    let keys = group_by.len();
    let mut output: Vec<(String, Out)> =
        (0..keys).map(|index| (format!("key{index}"), Out::Group(index))).collect();
    output.extend((0..aggs.len()).map(|index| (format!("agg{index}"), Out::Agg(index))));
    Plan { filter, group_by, aggs, output, order_by: vec![(0, false)], limit: None }
}

fn extra_plans() -> Vec<Plan> {
    let casted = Expr::CastInt(Box::new(path(&["time_us"])));
    vec![
        grouped(vec![value()], vec![Agg::CountStar, Agg::CountDistinct(path(&["did"]))], None),
        grouped(
            vec![path(&["kind"])],
            vec![Agg::Min(value()), Agg::Max(Expr::CastInt(Box::new(value())))],
            None,
        ),
        grouped(vec![], vec![Agg::CountStar, Agg::Min(casted.clone()), Agg::Max(casted)], None),
        grouped(vec![], vec![Agg::CountStar], Some(eq(value(), Scalar::Int(7)))),
        grouped(vec![], vec![Agg::CountStar], Some(eq(value(), Scalar::Float(12.5)))),
        grouped(vec![], vec![Agg::CountStar], Some(eq(value(), Scalar::Bool(true)))),
        grouped(vec![], vec![Agg::CountStar], Some(eq(path(&["missing"]), Scalar::Int(1)))),
        grouped(
            vec![eq(path(&["kind"]), Scalar::Str("commit".into()))],
            vec![Agg::CountDistinct(value())],
            Some(Expr::In(
                Box::new(value()),
                vec![Scalar::Int(3), Scalar::Str("v4".into()), Scalar::Bool(false), Scalar::Null],
            )),
        ),
        grouped(
            vec![Expr::HourOfMicros(Box::new(path(&["time_us"])))],
            vec![Agg::CountStar],
            Some(Expr::Eq(Box::new(path(&["did"])), Box::new(path(&["did"])))),
        ),
    ]
}

#[test]
fn matches_reference() {
    let lines = common::corpus();
    let segments: Vec<Segment> = lines
        .chunks(SEGMENT_LINES)
        .enumerate()
        .map(|(index, chunk)| {
            let built = Segment::build(chunk, index * SEGMENT_LINES + 1, InvalidLines::Reject);
            built.expect("shreds").segment
        })
        .collect();
    let plans = jsonbench_plans();
    let queries = plans.len();
    for (index, plan) in plans.into_iter().chain(extra_plans()).enumerate() {
        let expected = reference::execute(&plan, &lines).expect("the reference runs");
        let actual = exec::execute(&plan, &segments).expect("the executor runs");
        assert!(index >= queries || !expected.rows.is_empty(), "query {index} returns rows");
        assert_eq!(actual, expected, "plan {index}");
    }
}
