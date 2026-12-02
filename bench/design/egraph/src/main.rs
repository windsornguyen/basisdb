//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use egg::*;
use std::collections::{HashMap, HashSet};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

define_language! {
    enum Rel {
        "scan" = Scan(Id),
        "filter" = Filter([Id; 2]),
        "agg" = Aggregate([Id; 2]),
        "sort" = Sort([Id; 2]),
        "limit" = Limit([Id; 2]),
        "project" = Project([Id; 2]),
        "join" = Join([Id; 2]),
        "window" = WindowFn([Id; 2]),
        // Required-engine markers: C(x) = "x, delivered in columnar form", R(x) = "x, in runs form".
        "C" = NeedCol(Id),
        "R" = NeedRuns(Id),
        "runs-scan" = RunsScan(Id),
        "runs-index-range" = RunsIndexRange([Id; 2]),
        "col-scan" = ColScan(Id),
        "col-filter" = ColFilter([Id; 2]),
        "col-agg" = ColAggregate([Id; 2]),
        "col-sort" = ColSort([Id; 2]),
        "col-topk" = ColTopK([Id; 3]),
        "col-limit" = ColLimit([Id; 2]),
        "col-project" = ColProject([Id; 2]),
        "col-join" = ColHashJoin([Id; 2]),
        "cut" = Cut(Id),
        Num(i64),
        Sym(Symbol),
    }
}

#[derive(Debug, Clone, Default)]
struct Stats {
    table_rows: HashMap<Symbol, f64>,
    table_cols_read: HashMap<Symbol, f64>,
    selectivity: HashMap<Symbol, f64>,
    groups: HashMap<Symbol, f64>,
    indexed_columns: HashSet<String>,
    row_width: f64,
    index_row_width: f64,
}

impl Stats {
    fn indexed(&self, pred: Symbol) -> bool {
        let column = pred.as_str().split('=').next().unwrap();
        self.indexed_columns.contains(column)
    }
}

#[derive(Clone)]
struct RelAnalysis {
    stats: Arc<Stats>,
}

#[derive(Debug, Clone)]
struct Info {
    rows: f64,
    sym: Option<Symbol>,
    num: Option<i64>,
}

type G = EGraph<Rel, RelAnalysis>;

fn sym(eg: &G, id: Id) -> Symbol {
    eg[id].data.sym.expect("expected a symbol leaf")
}

impl Analysis<Rel> for RelAnalysis {
    type Data = Info;

    fn make(eg: &mut G, enode: &Rel, _id: Id) -> Info {
        let st = eg.analysis.stats.clone();
        let rows = |i: &Id| eg[*i].data.rows;
        let leaf = |rows: f64| Info { rows, sym: None, num: None };
        match enode {
            Rel::Sym(s) => Info { rows: 0.0, sym: Some(*s), num: None },
            Rel::Num(n) => Info { rows: 0.0, sym: None, num: Some(*n) },
            Rel::Scan(t) | Rel::RunsScan(t) | Rel::ColScan(t) => leaf(st.table_rows[&sym(eg, *t)]),
            Rel::Filter([p, x]) | Rel::ColFilter([p, x]) => leaf(rows(x) * st.selectivity[&sym(eg, *p)]),
            Rel::RunsIndexRange([p, t]) => {
                leaf(st.table_rows[&sym(eg, *t)] * st.selectivity[&sym(eg, *p)])
            }
            Rel::Aggregate([k, x]) | Rel::ColAggregate([k, x]) => {
                leaf(rows(x).min(st.groups[&sym(eg, *k)]))
            }
            Rel::Sort([_, x])
            | Rel::ColSort([_, x])
            | Rel::Project([_, x])
            | Rel::ColProject([_, x])
            | Rel::WindowFn([_, x]) => leaf(rows(x)),
            Rel::Limit([n, x]) | Rel::ColLimit([n, x]) | Rel::ColTopK([n, _, x]) => {
                leaf(rows(x).min(eg[*n].data.num.unwrap() as f64))
            }
            Rel::Join([a, b]) | Rel::ColHashJoin([a, b]) => leaf(rows(a).max(rows(b))),
            Rel::NeedCol(x) | Rel::NeedRuns(x) | Rel::Cut(x) => leaf(rows(x)),
        }
    }

