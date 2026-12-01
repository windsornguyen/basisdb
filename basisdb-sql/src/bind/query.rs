//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binds a `SELECT` over one table.

use sqlparser::ast::{
    Expr, GroupByExpr, Ident, LimitClause, OrderBy, OrderByExpr, OrderByKind, OrderByOptions,
    OrderBySort, Query, Select, SelectFlavor, SelectItem, SetExpr, TableFactor, TableWithJoins,
    Value, WildcardAdditionalOptions,
};

use super::expr::{Exprs, boolean, column};
use super::{Lookup, column_name, ident_name, reject, table};
use crate::error::{SqlError, unsupported};
use crate::logical::{LAgg, LExpr, LType, Logical, SortKey};

pub(super) fn bind(query: &Query, lookup: Lookup<'_>) -> Result<Logical, SqlError> {
    let Query {
        with,
        body,
        order_by,
        limit_clause,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
        pipe_operators,
    } = query;
    reject(&[
        (with.is_some(), "WITH"),
        (fetch.is_some(), "FETCH"),
        (!locks.is_empty(), "row locking clauses"),
        (for_clause.is_some(), "FOR clauses"),
        (settings.is_some(), "SETTINGS"),
        (format_clause.is_some(), "FORMAT"),
        (!pipe_operators.is_empty(), "pipe operators"),
    ])?;
    let SetExpr::Select(select) = body.as_ref() else {
        return Err(unsupported("set operations, VALUES or nested queries"));
    };
    let mut plan = bind_select(select, order_by.as_ref(), lookup)?;
    let (limit, offset) = limit(limit_clause.as_ref())?;
    if limit.is_some() || offset > 0 {
        plan = Logical::Limit { input: Box::new(plan), limit, offset };
    }
    Ok(plan)
}

fn bind_select(
    select: &Select,
    order_by: Option<&OrderBy>,
    lookup: Lookup<'_>,
) -> Result<Logical, SqlError> {
    check_select(select)?;
    let (table, schema) = scan(&select.from, lookup)?;
    let columns = schema.columns();
    let mut plan = Logical::Scan { table: table.clone() };
    if let Some(pred) = &select.selection {
        let pred = Exprs::row(&columns, "WHERE").bind(pred)?;
        boolean("WHERE", &pred)?;
        plan = Logical::Filter { input: Box::new(plan), pred };
    }
    let mut items = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        items.extend(select_items(item, &columns)?);
    }
    let group = group_keys(&select.group_by, &items, &columns)?;

    let mut aggs = Vec::new();
    let mut exprs = Vec::with_capacity(items.len());
    for (name, item) in &items {
        exprs.push((name.clone(), Exprs::grouped(&columns, &mut aggs).bind(item)?));
    }
    let having = match &select.having {
        Some(pred) => {
            let pred = Exprs::grouped(&columns, &mut aggs).bind(pred)?;
            boolean("HAVING", &pred)?;
            Some(pred)
        }
        None => None,
    };
    let mut sort = Vec::new();
    for item in order_items(order_by)? {
        let target = sort_target(item.expr, &items, &columns, &mut aggs)?;
        sort.push((target, item.desc, item.nulls_first));
    }

    let grouped = !group.is_empty() || !aggs.is_empty() || having.is_some();
    if grouped {
        let regroup = |e: LExpr| regroup(e, &group, &columns, &table);
        for (_, expr) in &mut exprs {
            *expr = regroup(expr.clone())?;
        }
        for (target, _, _) in &mut sort {
            if let SortTarget::Expr(expr) = target {
                *expr = regroup(expr.clone())?;
            }
        }
        let having = having.map(regroup).transpose()?;
        plan = Logical::Aggregate { input: Box::new(plan), group, aggs };
        if let Some(pred) = having {
            plan = Logical::Filter { input: Box::new(plan), pred };
        }
    }
    let keys = sort
        .into_iter()
        .map(|(target, desc, nulls_first)| {
            Ok(SortKey { column: target.column(&exprs)?, desc, nulls_first })
        })
        .collect::<Result<Vec<_>, SqlError>>()?;
    plan = Logical::Project { input: Box::new(plan), exprs };
    if !keys.is_empty() {
        plan = Logical::Sort { input: Box::new(plan), keys };
    }
    Ok(plan)
}

