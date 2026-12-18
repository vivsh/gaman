use crate::dialects::{Dialect, DialectError};
use crate::managed_rows::{ManagedRow, ManagedValue};
use crate::operations::Operation;
use crate::states::{Schema, Table};

/// Renders one managed-row operation for the selected dialect.
/// Use `Dialect::migration_to_sql` for PostgreSQL document comparisons that
/// require a declared storage type to distinguish json from jsonb.
pub fn render(dialect: Dialect, operation: &Operation) -> Result<Vec<String>, DialectError> {
    render_row(dialect, operation, None)
}

/// Resolves storage at the operation's position, including columns added in this migration.
pub(crate) fn render_with_schema(
    dialect: Dialect,
    operation: &Operation,
    schema: &Schema,
) -> Result<Vec<String>, DialectError> {
    let name = operation.table_name().ok_or_else(|| {
        DialectError::Unsupported(
            "managed_rows".into(),
            "managed operation requires a table".into(),
        )
    })?;
    let table = schema.tables.get(name).ok_or_else(|| {
        DialectError::Unsupported(
            "managed_rows".into(),
            format!("unknown managed table '{name}'"),
        )
    })?;
    render_row(dialect, operation, Some(table))
}

fn render_row(
    dialect: Dialect,
    operation: &Operation,
    table: Option<&Table>,
) -> Result<Vec<String>, DialectError> {
    let validate = |name: &str, key: &[String], row: &ManagedRow| {
        if !row.values.values().any(|value| value.json_text().is_some()) {
            return Ok(());
        }
        let invalid = |reason| DialectError::Unsupported("managed_rows".into(), reason);
        if key.is_empty() {
            return Err(invalid("typed JSON requires a nonempty key".into()));
        }
        row.identity(key).map_err(invalid)?;
        crate::managed_rows::validation::validate_json_types(name, table, row, Some(dialect))
            .map_err(invalid)
    };
    let sql = match operation {
        Operation::InsertRow {
            table_name,
            key,
            row,
        } => {
            validate(table_name, key, row)?;
            insert_sql(dialect, table_name, row)
        }
        Operation::UpdateRow {
            table_name,
            key,
            old,
            new,
        } => {
            validate(table_name, key, old)?;
            validate(table_name, key, new)?;
            if dialect == Dialect::Postgres
                && table.is_none()
                && new.values.iter().any(|(name, value)| {
                    value.json_text().is_some()
                        && old
                            .values
                            .get(name)
                            .is_some_and(|old| !old.is_null() && !old.is_json_null())
                })
            {
                return Err(DialectError::Unsupported(
                    "update_row".into(),
                    "PostgreSQL document comparison requires the table schema".into(),
                ));
            }
            update_sql(dialect, table_name, key, old, new, table)?
        }
        Operation::DeleteRow {
            table_name,
            key,
            row,
        } => {
            validate(table_name, key, row)?;
            delete_sql(dialect, table_name, key, row, table)?
        }
        _ => {
            return Err(DialectError::Unsupported(
                operation.type_name().into(),
                "not a managed-row operation".into(),
            ));
        }
    };
    Ok(vec![sql])
}

fn insert_sql(dialect: Dialect, table: &str, row: &ManagedRow) -> String {
    let columns = row
        .values
        .keys()
        .map(|name| quote_ident(dialect, name))
        .collect::<Vec<_>>()
        .join(", ");
    let values = row
        .values
        .values()
        .map(|value| literal(dialect, value))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT INTO {} ({columns}) VALUES ({values})",
        quote_qualified(dialect, table)
    )
}

fn update_sql(
    dialect: Dialect,
    table: &str,
    key: &[String],
    old: &ManagedRow,
    new: &ManagedRow,
    definition: Option<&Table>,
) -> Result<String, DialectError> {
    crate::managed_rows::update::validate(key, old, new)
        .map_err(|message| DialectError::Unsupported("update_row".to_string(), message))?;
    let expected = predicate(dialect, key, old, definition)?;
    if crate::managed_rows::update::removes_only(old, new) {
        let lock = if dialect == Dialect::Sqlite {
            ""
        } else {
            " FOR UPDATE"
        };
        return Ok(format!(
            "SELECT '1' FROM {} WHERE {expected}{lock}",
            quote_qualified(dialect, table),
        ));
    }
    let assignments = new
        .values
        .iter()
        .filter(|(name, value)| old.values.get(*name) != Some(*value))
        .map(|(name, value)| {
            format!(
                "{} = {}",
                quote_ident(dialect, name),
                literal(dialect, value)
            )
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "UPDATE {} SET {} WHERE {}",
        quote_qualified(dialect, table),
        assignments.join(", "),
        expected
    ))
}

