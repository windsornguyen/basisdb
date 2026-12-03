//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Generates SQL statements whose meaning Postgres, SQLite and BasisDB agree
//! on, so any difference in their answers is a bug.
//!
//! Every expression is typed as it is built, so every statement is valid. The
//! generator steers clear of what the three define differently: integer
//! overflow, division, collations other than bytewise, and nulls ordered by
//! default rather than by an explicit `NULLS FIRST` or `NULLS LAST`. Values
//! come from a small domain, so keys collide and predicates both match and
//! miss.

/// Where the generator's choices come from: a seeded random stream, or a
/// property test's draws.
pub trait Source {
    /// A uniform choice in `0..n`, for `n > 0`.
    fn below(&mut self, n: usize) -> usize;

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

impl<R: rand::Rng> Source for R {
    fn below(&mut self, n: usize) -> usize {
        rand::RngExt::random_range(self, 0..n)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Int,
    Text,
    Bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub ty: Ty,
    pub not_null: bool,
}

/// A table the generator believes exists. Column 0 is the primary key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Create(Table),
    Drop(String),
    Write,
    /// The type of each output column, and whether the rows come in one
    /// order every engine must match.
    Query {
        types: Vec<Ty>,
        ordered: bool,
    },
}

/// One statement, in each dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    pub postgres: String,
    pub sqlite: String,
    pub kind: Kind,
}

/// The tables that exist, as the oracle has confirmed them.
#[derive(Debug, Clone)]
pub struct Schema {
    prefix: String,
    tables: Vec<Table>,
}

const MAX_TABLES: usize = 3;
const MAX_COLUMNS: usize = 4;
const INTS: [i64; 7] = [-3, -2, -1, 0, 1, 2, 3];
const TEXTS: [&str; 6] = ["", "a", "b", "ab", "bc", "z"];
const TYPES: [Ty; 3] = [Ty::Int, Ty::Text, Ty::Bool];
const COMPARISONS: [&str; 6] = ["=", "<>", "<", "<=", ">", ">="];

impl Schema {
    /// Tables are named `<prefix>0` to `<prefix>2`.
    pub fn new(prefix: &str) -> Self {
        Self { prefix: prefix.to_owned(), tables: Vec::new() }
    }

    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// Records a statement the oracle ran without error.
    pub fn apply(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            Kind::Create(table) => self.tables.push(table.clone()),
            Kind::Drop(name) => self.tables.retain(|t| t.name != *name),
            Kind::Write | Kind::Query { .. } => {}
        }
    }

    pub fn statement(&self, src: &mut impl Source) -> Stmt {
        if self.tables.is_empty() || (self.tables.len() < MAX_TABLES && src.chance(1, 12)) {
            return self.create(src);
        }
        let table = src.pick(&self.tables).clone();
        match src.below(20) {
            0 => draw_drop(&table.name),
            1..=6 => draw_insert(src, &table),
            7..=9 => draw_update(src, &table),
            10..=11 => draw_delete(src, &table),
            _ => draw_query(src, &table),
        }
    }

    /// Sometimes a name already taken, which every engine must refuse.
    fn create(&self, src: &mut impl Source) -> Stmt {
        let name = format!("{}{}", self.prefix, src.below(MAX_TABLES));
        let mut columns =
            vec![Column { name: "c0".into(), ty: *src.pick(&[Ty::Int, Ty::Text]), not_null: true }];
        for i in 1..=src.below(MAX_COLUMNS) {
            columns.push(Column {
                name: format!("c{i}"),
                ty: *src.pick(&TYPES),
                not_null: src.chance(1, 4),
            });
        }
        let ddl = |types: fn(Ty) -> &'static str, suffix: &str| {
            let defs: Vec<String> = columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let constraint = match (i, c.not_null) {
                        (0, _) => " NOT NULL PRIMARY KEY",
                        (_, true) => " NOT NULL",
                        (_, false) => "",
                    };
                    format!("{} {}{constraint}", c.name, types(c.ty))
                })
                .collect();
            format!("CREATE TABLE {name} ({}){suffix}", defs.join(", "))
        };
        Stmt {
            postgres: ddl(name_postgres_type, ""),
            // STRICT makes SQLite enforce column types. A primary key still needs NOT NULL there.
            sqlite: ddl(name_sqlite_type, " STRICT"),
            kind: Kind::Create(Table { name, columns }),
        }
    }
}

fn name_postgres_type(ty: Ty) -> &'static str {
    match ty {
        Ty::Int => "BIGINT",
        Ty::Text => "TEXT",
        Ty::Bool => "BOOLEAN",
    }
}