    fn merge(&mut self, to: &mut Info, from: Info) -> DidMerge {
        if from.rows < to.rows {
            to.rows = from.rows;
            return DidMerge(true, false);
        }
        DidMerge(false, from.rows > to.rows)
    }
}

struct PlanCost<'a> {
    eg: &'a G,
}

fn rlog(r: f64) -> f64 {
    r.max(2.0).log2()
}

impl CostFunction<Rel> for PlanCost<'_> {
    type Cost = f64;

    fn cost<C: FnMut(Id) -> f64>(&mut self, enode: &Rel, mut costs: C) -> f64 {
        let eg = self.eg;
        let st = &eg.analysis.stats;
        let rows = |i: &Id| eg[*i].data.rows;
        let table_rows = |t: &Id| st.table_rows[&sym(eg, *t)];
        let own = match enode {
            Rel::Sym(_) | Rel::Num(_) => 0.0,
            Rel::Scan(_)
            | Rel::Filter(_)
            | Rel::Aggregate(_)
            | Rel::Sort(_)
            | Rel::Limit(_)
            | Rel::Project(_)
            | Rel::Join(_)
            | Rel::WindowFn(_)
            | Rel::NeedCol(_)
            | Rel::NeedRuns(_) => f64::INFINITY,
            Rel::RunsScan(t) => table_rows(t) * st.row_width,
            Rel::RunsIndexRange([p, t]) => {
                let n = table_rows(t);
                rlog(n) + n * st.selectivity[&sym(eg, *p)] * st.index_row_width
            }
            Rel::ColScan(t) => table_rows(t) * st.table_cols_read[&sym(eg, *t)],
            Rel::ColFilter([_, x])
            | Rel::ColAggregate([_, x])
            | Rel::ColProject([_, x])
            | Rel::Cut(x) => rows(x),
            Rel::ColSort([_, x]) => rows(x) * rlog(rows(x)),
            Rel::ColTopK([n, _, x]) => rows(x) * rlog(eg[*n].data.num.unwrap() as f64),
            Rel::ColLimit([n, x]) => rows(x).min(eg[*n].data.num.unwrap() as f64),
            Rel::ColHashJoin([a, b]) => rows(a) + rows(b),
        };
        enode.fold(own, |sum, id| sum + costs(id))
    }
}

fn rules() -> Vec<Rewrite<Rel, RelAnalysis>> {
    let indexed = |var: &'static str| {
        let v: Var = var.parse().unwrap();
        move |eg: &mut G, _: Id, s: &Subst| eg.analysis.stats.clone().indexed(sym(eg, s[v]))
    };
    vec![
        rewrite!("col-scan"; "(C (scan ?t))" => "(col-scan ?t)"),
        rewrite!("runs-scan"; "(R (scan ?t))" => "(runs-scan ?t)"),
        rewrite!("runs-index-range"; "(R (filter ?p (scan ?t)))" => "(runs-index-range ?p ?t)"
            if indexed("?p")),
        rewrite!("col-filter"; "(C (filter ?p ?x))" => "(col-filter ?p (C ?x))"),
        rewrite!("col-agg"; "(C (agg ?k ?x))" => "(col-agg ?k (C ?x))"),
        rewrite!("col-sort"; "(C (sort ?k ?x))" => "(col-sort ?k (C ?x))"),
        rewrite!("col-limit"; "(C (limit ?n ?x))" => "(col-limit ?n (C ?x))"),
        rewrite!("col-topk"; "(C (limit ?n (sort ?k ?x)))" => "(col-topk ?n ?k (C ?x))"),
        rewrite!("col-project"; "(C (project ?c ?x))" => "(col-project ?c (C ?x))"),
        rewrite!("col-join"; "(C (join ?a ?b))" => "(col-join (C ?a) (C ?b))"),
        rewrite!("cut"; "(C ?x)" => "(cut (R ?x))"),
    ]
}

struct Outcome {
    cost: f64,
    plan: RecExpr<Rel>,
    nodes: usize,
    classes: usize,
    iterations: usize,
    stop: StopReason,
}

fn optimize(expr: &RecExpr<Rel>, stats: &Arc<Stats>, rules: &[Rewrite<Rel, RelAnalysis>]) -> Outcome {
    optimize_with(expr, stats, rules, 30)
}

