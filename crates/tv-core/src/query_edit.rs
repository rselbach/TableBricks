use std::collections::HashMap;

use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, InTarget, ObjectName,
    ObjectNamePart, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor,
    WildcardAdditionalOptions,
};
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use crate::connection::DbEngine;
use crate::engine::{ColumnMeta, DbObjectKind, ForeignKeyRef, QueryEditTarget, TableTransactionSupport};

/// One item in the `SELECT` projection list of a single-table query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectedSelectItem {
    /// `*` or `table.*` / `alias.*` expanding to all columns of the target table.
    Wildcard,
    /// Direct column reference (optionally aliased in the `SELECT` list).
    Column(String),
    /// Computed expression, literal, or non-table reference.
    Computed,
}

/// Structural summary of a simple single-table `SELECT` statement eligible for result editing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditableSelectInfo {
    pub schema: Option<String>,
    pub table: String,
    pub table_alias: Option<String>,
    pub projections: Vec<ProjectedSelectItem>,
}

/// Analyzes `sql` to determine whether it is a simple single-table `SELECT` whose rows correspond
/// 1:1 with rows of one relation (no CTEs, set operations, joins, `DISTINCT`, `GROUP BY`, `HAVING`,
/// `QUALIFY`, aggregates, window functions, or set-returning projections).
pub fn analyze_editable_select_sql(engine: DbEngine, sql: &str) -> Option<EditableSelectInfo> {
    let trimmed = crate::sql::trim_sql_whitespace_for_engine(engine, sql);
    if trimmed.is_empty() {
        return None;
    }

    let statements = match engine {
        DbEngine::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, trimmed).ok()?,
        DbEngine::Mysql => Parser::parse_sql(&MySqlDialect {}, trimmed).ok()?,
        DbEngine::Sqlite => Parser::parse_sql(&SQLiteDialect {}, trimmed).ok()?,
    };
    if statements.len() != 1 {
        return None;
    }

    let Statement::Query(query) = &statements[0] else {
        return None;
    };
    if query.with.is_some() {
        return None;
    }
    let SetExpr::Select(sel) = query.body.as_ref() else {
        return None;
    };
    if sel.distinct.is_some()
        || sel.into.is_some()
        || sel.having.is_some()
        || sel.qualify.is_some()
        || !sel.lateral_views.is_empty()
        || !sel.cluster_by.is_empty()
        || !sel.distribute_by.is_empty()
        || !sel.named_window.is_empty()
        || sel.projection.is_empty()
    {
        return None;
    }
    match &sel.group_by {
        GroupByExpr::All(_) => return None,
        GroupByExpr::Expressions(exprs, _) if !exprs.is_empty() => return None,
        GroupByExpr::Expressions(_, _) => {}
    }

    if sel.from.len() != 1 || !sel.from[0].joins.is_empty() {
        return None;
    }

    let TableFactor::Table {
        name,
        alias,
        args,
        sample,
        partitions,
        ..
    } = &sel.from[0].relation
    else {
        return None;
    };
    if args.is_some() || sample.is_some() || !partitions.is_empty() {
        return None;
    }

    let (schema, table) = extract_schema_and_table(name)?;
    let table_alias = alias.as_ref().map(|a| a.name.value.clone());

    let mut projections = Vec::with_capacity(sel.projection.len());
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard(opts) => {
                if has_wildcard_modifiers(opts) {
                    return None;
                }
                projections.push(ProjectedSelectItem::Wildcard);
            }
            SelectItem::QualifiedWildcard(kind, opts) => {
                if has_wildcard_modifiers(opts) {
                    return None;
                }
                let SelectItemQualifiedWildcardKind::ObjectName(obj_name) = kind else {
                    return None;
                };
                if !qualifier_matches_table(obj_name, schema.as_deref(), &table, table_alias.as_deref()) {
                    return None;
                }
                projections.push(ProjectedSelectItem::Wildcard);
            }
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                if expr_changes_row_cardinality(expr) {
                    return None;
                }
                projections.push(classify_projected_expr(
                    expr,
                    schema.as_deref(),
                    &table,
                    table_alias.as_deref(),
                ));
            }
            SelectItem::ExprWithAliases { .. } => return None,
        }
    }

    Some(EditableSelectInfo {
        schema,
        table,
        table_alias,
        projections,
    })
}

fn has_wildcard_modifiers(opts: &WildcardAdditionalOptions) -> bool {
    opts.opt_ilike.is_some()
        || opts.opt_exclude.is_some()
        || opts.opt_except.is_some()
        || opts.opt_replace.is_some()
        || opts.opt_rename.is_some()
}