/// `INT`, not `INTEGER`: an `INTEGER PRIMARY KEY` is SQLite's rowid, which
/// fills in a NULL key instead of refusing it.
fn name_sqlite_type(ty: Ty) -> &'static str {
    match ty {
        Ty::Int | Ty::Bool => "INT",
        Ty::Text => "TEXT",
    }
}

/// Appends one clause to a statement being built.
fn push_clause(sql: &mut String, text: std::fmt::Arguments<'_>) {
    sql.push_str(&text.to_string());
}

fn both_dialects(sql: String, kind: Kind) -> Stmt {
    Stmt { sqlite: sql.clone(), postgres: sql, kind }
}

fn draw_drop(name: &str) -> Stmt {
    both_dialects(format!("DROP TABLE {name}"), Kind::Drop(name.to_owned()))
}

fn draw_literal(src: &mut impl Source, ty: Ty) -> String {
    match ty {
        Ty::Int => src.pick(&INTS).to_string(),
        Ty::Text => format!("'{}'", src.pick(&TEXTS)),
        Ty::Bool => (*src.pick(&["TRUE", "FALSE"])).to_owned(),
    }
}

/// A value for `column`. NOT NULL columns still get the odd NULL, which every
/// engine must refuse.
fn draw_value(src: &mut impl Source, column: &Column) -> String {
    let null = if column.not_null { src.chance(1, 20) } else { src.chance(1, 5) };
    if null { "NULL".into() } else { draw_literal(src, column.ty) }
}

fn draw_insert(src: &mut impl Source, table: &Table) -> Stmt {
    let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
    let rows: Vec<String> = (0..=src.below(4))
        .map(|_| {
            let values: Vec<String> = table.columns.iter().map(|c| draw_value(src, c)).collect();
            format!("({})", values.join(", "))
        })
        .collect();
    both_dialects(
        format!("INSERT INTO {} ({}) VALUES {}", table.name, names.join(", "), rows.join(", ")),
        Kind::Write,
    )
}

/// An assignment that cannot overflow however often it repeats: a literal,
/// the column plus a literal, or a choice between them.
fn draw_assignment(src: &mut impl Source, table: &Table, column: &Column) -> String {
    match (column.ty, src.below(4)) {
        (Ty::Int, 0) => format!("({} + {})", column.name, src.pick(&INTS)),
        (_, 1) => format!(
            "CASE WHEN {} THEN {} ELSE {} END",
            draw_predicate(src, table, 1),
            draw_literal(src, column.ty),
            column.name
        ),
        (_, 2) => draw_value(src, column),
        _ => draw_literal(src, column.ty),
    }
}

fn draw_update(src: &mut impl Source, table: &Table) -> Stmt {
    let targets: Vec<&Column> = table.columns.iter().skip(1).filter(|_| src.chance(1, 2)).collect();
    let Some(first) = table.columns.get(1) else {
        return draw_delete(src, table);
    };
    let targets = if targets.is_empty() { vec![first] } else { targets };
    let sets: Vec<String> = targets
        .iter()
        .map(|c| format!("{} = {}", c.name, draw_assignment(src, table, c)))
        .collect();
    let filter = draw_where_clause(src, table);
    both_dialects(format!("UPDATE {} SET {}{filter}", table.name, sets.join(", ")), Kind::Write)
}

fn draw_delete(src: &mut impl Source, table: &Table) -> Stmt {
    let filter = draw_where_clause(src, table);
    both_dialects(format!("DELETE FROM {}{filter}", table.name), Kind::Write)
}

fn draw_where_clause(src: &mut impl Source, table: &Table) -> String {
    if src.chance(1, 5) {
        return String::new();
    }
    // Pin the primary key half the time, so point reads and writes get exercised.
    let pred =
        if src.chance(1, 2) { draw_pinned(src, table) } else { draw_predicate(src, table, 2) };
    format!(" WHERE {pred}")
}

fn draw_pinned(src: &mut impl Source, table: &Table) -> String {
    let pk = &table.columns[0];
    let keys: Vec<String> = (0..=src.below(3)).map(|_| draw_literal(src, pk.ty)).collect();
    let pin = match keys.as_slice() {
        [one] => format!("({} = {one})", pk.name),
        many => format!("({} IN ({}))", pk.name, many.join(", ")),
    };
    if src.chance(1, 2) { format!("({pin} AND {})", draw_predicate(src, table, 1)) } else { pin }
}

fn filter_columns(table: &Table, ty: Ty) -> Vec<&Column> {
    table.columns.iter().filter(|c| c.ty == ty).collect()
}

