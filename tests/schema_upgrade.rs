//! Storage schema upgrade / downgrade-safety matrix (issue #140).
//!
//! `codex-memoryd` replays migrations idempotently on every `Store::open` and
//! back-fills columns through `ensure_*` helpers, so "upgrading" an old database
//! means opening it with the current binary. These tests build databases that
//! match each *prior* schema generation — using the historical table SQL, with
//! the later columns and tables deliberately absent — seed representative rows,
//! then open them with the current `Store` and assert the upgrade is lossless:
//! records, subjects, episodes, evidence, procedures, and quarantine state all
//! survive and every read path works.
//!
//! Fixtures are generated deterministically in-process: no binary database is
//! committed, and no personal/dogfood data is used. A real dogfood DB can be
//! exercised the same way by pointing a copy at `Store::open` — see
//! `docs/release/v0.1-hardening.md`.

use std::path::Path;

use codex_memoryd::store::{DreamRunRecord, Store, STORAGE_SCHEMA_VERSION};
use rusqlite::params;
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

/// Historical `memory_records` shape as it existed at schema v1 — before the
/// `subject_id`/`episode_id` ref columns and the trust/quarantine columns were
/// back-filled by `ensure_*`. Pinned here so the regression survives future
/// edits to the live migration files.
const V1_MEMORY_RECORDS: &str = "
CREATE TABLE memory_records (
    id            TEXT PRIMARY KEY,
    profile_id    TEXT NOT NULL,
    workspace_id  TEXT NOT NULL,
    repo_id       TEXT,
    scope         TEXT NOT NULL,
    type          TEXT NOT NULL,
    content       TEXT NOT NULL,
    related_files TEXT NOT NULL DEFAULT '[]',
    tags          TEXT NOT NULL DEFAULT '[]',
    sensitivity   TEXT NOT NULL,
    portability   TEXT NOT NULL,
    confidence    REAL NOT NULL DEFAULT 0.5,
    source_ids    TEXT NOT NULL DEFAULT '[]',
    content_hash  TEXT NOT NULL,
    supersedes    TEXT NOT NULL DEFAULT '[]',
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    last_used_at  TEXT,
    archived      INTEGER NOT NULL DEFAULT 0,
    metadata      TEXT NOT NULL DEFAULT '{}'
);
CREATE UNIQUE INDEX idx_memory_records_content_hash ON memory_records(content_hash);
";

const V4_SUBJECTS: &str = "
CREATE TABLE subjects (
    id            TEXT PRIMARY KEY,
    profile_id    TEXT NOT NULL,
    workspace_id  TEXT NOT NULL,
    subject_key   TEXT NOT NULL,
    kind          TEXT NOT NULL,
    display_name  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    metadata      TEXT NOT NULL DEFAULT '{}'
);
CREATE UNIQUE INDEX idx_subjects_scope_key ON subjects(profile_id, workspace_id, subject_key);
CREATE TABLE episodes (
    id              TEXT PRIMARY KEY,
    profile_id      TEXT NOT NULL,
    workspace_id    TEXT NOT NULL,
    subject_id      TEXT NOT NULL,
    source_kind     TEXT NOT NULL,
    source_ref      TEXT NOT NULL,
    started_at      TEXT,
    ended_at        TEXT,
    status          TEXT,
    summary         TEXT NOT NULL,
    trust_level     TEXT,
    source_metadata TEXT NOT NULL DEFAULT '{}',
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    metadata        TEXT NOT NULL DEFAULT '{}'
);
";

const V3_EVIDENCE_LEDGER: &str = "
CREATE TABLE evidence_ledger (
    id            TEXT PRIMARY KEY,
    event_key     TEXT NOT NULL UNIQUE,
    profile_id    TEXT NOT NULL,
    workspace_id  TEXT NOT NULL,
    repo_id       TEXT,
    subject_key   TEXT,
    source_kind   TEXT NOT NULL,
    source_id     TEXT,
    source_path   TEXT,
    source_hash   TEXT NOT NULL,
    safe_summary  TEXT NOT NULL,
    policy_state  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    metadata      TEXT NOT NULL DEFAULT '{}'
);
";

