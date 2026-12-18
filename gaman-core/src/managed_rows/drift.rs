//! Targeted live managed-row inspection and repair projection.

use std::collections::BTreeMap;

use crate::dialects::Dialect;
use crate::drift::{DriftFinding, VerificationReport};
use crate::migration_engine::{Executor, ExecutorError};
use crate::operations::Operation;
use crate::states::{EntityKind, Schema};

/// Compares replay-owned rows with live values through bounded SELECT queries.
pub async fn verify(
    expected: &Schema,
    dialect: Dialect,
    executor: &mut dyn Executor,
) -> Result<VerificationReport, ExecutorError> {
    let mut report = VerificationReport::default();
    for (table_name, declaration) in &expected.managed_rows {
        let table = expected.tables.get(table_name).ok_or_else(|| {
            ExecutorError::Fetch(format!(
                "managed row table '{table_name}' is absent from expected schema"
            ))
        })?;
        let key = super::validation::resolve_key(table, declaration).ok_or_else(|| {
            ExecutorError::Fetch(format!(
                "managed rows for '{table_name}' have no eligible table identity"
            ))
        })?;
        let json_columns = table
            .columns
            .iter()
            .filter(|column| {
                !key.contains(&column.name)
                    && super::validation::is_json_column(Some(dialect), &column.col_type)
            })
            .map(|column| (column.name.as_str(), column.col_type.trim()))
            .collect();
        for row in &declaration.rows {
            let identity = row.identity(&key).map_err(ExecutorError::Fetch)?;
            let sql = select_sql(dialect, table_name, &key, row, &json_columns);
            let observed = executor.fetch_strings(&sql).await?;
            match observed.as_slice() {
                [] => missing(&mut report, table_name, &identity, &key, row),
                [value] => {
                    let (observed_row, repairable) = parse_row(value, row, &json_columns, dialect).map_err(|cause| {
                        ExecutorError::Fetch(format!(
                            "managed row query returned invalid JSON for '{table_name}[{identity}]': {cause}"
                        ))
                    })?;
                    if !repairable || !rows_equal(row, &observed_row, dialect) {
                        changed(
                            &mut report,
                            table_name,
                            &identity,
                            &key,
                            row,
                            observed_row,
                            repairable,
                        );
                    }
                }
                _ => {
                    return Err(ExecutorError::Fetch(format!(
                        "managed row query returned multiple rows for '{table_name}[{identity}]'"
                    )));
                }
            }
        }
    }
    Ok(report)
}

fn missing(
    report: &mut VerificationReport,
    table: &str,
    identity: &str,
    key: &[String],
    row: &super::ManagedRow,
) {
    report.findings.push(finding(
        table,
        identity,
        "presence",
        "present".to_string(),
        "missing".to_string(),
    ));
    report.operations.push(Operation::InsertRow {
        table_name: table.to_string(),
        key: key.to_vec(),
        row: row.clone(),
    });
}

fn changed(
    report: &mut VerificationReport,
    table: &str,
    identity: &str,
    key: &[String],
    row: &super::ManagedRow,
    observed: super::ManagedRow,
    repairable: bool,
) {
    let mut finding = finding(
        table,
        identity,
        "values",
        canonical_row(row),
        canonical_row(&observed),
    );
    if !repairable {
        finding.note = Some(
            "manual repair required: observed JSON storage cannot be preserved by a checked write"
                .into(),
        );
    }
    report.findings.push(finding);
    if !repairable {
        return;
    }
    report.operations.push(Operation::UpdateRow {
        table_name: table.to_string(),
        key: key.to_vec(),
        old: observed,
        new: row.clone(),
    });
}

fn finding(
    table: &str,
    identity: &str,
    property: &'static str,
    expected: String,
    observed: String,
) -> DriftFinding {
    DriftFinding {
        operation: "repair_managed_row",
        entity_kind: EntityKind::Row,
        entity_name: format!("{table}[{identity}]"),
        property,
        expected,
        observed,
        note: None,
    }
}

fn canonical_row(row: &super::ManagedRow) -> String {
    serde_json::to_string(row).unwrap_or_else(|_| "{}".to_string())
}

#[derive(serde::Deserialize)]
struct InspectedJson {
    sql_null: u8,
    text: Option<String>,
    #[serde(default)]
    matches: bool,
    #[serde(default)]
    stored: serde_json::Value,
}

fn parse_row(
    value: &str,
    expected: &super::ManagedRow,
    json_columns: &BTreeMap<&str, &str>,
    dialect: Dialect,
) -> Result<(super::ManagedRow, bool), serde_json::Error> {
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_str(value)?;
    let mut repairable = true;
    let mut values = BTreeMap::new();
    for (name, value) in raw {
        let observed = if json_columns.contains_key(name.as_str()) {
            let cell: InspectedJson = serde_json::from_value(value)?;
            let (value, reversible) = observed_json(cell, expected.values.get(&name), dialect);
            repairable &= reversible;
            value
        } else {
            super::ManagedValue::from(value)
        };
        values.insert(name, observed);
    }
    Ok((super::ManagedRow { values }, repairable))
}