fn check_select(select: &Select) -> Result<(), SqlError> {
    let Select {
        select_token: _,
        optimizer_hints,
        distinct,
        select_modifiers,
        top,
        top_before_distinct: _,
        projection: _,
        exclude,
        into,
        from: _,
        lateral_views,
        prewhere,
        selection: _,
        connect_by,
        group_by: _,
        cluster_by,
        distribute_by,
        sort_by,
        having: _,
        named_window,
        qualify,
        window_before_qualify: _,
        value_table_mode,
        flavor,
    } = select;
    reject(&[
        (!optimizer_hints.is_empty(), "optimizer hints"),
        (distinct.is_some(), "SELECT DISTINCT"),
        (select_modifiers.is_some(), "SELECT modifiers"),
        (top.is_some(), "TOP"),
        (exclude.is_some(), "EXCLUDE"),
        (into.is_some(), "SELECT INTO"),
        (!lateral_views.is_empty(), "LATERAL VIEW"),
        (prewhere.is_some(), "PREWHERE"),
        (!connect_by.is_empty(), "CONNECT BY"),
        (!cluster_by.is_empty(), "CLUSTER BY"),
        (!distribute_by.is_empty(), "DISTRIBUTE BY"),
        (!sort_by.is_empty(), "SORT BY"),
        (!named_window.is_empty(), "WINDOW"),
        (qualify.is_some(), "QUALIFY"),
        (value_table_mode.is_some(), "SELECT AS VALUE"),
        (*flavor != SelectFlavor::Standard, "FROM-first SELECT"),
    ])
}

/// The one table `from` names.
fn scan(
    from: &[TableWithJoins],
    lookup: Lookup<'_>,
) -> Result<(String, crate::catalog::TableSchema), SqlError> {
    let [TableWithJoins { relation, joins }] = from else {
        return Err(unsupported(if from.is_empty() { "SELECT without FROM" } else { "joins" }));
    };
    if !joins.is_empty() {
        return Err(unsupported("joins"));
    }
    let TableFactor::Table {
        name,
        alias,
        args,
        with_hints,
        version,
        with_ordinality,
        partitions,
        json_path,
        sample,
        index_directives,
        inheritance,
    } = relation
    else {
        return Err(unsupported("FROM items other than a table"));
    };
    reject(&[
        (alias.is_some(), "table aliases"),
        (args.is_some(), "table functions"),
        (!with_hints.is_empty(), "table hints"),
        (version.is_some(), "time travel"),
        (*with_ordinality, "WITH ORDINALITY"),
        (!partitions.is_empty(), "PARTITION"),
        (json_path.is_some(), "JSON paths on tables"),
        (sample.is_some(), "TABLESAMPLE"),
        (!index_directives.is_empty(), "index hints"),
        (inheritance.is_some(), "ONLY"),
    ])?;
    table(name, lookup)
}

/// The named expressions one select item stands for. `*` stands for every
/// column of the table, in catalog order.
fn select_items(
    item: &SelectItem,
    columns: &[(String, LType)],
) -> Result<Vec<(String, Expr)>, SqlError> {
    match item {
        SelectItem::UnnamedExpr(expr) => Ok(vec![(column_name(expr), expr.clone())]),
        SelectItem::ExprWithAlias { expr, alias } => Ok(vec![(ident_name(alias), expr.clone())]),
        SelectItem::Wildcard(WildcardAdditionalOptions {
            wildcard_token: _,
            opt_ilike,
            opt_exclude,
            opt_except,
            opt_replace,
            opt_rename,
            opt_alias,
        }) => {
            reject(&[
                (opt_ilike.is_some(), "SELECT * ILIKE"),
                (opt_exclude.is_some(), "SELECT * EXCLUDE"),
                (opt_except.is_some(), "SELECT * EXCEPT"),
                (opt_replace.is_some(), "SELECT * REPLACE"),
                (opt_rename.is_some(), "SELECT * RENAME"),
                (opt_alias.is_some(), "an alias on SELECT *"),
            ])?;
            Ok(columns
                .iter()
                .map(|(name, _)| (name.clone(), Expr::Identifier(Ident::with_quote('"', name))))
                .collect())
        }
        SelectItem::QualifiedWildcard(..) => Err(unsupported("qualified wildcards")),
        SelectItem::ExprWithAliases { .. } => Err(unsupported("multiple aliases")),
    }
}

/// Postgres resolves a bare GROUP BY name to an input column first, then to an
/// output alias.
fn group_keys(
    group_by: &GroupByExpr,
    items: &[(String, Expr)],
    columns: &[(String, LType)],
) -> Result<Vec<LExpr>, SqlError> {
    let GroupByExpr::Expressions(keys, modifiers) = group_by else {
        return Err(unsupported("GROUP BY ALL"));
    };
    if !modifiers.is_empty() {
        return Err(unsupported("GROUP BY modifiers"));
    }
    let mut row = Exprs::row(columns, "GROUP BY");
    keys.iter()
        .map(|key| match key {
            Expr::Value(_) => Err(unsupported("GROUP BY position")),
            Expr::Identifier(id) if column(columns, id).is_err() => match alias(id, items) {
                Some(item) => row.bind(item),
                None => row.bind(key),
            },
            _ => row.bind(key),
        })
        .collect()
}

