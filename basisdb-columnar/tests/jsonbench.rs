//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The columnar executor returns exactly what the reference interpreter
//! returns, value for value with no float tolerance.
//!
//! The corpus is shredded into segment files of 70,000 rows and read back
//! with each plan's projection, so a file holds two record batches that
//! share its dictionaries, and the files have different dictionaries. Each
//! plan runs on the segments `read_table` returns and as `execute_table`
//! scans the files. Besides the five `JSONBench` plans, the cases cover what
//! those plans do not reach. A path with values of four types is read
//! untyped, typed and cast. Comparisons use integer, float and boolean
//! literals, and `In` mixed items. Plans group by a computed boolean and take
//! the first groups by a `min` or `max`, over an input with nulls among the
//! selected rows and without. Projections return rows: fields under a filter
//! in document order, a mixed-type field ordered with ties across morsels and
//! segments, and whole and partial documents rebuilt from their columns.

#![allow(clippy::expect_used, reason = "a failed expectation is a failed test")]

mod common;

use basisdb_columnar::exec;
use basisdb_columnar::jsonbench::jsonbench_plans;
use basisdb_columnar::plan::{Agg, Expr, Out, Plan, Scalar};
use basisdb_columnar::reference;
use basisdb_columnar::segment::{InvalidLines, Segment};
use basisdb_columnar::store::{Catalog, SegmentEntry, read_table, write_catalog, write_segment};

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

/// The first `limit` groups by their one aggregate, the shape whose batches
/// a threshold may skip.
fn top(group_by: Expr, agg: Agg, descending: bool, limit: usize) -> Plan {
    Plan {
        order_by: vec![(1, descending)],
        limit: Some(limit),
        ..grouped(vec![group_by], vec![agg], None)
    }
}

fn extra_plans() -> Vec<Plan> {
    let casted = Expr::CastInt(Box::new(path(&["time_us"])));
    vec![
        top(path(&["did"]), Agg::Max(casted.clone()), true, 3),
        top(path(&["kind"]), Agg::Min(casted.clone()), false, 2),
        top(path(&["did"]), Agg::Min(value()), false, 4),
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

fn projected(output: Vec<(&str, Out)>, filter: Option<Expr>) -> Plan {
    let output = output.into_iter().map(|(name, out)| (name.to_owned(), out)).collect();
    Plan { filter, group_by: vec![], aggs: vec![], output, order_by: vec![], limit: None }
}

fn projections() -> Vec<Plan> {
    let row = |expr| Out::Expr(expr);
    let micros = || row(Expr::CastInt(Box::new(path(&["time_us"]))));
    let identity = eq(path(&["kind"]), Scalar::Str("identity".into()));
    let fields = projected(
        vec![
            ("did", row(path(&["did"]))),
            ("seq", row(path(&["identity", "seq"]))),
            ("ms", Out::DivInt(Box::new(Out::Sub(Box::new(micros()), Box::new(micros()))), 1000)),
        ],
        Some(identity),
    );
    let ordered = Plan {
        order_by: vec![(0, true)],
        limit: Some(10),
        ..projected(
            vec![
                ("value", row(value())),
                ("did", row(path(&["did"]))),
                ("record", Out::Document(vec!["commit".into(), "record".into()])),
            ],
            None,
        )
    };
    let documents =
        Plan { limit: Some(5), ..projected(vec![("data", Out::Document(vec![]))], None) };
    let late = Plan {
        limit: Some(5),
        ..projected(
            vec![("langs", Out::Document(vec!["commit".into(), "record".into(), "langs".into()]))],
            Some(eq(path(&["commit", "operation"]), Scalar::Str("update".into()))),
        )
    };
    vec![fields, ordered, documents, late]
}

/// Writes the corpus as a table of segment files.
fn write_table(lines: &[String], dir: &std::path::Path) {
    let mut catalog = Catalog::default();
    for (index, chunk) in lines.chunks(SEGMENT_LINES).enumerate() {
        let built = Segment::build(chunk, index * SEGMENT_LINES + 1, InvalidLines::Reject);
        let file = format!("segment-{index:06}.arrow");
        write_segment(&built.expect("shreds").segment, &dir.join(&file)).expect("writes");
        catalog.segments.push(SegmentEntry { file, rows: chunk.len() });
    }
    write_catalog(dir, &catalog).expect("writes the catalog");
}

#[test]
fn matches_reference() {
    let lines = common::corpus();
    let dir = tempfile::tempdir().expect("a temporary directory");
    write_table(&lines, dir.path());
    let plans = jsonbench_plans();
    let extra = plans.len()..plans.len() + extra_plans().len();
    for (index, plan) in plans.into_iter().chain(extra_plans()).chain(projections()).enumerate() {
        let segments = read_table(dir.path(), plan.paths().as_deref()).expect("reads the table");
        let expected = reference::execute(&plan, &lines).expect("the reference runs");
        let actual = exec::execute(&plan, &segments).expect("the executor runs");
        let scanned = exec::execute_table(&plan, dir.path()).expect("the executor scans");
        assert!(extra.contains(&index) || !expected.rows.is_empty(), "plan {index} returns rows");
        assert_eq!(actual, expected, "plan {index}");
        assert_eq!(scanned, expected, "plan {index} scanned from files");
    }
}