fn extract_schema_and_table(name: &ObjectName) -> Option<(Option<String>, String)> {
    let mut parts = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(ident) => parts.push(ident.value.clone()),
            ObjectNamePart::Function(_) => return None,
        }
    }
    match parts.len() {
        1 => Some((None, parts.pop()?)),
        2 => {
            let table = parts.pop()?;
            let schema = parts.pop()?;
            Some((Some(schema), table))
        }
        _ => None,
    }
}

fn ident_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn qualifier_matches_table(
    qualifier: &ObjectName,
    schema: Option<&str>,
    table: &str,
    table_alias: Option<&str>,
) -> bool {
    let mut parts = Vec::with_capacity(qualifier.0.len());
    for part in &qualifier.0 {
        match part {
            ObjectNamePart::Identifier(ident) => parts.push(ident.value.as_str()),
            ObjectNamePart::Function(_) => return false,
        }
    }
    match parts.as_slice() {
        [single] => table_alias.map_or_else(|| ident_eq(single, table), |a| ident_eq(single, a)),
        [sch, tbl] => {
            table_alias.is_none()
                && ident_eq(tbl, table)
                && schema.is_none_or(|s| ident_eq(sch, s))
        }
        _ => false,
    }
}

fn classify_projected_expr(
    expr: &Expr,
    schema: Option<&str>,
    table: &str,
    table_alias: Option<&str>,
) -> ProjectedSelectItem {
    match expr {
        Expr::Identifier(ident) => ProjectedSelectItem::Column(ident.value.clone()),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [qual, col] => {
                let matches = table_alias.map_or_else(
                    || ident_eq(&qual.value, table),
                    |a| ident_eq(&qual.value, a),
                );
                if matches {
                    ProjectedSelectItem::Column(col.value.clone())
                } else {
                    ProjectedSelectItem::Computed
                }
            }
            [sch, tbl, col] => {
                let matches = table_alias.is_none()
                    && ident_eq(&tbl.value, table)
                    && schema.is_none_or(|s| ident_eq(&sch.value, s));
                if matches {
                    ProjectedSelectItem::Column(col.value.clone())
                } else {
                    ProjectedSelectItem::Computed
                }
            }
            _ => ProjectedSelectItem::Computed,
        },
        Expr::Nested(inner) => classify_projected_expr(inner, schema, table, table_alias),
        _ => ProjectedSelectItem::Computed,
    }
}