fn delete_sql(
    dialect: Dialect,
    table: &str,
    key: &[String],
    row: &ManagedRow,
    definition: Option<&Table>,
) -> Result<String, DialectError> {
    Ok(format!(
        "DELETE FROM {} WHERE {}",
        quote_qualified(dialect, table),
        predicate(dialect, key, row, definition)?
    ))
}

fn predicate(
    dialect: Dialect,
    key: &[String],
    row: &ManagedRow,
    definition: Option<&Table>,
) -> Result<String, DialectError> {
    let mut ordered = Vec::new();
    for name in key
        .iter()
        .chain(row.values.keys().filter(|name| !key.contains(name)))
    {
        let value = row.values.get(name).ok_or_else(|| {
            DialectError::Unsupported(
                "managed_rows".to_string(),
                format!("missing predicate column '{name}'"),
            )
        })?;
        let column = quote_ident(dialect, name);
        let storage = definition
            .and_then(|table| table.columns.iter().find(|field| field.name == *name))
            .map(|field| field.col_type.trim());
        if value.json_text().is_some()
            || (dialect == Dialect::Postgres
                && storage.is_some_and(|ty| ty.eq_ignore_ascii_case("json")))
        {
            if dialect == Dialect::Postgres && storage.is_none() && !value.is_json_null() {
                return Err(DialectError::Unsupported(
                    "managed_rows".into(),
                    "PostgreSQL document comparison requires the table schema".into(),
                ));
            }
            ordered.push(format!(
                "({})",
                json_predicate(dialect, &column, value, storage)
            ));
            continue;
        }
        let value = literal(dialect, value);
        ordered.push(match dialect {
            Dialect::Mysql | Dialect::Mariadb => format!("{column} <=> {value}"),
            Dialect::Postgres => format!("{column} IS NOT DISTINCT FROM {value}"),
            Dialect::Sqlite => format!("{column} IS {value}"),
        });
    }
    Ok(ordered.join(" AND "))
}

pub(crate) fn literal(dialect: Dialect, value: &ManagedValue) -> String {
    if let Some(text) = value.json_text() {
        return match dialect {
            Dialect::Postgres => format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''")),
            _ => format!("'{}'", text.replace('\'', "''")),
        };
    }
    match value.as_legacy() {
        None | Some(serde_json::Value::Null) => "NULL".to_string(),
        Some(serde_json::Value::Bool(value)) => if *value { "TRUE" } else { "FALSE" }.to_string(),
        Some(serde_json::Value::Number(value)) => value.to_string(),
        Some(serde_json::Value::String(value)) => format!("'{}'", value.replace('\'', "''")),
        Some(value @ (serde_json::Value::Array(_) | serde_json::Value::Object(_))) => {
            let encoded = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
            format!("'{}'", encoded.replace('\'', "''"))
        }
    }
}

/// PostgreSQL json stores source text, while jsonb normalizes and supports native equality.
pub(crate) fn json_predicate(
    dialect: Dialect,
    column: &str,
    value: &ManagedValue,
    storage: Option<&str>,
) -> String {
    if value.is_null() {
        return format!("{column} IS NULL");
    }
    if dialect == Dialect::Postgres && storage.is_some_and(|ty| ty.eq_ignore_ascii_case("jsonb")) {
        return format!("{column} = {}::jsonb", literal(dialect, value));
    }
    match (dialect, value.is_json_null()) {
        (Dialect::Postgres, true) => format!("json_typeof(CAST({column} AS json)) = 'null'"),
        (Dialect::Sqlite, true) => format!(
            "CASE WHEN typeof({column}) = 'text' AND json_valid({column}) THEN json_type({column}) = 'null' ELSE 0 END"
        ),
        (Dialect::Postgres, false) => format!(
            "CAST({column} AS text) COLLATE \"C\" = CAST({} AS text)",
            literal(dialect, value)
        ),
        _ => format!(
            "typeof({column}) = 'text' AND {column} COLLATE BINARY = {}",
            literal(dialect, value)
        ),
    }
}

pub(crate) fn quote_qualified(dialect: Dialect, value: &str) -> String {
    value
        .split('.')
        .map(|part| quote_ident(dialect, part))
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn quote_ident(dialect: Dialect, value: &str) -> String {
    match dialect {
        Dialect::Mysql | Dialect::Mariadb => format!("`{}`", value.replace('`', "``")),
        Dialect::Postgres | Dialect::Sqlite => format!("\"{}\"", value.replace('"', "\"\"")),
    }
}