fn optimize_with(expr: &RecExpr<Rel>, stats: &Arc<Stats>, rules: &[Rewrite<Rel, RelAnalysis>], iter_limit: usize) -> Outcome {
    let runner: Runner<Rel, RelAnalysis> = Runner::new(RelAnalysis { stats: stats.clone() })
        .with_iter_limit(iter_limit)
        .with_expr(expr)
        .run(rules);
    let extractor = Extractor::new(&runner.egraph, PlanCost { eg: &runner.egraph });
    let (cost, plan) = extractor.find_best(runner.roots[0]);
    Outcome {
        cost,
        plan,
        nodes: runner.egraph.total_number_of_nodes(),
        classes: runner.egraph.number_of_classes(),
        iterations: runner.iterations.len(),
        stop: runner.stop_reason.unwrap(),
    }
}

/// The logical operator under the topmost unresolved engine marker: the node no physical rule covered.
fn unsupported(plan: &RecExpr<Rel>) -> Option<String> {
    plan.as_ref().iter().rev().find_map(|n| match n {
        Rel::NeedCol(x) | Rel::NeedRuns(x) => Some(plan[*x].to_string()),
        _ => None,
    })
}

const N_ROWS: f64 = 1e7;
const ROW_WIDTH: f64 = 20.0;
const QUERY: &str = "(C (limit 3 (sort count_desc (agg kind (filter user=u42 (scan events))))))";

fn query_stats(sel: f64, index: bool, index_row_width: f64) -> Arc<Stats> {
    let mut st = Stats { row_width: ROW_WIDTH, index_row_width, ..Default::default() };
    st.table_rows.insert("events".into(), N_ROWS);
    st.table_cols_read.insert("events".into(), 2.0);
    st.selectivity.insert("user=u42".into(), sel);
    st.groups.insert("kind".into(), 50.0);
    if index {
        st.indexed_columns.insert("user".into());
    }
    Arc::new(st)
}

fn shape(plan: &RecExpr<Rel>) -> String {
    let s = plan.to_string();
    let filter = if s.contains("runs-index-range") { "runs-index-range" } else { "col-filter" };
    let top = if s.contains("col-topk") { "col-topk" } else { "col-sort+limit" };
    format!("filter={filter}, cuts={}, top={top}", s.matches("(cut").count())
}

fn crossover(index_row_width: f64, rules: &[Rewrite<Rel, RelAnalysis>]) {
    let expr: RecExpr<Rel> = QUERY.parse().unwrap();
    let plan_at = |sel: f64, index: bool| optimize(&expr, &query_stats(sel, index, index_row_width), rules);
    println!("\n## crossover, index_row_width={index_row_width}");
    println!("| selectivity | with index: plan | cost | without index: plan | cost |");
    println!("|---|---|---|---|---|");
    let mut points = Vec::new();
    for i in 0..=24 {
        let sel = 10f64.powf(-6.0 + i as f64 * 0.25);
        let a = plan_at(sel, true);
        let b = plan_at(sel, false);
        println!("| {sel:.3e} | {} | {:.4e} | {} | {:.4e} |", shape(&a.plan), a.cost, shape(&b.plan), b.cost);
        points.push((sel, shape(&a.plan)));
    }
    for w in points.windows(2) {
        if w[0].1 != w[1].1 {
            let (mut lo, mut hi) = (w[0].0.ln(), w[1].0.ln());
            for _ in 0..60 {
                let mid = (lo + hi) / 2.0;
                if shape(&plan_at(mid.exp(), true).plan) == w[0].1 { lo = mid } else { hi = mid }
            }
            println!("crossover (with index): {:.6e}  [{} -> {}]", lo.exp(), w[0].1, w[1].1);
        }
    }
    let low = plan_at(1e-6, true);
    println!("plan at 1e-6 with index: {}", low.plan);
    println!("plan at 1e-6 without index: {}", plan_at(1e-6, false).plan);
    println!("plan at 1 with index: {}", plan_at(1.0, true).plan);
}

