//! Native runner evidence shared between PostgreSQL and SQLite.

use gaman::runner_factory::{
    DirectoryMigrationStore, LazyExecutor, NativeMigrationStore, NativeRunnerFactory,
};
use gaman::{Config, Migration};
use gaman_core::migration_engine::MigrationEngine;
use gaman_core::{
    ApplyCommand, Command, CommandError, CommandResult, DatabaseTrackingStore, EmbeddedMigrations,
    Executor, MigrationRunner, MigrationStore, RepairOptions,
};

type Runner = MigrationRunner<NativeMigrationStore, DatabaseTrackingStore, LazyExecutor>;

pub(super) static HISTORY: EmbeddedMigrations = EmbeddedMigrations {
    dir: concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/gaman-core/tests/fixtures/managed_json"
    ),
    files: &[
        (
            "0001_documents.yaml",
            include_str!("../../gaman-core/tests/fixtures/managed_json/0001_documents.yaml"),
        ),
        (
            "0002_insert.yaml",
            include_str!("../../gaman-core/tests/fixtures/managed_json/0002_insert.yaml"),
        ),
        (
            "0003_json_null.yaml",
            include_str!("../../gaman-core/tests/fixtures/managed_json/0003_json_null.yaml"),
        ),
        (
            "0004_delete.yaml",
            include_str!("../../gaman-core/tests/fixtures/managed_json/0004_delete.yaml"),
        ),
    ],
    children: &[],
};

/// Runs migration, drift, stale-write, and reverse lifecycle checks on a disposable database.
pub(super) async fn lifecycle(config: Config, schemas: Vec<String>, storage_type: &str) {
    save(&config, 0, storage_type).await;
    save(&config, 1, storage_type).await;
    let mut runner = NativeRunnerFactory::from_directory(config.clone()).build();
    let mut observer = LazyExecutor::new(config.clone());
    apply(&mut runner, "0002_insert").await.unwrap();
    state(&mut observer, &["managed:sql-null:"]).await;
    observer
        .execute("INSERT INTO documents VALUES ('external', NULL, 'unchanged')")
        .await
        .unwrap();
    observer
        .execute("UPDATE documents SET metadata = 'null', note = 'keep' WHERE id = 'managed'")
        .await
        .unwrap();

    let preview = runner
        .run_command(&Command::Repair {
            schemas: schemas.clone(),
            options: RepairOptions {
                sql_only: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let CommandResult::Repair(preview) = preview else {
        panic!("expected a repair preview")
    };
    assert_eq!(preview.verification.findings.len(), 1);
    assert_eq!(preview.operations.len(), 1);
    assert!(!preview.sql[0].contains("note"));

    observer
        .execute("UPDATE documents SET metadata = '\"null\"' WHERE id = 'managed'")
        .await
        .unwrap();
    let mut repair = MigrationEngine::new(
        config.dialect,
        DirectoryMigrationStore::new(&config.migrations_dir),
        DatabaseTrackingStore,
        LazyExecutor::new(config.clone()),
    );
    let result = repair
        .execute_operations_untracked(&preview.operations)
        .await;
    assert!(result.unwrap_err().to_string().contains("precondition"));
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:\"null\":keep"],
    )
    .await;
    records(&mut observer, 2).await;

    let repaired = runner
        .run_command(&Command::Repair {
            schemas: schemas.clone(),
            options: RepairOptions {
                apply: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    assert!(
        matches!(&repaired, CommandResult::Repair(report) if report.applied && report.verification.findings.is_empty()),
        "{repaired:?}"
    );
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:sql-null:keep"],
    )
    .await;

    reverse_lifecycle(config, schemas, storage_type, runner, observer).await;
}

/// Reverses both ownership transitions and checks that stale data blocks rollback.
async fn reverse_lifecycle(
    config: Config,
    schemas: Vec<String>,
    storage_type: &str,
    mut runner: Runner,
    mut observer: LazyExecutor,
) {
    save(&config, 2, storage_type).await;
    apply(&mut runner, "0003_json_null").await.unwrap();
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:null:keep"],
    )
    .await;
    let checked = runner
        .run_command(&Command::Verify { schemas })
        .await
        .unwrap();
    assert!(
        matches!(&checked, CommandResult::Verify(report) if report.findings.is_empty()),
        "{checked:?}"
    );

    observer
        .execute("UPDATE documents SET metadata = '\"null\"' WHERE id = 'managed'")
        .await
        .unwrap();
    let stale = apply(&mut runner, "0002_insert").await.unwrap_err();
    assert!(stale.to_string().contains("precondition"), "{stale:?}");
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:\"null\":keep"],
    )
    .await;
    records(&mut observer, 3).await;

    observer
        .execute("UPDATE documents SET metadata = 'null' WHERE id = 'managed'")
        .await
        .unwrap();
    save(&config, 3, storage_type).await;
    apply(&mut runner, "0004_delete").await.unwrap();
    state(&mut observer, &["external:sql-null:unchanged"]).await;
    apply(&mut runner, "0003_json_null").await.unwrap();
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:null:"],
    )
    .await;
    apply(&mut runner, "0002_insert").await.unwrap();
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:sql-null:"],
    )
    .await;
    records(&mut observer, 2).await;
    apply(&mut runner, "0003_json_null").await.unwrap();
    state(
        &mut observer,
        &["external:sql-null:unchanged", "managed:null:"],
    )
    .await;
}

pub(super) async fn save(config: &Config, index: usize, storage_type: &str) {
    let (filename, yaml) = HISTORY.files[index];
    let mut migration =
        Migration::from_yaml_str(&yaml.replace("type: json,", &format!("type: {storage_type},")))
            .unwrap();
    migration.id = filename.trim_end_matches(".yaml").into();
    DirectoryMigrationStore::new(&config.migrations_dir)
        .save(&migration)
        .await
        .unwrap();
}

pub(super) async fn apply(
    runner: &mut Runner,
    target: &str,
) -> Result<CommandResult, CommandError> {
    runner
        .run_command(&Command::Apply(ApplyCommand::Execute {
            target: Some(target.into()),
            fake: false,
            fake_verified: false,
            schemas: Vec::new(),
        }))
        .await
}

async fn state(observer: &mut LazyExecutor, expected: &[&str]) {
    let rows = observer.fetch_strings(
        "SELECT id || ':' || CASE WHEN metadata IS NULL THEN 'sql-null' ELSE CAST(metadata AS TEXT) END || ':' || COALESCE(note, '') FROM documents ORDER BY id"
    ).await.unwrap();
    assert_eq!(rows, expected);
}

async fn records(observer: &mut LazyExecutor, count: usize) {
    let ids = observer
        .fetch_strings("SELECT id FROM gaman_migrations ORDER BY id")
        .await
        .unwrap();
    let expected = HISTORY
        .files
        .iter()
        .take(count)
        .map(|(name, _)| name.trim_end_matches(".yaml"))
        .collect::<Vec<_>>();
    assert_eq!(ids, expected);
}