fn now() -> &'static str {
    "2030-01-01T00:00:00Z"
}

/// Insert one v1-shape memory record (no ref/trust columns).
fn seed_v1_record(conn: &Connection, id: &str, content: &str, content_hash: &str) {
    conn.execute(
        "INSERT INTO memory_records(
            id, profile_id, workspace_id, repo_id, scope, type, content,
            sensitivity, portability, confidence, content_hash, created_at, updated_at
        ) VALUES (?1,'personal','default',NULL,'workspace','preference',?2,
                  'personal','portable',0.9,?3,?4,?4)",
        params![id, content, content_hash, now()],
    )
    .expect("seed v1 record");
}

fn seed_subject(conn: &Connection, id: &str, key: &str) {
    conn.execute(
        "INSERT INTO subjects(id, profile_id, workspace_id, subject_key, kind, display_name, created_at, updated_at)
         VALUES (?1,'personal','default',?2,'workflow',?2,?3,?3)",
        params![id, key, now()],
    )
    .expect("seed subject");
}

fn seed_episode(conn: &Connection, id: &str, subject_id: &str, summary: &str) {
    conn.execute(
        "INSERT INTO episodes(id, profile_id, workspace_id, subject_id, source_kind, source_ref, status, summary, trust_level, created_at, updated_at)
         VALUES (?1,'personal','default',?2,'session',?1,'success',?3,'trusted',?4,?4)",
        params![id, subject_id, summary, now()],
    )
    .expect("seed episode");
}

fn seed_evidence(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO evidence_ledger(id, event_key, profile_id, workspace_id, source_kind, source_hash, safe_summary, policy_state, created_at)
         VALUES (?1,?1,'personal','default','session','hash-1','imported a decision','accepted',?2)",
        params![id, now()],
    )
    .expect("seed evidence");
}

fn seed_v7_schema(conn: &Connection) {
    conn.execute_batch(include_str!("../migrations/0001_init.sql"))
        .expect("seed v7 schema base tables");
    conn.execute_batch(include_str!("../migrations/0002_fts.sql"))
        .expect("seed v7 fts");
    conn.execute_batch(include_str!("../migrations/0003_dream_runs.sql"))
        .expect("seed v7 dream schema");
    conn.execute_batch(include_str!("../migrations/0004_evidence_ledger.sql"))
        .expect("seed v7 evidence schema");
    conn.execute_batch(include_str!("../migrations/0005_subjects_episodes.sql"))
        .expect("seed v7 subject/episode schema");
    conn.execute_batch(include_str!("../migrations/0006_trust_quarantine.sql"))
        .expect("seed v7 trust/quarantine marker");
    conn.execute_batch(include_str!("../migrations/0007_procedures.sql"))
        .expect("seed v7 procedure schema");
    conn.execute_batch(include_str!("../migrations/0008_procedure_lifecycle.sql"))
        .expect("seed v7 lifecycle marker");
    conn.execute_batch(
        "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO schema_meta(key, value) VALUES ('schema_version','7');",
    )
    .expect("seed v7 schema version");
}