/// Returns `true` if `expr` contains an aggregate function, window function, or set-returning
/// function whose presence means output rows no longer correspond 1:1 with base table rows.
fn expr_changes_row_cardinality(expr: &Expr) -> bool {
    match expr {
        Expr::Function(func) => function_changes_row_cardinality(func),
        Expr::BinaryOp { left, right, .. }
        | Expr::AnyOp { left, right, .. }
        | Expr::AllOp { left, right, .. } => {
            expr_changes_row_cardinality(left) || expr_changes_row_cardinality(right)
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Nested(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsNotFalse(inner)
        | Expr::IsUnknown(inner)
        | Expr::IsNotUnknown(inner)
        | Expr::Extract { expr: inner, .. }
        | Expr::Ceil { expr: inner, .. }
        | Expr::Floor { expr: inner, .. }
        | Expr::Collate { expr: inner, .. } => expr_changes_row_cardinality(inner),
        Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => {
            expr_changes_row_cardinality(a) || expr_changes_row_cardinality(b)
        }
        Expr::Between {
            expr: target,
            low,
            high,
            ..
        } => {
            expr_changes_row_cardinality(target)
                || expr_changes_row_cardinality(low)
                || expr_changes_row_cardinality(high)
        }
        Expr::In { expr: target, target: in_target, .. } => {
            expr_changes_row_cardinality(target)
                || match in_target {
                    InTarget::List(list) => list.iter().any(expr_changes_row_cardinality),
                    InTarget::Unnest(arr) => expr_changes_row_cardinality(arr),
                    _ => false,
                }
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            operand.as_deref().is_some_and(expr_changes_row_cardinality)
                || conditions.iter().any(|cw| {
                    expr_changes_row_cardinality(&cw.condition)
                        || expr_changes_row_cardinality(&cw.result)
                })
                || else_result.as_deref().is_some_and(expr_changes_row_cardinality)
        }
        Expr::Like { expr: target, pattern, .. }
        | Expr::ILike { expr: target, pattern, .. }
        | Expr::SimilarTo { expr: target, pattern, .. }
        | Expr::RLike { expr: target, pattern, .. } => {
            expr_changes_row_cardinality(target) || expr_changes_row_cardinality(pattern)
        }
        Expr::Tuple(items) => items.iter().any(expr_changes_row_cardinality),
        Expr::Array(arr) => arr.elem.iter().any(expr_changes_row_cardinality),
        Expr::Substring {
            expr: target,
            substring_from,
            substring_for,
            ..
        } => {
            expr_changes_row_cardinality(target)
                || substring_from.as_deref().is_some_and(expr_changes_row_cardinality)
                || substring_for.as_deref().is_some_and(expr_changes_row_cardinality)
        }
        Expr::Trim {
            expr: target,
            trim_what,
            trim_characters,
            ..
        } => {
            expr_changes_row_cardinality(target)
                || trim_what.as_deref().is_some_and(expr_changes_row_cardinality)
                || trim_characters
                    .as_ref()
                    .is_some_and(|v| v.iter().any(expr_changes_row_cardinality))
        }
        Expr::Position { expr: a, r#in: b } => {
            expr_changes_row_cardinality(a) || expr_changes_row_cardinality(b)
        }
        _ => false,
    }
}

fn function_changes_row_cardinality(func: &Function) -> bool {
    if func.over.is_some() || func.filter.is_some() || !func.within_group.is_empty() {
        return true;
    }
    let fn_name = func
        .name
        .0
        .last()
        .and_then(|part| match part {
            ObjectNamePart::Identifier(ident) => Some(ident.value.to_ascii_lowercase()),
            ObjectNamePart::Function(_) => None,
        })
        .unwrap_or_default();
    if is_aggregate_or_srf_name(&fn_name) {
        return true;
    }
    if let FunctionArguments::List(arg_list) = &func.args {
        for arg in &arg_list.args {
            let arg_expr = match arg {
                FunctionArg::Named { arg, .. }
                | FunctionArg::ExprNamed { arg, .. }
                | FunctionArg::Unnamed(arg) => arg,
            };
            if let FunctionArgExpr::Expr(e) = arg_expr
                && expr_changes_row_cardinality(e)
            {
                return true;
            }
        }
    }
    false
}

fn is_aggregate_or_srf_name(lower: &str) -> bool {
    matches!(
        lower,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "total"
            | "group_concat"
            | "string_agg"
            | "array_agg"
            | "json_agg"
            | "jsonb_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
            | "json_arrayagg"
            | "json_objectagg"
            | "json_group_array"
            | "json_group_object"
            | "bool_and"
            | "bool_or"
            | "every"
            | "bit_and"
            | "bit_or"
            | "bit_xor"
            | "stddev"
            | "stddev_pop"
            | "stddev_samp"
            | "std"
            | "var_pop"
            | "var_samp"
            | "variance"
            | "percentile_cont"
            | "percentile_disc"
            | "mode"
            | "unnest"
            | "generate_series"
            | "generate_subscripts"
            | "json_each"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "json_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "regexp_matches"
            | "regexp_split_to_table"
            | "string_to_table"
    )
}

/// Builds a [`QueryEditTarget`] from resolved base-table metadata and a per-result-column source
/// mapping, clearing duplicate source-column projections so every mapped column is unambiguous,
/// and enriching `display_columns` with table metadata (preserving query aliases in `name`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_query_edit_target(
    schema: String,
    table: String,
    object_kind: DbObjectKind,
    transaction_support: TableTransactionSupport,
    table_columns: Vec<ColumnMeta>,
    foreign_keys: Vec<ForeignKeyRef>,
    mut raw_column_sources: Vec<Option<ColumnMeta>>,
    display_columns: &mut [ColumnMeta],
) -> QueryEditTarget {
    // Reject duplicate projections of the same source column so UPDATE/WHERE clauses stay unambiguous.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for src in raw_column_sources.iter().flatten() {
        *counts.entry(src.name.clone()).or_insert(0) += 1;
    }
    for slot in &mut raw_column_sources {
        if let Some(src) = slot.as_ref()
            && counts.get(&src.name).copied().unwrap_or(0) > 1
        {
            *slot = None;
        }
    }

    for (disp, src_opt) in display_columns.iter_mut().zip(raw_column_sources.iter()) {
        if let Some(src) = src_opt {
            // Preserve the result column's displayed/aliased name, but enrich all structural metadata.
            disp.data_type = src.data_type.clone();
            disp.udt_name = src.udt_name.clone();
            disp.nullable = src.nullable;
            disp.default_expr = src.default_expr.clone();
            disp.is_primary_key = src.is_primary_key;
            disp.is_unique = src.is_unique;
            disp.comment = src.comment.clone();
            disp.foreign_key = src.foreign_key.clone();
        }
    }

    let pk_names: Vec<&str> = table_columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.as_str())
        .collect();
    let has_all_primary_keys = !pk_names.is_empty()
        && pk_names.iter().all(|pk| {
            raw_column_sources
                .iter()
                .flatten()
                .any(|src| src.name == *pk)
        });

    QueryEditTarget {
        schema,
        table,
        object_kind,
        transaction_support,
        table_columns,
        foreign_keys,
        column_sources: raw_column_sources,
        has_all_primary_keys,
    }
}