struct OrderItem<'a> {
    expr: &'a Expr,
    desc: bool,
    nulls_first: bool,
}

/// Postgres sorts nulls as larger than every value unless told otherwise.
fn order_items(order_by: Option<&OrderBy>) -> Result<Vec<OrderItem<'_>>, SqlError> {
    let Some(OrderBy { kind, interpolate }) = order_by else {
        return Ok(Vec::new());
    };
    let OrderByKind::Expressions(items) = kind else {
        return Err(unsupported("ORDER BY ALL"));
    };
    reject(&[(interpolate.is_some(), "INTERPOLATE")])?;
    items
        .iter()
        .map(|OrderByExpr { expr, options: OrderByOptions { sort, nulls_first }, with_fill }| {
            reject(&[(with_fill.is_some(), "WITH FILL")])?;
            let desc = match sort {
                None | Some(OrderBySort::Asc) => false,
                Some(OrderBySort::Desc) => true,
                Some(_) => return Err(unsupported("ORDER BY USING")),
            };
            Ok(OrderItem { expr, desc, nulls_first: nulls_first.unwrap_or(desc) })
        })
        .collect()
}

enum SortTarget {
    Alias(usize),
    Expr(LExpr),
}

impl SortTarget {
    fn column(&self, exprs: &[(String, LExpr)]) -> Result<usize, SqlError> {
        match self {
            Self::Alias(column) => Ok(*column),
            Self::Expr(expr) => exprs
                .iter()
                .position(|(_, e)| e == expr)
                .ok_or_else(|| unsupported("ORDER BY an expression outside the select list")),
        }
    }
}

/// Postgres resolves a bare ORDER BY name to an output alias first.
fn sort_target(
    expr: &Expr,
    items: &[(String, Expr)],
    columns: &[(String, LType)],
    aggs: &mut Vec<LAgg>,
) -> Result<SortTarget, SqlError> {
    match expr {
        Expr::Value(_) => Err(unsupported("ORDER BY position")),
        Expr::Identifier(id) => match items.iter().position(|(n, _)| *n == ident_name(id)) {
            Some(column) => Ok(SortTarget::Alias(column)),
            None => Exprs::grouped(columns, aggs).bind(expr).map(SortTarget::Expr),
        },
        _ => Exprs::grouped(columns, aggs).bind(expr).map(SortTarget::Expr),
    }
}

fn alias<'a>(id: &Ident, items: &'a [(String, Expr)]) -> Option<&'a Expr> {
    let name = ident_name(id);
    items.iter().find(|(n, _)| *n == name).map(|(_, e)| e)
}

/// Rewrites a select expression over the aggregate's output: group keys become
/// its first columns and aggregate slots its last.
fn regroup(
    expr: LExpr,
    group: &[LExpr],
    columns: &[(String, LType)],
    table: &str,
) -> Result<LExpr, SqlError> {
    if let Some(index) = group.iter().position(|g| *g == expr) {
        return Ok(LExpr::Column { index, ty: expr.ty() });
    }
    match expr {
        LExpr::Column { index, ty } if index >= columns.len() => {
            Ok(LExpr::Column { index: group.len() + index - columns.len(), ty })
        }
        LExpr::Column { index, .. } => {
            Err(SqlError::Ungrouped(format!("{table}.{}", columns[index].0)))
        }
        other => other.try_map_children(|child| regroup(child, group, columns, table)),
    }
}

fn number(expr: &Expr, clause: &str) -> Result<u64, SqlError> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::Number(n, false) => n.parse().map_err(|_| unsupported(format!("{clause} {n}"))),
            _ => Err(unsupported(format!("{clause} other than a number"))),
        },
        _ => Err(unsupported(format!("{clause} other than a number"))),
    }
}

fn limit(clause: Option<&LimitClause>) -> Result<(Option<u64>, u64), SqlError> {
    match clause {
        None => Ok((None, 0)),
        Some(LimitClause::LimitOffset { limit, offset, limit_by }) if limit_by.is_empty() => {
            let limit = limit.as_ref().map(|e| number(e, "LIMIT")).transpose()?;
            let offset = match offset {
                None => 0,
                Some(offset) => number(&offset.value, "OFFSET")?,
            };
            Ok((limit, offset))
        }
        Some(_) => Err(unsupported("LIMIT BY and MySQL LIMIT offsets")),
    }
}