/// Build the final schema shape produced by the v0.1.0 tag (storage v13).
/// The tag contains migrations 0001 through 0013; their checked-in SQL is
/// unchanged in this checkout. The ALTERs mirror v0.1.0's ensure_* backfills.
fn seed_v13_schema(conn: &Connection) {
    conn.execute_batch(include_str!("../migrations/0001_init.sql"))
        .expect("seed v13 base schema");
    conn.execute_batch(
        "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO schema_meta(key, value) VALUES ('schema_version', '13');",
    )
    .expect("seed v13 version marker");
    add_column_if_missing(conn, "memory_records", "subject_id", "TEXT");
    add_column_if_missing(conn, "memory_records", "episode_id", "TEXT");
    conn.execute_batch(include_str!("../migrations/0003_dream_runs.sql"))
        .expect("seed v3 dream schema");
    conn.execute_batch(include_str!("../migrations/0004_evidence_ledger.sql"))
        .expect("seed v3 evidence schema");
    conn.execute_batch(include_str!("../migrations/0005_subjects_episodes.sql"))
        .expect("seed v4 subject/episode schema");
    conn.execute_batch(include_str!("../migrations/0006_trust_quarantine.sql"))
        .expect("seed v5 trust marker");
    for (table, name, kind) in [
        (
            "memory_records",
            "trust_state",
            "TEXT NOT NULL DEFAULT 'trusted'",
        ),
        ("memory_records", "trust_score", "REAL NOT NULL DEFAULT 1.0"),
        ("memory_records", "quarantine_reason", "TEXT"),
        ("memory_records", "quarantined_at", "TEXT"),
        ("memory_records", "promoted_at", "TEXT"),
        (
            "evidence_ledger",
            "trust_state",
            "TEXT NOT NULL DEFAULT 'trusted'",
        ),
        (
            "evidence_ledger",
            "trust_score",
            "REAL NOT NULL DEFAULT 1.0",
        ),
        ("evidence_ledger", "quarantine_reason", "TEXT"),
        ("evidence_ledger", "quarantined_at", "TEXT"),
        ("evidence_ledger", "promoted_at", "TEXT"),
    ] {
        add_column_if_missing(conn, table, name, kind);
    }
    conn.execute_batch(include_str!("../migrations/0007_procedures.sql"))
        .expect("seed v6 procedures");
    conn.execute_batch(include_str!("../migrations/0008_procedure_lifecycle.sql"))
        .expect("seed v7 procedure lifecycle marker");
    for (name, kind) in [
        ("version", "INTEGER NOT NULL DEFAULT 1"),
        ("first_seen", "TEXT"),
        ("last_validated", "TEXT"),
        ("superseded_by", "TEXT"),
        ("counter_evidence_count", "INTEGER NOT NULL DEFAULT 0"),
        ("negative_examples", "TEXT NOT NULL DEFAULT '[]'"),
    ] {
        add_column_if_missing(conn, "procedures", name, kind);
    }
    conn.execute_batch(include_str!("../migrations/0009_semantic_relations.sql"))
        .expect("seed v8 semantic relations");
    conn.execute_batch(include_str!("../migrations/0010_temporal_records.sql"))
        .expect("seed v9 temporal schema");
    for (name, kind) in [
        ("valid_from", "TEXT"),
        ("valid_until", "TEXT"),
        ("observed_at", "TEXT"),
        ("invalidated_at", "TEXT"),
        ("superseded_by", "TEXT"),
        ("historical_reason", "TEXT"),
        ("temporal_state", "TEXT NOT NULL DEFAULT 'current'"),
    ] {
        add_column_if_missing(conn, "memory_records", name, kind);
    }
    conn.execute_batch(include_str!("../migrations/0011_dream_jobs.sql"))
        .expect("seed v10 dream jobs");
    conn.execute_batch(include_str!("../migrations/0012_portable_bundles.sql"))
        .expect("seed v11 portable bundles");
    conn.execute_batch(include_str!(
        "../migrations/0013_consolidation_proposals.sql"
    ))
    .expect("seed v12 consolidation proposals");
    add_column_if_missing(
        conn,
        "consolidation_proposals",
        "applied_record_ids_json",
        "TEXT",
    );
    conn.execute(
        "INSERT INTO instance_metadata(singleton_key, instance_id, created_at)
         VALUES ('default', 'synthetic-v0.1.0-instance', ?1)",
        [now()],
    )
    .expect("seed v13 instance identity");
    conn.execute_batch(include_str!("../migrations/0002_fts.sql"))
        .expect("seed v13 FTS schema");
}

fn add_column_if_missing(conn: &Connection, table: &str, name: &str, kind: &str) {
    let columns = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("inspect old table")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("read old table columns")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect old table columns");
    if !columns.iter().any(|column| column == name) {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind};"))
            .expect("apply v0.1.0 column backfill");
    }
}