fn refusal(rules: &[Rewrite<Rel, RelAnalysis>]) {
    println!("\n## refusal");
    let q = "(C (limit 3 (sort count_desc (window kind (filter user=u42 (scan events))))))";
    let expr: RecExpr<Rel> = q.parse().unwrap();
    for index in [true, false] {
        let o = optimize(&expr, &query_stats(1e-6, index, 1.0), rules);
        println!(
            "index={index}: cost={} finite={} stop={:?} unsupported={:?}\n  extracted={}",
            o.cost, o.cost.is_finite(), o.stop, unsupported(&o.plan), o.plan
        );
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn random_stats(rng: &mut Rng) -> Arc<Stats> {
    let mut st = Stats { row_width: ROW_WIDTH, index_row_width: 1.0, ..Default::default() };
    for t in 0..5 {
        st.table_rows.insert(format!("t{t}").into(), 10f64.powf(4.0 + 3.0 * rng.unit()).round());
        st.table_cols_read.insert(format!("t{t}").into(), 3.0);
    }
    for c in 0..10 {
        for v in 0..10 {
            st.selectivity.insert(format!("c{c}=v{v}").into(), 10f64.powf(-6.0 * rng.unit()));
        }
        st.groups.insert(format!("k{c}").into(), 10f64.powf(1.0 + 3.0 * rng.unit()).round());
    }
    for c in 0..4 {
        st.indexed_columns.insert(format!("c{c}"));
    }
    Arc::new(st)
}

fn gen_tree(rng: &mut Rng, budget: usize, out: &mut String) {
    if budget == 1 {
        out.push_str(&format!("(scan t{})", rng.below(5)));
        return;
    }
    if budget >= 3 && rng.below(100) < 12 {
        let left = 1 + rng.below((budget - 2) as u64) as usize;
        out.push_str("(join ");
        gen_tree(rng, left, out);
        out.push(' ');
        gen_tree(rng, budget - 1 - left, out);
        out.push(')');
        return;
    }
    let head = match rng.below(5) {
        0 => format!("(filter c{}=v{} ", rng.below(10), rng.below(10)),
        1 => format!("(agg k{} ", rng.below(10)),
        2 => format!("(sort k{} ", rng.below(10)),
        3 => format!("(limit {} ", 1 + rng.below(1000)),
        _ => format!("(project k{} ", rng.below(10)),
    };
    out.push_str(&head);
    gen_tree(rng, budget - 1, out);
    out.push(')');
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    sorted[((p * sorted.len() as f64).ceil() as usize).saturating_sub(1)]
}

fn search_time(rules: &[Rewrite<Rel, RelAnalysis>], iter_limit: usize) {
    println!("\n## search time, iter_limit={iter_limit} (200 trees per size; build + saturate + extract)");
    println!("| ops | median us | p99 us | max us | median e-nodes | max e-nodes | median classes | max iters | stop reasons | infinite-cost plans |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let stats = random_stats(&mut rng);
    for size in [5usize, 10, 20, 50] {
        let trees: Vec<RecExpr<Rel>> = (0..200)
            .map(|_| {
                let mut s = String::from("(C ");
                gen_tree(&mut rng, size, &mut s);
                s.push(')');
                s.parse().unwrap()
            })
            .collect();
        for t in trees.iter().take(20) {
            black_box(optimize_with(t, &stats, rules, iter_limit));
        }
        let mut us = Vec::new();
        let mut nodes = Vec::new();
        let mut classes = Vec::new();
        let mut iters = 0;
        let mut stops: HashMap<String, usize> = HashMap::new();
        let mut infinite = 0;
        for t in &trees {
            let t0 = Instant::now();
            let o = optimize_with(t, &stats, rules, iter_limit);
            us.push(t0.elapsed().as_secs_f64() * 1e6);
            black_box(&o.plan);
            nodes.push(o.nodes as f64);
            classes.push(o.classes as f64);
            iters = iters.max(o.iterations);
            *stops.entry(format!("{:?}", o.stop)).or_default() += 1;
            infinite += (!o.cost.is_finite()) as usize;
        }
        for v in [&mut us, &mut nodes, &mut classes] {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        }
        println!(
            "| {size} | {:.1} | {:.1} | {:.1} | {} | {} | {} | {iters} | {stops:?} | {infinite} |",
            pct(&us, 0.5), pct(&us, 0.99), us[us.len() - 1],
            pct(&nodes, 0.5), nodes[nodes.len() - 1], pct(&classes, 0.5)
        );
    }
}

fn main() {
    let t0 = Instant::now();
    let rules = rules();
    println!("rule construction: {:.1} us", t0.elapsed().as_secs_f64() * 1e6);
    crossover(1.0, &rules);
    crossover(ROW_WIDTH, &rules);
    refusal(&rules);
    search_time(&rules, 30);
    search_time(&rules, 1000);
}
