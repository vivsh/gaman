use super::{ManagedRow, ManagedValue};
use crate::operations::Operation;
use crate::states::Schema;
use crate::{Dialect, Migration};

/// The public builder accepts both typed rows and ordinary records with a typed field.
#[test]
fn builder_preserves_json_null_at_both_entry_points() {
    #[derive(serde::Serialize)]
    struct Record {
        id: i32,
        metadata: ManagedValue,
    }
    let typed: ManagedRow = serde_yaml::from_str(
        "[{format: managed-json-v1, values: {id: 1}, json: {metadata: 'null'}}]",
    )
    .unwrap();
    let table = Schema::from_sql_str(
        "CREATE TABLE documents (id integer PRIMARY KEY NOT NULL, metadata jsonb)",
        Dialect::Postgres,
    )
    .unwrap()
    .tables["documents"]
        .clone();
    let schema = crate::schema::SchemaBuilder::new(Dialect::Postgres)
        .managed_rows("documents", [typed])
        .table_def(table)
        .managed_rows(
            "documents",
            [Record {
                id: 2,
                metadata: ManagedValue::json_null(),
            }],
        )
        .build()
        .expect("both typed input forms");
    let rows = &schema.managed_rows["documents"].rows;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.values["metadata"].is_json_null()));
}

/// Keeps legacy rows byte-compatible and makes the opt-in shape unambiguous.
#[test]
fn legacy_and_typed_rows_round_trip_without_ambiguity() {
    let legacy_yaml = "id: 1\nmetadata: null\n";
    let mut row: ManagedRow = serde_yaml::from_str(legacy_yaml).unwrap();
    assert_eq!(serde_yaml::to_string(&row).unwrap(), legacy_yaml);
    assert!(row.values["metadata"].is_null());
    row.values
        .insert("metadata".into(), ManagedValue::json_null());
    let encoded = serde_yaml::to_string(&row).unwrap();
    assert!(encoded.starts_with("- format: managed-json-v1"));
    assert!(
        serde_yaml::from_str::<std::collections::BTreeMap<String, serde_json::Value>>(&encoded)
            .is_err()
    );
    assert_eq!(serde_yaml::from_str::<ManagedRow>(&encoded).unwrap(), row);
    assert_eq!(
        serde_json::from_str::<ManagedRow>(&serde_json::to_string(&row).unwrap()).unwrap(),
        row
    );
    assert!(!row.values["metadata"].is_null());
    assert_ne!(
        row.values["metadata"],
        ManagedValue::from(serde_json::json!("null"))
    );
}

/// Rejects version mismatches, duplicate columns, and non-document JSON text.
#[test]
fn typed_rows_reject_invalid_envelopes() {
    for envelope in [
        "[{format: other, values: {id: 1}, json: {metadata: 'null'}}]",
        "[{format: managed-json-v1, values: {metadata: null}, json: {metadata: 'null'}}]",
        "[{format: managed-json-v1, values: {id: 1, id: 2}, json: {metadata: 'null'}}]",
        "[{format: managed-json-v1, values: {id: 1}, json: {metadata: 'null', metadata: '{}'}}]",
        "[{format: managed-json-v1, values: {id: 1}, json: {metadata: 'null; DROP TABLE t'}}]",
        "[{format: managed-json-v1, values: {id: 1}, json: {}}]",
    ] {
        assert!(
            serde_yaml::from_str::<ManagedRow>(envelope).is_err(),
            "{envelope}"
        );
    }
}

/// Rejects typed values on unsupported dialects and non-JSON targets before rendering.
#[test]
fn preflight_checks_typed_operations_against_declared_storage() {
    let yaml = include_str!("../../../tests/fixtures/managed_json/0001_documents.yaml");
    let table = Migration::from_yaml_str(yaml).unwrap();
    let mut state = Schema::default();
    for op in &table.operations {
        state.apply(op).unwrap();
    }
    let update = Migration::from_yaml_str(include_str!(
        "../../../tests/fixtures/managed_json/0003_json_null.yaml"
    ))
    .unwrap();
    assert!(Dialect::Mysql.migration_to_sql(&update, &state).is_err());
    assert!(Dialect::Mariadb.migration_to_sql(&update, &state).is_err());
    let column = state
        .tables
        .get_mut("documents")
        .unwrap()
        .columns
        .iter_mut()
        .find(|col| col.name == "metadata")
        .unwrap();
    column.col_type = "text".into();
    for dialect in [Dialect::Postgres, Dialect::Sqlite] {
        assert!(dialect.migration_to_sql(&update, &state).is_err());
    }
}

/// Rejects a typed JSON value as a row identity with the same key check as legacy rows.
#[test]
fn typed_json_cannot_be_used_as_a_key() {
    let migration = Migration::from_yaml_str(include_str!(
        "../../../tests/fixtures/managed_json/0004_delete.yaml"
    ))
    .unwrap();
    let Operation::DeleteRow { row, .. } = &migration.operations[0] else {
        panic!("delete fixture")
    };
    assert!(row.identity(&["metadata".into()]).is_err());
}