/// An expression of type `ty`, at most `depth` operators deep. Bare NULLs
/// stay out of arithmetic, where Postgres cannot type them.
fn draw_expr(src: &mut impl Source, table: &Table, ty: Ty, depth: usize) -> String {
    if ty == Ty::Bool {
        return if depth == 0 {
            draw_leaf(src, table, ty)
        } else {
            draw_predicate(src, table, depth)
        };
    }
    if depth == 0 || ty == Ty::Text || src.chance(1, 3) {
        return draw_leaf(src, table, ty);
    }
    match src.below(5) {
        0 => format!(
            "({} + {})",
            draw_expr(src, table, ty, depth - 1),
            draw_expr(src, table, ty, depth - 1)
        ),
        1 => format!(
            "({} - {})",
            draw_expr(src, table, ty, depth - 1),
            draw_expr(src, table, ty, depth - 1)
        ),
        2 => format!("({} * {})", draw_leaf(src, table, ty), draw_leaf(src, table, ty)),
        // Parenthesized, since `--` would start a comment.
        3 => format!("(-({}))", draw_leaf(src, table, ty)),
        _ => format!(
            "CASE WHEN {} THEN {} ELSE {} END",
            draw_predicate(src, table, depth - 1),
            draw_expr(src, table, ty, depth - 1),
            if src.chance(1, 4) { "NULL".into() } else { draw_expr(src, table, ty, depth - 1) },
        ),
    }
}

/// A column of type `ty` or a literal.
fn draw_leaf(src: &mut impl Source, table: &Table, ty: Ty) -> String {
    let columns = filter_columns(table, ty);
    if !columns.is_empty() && src.chance(2, 3) {
        src.pick(&columns).name.clone()
    } else {
        draw_literal(src, ty)
    }
}

fn draw_predicate(src: &mut impl Source, table: &Table, depth: usize) -> String {
    let bools = filter_columns(table, Ty::Bool);
    if depth == 0 {
        return match src.below(3) {
            0 if !bools.is_empty() => src.pick(&bools).name.clone(),
            _ => draw_comparison(src, table, 0),
        };
    }
    match src.below(7) {
        0 => format!(
            "({} AND {})",
            draw_predicate(src, table, depth - 1),
            draw_predicate(src, table, depth - 1)
        ),
        1 => format!(
            "({} OR {})",
            draw_predicate(src, table, depth - 1),
            draw_predicate(src, table, depth - 1)
        ),
        2 => format!("(NOT {})", draw_predicate(src, table, depth - 1)),
        3 => {
            let column = src.pick(&table.columns);
            let not = if src.chance(1, 2) { "NOT " } else { "" };
            format!("({} IS {not}NULL)", column.name)
        }
        4 => {
            let column = src.pick(&table.columns);
            let items: Vec<String> = (0..=src.below(2))
                .map(
                    |_| if src.chance(1, 6) { "NULL".into() } else { draw_literal(src, column.ty) },
                )
                .collect();
            format!("({} IN ({}))", column.name, items.join(", "))
        }
        _ => draw_comparison(src, table, depth - 1),
    }
}

fn draw_comparison(src: &mut impl Source, table: &Table, depth: usize) -> String {
    let ty = src.pick(&table.columns).ty;
    let op = src.pick(&COMPARISONS);
    format!("({} {op} {})", draw_expr(src, table, ty, depth), draw_expr(src, table, ty, depth))
}

/// One sort key in each dialect. SQLite places nulls opposite to Postgres
/// by default, so it always gets the placement spelled out, while the
/// Postgres text leaves out a placement that is Postgres's default.
fn draw_order(src: &mut impl Source, alias: &str) -> (String, String) {
    let desc = src.chance(1, 2);
    let nulls_first = src.chance(1, 2);
    let dir = if desc { " DESC" } else { "" };
    let nulls = if nulls_first { " NULLS FIRST" } else { " NULLS LAST" };
    let postgres = if nulls_first == desc { "" } else { nulls };
    (format!("{alias}{dir}{postgres}"), format!("{alias}{dir}{nulls}"))
}

/// A query whose ORDER BY differs between dialects.
fn draw_ordered(head: &str, keys: Vec<(String, String)>, tail: &str, types: Vec<Ty>) -> Stmt {
    let (postgres, sqlite): (Vec<String>, Vec<String>) = keys.into_iter().unzip();
    Stmt {
        postgres: format!("{head} ORDER BY {}{tail}", postgres.join(", ")),
        sqlite: format!("{head} ORDER BY {}{tail}", sqlite.join(", ")),
        kind: Kind::Query { types, ordered: true },
    }
}