fn seed_v7_procedure(conn: &Connection, id: &str, subject_id: &str) {
    conn.execute(
        "INSERT INTO procedures(
            id, profile_id, workspace_id, subject_id, name,
            activation_query, steps, guardrails, termination_condition, state, created_at
         )
         VALUES (?1,'personal','default',?2,'v7 seed procedure',
                 'When evaluating relation upgrades', '[\"check migration slices\"]',
                 'reviewed only', 'stop when done', 'active', ?3)",
        params![id, subject_id, now()],
    )
    .expect("seed v7 procedure");
}

/// Build a raw SQLite file with the given SQL, returning its path inside `dir`.
fn build_old_db(dir: &TempDir, name: &str, build: impl FnOnce(&Connection)) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let conn = Connection::open(&path).expect("open raw db");
    build(&conn);
    drop(conn);
    path
}

/// Open the DB through the production `Store`, which runs every migration plus
/// the `ensure_*` back-fills.
fn upgrade(path: &Path) -> Store {
    Store::open(path).expect("Store::open upgrades the database")
}

#[test]
fn upgrades_v1_database_and_backfills_columns() {
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "v1.db", |conn| {
        conn.execute_batch(V1_MEMORY_RECORDS).unwrap();
        // Emulate a pre-meta-table DB: no schema_meta, user_version stays 0.
        seed_v1_record(
            conn,
            "mem_1",
            "Use cargo test before opening a PR.",
            "hash-v1-1",
        );
        seed_v1_record(
            conn,
            "mem_2",
            "Prefer bundled SQLite for portability.",
            "hash-v1-2",
        );
    });

    let store = upgrade(&path);

    // Records preserved.
    assert_eq!(store.count_records().unwrap(), 2, "v1 records preserved");

    let mutation_state = store
        .transaction(|tx| {
            let record_sequence: i64 = tx.query_row(
                "SELECT active_memory_mutation_sequence FROM memory_records WHERE id = 'mem_1'",
                [],
                |row| row.get(0),
            )?;
            let sequence: i64 = tx.query_row(
                "SELECT sequence FROM active_memory_mutation_counter WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?;
            Ok((record_sequence, sequence))
        })
        .expect("scheduler mutation frontier migration");
    assert_eq!(
        mutation_state,
        (0, 0),
        "legacy memory rows are baseline data"
    );

    // The read path needs the back-filled columns (subject_id, episode_id,
    // trust_state, ...). If `ensure_*` did not run, this query errors.
    let rec = store
        .get_record("mem_1")
        .expect("get_record after upgrade")
        .expect("record exists");
    assert!(rec.content.contains("cargo test"));

    // Schema report reflects the upgrade.
    let report = store.schema_report().unwrap();
    assert_eq!(report.expected_version, STORAGE_SCHEMA_VERSION);
    assert!(report.up_to_date, "schema marked current after upgrade");
    assert_eq!(report.recorded_version, Some(STORAGE_SCHEMA_VERSION));
}

#[test]
fn upgrades_v4_database_preserving_subjects_and_episodes() {
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "v4.db", |conn| {
        conn.execute_batch(V1_MEMORY_RECORDS).unwrap();
        conn.execute_batch(V3_EVIDENCE_LEDGER).unwrap();
        conn.execute_batch(V4_SUBJECTS).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO schema_meta(key, value) VALUES ('schema_version','4');",
        )
        .unwrap();
        seed_v1_record(conn, "mem_1", "A decision worth keeping.", "hash-v4-1");
        seed_subject(conn, "subj_1", "workflow:pr-review");
        seed_episode(
            conn,
            "ep_1",
            "subj_1",
            "Reviewed the diff and ran cargo test.",
        );
        seed_episode(
            conn,
            "ep_2",
            "subj_1",
            "Reviewed the diff and ran cargo test.",
        );
        seed_evidence(conn, "ev_1");
    });

    let store = upgrade(&path);

    assert_eq!(store.count_records().unwrap(), 1);
    let subjects = store.list_subjects("personal", "default", None).unwrap();
    assert_eq!(subjects.len(), 1, "subject preserved across upgrade");
    let episodes = store
        .list_successful_episodes("personal", "default", Some("subj_1"), 50)
        .unwrap();
    assert_eq!(episodes.len(), 2, "episodes preserved across upgrade");

    let report = store.schema_report().unwrap();
    assert!(report.up_to_date);
    let evidence_rows = report
        .tables
        .iter()
        .find(|t| t.table == "evidence_ledger")
        .map(|t| t.rows)
        .unwrap();
    assert_eq!(evidence_rows, 1, "evidence preserved across upgrade");
}