/// A user document can contain every reserved field name without acquiring JSON semantics.
#[test]
fn regular_documents_cannot_be_mistaken_for_typed_fields() {
    let ordinary = serde_json::json!({
        "format": "managed-json-v1", "values": {"id": 1},
        "json": {"metadata": "null"}, "payload": {"gaman::managed-json-v1": "null"}
    });
    let row = ManagedRow::from_serializable(&ordinary).unwrap();
    assert_eq!(serde_json::to_value(&row).unwrap(), ordinary);
    assert!(row.values.values().all(|value| value.as_legacy().is_some()));
}

fn document_schema(ty: &str, document: &str) -> String {
    format!(
        r#"
tables:
  docs:
    columns:
      - {{name: id, type: integer, primary_key: true}}
      - {{name: data, type: {ty}, nullable: true}}
managed_rows:
  docs:
    rows:
      - - format: managed-json-v1
          values: {{id: 1}}
          json: {{data: '{document}'}}
"#
    )
}

/// Only top-level numbers are affected by SQLite numeric affinity.
#[test]
fn sqlite_numeric_affinity_is_rejected_before_rendering() {
    for number in ["0", "-1", " 12.34 ", "1e5", "9999999999999999999999999"] {
        let yaml = document_schema("json", number);
        let error = Schema::from_yaml_str(&yaml, Dialect::Sqlite).unwrap_err();
        assert!(error.to_string().contains("numeric affinity"), "{error}");
        assert!(Schema::from_yaml_str(&yaml, Dialect::Postgres).is_ok());
    }
    for text in ["null", "true", r#""123""#, "[1,2]", r#"{"x":null}"#] {
        Schema::from_yaml_str(&document_schema("JSON", text), Dialect::Sqlite).unwrap();
    }
    for (ty, dialect) in [
        ("text", Dialect::Postgres),
        ("text", Dialect::Sqlite),
        ("jsonb", Dialect::Sqlite),
        ("json", Dialect::Mysql),
        ("json", Dialect::Mariadb),
    ] {
        assert!(Schema::from_yaml_str(&document_schema(ty, "null"), dialect).is_err());
    }
}

/// The planner must validate each operation even if the final replay state has no managed rows.
#[test]
fn invalid_transient_json_storage_and_keys_fail_closed() {
    let mut migration = Migration::from_yaml_str(include_str!(
        "../../../tests/fixtures/managed_json/0004_delete.yaml"
    ))
    .unwrap();
    let delete = migration.operations.pop().unwrap();
    let mut insert = delete.inverse().unwrap();
    let schema = Schema::from_sql_str(
        "CREATE TABLE documents (id text PRIMARY KEY NOT NULL, metadata text)",
        Dialect::Postgres,
    )
    .unwrap();
    migration.operations = vec![insert.clone(), delete];
    assert!(
        Dialect::Postgres
            .migration_to_sql(&migration, &schema)
            .is_err()
    );
    if let Operation::InsertRow { key, .. } = &mut insert {
        *key = vec!["metadata".into()];
    }
    for dialect in [Dialect::Postgres, Dialect::Sqlite] {
        assert!(crate::managed_rows::sql::render(dialect, &insert).is_err());
    }
}

/// Generated migrations and schema serialization preserve the three distinct null representations.
#[test]
fn generated_null_transitions_round_trip_and_replay() {
    for (ty, dialect) in [
        ("json", Dialect::Postgres),
        ("jsonb", Dialect::Postgres),
        ("json", Dialect::Sqlite),
    ] {
        let mut history = Vec::new();
        for value in [
            "null",
            r#""null""#,
            "sql-null",
            "null",
            r#"{"a":[null]}"#,
            "null",
        ] {
            let mut desired = Schema::from_yaml_str(
                &document_schema(ty, value.replace("sql-null", "null").as_str()),
                dialect,
            )
            .unwrap();
            if value == "sql-null" {
                desired.managed_rows.get_mut("docs").unwrap().rows[0]
                    .values
                    .insert("data".into(), ManagedValue::from(serde_json::Value::Null));
            }
            let json = serde_json::to_string(&desired).unwrap();
            assert_eq!(Schema::from_json_str(&json, dialect).unwrap(), desired);
            assert_eq!(
                Schema::from_yaml_str(&serde_yaml::to_string(&desired).unwrap(), dialect).unwrap(),
                desired
            );
            let planner = crate::OfflinePlanner::new(dialect).from_migrations(history.clone());
            // SQLite accepts JSON as a declared type, not a native storage class.
            let keep_json = [crate::clarifier::Decision {
                clarification_id: "unknown_type:docs:data".into(),
                answer: crate::clarifier::Answer::KeepType,
            }];
            let decisions: &[_] = if dialect == Dialect::Sqlite && history.is_empty() {
                &keep_json
            } else {
                &[]
            };
            let migration = planner
                .make_migration(desired.clone(), decisions)
                .unwrap()
                .expect("changed null representation");
            let mut loaded =
                Migration::from_yaml_str(&migration.to_yaml_string().unwrap()).unwrap();
            loaded.id.clone_from(&migration.id);
            assert_eq!(loaded.operations, migration.operations);
            history.push(loaded);
            let renderer = crate::sql_plan::SqlPlanRenderer::new(dialect, history.clone()).unwrap();
            let selected = std::slice::from_ref(&migration);
            renderer.render_migrations(selected).unwrap();
            renderer.render_rollback_migrations(selected).unwrap();
            let replayed = crate::OfflinePlanner::new(dialect)
                .from_migrations(history.clone())
                .replay()
                .unwrap();
            assert_eq!(replayed, desired);
        }
    }
}