/// LIMIT and OFFSET come only with an order every engine shares.
fn draw_limit(src: &mut impl Source) -> String {
    match src.below(3) {
        0 => format!(" LIMIT {}", src.below(4)),
        1 => format!(" LIMIT {} OFFSET {}", src.below(4), src.below(3)),
        _ => String::new(),
    }
}

fn draw_query(src: &mut impl Source, table: &Table) -> Stmt {
    if src.chance(1, 3) { draw_grouped(src, table) } else { draw_plain(src, table) }
}

/// Ordered queries select the primary key first and sort by it last, so
/// ties never leave the order to the engine.
fn draw_plain(src: &mut impl Source, table: &Table) -> Stmt {
    let ordered = src.chance(1, 2);
    let mut items: Vec<(String, Ty)> = Vec::new();
    if ordered {
        items.push(("c0".into(), table.columns[0].ty));
    }
    for _ in 0..=src.below(3) {
        let ty = *src.pick(&TYPES);
        items.push((draw_expr(src, table, ty, 1), ty));
    }
    let select: Vec<String> =
        items.iter().enumerate().map(|(i, (e, _))| format!("{e} AS o{i}")).collect();
    let mut sql = format!("SELECT {} FROM {}", select.join(", "), table.name);
    if src.chance(2, 3) {
        push_clause(
            &mut sql,
            format_args!(
                " WHERE {}",
                if src.chance(1, 3) {
                    draw_pinned(src, table)
                } else {
                    draw_predicate(src, table, 2)
                }
            ),
        );
    }
    let types = items.into_iter().map(|(_, ty)| ty).collect();
    if !ordered {
        return both_dialects(sql, Kind::Query { types, ordered });
    }
    let mut keys = Vec::new();
    for i in 1..types.len() {
        if src.chance(1, 2) {
            keys.push(draw_order(src, &format!("o{i}")));
        }
    }
    keys.push(draw_order(src, "o0"));
    let tail = draw_limit(src);
    draw_ordered(&sql, keys, &tail, types)
}

/// Group keys come first in the select list. Sorting by every key orders
/// the groups completely.
fn draw_grouped(src: &mut impl Source, table: &Table) -> Stmt {
    let mut keys: Vec<&Column> = Vec::new();
    for column in &table.columns {
        if keys.len() < 2 && src.chance(1, 3) {
            keys.push(column);
        }
    }
    let ints = filter_columns(table, Ty::Int);
    let ordered_cols: Vec<&Column> = table.columns.iter().filter(|c| c.ty != Ty::Bool).collect();
    let mut items: Vec<(String, Ty)> = keys.iter().map(|c| (c.name.clone(), c.ty)).collect();
    for _ in 0..=src.below(2) {
        let item = match src.below(5) {
            0 => ("count(*)".into(), Ty::Int),
            1 => (format!("count({})", src.pick(&table.columns).name), Ty::Int),
            2 if !ints.is_empty() => {
                (format!("sum({})", draw_expr(src, table, Ty::Int, 1)), Ty::Int)
            }
            3 => {
                let c = src.pick(&ordered_cols);
                (format!("min({})", c.name), c.ty)
            }
            _ => {
                let c = src.pick(&ordered_cols);
                (format!("max({})", c.name), c.ty)
            }
        };
        items.push(item);
    }
    let select: Vec<String> =
        items.iter().enumerate().map(|(i, (e, _))| format!("{e} AS o{i}")).collect();
    let mut sql = format!("SELECT {} FROM {}", select.join(", "), table.name);
    if src.chance(1, 2) {
        push_clause(&mut sql, format_args!(" WHERE {}", draw_predicate(src, table, 1)));
    }
    if !keys.is_empty() {
        let names: Vec<&str> = keys.iter().map(|c| c.name.as_str()).collect();
        push_clause(&mut sql, format_args!(" GROUP BY {}", names.join(", ")));
        if src.chance(1, 3) {
            push_clause(&mut sql, format_args!(" HAVING (count(*) > {})", src.below(3)));
        }
    }
    let types = items.into_iter().map(|(_, ty)| ty).collect();
    // Without group keys there is one row, which needs no order.
    if keys.is_empty() || src.chance(1, 2) {
        return both_dialects(sql, Kind::Query { types, ordered: keys.is_empty() });
    }
    let order = (0..keys.len()).map(|i| draw_order(src, &format!("o{i}"))).collect();
    let tail = draw_limit(src);
    draw_ordered(&sql, order, &tail, types)
}
