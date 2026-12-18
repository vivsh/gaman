use super::support::with_database;

/// A legacy document and a typed JSONB document must survive writes, rollback and repair together.
#[tokio::test]
#[ignore = "requires dbharness; run with --include-ignored"]
async fn checked_mixed_json_documents() {
    use super::support::{apply, records, rows, save, sql, verified};
    use gaman::runner_factory::NativeRunnerFactory;
    use gaman_core::{Command, CommandResult, Migration, RepairOptions};
    with_database(|config, mut observer| async move {
        let mut base = Migration::from_yaml_str(r#"
operations:
  - type: create_table
    table:
      name: docs
      columns:
        - {name: id, type: integer, primary_key: true}
        - {name: data, type: json, nullable: true}
        - {name: other, type: jsonb, nullable: true}
  - type: insert_row
    table_name: docs
    key: [id]
    row: {id: 1, data: {a: true}, other: null}
"#).unwrap();
        base.id = "0001_docs".into();
        let mut change = Migration::from_yaml_str(r#"
dependencies: [0001_docs]
operations:
  - type: update_row
    table_name: docs
    key: [id]
    old: {id: 1, data: {a: true}, other: null}
    new:
      - format: managed-json-v1
        values: {id: 1}
        json: {data: 'null', other: '{"z":1,"a":[null]}'}
"#).unwrap();
        change.id = "0002_change".into();
        save(&config, &base).await;
        save(&config, &change).await;
        let mut runner = NativeRunnerFactory::from_directory(config).build();
        apply(&mut runner, &base.id).await.unwrap();
        sql(&mut observer, "UPDATE docs SET data = '{}'").await;
        let err = apply(&mut runner, &change.id).await.unwrap_err();
        assert!(err.to_string().contains("precondition"), "{err}");
        records(&mut observer, &[&base.id]).await;
        sql(&mut observer, r#"UPDATE docs SET data = '{"a":true}'"#).await;
        apply(&mut runner, &change.id).await.unwrap();
        verified(&mut runner).await;
        sql(&mut observer, "UPDATE docs SET data = '[]'").await;
        let result = runner.run_command(&Command::Repair {
            schemas: vec!["public".into()],
            options: RepairOptions { apply: true, ..Default::default() },
        }).await.unwrap();
        assert!(matches!(result, CommandResult::Repair(report) if report.applied && report.verification.findings.is_empty()));
        apply(&mut runner, &base.id).await.unwrap();
        rows(&mut observer, "SELECT data::text FROM docs WHERE other IS NULL", &[r#"{"a":true}"#]).await;
        apply(&mut runner, &change.id).await.unwrap();
        verified(&mut runner).await;
        records(&mut observer, &[&base.id, &change.id]).await;
    }).await;
}

#[path = "../shared/managed_json.rs"]
mod shared;

/// Exercises the exact JSON null lifecycle and drift repair against PostgreSQL json.
#[tokio::test]
#[ignore = "requires dbharness; run with --include-ignored"]
async fn postgres_managed_json_null() {
    with_database(|config, _| shared::lifecycle(config, vec!["public".into()], "json")).await;
}

/// Runs the same checks on PostgreSQL jsonb without relying on the json equality operator.
#[tokio::test]
#[ignore = "requires dbharness; run with --include-ignored"]
async fn postgres_managed_jsonb_null() {
    with_database(|config, _| shared::lifecycle(config, vec!["public".into()], "jsonb")).await;
}

/// Proves the typed wire format is accepted by the embedded native runner.
#[tokio::test]
#[ignore = "requires dbharness; run with --include-ignored"]
async fn embedded_managed_json_null() {
    with_database(|config, mut observer| async move {
        use super::support::{apply, embedded, records, rows};
        let mut runner = embedded(config, &shared::HISTORY);
        let query = "SELECT COALESCE(metadata::text, 'sql-null') FROM documents";
        apply(&mut runner, "0003_json_null").await.unwrap();
        rows(&mut observer, query, &["null"]).await;
        apply(&mut runner, "0002_insert").await.unwrap();
        rows(&mut observer, query, &["sql-null"]).await;
        records(&mut observer, &["0001_documents", "0002_insert"]).await;
    })
    .await;
}