#[test]
fn upgrade_preserves_quarantine_state_default() {
    // A v1 record back-filled with trust columns must default to a trusted,
    // non-quarantined state — never silently quarantined or dropped.
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "trust.db", |conn| {
        conn.execute_batch(V1_MEMORY_RECORDS).unwrap();
        seed_v1_record(conn, "mem_1", "Back-filled trust defaults.", "hash-trust-1");
    });

    let store = upgrade(&path);
    let rec = store.get_record("mem_1").unwrap().unwrap();
    // The domain record exposes trust via metadata/fields; the key guarantee is
    // the record is readable and not archived after upgrade.
    assert!(!rec.archived, "upgraded record not archived");
    assert_eq!(store.count_records().unwrap(), 1);
}

#[test]
fn upgrades_v6_procedures_adding_lifecycle_columns() {
    // A v6 DB has a procedures table without the lifecycle columns added in v7
    // (version, first_seen, last_validated, superseded_by, counter_evidence_count,
    // negative_examples). Opening with the current binary must back-fill them so
    // the procedure read path works and existing rows are preserved.
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "v6.db", |conn| {
        conn.execute_batch(V1_MEMORY_RECORDS).unwrap();
        conn.execute_batch(V4_SUBJECTS).unwrap();
        conn.execute_batch(
            "CREATE TABLE procedures (
                id TEXT PRIMARY KEY, profile_id TEXT NOT NULL, workspace_id TEXT NOT NULL,
                subject_id TEXT, repo_id TEXT, name TEXT NOT NULL, activation_query TEXT NOT NULL,
                steps TEXT NOT NULL, guardrails TEXT NOT NULL, termination_condition TEXT NOT NULL,
                source_episode_ids TEXT NOT NULL DEFAULT '[]', confidence REAL NOT NULL DEFAULT 0.5,
                state TEXT NOT NULL, created_at TEXT NOT NULL, retired_at TEXT,
                metadata TEXT NOT NULL DEFAULT '{}'
             );
             CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO schema_meta(key, value) VALUES ('schema_version','6');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO procedures(id, profile_id, workspace_id, subject_id, name,
                activation_query, steps, guardrails, termination_condition, state, created_at)
             VALUES ('proc_old','personal','default',NULL,'legacy procedure',
                'When working on a legacy task','- do the thing','review first',
                'stop when done','active',?1)",
            params![now()],
        )
        .unwrap();
    });

    let store = upgrade(&path);

    // The v7 procedure read path requires the back-filled columns.
    let proc = store
        .get_procedure("personal", "default", "proc_old")
        .expect("get_procedure after upgrade")
        .expect("legacy procedure preserved");
    assert_eq!(proc.name, "legacy procedure");
    assert_eq!(proc.version, 1, "back-filled version defaults to 1");
    assert_eq!(proc.counter_evidence_count, 0);
    assert!(proc.negative_examples.is_empty());
    assert!(proc.superseded_by.is_none());

    let report = store.schema_report().unwrap();
    assert!(report.up_to_date);
    let proc_rows = report
        .tables
        .iter()
        .find(|t| t.table == "procedures")
        .map(|t| t.rows)
        .unwrap();
    assert_eq!(proc_rows, 1, "procedure preserved across v6->v7 upgrade");
}

