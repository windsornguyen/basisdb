//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The five `JSONBench` queries (`github.com/ClickHouse/JSONBench`) as plans,
//! following the `PostgreSQL` text, so a SQL frontend lowers to these exactly.
//!
//! Timestamps stay unix microseconds: Q4's `first_post_ts` is an `i64`, and
//! Q5's `activity_span` is whole milliseconds.

use crate::plan::{Agg, Expr, Out, Plan, Scalar};

const POST: &str = "app.bsky.feed.post";
const MICROS_PER_MILLI: i64 = 1000;

/// Q1 to Q5, in order.
pub fn jsonbench_plans() -> Vec<Plan> {
    vec![q1(), q2(), q3(), q4(), q5()]
}

fn path(keys: &[&str]) -> Expr {
    Expr::Path(keys.iter().map(ToString::to_string).collect())
}

fn text(value: &str) -> Scalar {
    Scalar::Str(value.to_owned())
}

fn equals(keys: &[&str], value: &str) -> Expr {
    Expr::Eq(Box::new(path(keys)), Box::new(Expr::Lit(text(value))))
}

fn collection() -> Expr {
    path(&["commit", "collection"])
}

fn time_us() -> Expr {
    Expr::CastInt(Box::new(path(&["time_us"])))
}

fn created_commits(mut terms: Vec<Expr>) -> Expr {
    let mut all = vec![equals(&["kind"], "commit"), equals(&["commit", "operation"], "create")];
    all.append(&mut terms);
    Expr::And(all)
}

fn column(name: &str, out: Out) -> (String, Out) {
    (name.to_owned(), out)
}

fn q1() -> Plan {
    Plan {
        filter: None,
        group_by: vec![collection()],
        aggs: vec![Agg::CountStar],
        output: vec![column("event", Out::Group(0)), column("count", Out::Agg(0))],
        order_by: vec![(1, true)],
        limit: None,
    }
}

fn q2() -> Plan {
    Plan {
        filter: Some(created_commits(Vec::new())),
        group_by: vec![collection()],
        aggs: vec![Agg::CountStar, Agg::CountDistinct(path(&["did"]))],
        output: vec![
            column("event", Out::Group(0)),
            column("count", Out::Agg(0)),
            column("users", Out::Agg(1)),
        ],
        order_by: vec![(1, true)],
        limit: None,
    }
}

fn q3() -> Plan {
    let collections = ["app.bsky.feed.post", "app.bsky.feed.repost", "app.bsky.feed.like"];
    Plan {
        filter: Some(created_commits(vec![Expr::In(
            Box::new(collection()),
            collections.iter().map(|value| text(value)).collect(),
        )])),
        group_by: vec![collection(), Expr::HourOfMicros(Box::new(time_us()))],
        aggs: vec![Agg::CountStar],
        output: vec![
            column("event", Out::Group(0)),
            column("hour_of_day", Out::Group(1)),
            column("count", Out::Agg(0)),
        ],
        order_by: vec![(1, false), (0, false)],
        limit: None,
    }
}

fn q4() -> Plan {
    Plan {
        filter: Some(created_commits(vec![equals(&["commit", "collection"], POST)])),
        group_by: vec![path(&["did"])],
        aggs: vec![Agg::Min(time_us())],
        output: vec![column("user_id", Out::Group(0)), column("first_post_ts", Out::Agg(0))],
        order_by: vec![(1, false)],
        limit: Some(3),
    }
}

fn q5() -> Plan {
    let span = Out::Sub(Box::new(Out::Agg(0)), Box::new(Out::Agg(1)));
    Plan {
        filter: Some(created_commits(vec![equals(&["commit", "collection"], POST)])),
        group_by: vec![path(&["did"])],
        aggs: vec![Agg::Max(time_us()), Agg::Min(time_us())],
        output: vec![
            column("user_id", Out::Group(0)),
            column("activity_span", Out::DivInt(Box::new(span), MICROS_PER_MILLI)),
        ],
        order_by: vec![(1, true)],
        limit: Some(3),
    }
}