/// Preserves a drifted JSON document for checked repair without normalizing its text.
fn observed_json(
    cell: InspectedJson,
    expected: Option<&super::ManagedValue>,
    dialect: Dialect,
) -> (super::ManagedValue, bool) {
    use super::ManagedValue;

    if cell.sql_null != 0 {
        return (ManagedValue::from(serde_json::Value::Null), true);
    }
    if cell.matches
        && let Some(expected) = expected
    {
        return (expected.clone(), true);
    }
    let Some(text) = cell.text else {
        let reversible = expected
            .and_then(ManagedValue::as_legacy)
            .is_some_and(|value| {
                !cell.stored.is_null() && values_equal(value, &cell.stored, dialect)
            });
        return (ManagedValue::from(cell.stored), reversible);
    };
    let legacy = expected
        .filter(|_| dialect == Dialect::Sqlite)
        .and_then(ManagedValue::as_legacy);
    // Keep the legacy comparison for non-null documents that already agree with history.
    let equivalent = legacy.filter(|value| !value.is_null()).and_then(|value| {
        let observed = if !matches!(
            value,
            serde_json::Value::Array(_) | serde_json::Value::Object(_)
        ) {
            serde_json::Value::String(text.clone())
        } else {
            serde_json::from_str(&text).ok()?
        };
        values_equal(value, &observed, dialect).then(|| value.clone())
    });
    if let Some(value) = equivalent {
        return (ManagedValue::from(value), true);
    }
    match ManagedValue::from_json_text(text) {
        Ok(value) => (value, true),
        Err(_) => (ManagedValue::from(cell.stored), false),
    }
}

fn rows_equal(
    expected: &super::ManagedRow,
    observed: &super::ManagedRow,
    dialect: Dialect,
) -> bool {
    expected.values.len() == observed.values.len()
        && expected.values.iter().all(|(name, expected)| {
            observed.values.get(name).is_some_and(|observed| {
                expected == observed
                    || (expected.is_json_null() && observed.is_json_null())
                    || match (expected.as_legacy(), observed.as_legacy()) {
                        (Some(expected), Some(observed)) => {
                            values_equal(expected, observed, dialect)
                        }
                        _ => false,
                    }
            })
        })
}

fn values_equal(
    expected: &serde_json::Value,
    observed: &serde_json::Value,
    dialect: Dialect,
) -> bool {
    if expected == observed {
        return true;
    }
    matches!(
        (dialect, expected, observed),
        (Dialect::Sqlite, serde_json::Value::Bool(true), serde_json::Value::Number(number))
            if number.as_i64() == Some(1)
    ) || matches!(
        (dialect, expected, observed),
        (Dialect::Sqlite, serde_json::Value::Bool(false), serde_json::Value::Number(number))
            if number.as_i64() == Some(0)
    )
}

fn select_sql(
    dialect: Dialect,
    table: &str,
    key: &[String],
    row: &super::ManagedRow,
    json_columns: &BTreeMap<&str, &str>,
) -> String {
    let pairs = row
        .values
        .iter()
        .map(|(name, value)| {
            let quoted = super::sql::quote_ident(dialect, name);
            let expression = if let Some(storage) = json_columns.get(name.as_str()) {
                match dialect {
                    Dialect::Postgres => {
                        // Use the write precondition for verification, retaining the actual
                        // document for checked repair when the comparison fails.
                        let matches = super::sql::json_predicate(dialect, &quoted, value, Some(storage));
                        format!("json_build_object('sql_null', CASE WHEN {quoted} IS NULL THEN 1 ELSE 0 END, 'matches', ({matches}) IS TRUE, 'text', CAST({quoted} AS text))")
                    }
                    Dialect::Sqlite => format!(
                        "json_object('sql_null', {quoted} IS NULL, 'text', CASE WHEN typeof({quoted}) = 'text' THEN {quoted} END, 'stored', CASE WHEN typeof({quoted}) IN ('integer', 'real', 'text') THEN {quoted} END)"
                    ),
                    _ => quoted,
                }
            } else if dialect == Dialect::Sqlite
                && matches!(value.as_legacy(), Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)))
            {
                format!("json({quoted})")
            } else {
                quoted
            };
            format!("'{}', {expression}", name.replace('\'', "''"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let json = match dialect {
        Dialect::Postgres => format!("json_build_object({pairs})::text"),
        Dialect::Sqlite => format!("json_object({pairs})"),
        Dialect::Mysql | Dialect::Mariadb => format!("CAST(JSON_OBJECT({pairs}) AS CHAR)"),
    };
    let predicate = key
        .iter()
        .map(|name| {
            let column = super::sql::quote_ident(dialect, name);
            let value = row
                .values
                .get(name)
                .map(|value| super::sql::literal(dialect, value))
                .unwrap_or_else(|| "NULL".to_string());
            match dialect {
                Dialect::Mysql | Dialect::Mariadb => format!("{column} <=> {value}"),
                Dialect::Postgres => format!("{column} IS NOT DISTINCT FROM {value}"),
                Dialect::Sqlite => format!("{column} IS {value}"),
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    format!(
        "SELECT {json} FROM {} WHERE {predicate}",
        super::sql::quote_qualified(dialect, table)
    )
}