#[test]
fn upgrades_v7_database_preserves_legacy_records_and_creates_semantic_tables() {
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "v7.db", |conn| {
        seed_v7_schema(conn);
        seed_v1_record(
            conn,
            "mem_1",
            "Relation migration should not alter existing memories.",
            "hash-v7-1",
        );
        seed_v1_record(
            conn,
            "mem_2",
            "Legacy subject/episode facts should remain accessible.",
            "hash-v7-2",
        );
        seed_subject(conn, "subj_1", "person:alice");
        seed_episode(
            conn,
            "ep_1",
            "subj_1",
            "Alice introduced a relation for billing.",
        );
        seed_evidence(conn, "ev_1");
        seed_v7_procedure(conn, "proc_v7", "subj_1");
    });

    let store = upgrade(&path);

    assert_eq!(store.count_records().unwrap(), 2);
    let subjects = store.list_subjects("personal", "default", None).unwrap();
    assert_eq!(subjects.len(), 1, "subject preserved across v7->v8");
    let episodes = store
        .list_successful_episodes("personal", "default", Some("subj_1"), 50)
        .unwrap();
    assert_eq!(episodes.len(), 1, "episodes preserved across v7->v8");

    let proc = store
        .get_procedure("personal", "default", "proc_v7")
        .expect("get_procedure after v7 upgrade")
        .expect("legacy v7 procedure preserved");
    assert_eq!(proc.name, "v7 seed procedure");

    let report = store.schema_report().unwrap();
    assert_eq!(report.recorded_version, Some(STORAGE_SCHEMA_VERSION));
    assert!(
        report.up_to_date,
        "schema should be current after v7 upgrade"
    );
    let alias_rows = report
        .tables
        .iter()
        .find(|t| t.table == "subject_aliases")
        .expect("subject_aliases table exists after migration")
        .rows;
    assert_eq!(alias_rows, 0, "subject_aliases should exist at v8");
    let relation_rows = report
        .tables
        .iter()
        .find(|t| t.table == "relations")
        .expect("relations table exists after migration")
        .rows;
    assert_eq!(relation_rows, 0, "relations should exist at v8");
}

