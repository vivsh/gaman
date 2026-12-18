#![cfg(all(feature = "sqlite", feature = "fs"))]

#[path = "shared/managed_json.rs"]
mod shared;

use gaman::runner_factory::{DirectoryMigrationStore, LazyExecutor, NativeRunnerFactory};
use gaman_core::{Command, CommandResult, Executor, MigrationStore};

/// Exercises the checked JSON null lifecycle and repair on a real SQLite file.
#[tokio::test]
async fn sqlite_managed_json_null() {
    let directory = tempfile::tempdir().unwrap();
    shared::lifecycle(config(directory.path()), Vec::new(), "json").await;
}

fn config(root: &std::path::Path) -> gaman::Config {
    gaman::Config {
        database_url: format!(
            "sqlite://{}?mode=rwc",
            root.join("managed.sqlite").display()
        ),
        migrations_dir: root.join("migrations"),
        schema_file: root.join("schema.yaml"),
        tls: gaman::TlsMode::NoTls,
        dialect: gaman_core::Dialect::Sqlite,
    }
}

/// Values without a reversible JSON text representation must never become repair writes.
#[tokio::test]
async fn sqlite_unrepresentable_values_require_manual_repair() {
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path());
    for index in 0..3 {
        shared::save(&config, index, "json").await;
    }
    let mut runner = NativeRunnerFactory::from_directory(config.clone()).build();
    let mut observer = LazyExecutor::new(config);
    shared::apply(&mut runner, "0003_json_null").await.unwrap();
    for value in ["'not-json'", "'123'", "3.25", "X'6e756c6c'"] {
        observer
            .execute(&format!("UPDATE documents SET metadata = {value}"))
            .await
            .unwrap();
        let CommandResult::Verify(report) = runner
            .run_command(&Command::Verify { schemas: vec![] })
            .await
            .unwrap()
        else {
            panic!("expected verification");
        };
        assert_eq!(report.findings.len(), 1, "{value}");
        assert!(
            report.findings[0]
                .note
                .as_deref()
                .unwrap()
                .contains("manual repair")
        );
        assert!(report.operations.is_empty(), "{value}");
        let error = shared::apply(&mut runner, "0002_insert").await.unwrap_err();
        assert!(error.to_string().contains("precondition"), "{error:?}");
    }
}

/// Identical raw SQL must not consume the managed operation's affected-row check.
#[tokio::test]
async fn sqlite_equal_statement_text_preserves_checked_execution() {
    use gaman_core::operations::Operation;
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path());
    for index in 0..2 {
        shared::save(&config, index, "json").await;
    }
    let mut runner = NativeRunnerFactory::from_directory(config.clone()).build();
    shared::apply(&mut runner, "0002_insert").await.unwrap();
    let mut migration = gaman::Migration::from_yaml_str(shared::HISTORY.files[2].1).unwrap();
    migration.id = "0003_identical".into();
    let sql =
        gaman_core::managed_rows::sql::render(config.dialect, &migration.operations[0]).unwrap();
    migration.operations.insert(
        0,
        Operation::Statement {
            up: sql[0].clone(),
            down: Some("UPDATE documents SET metadata = NULL".into()),
        },
    );
    DirectoryMigrationStore::new(&config.migrations_dir)
        .save(&migration)
        .await
        .unwrap();
    let error = shared::apply(&mut runner, &migration.id).await.unwrap_err();
    assert!(error.to_string().contains("precondition"), "{error:?}");
    let mut observer = LazyExecutor::new(config);
    let values = observer
        .fetch_strings("SELECT typeof(metadata) FROM documents")
        .await
        .unwrap();
    assert_eq!(values, ["null"]);
}