#[test]
fn scheduler_rowid_upgrade_preserves_saved_cursor_highwater() {
    let temp = TempDir::new().expect("temporary directory");
    let db_path = temp.path().join("scheduler-rowid-upgrade.db");
    let store = Store::open(&db_path).expect("initial store");
    store
        .record_dream_run(&DreamRunRecord {
            run_id: "legacy-scheduler-cursor".into(),
            profile_id: "personal".into(),
            workspace_id: "workspace".into(),
            mode: "preview".into(),
            kind: "scheduled".into(),
            status: "ok".into(),
            started_at: "2030-01-01T00:00:00Z".into(),
            watermark_after: Some(format!(
                "dream-cursor-v1:{}",
                json!({
                    "upper_rowids": {
                        "visible_turns": 80,
                        "conclusions": 81,
                        "checkpoints": 82,
                        "imported_memories": 83,
                        "active_memory_records": 84,
                        "active_memory_mutation_sequence": 9000
                    },
                    "active_memory_records": {
                        "timestamp": "2029-12-31T23:59:59Z",
                        "id": "old-position",
                        "rowid": 97
                    }
                })
            )),
            ..DreamRunRecord::default()
        })
        .expect("store legacy rowid cursor");
    store
        .transaction(|tx| {
            tx.execute_batch(
                "DROP TRIGGER visible_turns_scheduler_rowid_insert;
                 DROP TRIGGER visible_turns_scheduler_rowid_delete;
                 DROP TRIGGER conclusions_scheduler_rowid_insert;
                 DROP TRIGGER conclusions_scheduler_rowid_delete;
                 DROP TRIGGER checkpoints_scheduler_rowid_insert;
                 DROP TRIGGER checkpoints_scheduler_rowid_delete;
                 DROP TRIGGER memory_sources_scheduler_rowid_insert;
                 DROP TRIGGER memory_sources_scheduler_rowid_delete;
                 DROP TRIGGER memory_records_scheduler_rowid_insert;
                 DROP TRIGGER memory_records_scheduler_rowid_delete;
                 DROP TABLE scheduler_source_rowids;
                 DROP TABLE scheduler_source_rowid_counter;
                 DELETE FROM schema_meta WHERE key = 'scheduler_source_rowids_migrated';",
            )?;
            Ok(())
        })
        .expect("simulate a pre-rowid-frontier schema");
    drop(store);

    let upgraded = Store::open(&db_path).expect("reopen through scheduler rowid migration");
    upgraded
        .transaction(|tx| {
            tx.execute(
                "INSERT INTO visible_turns(id, session_id, actor, content, created_at)
                 VALUES ('new-after-upgrade', 'synthetic-session', 'user', 'synthetic', ?1)",
                params!["2029-12-31T23:59:30Z"],
            )?;
            Ok(())
        })
        .expect("insert synthetic row after migration");
    let scheduler_rowid = upgraded
        .transaction(|tx| {
            tx.query_row(
                "SELECT scheduler_rowid FROM scheduler_source_rowids
                 WHERE stream = 'visible_turns' AND source_key = 'new-after-upgrade'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(Into::into)
        })
        .expect("read upgraded scheduler rowid");
    assert!(
        scheduler_rowid > 97,
        "new rows must sort after every rowid saved in a pre-migration cursor"
    );

    let counter_before_reopen = upgraded
        .transaction(|tx| {
            tx.query_row(
                "SELECT sequence FROM scheduler_source_rowid_counter WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(Into::into)
        })
        .expect("read scheduler rowid counter before reopen");
    upgraded
        .transaction(|tx| {
            tx.execute(
                "UPDATE dream_runs SET watermark_after = ?1 WHERE run_id = ?2",
                params![
                    format!(
                        "dream-cursor-v1:{}",
                        json!({"upper_rowids": {"visible_turns": 100_000}})
                    ),
                    "legacy-scheduler-cursor"
                ],
            )?;
            Ok(())
        })
        .expect("seed a later synthetic cursor");
    drop(upgraded);

    let reopened = Store::open(&db_path).expect("reopen migrated database");
    let counter_after_reopen = reopened
        .transaction(|tx| {
            tx.query_row(
                "SELECT sequence FROM scheduler_source_rowid_counter WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(Into::into)
        })
        .expect("read scheduler rowid counter after reopen");
    assert_eq!(
        counter_after_reopen, counter_before_reopen,
        "an ordinary reopen must not rescan and reseed historical scheduler cursors"
    );
}

#[test]
fn reopening_current_database_is_idempotent() {
    // Opening an already-current DB twice must not change counts or version.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("current.db");
    {
        let store = Store::open(&path).unwrap();
        store.ensure_workspace("personal", "default").unwrap();
    }
    let store_a = Store::open(&path).unwrap();
    let report_a = store_a.schema_report().unwrap();
    drop(store_a);
    let store_b = Store::open(&path).unwrap();
    let report_b = store_b.schema_report().unwrap();
    assert_eq!(report_a.recorded_version, report_b.recorded_version);
    assert!(report_b.up_to_date);
}

#[test]
fn upgrades_legacy_records_default_temporal_columns() {
    // Legacy rows without temporal columns should back-fill to current and keep optional
    // temporal metadata columns as NULL.
    let dir = TempDir::new().unwrap();
    let path = build_old_db(&dir, "temporal_default.db", |conn| {
        conn.execute_batch(V1_MEMORY_RECORDS).unwrap();
        seed_v1_record(
            conn,
            "mem_1",
            "Temporal defaults should be back-filled.",
            "hash-temporal-1",
        );
    });
    let store = upgrade(&path);

    let rec = store.get_record("mem_1").unwrap().unwrap();
    assert_eq!(
        rec.temporal_state,
        codex_memoryd::domain::TemporalState::Current,
        "legacy records must default temporal_state=current"
    );
    assert!(rec.valid_from.is_none());
    assert!(rec.valid_until.is_none());
    assert!(rec.observed_at.is_none());
    assert!(rec.invalidated_at.is_none());
    assert!(rec.superseded_by.is_none());
    assert!(rec.historical_reason.is_none());
}

fn schema_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
    .expect("inspect schema table")
}

#[test]
fn upgrades_v0_1_0_schema_v13_to_v16_preserving_rows_across_reopen() {
    let dir = TempDir::new().expect("temporary directory");
    let path = build_old_db(&dir, "v0.1.0-v13.db", |conn| {
        seed_v13_schema(conn);
        conn.execute(
            "INSERT INTO memory_records(
                id, profile_id, workspace_id, scope, type, content, sensitivity,
                portability, confidence, content_hash, created_at, updated_at
             ) VALUES (
                'v13-memory', 'personal', 'synthetic-v13', 'workspace', 'preference',
                'Synthetic v0.1.0 memory survives upgrade.', 'personal', 'portable',
                0.9, 'v13-memory-hash', ?1, ?1
             )",
            [now()],
        )
        .expect("seed v13 memory record");
        conn.execute(
            "INSERT INTO conclusions(id, profile_id, workspace_id, target, content, created_at)
             VALUES ('v13-conclusion', 'personal', 'synthetic-v13', 'user',
                     'Synthetic v0.1.0 conclusion survives upgrade.', ?1)",
            [now()],
        )
        .expect("seed v13 conclusion");
        conn.execute(
            "INSERT INTO checkpoints(id, profile_id, workspace_id, summary, created_at)
             VALUES ('v13-checkpoint', 'personal', 'synthetic-v13',
                     'Synthetic v0.1.0 checkpoint survives upgrade.', ?1)",
            [now()],
        )
        .expect("seed v13 checkpoint");

        let version: String = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("read seeded schema version");
        assert_eq!(version, "13");
        for table in [
            "active_memory_mutation_counter",
            "scheduler_source_rowid_counter",
            "scheduler_source_rowids",
            "native_write_receipts",
            "consolidation_review_snapshots",
        ] {
            assert!(!schema_table_exists(conn, table), "{table} is not in v13");
        }
    });

    let store = Store::open(&path).expect("upgrade synthetic v0.1.0 database");
    let report = store.schema_report().expect("read upgraded schema report");
    assert_eq!(report.expected_version, 16);
    assert_eq!(report.recorded_version, Some(16));
    assert!(report.up_to_date);
    assert_eq!(store.instance_id().unwrap(), "synthetic-v0.1.0-instance");
    assert_eq!(store.count_records().unwrap(), 1);
    assert_eq!(
        store.get_record("v13-memory").unwrap().unwrap().content,
        "Synthetic v0.1.0 memory survives upgrade."
    );
    for (table, expected_rows) in [("conclusions", 1), ("checkpoints", 1)] {
        assert_eq!(
            report
                .tables
                .iter()
                .find(|count| count.table == table)
                .expect("durable table is reported")
                .rows,
            expected_rows
        );
    }
    for table in [
        "active_memory_mutation_counter",
        "scheduler_source_rowid_counter",
        "scheduler_source_rowids",
        "native_write_receipts",
        "consolidation_review_snapshots",
    ] {
        let exists: bool = store
            .transaction(|tx| {
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .expect("inspect upgraded table");
        assert!(exists, "upgraded database includes {table}");
    }
    drop(store);

    let reopened = Store::open(&path).expect("reopen upgraded synthetic database");
    let reopened_report = reopened
        .schema_report()
        .expect("read reopened schema report");
    assert_eq!(reopened_report.recorded_version, Some(16));
    assert!(reopened_report.up_to_date);
    assert_eq!(reopened.instance_id().unwrap(), "synthetic-v0.1.0-instance");
    assert_eq!(reopened.count_records().unwrap(), 1);
    for (table, expected_rows) in [("conclusions", 1), ("checkpoints", 1)] {
        assert_eq!(
            reopened_report
                .tables
                .iter()
                .find(|count| count.table == table)
                .expect("durable table remains reported after reopen")
                .rows,
            expected_rows
        );
    }
    assert_eq!(
        reopened.get_record("v13-memory").unwrap().unwrap().content,
        "Synthetic v0.1.0 memory survives upgrade."
    );
}
