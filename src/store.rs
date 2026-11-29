//! Durable storage layer over SQLite (SPEC §3.1, §4). Owns the connection pool,
//! migrations, the FTS5 capability probe with LIKE fallback, and all CRUD /
//! search / dedupe operations.
//!
//! The store is intentionally free of policy logic: callers (ingest, server)
//! screen content via [`crate::policy`] before persisting.

use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::path::PathBuf;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::params;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use serde_json::json;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::Duration;
use time::OffsetDateTime;

use crate::consolidation::{
    ConsolidationBatch, ConsolidationCandidate, ConsolidationDecision, ConsolidationMode,
    ConsolidationOperation, ConsolidationPolicy, ConsolidationReviewAction,
    ConsolidationReviewAuthorization, ConsolidationReviewProposal, ConsolidationReviewSnapshot,
};
use crate::domain::Checkpoint;
use crate::domain::Conclusion;
use crate::domain::Episode;
use crate::domain::MemoryRecord;
use crate::domain::MemorySource;
use crate::domain::Portability;
use crate::domain::Procedure;
use crate::domain::Profile;
use crate::domain::RecordType;
use crate::domain::Relation;
use crate::domain::RelationExpansion;
use crate::domain::Scope;
use crate::domain::Sensitivity;
use crate::domain::Subject;
use crate::domain::SubjectAlias;
use crate::domain::SubjectKind;
use crate::domain::TemporalState;
use crate::domain::VisibleTurn;
use crate::error::Error;
use crate::error::ErrorCode;
use crate::error::Result;
use crate::ids;
use crate::protocol::DreamJobBudget;
use crate::protocol::DreamJobProvider;

pub(crate) struct NativeWriteOperation<'a> {
    pub(crate) principal: &'a str,
    pub(crate) id: &'a str,
}

pub const STORAGE_SCHEMA_VERSION: i64 = 16;

const MIGRATION_INIT: &str = include_str!("../migrations/0001_init.sql");
const MIGRATION_FTS: &str = include_str!("../migrations/0002_fts.sql");
const MIGRATION_DREAM_RUNS: &str = include_str!("../migrations/0003_dream_runs.sql");
const MIGRATION_EVIDENCE_LEDGER: &str = include_str!("../migrations/0004_evidence_ledger.sql");
const MIGRATION_SUBJECTS_EPISODES: &str = include_str!("../migrations/0005_subjects_episodes.sql");
const MIGRATION_TRUST_QUARANTINE: &str = include_str!("../migrations/0006_trust_quarantine.sql");
const MIGRATION_PROCEDURES: &str = include_str!("../migrations/0007_procedures.sql");
const MIGRATION_PROCEDURE_LIFECYCLE: &str =
    include_str!("../migrations/0008_procedure_lifecycle.sql");
const MIGRATION_SEMANTIC_RELATIONS: &str =
    include_str!("../migrations/0009_semantic_relations.sql");
const MIGRATION_TEMPORAL_RECORDS: &str = include_str!("../migrations/0010_temporal_records.sql");
const MIGRATION_DREAM_JOBS: &str = include_str!("../migrations/0011_dream_jobs.sql");
const MIGRATION_PORTABLE_BUNDLES: &str = include_str!("../migrations/0012_portable_bundles.sql");
const MIGRATION_CONSOLIDATION_PROPOSALS: &str =
    include_str!("../migrations/0013_consolidation_proposals.sql");
const MIGRATION_SCHEDULER_MUTATION_FRONTIER: &str =
    include_str!("../migrations/0014_scheduler_mutation_frontier.sql");
const MIGRATION_SCHEDULER_NONREUSABLE_SOURCE_ROWIDS: &str =
    include_str!("../migrations/0015_scheduler_nonreusable_source_rowids.sql");
const MIGRATION_REVIEWED_LIFECYCLE: &str =
    include_str!("../migrations/0016_reviewed_lifecycle.sql");
const SCHEDULER_SOURCE_ROWIDS_MIGRATION_KEY: &str = "scheduler_source_rowids_migrated";

type SqlitePool = Pool<SqliteConnectionManager>;

/// Sync cursor timestamps: (last_started_at, last_completed_at, last_error).
pub type SyncCursorTimes = (Option<String>, Option<String>, Option<String>);

/// Append-only evidence ledger row.
#[derive(Debug, Clone)]
pub struct EvidenceLedgerEntry {
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub subject_key: Option<String>,
    pub source_kind: String,
    pub source_id: Option<String>,
    pub source_path: Option<String>,
    pub source_hash: String,
    pub safe_summary: String,
    pub policy_state: String,
    pub metadata: Value,
}

/// Sanitized evidence-ledger data used by portability projections.
#[derive(Debug, Clone)]
pub struct EvidenceLedgerRecord {
    pub id: String,
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub subject_key: Option<String>,
    pub source_kind: String,
    pub source_id: Option<String>,
    pub source_path: Option<String>,
    pub source_hash: String,
    pub safe_summary: String,
    pub policy_state: String,
    pub created_at: String,
    pub trust_state: String,
    pub trust_score: f64,
    pub metadata: Value,
}

#[derive(Debug, Clone)]
pub struct DreamRunAudit {
    pub id: String,
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub mode: String,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub implementation_version: String,
    pub config_hash: String,
    pub ruleset_version: String,
    pub fixture_schema_version: Option<String>,
    pub source_window_start: Option<String>,
    pub source_window_end: Option<String>,
    pub source_counts: Value,
    pub candidate_counts: Value,
    pub created_count: i64,
    pub archived_count: i64,
    pub rejected_count: i64,
    pub error_summary: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DreamRunRecord {
    pub run_id: String,
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub mode: String,
    pub kind: String,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub watermark_before: Option<String>,
    pub watermark_after: Option<String>,
    pub error: Option<String>,
    pub candidates: usize,
    pub created: usize,
    pub archived: usize,
    pub limits_hit: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DreamRunSummary {
    pub id: String,
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub mode: String,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub source_window_start: Option<String>,
    pub source_window_end: Option<String>,
    pub created_count: i64,
    pub archived_count: i64,
    pub rejected_count: i64,
    pub error_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DreamJobRecord {
    pub id: String,
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub kind: String,
    pub mode: String,
    pub status: String,
    pub budget: DreamJobBudget,
    pub provider: DreamJobProvider,
    pub created_at: String,
    pub updated_at: String,
    pub last_run_id: Option<String>,
    pub last_run_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ConsolidationProposalRecord {
    pub batch: ConsolidationBatch,
    pub decisions: Option<Vec<ConsolidationDecision>>,
    pub status: String,
}

#[derive(Debug, Clone, Default)]
pub struct ScheduledDreamRunSummary {
    pub run_id: String,
    pub status: String,
    pub completed_at: Option<String>,
    pub watermark_after: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionActivity {
    pub started_at: Option<String>,
    pub last_activity_at: Option<String>,
    pub turn_count: usize,
}

/// Normalize and cap a ledger summary so callers can safely pass content
/// excerpts, policy reasons, or operation summaries without raw blobs.
pub fn ledger_safe_summary(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}

/// Filters applied to a record query.
#[derive(Debug, Clone, Default)]
pub struct RecordQuery {
    pub profile_id: Option<String>,
    pub workspace_id: Option<String>,
    pub repo_id: Option<String>,
    pub record_type: Option<RecordType>,
    pub scope: Option<Scope>,
    pub include_archived: bool,
    pub recency_cutoff: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

/// Counts of records omitted before recall ranking for deterministic storage reasons.
#[derive(Debug, Clone, Default)]
pub struct RecallOmissionCounts {
    pub archived: usize,
    pub secret_blocked: usize,
    pub quarantined: usize,
}

/// A new memory record to upsert. The store computes nothing here except
/// applying defaults; ids/hashes come from the caller.
#[derive(Debug, Clone)]
pub struct NewRecord {
    pub profile_id: String,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub subject_id: Option<String>,
    pub episode_id: Option<String>,
    pub scope: Scope,
    pub record_type: RecordType,
    pub content: String,
    pub related_files: Vec<String>,
    pub tags: Vec<String>,
    pub sensitivity: Sensitivity,
    pub portability: Portability,
    pub confidence: f64,
    pub source_ids: Vec<String>,
    pub content_hash: String,
    pub supersedes: Vec<String>,
    pub metadata: Value,
}

/// The result of an idempotent upsert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertOutcome {
    Created(String),
    Skipped(String),
}

/// Durable source identity carried by a portable bundle origin mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableObjectOrigin {
    pub origin_instance_id: String,
    pub object_kind: String,
    pub origin_object_id: String,
    pub local_object_id: String,
    pub imported_object_digest: String,
    pub canonical: bool,
    pub first_bundle_id: String,
    pub imported_at: String,
}

impl UpsertOutcome {
    pub fn id(&self) -> &str {
        match self {
            UpsertOutcome::Created(id) | UpsertOutcome::Skipped(id) => id,
        }
    }
    pub fn created(&self) -> bool {
        matches!(self, UpsertOutcome::Created(_))
    }
}

fn merge_allowlisted_metadata(
    existing: &MemoryRecord,
    incoming: &NewRecord,
    original: &Value,
) -> Value {
    let Some(existing_object) = existing.metadata.as_object() else {
        return existing.metadata.clone();
    };
    let Some(incoming_object) = incoming.metadata.as_object() else {
        return existing.metadata.clone();
    };
    // A content-hash collision is not proof that two writers described the
    // same conclusion. Only legacy conclusion records with the same identity
    // tuple may receive provenance backfill.
    if existing_object.get("origin").and_then(Value::as_str) != Some("conclusion")
        || incoming_object.get("origin").and_then(Value::as_str) != Some("conclusion")
        || existing_object.get("target") != incoming_object.get("target")
        || existing.scope != incoming.scope
        || existing.profile_id != incoming.profile_id
        || existing.workspace_id != incoming.workspace_id
        || existing.repo_id != incoming.repo_id
        || existing.record_type != incoming.record_type
    {
        return existing.metadata.clone();
    }
    let Some(incoming_provenance) = original.as_object() else {
        return existing.metadata.clone();
    };
    let mut result = existing_object.clone();
    let mut provenance = result
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in [
        "source_kind",
        "actor",
        "write_origin",
        "execution_context",
        "session_id",
    ] {
        if let Some(value) = incoming_provenance.get(key).and_then(Value::as_str) {
            if let Some(old) = provenance.get(key).and_then(Value::as_str) {
                if old != value {
                    return existing.metadata.clone();
                }
            } else if !value.trim().is_empty() && !value.contains(['\r', '\n']) {
                provenance.insert(key.to_string(), Value::String(value.to_string()));
            }
        }
    }
    if let (Some(old), Some(new)) = (
        existing_object.get("actor").and_then(Value::as_str),
        incoming_provenance.get("actor").and_then(Value::as_str),
    ) {
        if old != new {
            return existing.metadata.clone();
        }
    }
    if !provenance.is_empty() {
        result.insert("provenance".to_string(), Value::Object(provenance));
    }
    Value::Object(result)
}

/// Enforce the active consolidation budget before an apply transaction can
/// mutate any memory records.
fn enforce_consolidation_budget(
    batch: &ConsolidationBatch,
    policy: &crate::consolidation::ConsolidationPolicy,
) -> Result<()> {
    let over_budget = |name: &str, actual: usize, limit: usize| {
        Error::new(
            ErrorCode::BundleLimitExceeded,
            format!("consolidation {name} budget exceeded: {actual} > {limit}"),
        )
    };
    let candidate_count = batch.candidates.len();
    if candidate_count > policy.budget.max_candidates {
        return Err(over_budget(
            "max_candidates",
            candidate_count,
            policy.budget.max_candidates,
        ));
    }

    let source_records = batch
        .candidates
        .iter()
        .flat_map(|candidate| candidate.source_ids.iter())
        .collect::<BTreeSet<_>>()
        .len();
    if source_records > policy.budget.max_source_records {
        return Err(over_budget(
            "max_source_records",
            source_records,
            policy.budget.max_source_records,
        ));
    }

    let input_payload = batch
        .candidates
        .iter()
        .map(|candidate| (&candidate.source_ids, &candidate.supporting_spans))
        .collect::<Vec<_>>();
    let input_bytes = serde_json::to_vec(&input_payload)?.len();
    if input_bytes > policy.budget.max_input_bytes {
        return Err(over_budget(
            "max_input_bytes",
            input_bytes,
            policy.budget.max_input_bytes,
        ));
    }

    let output_claims = batch
        .candidates
        .iter()
        .map(|candidate| &candidate.claim)
        .collect::<Vec<_>>();
    let output_bytes = serde_json::to_vec(&output_claims)?.len();
    if output_bytes > policy.budget.max_output_bytes {
        return Err(over_budget(
            "max_output_bytes",
            output_bytes,
            policy.budget.max_output_bytes,
        ));
    }
    Ok(())
}

/// The durable store handle. Cloneable (shares the pool).
#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    review_approval_public_key: Option<String>,
    fts_enabled: bool,
    path: PathBuf,
    degraded_reasons: Vec<String>,
}

/// Storage engine family used by the durable store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageBackendKind {
    /// The current local SQLite backend driven through `rusqlite`.
    Sqlite,
}

/// Search implementation currently available for the durable store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageSearchMode {
    /// SQLite FTS5 virtual tables are available.
    Fts5,
    /// FTS5 is unavailable; search falls back to bounded `LIKE` queries.
    LikeFallback,
}

/// Description-only storage backend capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageBackendInfo {
    pub kind: StorageBackendKind,
    pub driver: &'static str,
    pub local: bool,
    pub remote: bool,
    pub writable: bool,
    pub search_mode: StorageSearchMode,
    pub backup_supported: bool,
    pub sync_supported: bool,
    pub degraded_reasons: Vec<String>,
}

fn review_stale(reason: &str) -> Error {
    Error::new(ErrorCode::BundlePlanStale, reason)
}

impl Store {
    /// Open (or create) the SQLite store at `path`, run migrations, and probe
    /// FTS5. An in-memory store is created when `path` is `:memory:`.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let path = path.as_ref().to_path_buf();
        let is_memory = path.as_os_str() == ":memory:";
        let manager = if is_memory {
            SqliteConnectionManager::memory()
        } else {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        Error::storage(format!(
                            "create storage dir {}: {e}; check --db/CODEX_MEMORYD_DB path and directory permissions",
                            parent.display()
                        ))
                    })?;
                }
            }
            // Enable WAL once, up front, on a single connection. WAL is a
            // persistent property of the database file, so pooled connections
            // inherit it without each having to switch journal mode — which
            // would otherwise race to "database is locked" on a fresh file.
            let bootstrap = rusqlite::Connection::open(&path)
                .map_err(|e| Error::storage(format!("open {}: {e}", path.display())))?;
            bootstrap
                .execute_batch("PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;")
                .map_err(|e| {
                    Error::storage(format!(
                        "enable WAL for {}: {e}; check database write permissions",
                        path.display()
                    ))
                })?;
            SqliteConnectionManager::file(&path)
        };
        // Per-connection pragmas. journal_mode is intentionally NOT set here: it
        // is already persisted on the file (or irrelevant for in-memory).
        let manager = manager.with_init(|conn| {
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA foreign_keys = ON;
                 PRAGMA synchronous = NORMAL;",
            )?;
            Ok(())
        });

        // In-memory pools must use a single connection or each checkout gets a
        // fresh empty database. Use max_size = 1 for memory.
        let max_size = if is_memory { 1 } else { 8 };
        let pool = Pool::builder()
            .max_size(max_size)
            .build(manager)
            .map_err(|e| Error::storage(format!("build pool: {e}")))?;

        let mut store = Store {
            pool,
            review_approval_public_key: None,
            fts_enabled: false,
            path,
            degraded_reasons: Vec::new(),
        };
        store.migrate()?;
        Ok(store)
    }

    pub(crate) fn with_review_approval_key(mut self, public_key: Option<String>) -> Self {
        if public_key.is_some() {
            self.review_approval_public_key = public_key;
        }
        self
    }

    pub(crate) fn owner_approval_required(&self) -> bool {
        self.review_approval_public_key.is_some()
    }

    pub(crate) fn require_unsigned_dream_allowed(&self) -> Result<()> {
        if self.owner_approval_required() {
            return Err(Error::policy(
                "Dreamer mutations require proposal-bound owner approval",
            ));
        }
        Ok(())
    }

    fn conn(&self) -> Result<r2d2::PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(Error::from)
    }

    /// Run a logical import as one SQLite transaction. The callback may stage
    /// many rows, but none become durable unless it returns successfully.
    pub fn transaction<T>(
        &self,
        operation: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let value = operation(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Run a logical import under SQLite's immediate write lock. Portable
    /// bundle apply uses this to make its revalidation and writes one atomic
    /// destination operation.
    pub fn transaction_immediate<T>(
        &self,
        operation: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = operation(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    pub(crate) fn native_write<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        operation: Option<&NativeWriteOperation<'_>>,
        kind: &str,
        scope: (&str, &str, Option<&str>),
        request: &impl serde::Serialize,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<(T, bool)> {
        let Some(operation) = operation else {
            return self.transaction_immediate(write).map(|value| (value, true));
        };
        // The typed request normalizes structural defaults. JSON object keys
        // are sorted, including nested request metadata.
        let digest = ids::sha256_hex(&serde_json::to_vec(&serde_json::to_value(request)?)?);
        let (profile, workspace, repo) = scope;
        let operation_id = ids::sha256_hex(operation.id.as_bytes());
        let key = params![
            operation.principal,
            kind,
            profile,
            workspace,
            repo.unwrap_or(""),
            operation_id
        ];
        self.transaction_immediate(|tx| {
            let existing: Option<(String, String)> = tx.query_row(
                "SELECT request_digest, receipt_json FROM native_write_receipts
                 WHERE principal = ?1 AND operation = ?2 AND profile_id = ?3
                   AND workspace_id = ?4 AND repo_key = ?5 AND operation_id = ?6",
                key,
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            if let Some((stored_digest, receipt)) = existing {
                if stored_digest != digest {
                    return Err(Error::new(ErrorCode::OperationConflict,
                        "operation ID already has a different request"));
                }
                return Ok((serde_json::from_str(&receipt)?, false));
            }
            let receipt = write(tx)?;
            tx.execute(
                "INSERT INTO native_write_receipts
                 (principal, operation, profile_id, workspace_id, repo_key, operation_id, request_digest, receipt_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![operation.principal, kind, profile, workspace, repo.unwrap_or(""), operation_id,
                    digest, serde_json::to_string(&receipt)?],
            )?;
            Ok((receipt, true))
        })
    }

    /// Persist an immutable consolidation proposal before any application.
    /// Replaying the same batch returns the existing proposal and never
    /// replaces its payload.
    pub fn persist_consolidation_batch(
        &self,
        batch: &ConsolidationBatch,
        decisions: Option<&[ConsolidationDecision]>,
        status: &str,
    ) -> Result<bool> {
        batch.validate().map_err(Error::invalid_request)?;
        if status.trim().is_empty() {
            return Err(Error::invalid_request(
                "consolidation proposal status is required",
            ));
        }
        let batch_json = serde_json::to_string(batch)?;
        let decisions_json = decisions.map(serde_json::to_string).transpose()?;
        let now = ids::now_rfc3339();
        let inserted = self.transaction_immediate(|tx| {
            let changed = tx.execute(
                "INSERT INTO consolidation_proposals(
                    batch_id, scope, proposal_digest, batch_json, decisions_json,
                    status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT DO NOTHING",
                rusqlite::params![
                    batch.batch_id,
                    batch.scope,
                    batch.snapshot_digest,
                    batch_json,
                    decisions_json,
                    status,
                    now
                ],
            )?;
            if changed == 0 {
                let (existing, existing_decisions): (String, Option<String>) = tx.query_row(
                    "SELECT batch_json, decisions_json FROM consolidation_proposals
                     WHERE batch_id = ?1 OR (scope = ?2 AND proposal_digest = ?3)
                     ORDER BY CASE WHEN batch_id = ?1 THEN 0 ELSE 1 END LIMIT 1",
                    rusqlite::params![batch.batch_id, batch.scope, batch.snapshot_digest],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let mut existing_batch: ConsolidationBatch = serde_json::from_str(&existing)?;
                // A later scheduler tick may change only the run identity/cursor.
                // Reuse the immutable proposal, never overwrite its decisions.
                if existing_batch.batch_id != batch.batch_id {
                    existing_batch.batch_id = batch.batch_id.clone();
                    existing_batch.source_cursor = batch.source_cursor.clone();
                }
                if existing_batch != *batch || existing_decisions != decisions_json {
                    return Err(Error::new(
                        ErrorCode::BundlePlanStale,
                        "consolidation batch id already has a different payload",
                    ));
                }
            }
            if changed == 1 {
                for id in batch.candidates.iter().flat_map(|c| c.supersedes.iter()).collect::<BTreeSet<_>>() {
                    let revision = Self::consolidation_record_revision(tx, id)?;
                    tx.execute(
                        "INSERT INTO consolidation_target_revisions(batch_id, record_id, proposed_revision) VALUES (?1, ?2, ?3)",
                        params![batch.batch_id, id, revision],
                    )?;
                }
            }
            Ok(changed == 1)
        })?;
        Ok(inserted)
    }

    /// Resolve the canonical immutable proposal after a different-tick replay.
    pub fn consolidation_batch_id_by_digest(
        &self,
        scope: &str,
        digest: &str,
    ) -> Result<Option<String>> {
        self.conn()?.query_row(
            "SELECT batch_id FROM consolidation_proposals WHERE scope = ?1 AND proposal_digest = ?2",
            params![scope, digest], |row| row.get(0),
        ).optional().map_err(Error::from)
    }

    fn consolidation_record_revision(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<String> {
        let raw: String = tx.query_row(
            "SELECT json_object('hash', content_hash, 'updated', updated_at,
                'sources', source_ids, 'metadata', metadata, 'archived', archived,
                'temporal', temporal_state, 'by', superseded_by, 'supersedes', supersedes,
                'valid_until', valid_until) FROM memory_records WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(ids::sha256_hex(raw.as_bytes()))
    }

    /// Read the exact proposal payload retained by the canonical store.
    pub fn read_consolidation_batch(&self, batch_id: &str) -> Result<Option<ConsolidationBatch>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT batch_json FROM consolidation_proposals WHERE batch_id = ?1",
            rusqlite::params![batch_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw).map_err(Error::from))
        .transpose()
    }

    /// Read the immutable batch together with its persisted decision snapshot.
    pub fn read_consolidation_proposal(
        &self,
        batch_id: &str,
    ) -> Result<Option<ConsolidationProposalRecord>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT batch_json, decisions_json, status
             FROM consolidation_proposals WHERE batch_id = ?1",
            rusqlite::params![batch_id],
            |row| {
                let batch_json: String = row.get(0)?;
                let decisions_json: Option<String> = row.get(1)?;
                let status: String = row.get(2)?;
                Ok((batch_json, decisions_json, status))
            },
        )
        .optional()?
        .map(|(batch_json, decisions_json, status)| {
            let batch = serde_json::from_str(&batch_json)?;
            let decisions = decisions_json
                .map(|raw| serde_json::from_str(&raw))
                .transpose()?;
            Ok(ConsolidationProposalRecord {
                batch,
                decisions,
                status,
            })
        })
        .transpose()
    }

    /// Check whether an inferred candidate repeats a previously rejected
    /// insight without adding a new source lineage root.
    pub fn is_consolidation_candidate_suppressed(
        &self,
        scope: &str,
        candidate: &ConsolidationCandidate,
        retention_days: u32,
        now: &str,
    ) -> Result<bool> {
        if !candidate.inferred {
            return Ok(false);
        }
        if retention_days == 0 {
            return Err(Error::invalid_request(
                "consolidation retention_days must be positive",
            ));
        }
        let cutoff = OffsetDateTime::parse(now, &Rfc3339)
            .map_err(|_| Error::invalid_request("consolidation retention cutoff is invalid"))?
            .checked_sub(Duration::days(i64::from(retention_days)))
            .ok_or_else(|| Error::invalid_request("consolidation retention cutoff is invalid"))?
            .format(&Rfc3339)
            .map_err(|_| Error::invalid_request("consolidation retention cutoff is invalid"))?;
        let fingerprint = crate::consolidation::policy::rejection_fingerprint(candidate);
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT batch_json, decisions_json
             FROM consolidation_proposals
             WHERE scope = ?1 AND created_at >= ?2 AND decisions_json IS NOT NULL",
        )?;
        let rows = stmt.query_map(rusqlite::params![scope, cutoff], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (batch_json, decisions_json) = row?;
            let batch: ConsolidationBatch = serde_json::from_str(&batch_json)?;
            let decisions: Vec<ConsolidationDecision> = serde_json::from_str(&decisions_json)?;
            if decisions.iter().any(|decision| {
                decision.operation == ConsolidationOperation::Reject
                    && batch
                        .candidates
                        .iter()
                        .find(|item| item.candidate_id == decision.candidate_id)
                        .is_some_and(|rejected| {
                            rejected.inferred
                                && crate::consolidation::policy::rejection_fingerprint(rejected)
                                    == fingerprint
                        })
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Withdraw one source within a profile/workspace. Derived records are
    /// invalidated atomically and proposals citing the source become
    /// non-applicable while their audit payload remains inspectable.
    pub fn withdraw_consolidation_source(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_id: &str,
        reason: &str,
    ) -> Result<Vec<String>> {
        if source_id.trim().is_empty() {
            return Err(Error::invalid_request("source id is required"));
        }
        let source_id = source_id.to_string();
        let reason = ledger_safe_summary(reason);
        self.transaction_immediate(|tx| {
            let source_metadata: String = tx
                .query_row(
                    "SELECT metadata FROM memory_sources
                     WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3",
                    params![source_id, profile_id, workspace_id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| Error::not_found("consolidation source not found"))?;
            let now = ids::now_rfc3339();
            let mut source_metadata =
                serde_json::from_str::<Value>(&source_metadata).unwrap_or_else(|_| json!({}));
            if !source_metadata.is_object() {
                source_metadata = json!({});
            }
            if let Some(object) = source_metadata.as_object_mut() {
                object.insert("withdrawn".into(), Value::Bool(true));
                object.insert("withdrawn_at".into(), Value::String(now.clone()));
                object.insert("withdrawal_reason".into(), Value::String(reason.clone()));
            }
            tx.execute(
                "UPDATE memory_sources SET metadata = ?1 WHERE id = ?2",
                params![source_metadata.to_string(), source_id],
            )?;

            let mut records = tx
                .prepare(
                    "SELECT id, metadata FROM memory_records
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND archived = 0
                       AND EXISTS (
                           SELECT 1 FROM json_each(memory_records.source_ids)
                           WHERE json_each.value = ?3
                       )",
                )?
                .query_map(params![profile_id, workspace_id, source_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut withdrawn_records = Vec::with_capacity(records.len());
            for (id, raw_metadata) in records.drain(..) {
                let mut metadata =
                    serde_json::from_str::<Value>(&raw_metadata).unwrap_or_else(|_| json!({}));
                if !metadata.is_object() {
                    metadata = json!({});
                }
                if let Some(object) = metadata.as_object_mut() {
                    object.insert("state".into(), Value::String("invalidated".into()));
                    object.insert("policy_outcome".into(), Value::String("withdrawn".into()));
                    object.insert(
                        "withdrawn_source_id".into(),
                        Value::String(source_id.clone()),
                    );
                    object.insert("withdrawn_at".into(), Value::String(now.clone()));
                    object.insert("historical_reason".into(), Value::String(reason.clone()));
                }
                if tx.execute(
                    "UPDATE memory_records
                     SET archived = 1, temporal_state = 'invalidated',
                         invalidated_at = ?1, valid_until = COALESCE(valid_until, ?1),
                         historical_reason = ?2, updated_at = ?1, metadata = ?3
                     WHERE id = ?4 AND profile_id = ?5 AND workspace_id = ?6 AND archived = 0",
                    params![
                        now,
                        reason,
                        metadata.to_string(),
                        id,
                        profile_id,
                        workspace_id
                    ],
                )? > 0
                {
                    withdrawn_records.push(id);
                }
            }

            let mut proposals = tx
                .prepare(
                    "SELECT p.batch_id, p.batch_json, p.status,
                        EXISTS(SELECT 1 FROM json_each(r.snapshot_json, '$.source_revisions')
                               WHERE key = ?1)
                     FROM consolidation_proposals p
                     LEFT JOIN consolidation_review_snapshots r USING(batch_id)",
                )?
                .query_map([&source_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (batch_id, batch_json, status, in_review_snapshot) in proposals.drain(..) {
                let batch: ConsolidationBatch = serde_json::from_str(&batch_json)?;
                if batch.profile == profile_id
                    && batch.workspace == workspace_id
                    && status != "reverted"
                    && (in_review_snapshot
                        || batch.candidates.iter().any(|candidate| {
                            candidate.source_ids.iter().any(|id| id == &source_id)
                        }))
                {
                    tx.execute(
                        "UPDATE consolidation_proposals
                         SET status = 'rejected', updated_at = ?1 WHERE batch_id = ?2",
                        params![now, batch_id],
                    )?;
                }
            }
            tx.execute(
                "UPDATE evidence_ledger SET policy_state = 'withdrawn'
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND source_id = ?3",
                params![profile_id, workspace_id, source_id],
            )?;
            withdrawn_records.sort();
            Ok(withdrawn_records)
        })
    }

    pub(crate) fn consolidation_review_generation(&self) -> Result<i64> {
        Self::consolidation_review_generation_on(&*self.conn()?)
    }

    fn consolidation_review_generation_on(conn: &rusqlite::Connection) -> Result<i64> {
        Ok(conn.query_row(
            "SELECT generation FROM consolidation_review_generation WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn persist_consolidation_review(
        &self,
        mut batch: ConsolidationBatch,
        mut decisions: Vec<ConsolidationDecision>,
        policy: ConsolidationPolicy,
        principal: &str,
        generation: i64,
        candidate_evidence: BTreeMap<String, BTreeSet<String>>,
    ) -> Result<ConsolidationReviewProposal> {
        batch.validate().map_err(Error::invalid_request)?;
        enforce_consolidation_budget(&batch, &policy)?;
        let profile = Profile::parse(&batch.profile)
            .ok_or_else(|| Error::invalid_request("consolidation batch profile is invalid"))?;
        self.transaction_immediate(|tx| {
            if Self::consolidation_review_generation_on(tx)? != generation {
                return Err(review_stale("consolidation evidence changed during preview"));
            }
            let classifications = batch.candidates.iter()
                .map(|candidate| Self::consolidation_destination(&batch, profile, candidate))
                .collect::<Result<Vec<_>>>()?;
            let supersession_destinations = batch.candidates.iter().zip(&classifications)
                .filter(|(candidate, _)| !candidate.supersedes.is_empty())
                .map(|(_, (_, hash))| hash.clone())
                .collect::<BTreeSet<_>>();
            let mut actions = Vec::with_capacity(batch.candidates.len());
            let mut destinations = BTreeSet::new();
            let mut targets = BTreeSet::new();
            let mut redundant = BTreeSet::new();
            for (candidate, (classification, hash)) in batch.candidates.iter().zip(classifications) {
                // A reaffirmation of the replacement adds no action to the
                // correction already applying that same claim.
                if candidate.supersedes.is_empty() && supersession_destinations.contains(&hash) {
                    redundant.insert(candidate.candidate_id.clone());
                    continue;
                }
                if !destinations.insert(hash.clone()) {
                    return Err(review_stale("multiple reviewed actions share a destination"));
                }
                let existing = Self::consolidation_destination_record(tx, &batch, candidate, &classification, &hash, candidate.supersedes.is_empty())?;
                let reuse_revision = existing.as_deref()
                    .map(|id| Self::review_destination_revision(tx, id)).transpose()?;
                let mut supersedes = BTreeMap::new();
                for id in &candidate.supersedes {
                    if existing.as_ref() == Some(id) || !targets.insert(id.clone()) {
                        return Err(review_stale("reviewed actions have overlapping supersession targets"));
                    }
                    let revision = Self::review_record_revision(tx, id)?;
                    let current: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM memory_records WHERE id = ?1
                         AND profile_id = ?2 AND workspace_id = ?3 AND repo_id IS ?4
                         AND archived = 0 AND temporal_state = 'current' AND trust_state != 'quarantined'
                         AND sensitivity != 'secret_blocked')",
                        params![id, batch.profile, batch.workspace, batch.repo_id], |row| row.get(0),
                    )?;
                    if !current {
                        return Err(review_stale("reviewed supersession target is outside scope or inactive"));
                    }
                    supersedes.insert(id.clone(), revision);
                }
                actions.push(ConsolidationReviewAction {
                    candidate_id: candidate.candidate_id.clone(),
                    record_id: existing.unwrap_or_else(|| ids::new_id("mem")),
                    classification,
                    content_hash: hash,
                    reuse_revision,
                    supersedes,
                });
            }
            // A standalone reaffirmation of a target that this proposal is
            // superseding would reactivate that target. Keep the supersession.
            redundant.extend(actions.iter().filter(|action| {
                action.reuse_revision.is_some() && action.supersedes.is_empty()
                    && targets.contains(&action.record_id)
            }).map(|action| action.candidate_id.clone()));
            actions.retain(|action| !redundant.contains(&action.candidate_id));
            batch.candidates.retain(|candidate| !redundant.contains(&candidate.candidate_id));
            decisions.retain(|decision| !redundant.contains(&decision.candidate_id));
            if actions.iter().any(|action| targets.contains(&action.record_id)) {
                return Err(review_stale("a reviewed destination is also a supersession target"));
            }
            let mut evidence_ids: BTreeSet<_> = batch.candidates.iter()
                .filter_map(|candidate| candidate_evidence.get(&candidate.candidate_id))
                .flatten().cloned().collect();
            let source_events = evidence_ids.iter().map(|id| {
                tx.query_row(
                    "SELECT CASE json_extract(metadata, '$.origin')
                       WHEN 'conclusion' THEN json_extract(metadata, '$.conclusion_id')
                       WHEN 'checkpoint' THEN json_extract(metadata, '$.checkpoint_id')
                     END FROM memory_records WHERE id = ?1",
                    params![id], |row| row.get::<_, Option<String>>(0),
                ).optional().map(|id| id.flatten()).map_err(Error::from)
            }).collect::<Result<Vec<_>>>()?;
            evidence_ids.extend(source_events.into_iter().flatten());
            let source_revisions = evidence_ids.into_iter().map(|id| {
                let revision = Self::review_source_revision(tx, &batch, &id)?;
                Ok((id, revision))
            }).collect::<Result<BTreeMap<_, _>>>()?;
            let instance_id = tx.query_row(
                "SELECT instance_id FROM instance_metadata WHERE singleton_key = 'default'",
                [], |row| row.get(0),
            )?;
            let snapshot = ConsolidationReviewSnapshot {
                instance_id, principal: principal.to_string(), policy, source_revisions, actions,
            };
            let digest = ConsolidationReviewProposal::compute_digest(&batch, &decisions, &snapshot)?;
            batch.snapshot_digest.clone_from(&digest);
            let status = "review_required";
            let now = ids::now_rfc3339();
            tx.execute(
                "INSERT INTO consolidation_proposals(batch_id, scope, proposal_digest,
                     batch_json, decisions_json, status, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?7)",
                params![batch.batch_id, batch.scope, digest, serde_json::to_string(&batch)?,
                    serde_json::to_string(&decisions)?, status, now],
            )?;
            tx.execute(
                "INSERT INTO consolidation_review_snapshots(batch_id, snapshot_json) VALUES (?1, ?2)",
                params![batch.batch_id, serde_json::to_string(&snapshot)?],
            )?;
            for id in targets {
                let revision = Self::consolidation_record_revision(tx, &id)?;
                tx.execute(
                    "INSERT INTO consolidation_target_revisions(batch_id, record_id, proposed_revision)
                     VALUES (?1, ?2, ?3)", params![batch.batch_id, id, revision],
                )?;
            }
            Ok(ConsolidationReviewProposal { batch, decisions, snapshot, digest, status: status.into() })
        })
    }

    pub(crate) fn read_consolidation_review(
        &self,
        batch_id: &str,
    ) -> Result<ConsolidationReviewProposal> {
        Self::read_consolidation_review_on(&*self.conn()?, batch_id)
    }

    fn read_consolidation_review_on(
        conn: &rusqlite::Connection,
        batch_id: &str,
    ) -> Result<ConsolidationReviewProposal> {
        let (batch, decisions, snapshot, digest, status): (String, String, String, String, String) =
            conn.query_row(
                "SELECT p.batch_json, p.decisions_json, r.snapshot_json, p.proposal_digest, p.status
                 FROM consolidation_proposals p JOIN consolidation_review_snapshots r USING(batch_id)
                 WHERE p.batch_id = ?1",
                params![batch_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            ).optional()?.ok_or_else(|| Error::not_found("reviewed consolidation proposal not found"))?;
        let proposal = ConsolidationReviewProposal {
            batch: serde_json::from_str(&batch)?,
            decisions: serde_json::from_str(&decisions)?,
            snapshot: serde_json::from_str(&snapshot)?,
            digest,
            status,
        };
        if proposal.batch.batch_id != batch_id
            || proposal.batch.snapshot_digest != proposal.digest
            || ConsolidationReviewProposal::compute_digest(
                &proposal.batch,
                &proposal.decisions,
                &proposal.snapshot,
            )? != proposal.digest
        {
            return Err(review_stale(
                "stored reviewed consolidation digest mismatch",
            ));
        }
        Ok(proposal)
    }

    fn review_record_revision(conn: &rusqlite::Connection, id: &str) -> Result<String> {
        // Ignore recall bookkeeping, which is not a semantic record revision.
        let mut record = conn
            .query_row(
                &format!("SELECT {RECORD_COLS} FROM memory_records WHERE id = ?1"),
                params![id],
                row_to_record,
            )
            .optional()?
            .ok_or_else(|| review_stale("reviewed memory record no longer exists"))?;
        record.last_used_at = None;
        Ok(ids::sha256_hex(&serde_json::to_vec(&record)?))
    }

    fn review_destination_revision(conn: &rusqlite::Connection, id: &str) -> Result<String> {
        let eligible: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_records WHERE id = ?1
             AND trust_state != 'quarantined' AND sensitivity != 'secret_blocked')",
            params![id],
            |row| row.get(0),
        )?;
        if !eligible {
            return Err(review_stale(
                "reviewed destination is quarantined or blocked",
            ));
        }
        Self::review_record_revision(conn, id)
    }

    fn review_source_revision(
        conn: &rusqlite::Connection,
        batch: &ConsolidationBatch,
        id: &str,
    ) -> Result<String> {
        let (profile, workspace, repo) = (&batch.profile, &batch.workspace, &batch.repo_id);
        let ledger: Vec<String> = conn.prepare(
            "SELECT json_array(event_key, policy_state, trust_state, trust_score, source_hash, metadata)
             FROM evidence_ledger WHERE source_id = ?1 AND profile_id = ?2 AND workspace_id = ?3
               AND (repo_id IS ?4 OR repo_id IS NULL) ORDER BY event_key",
        )?.query_map(params![id, profile, workspace, repo], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let blocked: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM evidence_ledger WHERE source_id = ?1
               AND profile_id = ?2 AND workspace_id = ?3 AND (repo_id IS ?4 OR repo_id IS NULL)
               AND (policy_state = 'withdrawn' OR trust_state = 'quarantined'))",
            params![id, profile, workspace, repo],
            |row| row.get(0),
        )?;
        if blocked {
            return Err(review_stale("reviewed source was withdrawn or quarantined"));
        }
        let in_scope_record: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_records WHERE id = ?1 AND profile_id = ?2
               AND workspace_id = ?3 AND repo_id IS ?4 AND archived = 0
               AND temporal_state NOT IN ('invalidated', 'superseded') AND trust_state != 'quarantined'
               AND sensitivity != 'secret_blocked')",
            params![id, profile, workspace, repo], |row| row.get(0),
        )?;
        if in_scope_record {
            return Ok(ids::sha256_hex(&serde_json::to_vec(&(
                Self::review_record_revision(conn, id)?,
                &ledger,
            ))?));
        }
        // All branches bind the source to its authoritative parent scope.
        // memory_sources have workspace scope and can be lineage roots of
        // in-scope records; the record itself is also pinned.
        let event: Option<String> = conn.query_row(
            "SELECT json_array('turn', t.session_id, t.actor, t.content, t.created_at, t.metadata)
               FROM visible_turns t JOIN sessions s ON s.id = t.session_id
               WHERE t.id = ?1 AND s.profile_id = ?2 AND s.workspace_id = ?3 AND s.repo_id IS ?4
             UNION ALL
             SELECT json_array('conclusion', target, content, source_id, created_at, metadata)
               FROM conclusions WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3 AND repo_id IS ?4
             UNION ALL
             SELECT json_array('checkpoint', session_id, summary, changed_files, decisions, blockers,
                 next_steps, tests_run, tests_not_run, branch, commit_sha, created_at)
               FROM checkpoints WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3 AND repo_id IS ?4
             UNION ALL
             SELECT json_array('source', kind, source_path, source_hash, created_at, ingested_at, metadata)
               FROM memory_sources WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3
                 AND COALESCE(json_extract(metadata, '$.withdrawn'), 0) = 0",
            params![id, profile, workspace, repo], |row| row.get(0),
        ).optional()?;
        let event = event.ok_or_else(|| {
            review_stale("reviewed source is missing, inactive, or outside scope")
        })?;
        Ok(ids::sha256_hex(&serde_json::to_vec(&(event, ledger))?))
    }

    pub(crate) fn apply_reviewed_consolidation(
        &self,
        batch_id: &str,
        policy: &ConsolidationPolicy,
        auth: &ConsolidationReviewAuthorization<'_>,
    ) -> Result<Vec<String>> {
        let proposal = self.read_consolidation_review(batch_id)?;
        self.apply_consolidation_proposal_inner(batch_id, policy, &proposal.decisions, Some(auth))
    }

    /// Apply an already persisted, validated proposal atomically. The caller
    /// must supply the exact decision snapshot that was persisted with it.
    pub fn apply_consolidation_proposal(
        &self,
        batch_id: &str,
        policy: &crate::consolidation::ConsolidationPolicy,
        decisions: &[ConsolidationDecision],
    ) -> Result<Vec<String>> {
        self.apply_consolidation_proposal_inner(batch_id, policy, decisions, None)
    }

    fn apply_consolidation_proposal_inner(
        &self,
        batch_id: &str,
        policy: &ConsolidationPolicy,
        decisions: &[ConsolidationDecision],
        auth: Option<&ConsolidationReviewAuthorization<'_>>,
    ) -> Result<Vec<String>> {
        if auth.is_none() {
            self.require_unsigned_dream_allowed()?;
        }
        let mode = if auth.is_some() {
            ConsolidationMode::Reviewed
        } else {
            ConsolidationMode::Automatic
        };
        if policy.mode != mode {
            return Err(Error::invalid_request(
                "consolidation policy mode does not match apply authority",
            ));
        }
        policy.validate().map_err(Error::invalid_request)?;
        let decisions_json = serde_json::to_string(decisions)?;
        let ids = self.transaction_immediate(|tx| {
            let (batch_json, stored_decisions, status, stored_record_ids):
                (String, Option<String>, String, Option<String>) = tx
                .query_row(
                    "SELECT batch_json, decisions_json, status, applied_record_ids_json
                     FROM consolidation_proposals WHERE batch_id = ?1",
                    rusqlite::params![batch_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?
                .ok_or_else(|| Error::not_found("consolidation proposal not found"))?;
            let reviewed = if let Some(auth) = auth {
                let proposal = Self::read_consolidation_review_on(tx, batch_id)?;
                let key = self.review_approval_public_key.as_deref()
                    .ok_or_else(|| Error::policy("reviewed consolidation approval is not configured"))?;
                proposal.verify_approval(auth, key)?;
                let instance_id: String = tx.query_row(
                    "SELECT instance_id FROM instance_metadata WHERE singleton_key = 'default'",
                    [], |row| row.get(0),
                )?;
                if instance_id != proposal.snapshot.instance_id {
                    return Err(review_stale("reviewed consolidation belongs to a different store"));
                }
                Some(proposal)
            } else {
                Self::reject_reviewed_batch(tx, batch_id)?;
                None
            };
            if status == "reverted" {
                return Err(Error::invalid_request(
                    "consolidation proposal has already been reverted",
                ));
            }
            if status == "rejected" {
                return Err(Error::policy(
                    "consolidation proposal source was withdrawn or rejected",
                ));
            }
            if stored_decisions.as_deref() != Some(decisions_json.as_str()) {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation decision snapshot changed before apply",
                ));
            }
            let batch: ConsolidationBatch = serde_json::from_str(&batch_json)?;
            batch.validate().map_err(Error::invalid_request)?;
            if batch.policy_digest != policy.digest() {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation policy changed before apply",
                ));
            }
            if !policy.scopes.iter().any(|scope| scope == &batch.scope) {
                return Err(Error::policy("consolidation batch scope is outside the active policy"));
            }
            let profile = Profile::parse(&batch.profile)
                .ok_or_else(|| Error::invalid_request("consolidation batch profile is invalid"))?;
            enforce_consolidation_budget(&batch, policy)?;
            if status == "applied" {
                if reviewed.is_some() && stored_record_ids.is_none() {
                    return Err(review_stale("reviewed apply receipt is missing"));
                }
                return stored_record_ids
                    .map(|raw| serde_json::from_str(&raw).map_err(Error::from))
                    .transpose()
                    .map(|ids| ids.unwrap_or_default());
            }
            if let Some(proposal) = &reviewed {
                if status != "review_required" {
                    return Err(review_stale("reviewed consolidation is unavailable for apply"));
                }
                Self::validate_reviewed_revisions(tx, proposal, profile)?;
            }

            let mut applied = Vec::new();
            let mut active_memory_mutation_sequence = None;
            for decision in decisions {
                let Some(candidate) = batch.candidates.iter().find(|item| item.candidate_id == decision.candidate_id) else {
                    return Err(Error::invalid_request("consolidation decision references unknown candidate"));
                };
                if candidate.output_digest != decision.output_digest {
                    return Err(Error::new(ErrorCode::BundlePlanStale, "consolidation output identity changed"));
                }
                if !matches!(decision.operation, ConsolidationOperation::AdoptStatement | ConsolidationOperation::AdoptInference) {
                    continue;
                }
                if !policy.operations.contains(&decision.operation) {
                    return Err(Error::policy("consolidation operation is not permitted by policy"));
                }
                let temporal_state = candidate
                    .temporal_state
                    .as_deref()
                    .map(|value| {
                        TemporalState::parse(value).ok_or_else(|| {
                            Error::invalid_request("consolidation temporal state is invalid")
                        })
                    })
                    .transpose()?
                    .unwrap_or(TemporalState::Current);
                let reused_temporal_state = candidate
                    .temporal_state
                    .as_ref()
                    .map(|_| temporal_state.as_str());
                let reviewed_action = reviewed.as_ref().map(|proposal| {
                    proposal.snapshot.actions.iter().find(|action| action.candidate_id == candidate.candidate_id)
                        .ok_or_else(|| review_stale("reviewed action is missing"))
                }).transpose()?;
                let (classification, exact_content_hash) = if let Some(action) = reviewed_action {
                    (action.classification.clone(), action.content_hash.clone())
                } else {
                    Self::consolidation_destination(&batch, profile, candidate)?
                };
                let existing = if let Some(action) = reviewed_action {
                    action.reuse_revision.as_ref().map(|_| action.record_id.clone())
                } else {
                    Self::consolidation_destination_record(tx, &batch, candidate, &classification, &exact_content_hash, decision.supersedes.is_empty())?
                };
                let (record_id, reused_existing) = if let Some(id) = existing {
                    (id, true)
                } else {
                    let id = reviewed_action.map(|action| action.record_id.clone())
                        .unwrap_or_else(|| ids::new_id("mem"));
                    let now = ids::now_rfc3339();
                    let record = MemoryRecord {
                        id: id.clone(), profile_id: profile.as_str().into(), workspace_id: batch.workspace.clone(),
                        repo_id: batch.repo_id.clone(), subject_id: None, episode_id: None, scope: classification.scope,
                        record_type: classification.record_type, content: candidate.claim.clone(),
                        related_files: classification.related_files, tags: classification.tags,
                        sensitivity: classification.sensitivity, portability: classification.portability,
                        confidence: classification.confidence, source_ids: candidate.source_ids.clone(),
                        content_hash: exact_content_hash, supersedes: vec![], created_at: now.clone(), updated_at: now.clone(),
                        last_used_at: None, archived: false, trust_state: "trusted".into(), trust_score: classification.confidence,
                        quarantine_reason: None, quarantined_at: None, promoted_at: Some(now.clone()),
                        valid_from: None, valid_until: candidate.valid_until.clone(), observed_at: Some(now), invalidated_at: None,
                        superseded_by: None, historical_reason: candidate.historical_reason.clone(), temporal_state,
                        metadata: json!({"origin":"governed_consolidation","batch_id":batch.batch_id,"candidate_id":candidate.candidate_id,"inferred":candidate.inferred,"decision_digest":decision.output_digest,"temporal_state":candidate.temporal_state,"valid_until":candidate.valid_until,"historical_reason":candidate.historical_reason}),
                    };
                    Store::insert_record_in_transaction(tx, &record)?;
                    (id, false)
                };
                if reused_existing {
                    if active_memory_mutation_sequence.is_none() {
                        active_memory_mutation_sequence =
                            Some(next_active_memory_mutation_sequence(tx)?);
                    }
                    let (raw_source_ids, raw_metadata): (String, String) = tx.query_row(
                        "SELECT source_ids, metadata FROM memory_records WHERE id = ?1",
                        rusqlite::params![&record_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    let mut source_ids = json_str_list(&raw_source_ids);
                    for source_id in &candidate.source_ids {
                        if !source_ids.contains(source_id)
                            && (reviewed_action.is_none() || source_id != &record_id)
                        {
                            source_ids.push(source_id.clone());
                        }
                    }
                    let mut metadata = serde_json::from_str::<Value>(&raw_metadata)
                        .unwrap_or_else(|_| json!({}));
                    if !metadata.is_object() {
                        metadata = json!({});
                    }
                    metadata["governed_consolidation_applied"] = Value::Bool(true);
                    let updated = tx.execute(
                        "UPDATE memory_records
                         SET source_ids = ?1,
                             temporal_state = COALESCE(?2, temporal_state),
                             valid_until = COALESCE(?3, valid_until),
                             historical_reason = COALESCE(?4, historical_reason),
                             metadata = ?5, updated_at = ?6, archived = 0,
                             active_memory_mutation_sequence = ?7
                         WHERE id = ?8 AND (archived = 0 OR ?9 = 1)
                           AND COALESCE(temporal_state, 'current') = 'current'",
                        rusqlite::params![
                            serde_json::to_string(&source_ids)?,
                            reused_temporal_state,
                            candidate.valid_until.as_deref(),
                            candidate.historical_reason.as_deref(),
                            metadata.to_string(),
                            ids::now_rfc3339(),
                            active_memory_mutation_sequence
                                .expect("sequence initialized before reused-record update"),
                            &record_id,
                            decision.supersedes.is_empty(),
                        ],
                    )?;
                    if updated != 1 {
                        return Err(Error::new(
                            ErrorCode::BundlePlanStale,
                            "consolidation reused record changed before update",
                        ));
                    }
                }
                Self::apply_consolidation_supersession(
                    tx,
                    &batch.profile,
                    &batch.workspace,
                    batch.repo_id.as_deref(),
                    &record_id,
                    &decision.supersedes,
                    batch_id,
                    &ids::now_rfc3339(),
                )?;
                if !applied.contains(&record_id) {
                    applied.push(record_id);
                }
            }
            tx.execute(
                "UPDATE consolidation_proposals
                 SET status = 'applied', applied_record_ids_json = ?1, updated_at = ?2
                 WHERE batch_id = ?3",
                rusqlite::params![serde_json::to_string(&applied)?, ids::now_rfc3339(), batch_id],
            )?;
            Ok(applied)
        })?;
        Ok(ids)
    }

    fn consolidation_destination(
        batch: &ConsolidationBatch,
        profile: Profile,
        candidate: &ConsolidationCandidate,
    ) -> Result<(crate::policy::Classification, String)> {
        let record_type = RecordType::parse(&candidate.claim_class)
            .ok_or_else(|| Error::invalid_request("consolidation claim class is invalid"))?;
        let classification = crate::policy::classify_as(
            &candidate.claim,
            profile,
            batch.repo_id.is_some(),
            record_type,
        );
        let exact_content_hash = ids::exact_content_hash(
            profile.as_str(),
            &batch.workspace,
            batch.repo_id.as_deref(),
            classification.record_type.as_str(),
            classification.scope.as_str(),
            &candidate.claim,
        );
        Ok((classification, exact_content_hash))
    }

    fn consolidation_destination_record(
        tx: &rusqlite::Transaction<'_>,
        batch: &ConsolidationBatch,
        candidate: &ConsolidationCandidate,
        classification: &crate::policy::Classification,
        exact_content_hash: &str,
        allow_archived_reuse: bool,
    ) -> Result<Option<String>> {
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM memory_records
             WHERE content_hash = ?1 AND profile_id = ?2 AND workspace_id = ?3
               AND repo_id IS ?4 AND type = ?5 AND scope = ?6
               AND archived = 0
               AND COALESCE(temporal_state, 'current') = 'current'
             ORDER BY updated_at DESC, id DESC LIMIT 1",
                rusqlite::params![
                    exact_content_hash,
                    batch.profile,
                    &batch.workspace,
                    batch.repo_id.as_deref(),
                    classification.record_type.as_str(),
                    classification.scope.as_str(),
                ],
                |row| row.get(0),
            )
            .optional()?;
        let existing = match existing {
            Some(id) => Some(id),
            None => tx
                .query_row(
                    "SELECT id FROM memory_records
                     WHERE profile_id = ?1 AND workspace_id = ?2
                       AND repo_id IS ?3 AND type = ?4 AND scope = ?5
                       AND content = ?6 AND archived = 0
                       AND COALESCE(temporal_state, 'current') = 'current'
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    rusqlite::params![
                        batch.profile,
                        &batch.workspace,
                        batch.repo_id.as_deref(),
                        classification.record_type.as_str(),
                        classification.scope.as_str(),
                        &candidate.claim,
                    ],
                    |row| row.get(0),
                )
                .optional()?,
        };
        // Fresh evidence may re-adopt a plainly archived claim, but an
        // inactive replacement must never archive other current targets.
        let existing = if existing.is_none() && allow_archived_reuse {
            tx.query_row(
                "SELECT id FROM memory_records WHERE content_hash = ?1
                 AND profile_id = ?2 AND workspace_id = ?3 AND repo_id IS ?4
                 AND type = ?5 AND scope = ?6 AND archived = 1
                 AND COALESCE(temporal_state, 'current') = 'current'",
                params![
                    exact_content_hash,
                    batch.profile,
                    batch.workspace,
                    batch.repo_id.as_deref(),
                    classification.record_type.as_str(),
                    classification.scope.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?
        } else {
            existing
        };
        if existing.is_none() {
            let inactive_exact: Option<String> = tx
                .query_row(
                    "SELECT id FROM memory_records
                     WHERE content_hash = ?1 AND profile_id = ?2 AND workspace_id = ?3
                       AND repo_id IS ?4 AND type = ?5 AND scope = ?6
                       AND (archived != 0
                            OR COALESCE(temporal_state, 'current') != 'current')
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    rusqlite::params![
                        exact_content_hash,
                        batch.profile,
                        &batch.workspace,
                        batch.repo_id.as_deref(),
                        classification.record_type.as_str(),
                        classification.scope.as_str(),
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if inactive_exact.is_some() {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation exact-hash replacement is inactive",
                ));
            }
        }
        Ok(existing)
    }

    fn validate_reviewed_revisions(
        tx: &rusqlite::Transaction<'_>,
        proposal: &ConsolidationReviewProposal,
        profile: Profile,
    ) -> Result<()> {
        let batch = &proposal.batch;
        for (id, expected) in &proposal.snapshot.source_revisions {
            if Self::review_source_revision(tx, batch, id)? != *expected {
                return Err(review_stale("reviewed source changed before apply"));
            }
        }
        for (candidate, action) in batch.candidates.iter().zip(&proposal.snapshot.actions) {
            let (classification, hash) =
                Self::consolidation_destination(batch, profile, candidate)?;
            if action.candidate_id != candidate.candidate_id
                || action.classification != classification
                || action.content_hash != hash
            {
                return Err(review_stale(
                    "reviewed output classification changed before apply",
                ));
            }
            let existing = Self::consolidation_destination_record(
                tx,
                batch,
                candidate,
                &classification,
                &hash,
                candidate.supersedes.is_empty(),
            )?;
            let unchanged = match (existing.as_deref(), action.reuse_revision.as_deref()) {
                (None, None) => true,
                (Some(id), Some(revision)) if id == action.record_id => {
                    Self::review_destination_revision(tx, id)? == revision
                }
                _ => false,
            };
            if !unchanged {
                return Err(review_stale("reviewed destination changed before apply"));
            }
            for (id, revision) in &action.supersedes {
                if Self::review_record_revision(tx, id)? != *revision {
                    return Err(review_stale(
                        "reviewed supersession target changed before apply",
                    ));
                }
            }
        }
        Ok(())
    }

    fn reject_reviewed_batch(conn: &rusqlite::Connection, batch_id: &str) -> Result<()> {
        let reviewed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM consolidation_review_snapshots WHERE batch_id = ?1)",
            params![batch_id],
            |row| row.get(0),
        )?;
        if reviewed {
            return Err(Error::policy(
                "reviewed consolidation requires proposal-bound approval",
            ));
        }
        Ok(())
    }

    /// Guarded inverse for an applied batch. Records changed after adoption
    /// are left untouched; this is never a whole-database rollback.
    pub fn undo_consolidation_proposal(&self, batch_id: &str) -> Result<Vec<String>> {
        self.require_unsigned_dream_allowed()?;
        self.transaction_immediate(|tx| {
            Self::reject_reviewed_batch(tx, batch_id)?;
            let status: String = tx
                .query_row(
                    "SELECT status FROM consolidation_proposals WHERE batch_id = ?1",
                    rusqlite::params![batch_id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| Error::not_found("consolidation proposal not found"))?;
            if status != "applied" {
                return Err(Error::invalid_request(
                    "only an applied consolidation proposal can be undone",
                ));
            }
            let mut stmt = tx.prepare(
                "SELECT id FROM memory_records
                 WHERE json_extract(metadata, '$.batch_id') = ?1
                   AND archived = 0 AND updated_at = created_at
                 ORDER BY id",
            )?;
            let ids = stmt
                .query_map(rusqlite::params![batch_id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            drop(stmt);
            let mut reverted = Vec::new();
            let mut reactivation_sequence = None;
            for replacement_id in &ids {
                let old_records = tx
                    .prepare(
                        "SELECT id, metadata FROM memory_records
                         WHERE archived = 1 AND temporal_state = 'superseded'
                           AND superseded_by = ?1
                           AND json_extract(metadata, '$.consolidation_batch_id') = ?2",
                    )?
                    .query_map(rusqlite::params![replacement_id, batch_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut unchanged = true;
                for (old_id, _) in &old_records {
                    let expected: Option<String> = tx.query_row(
                        "SELECT applied_revision FROM consolidation_target_revisions WHERE batch_id = ?1 AND record_id = ?2",
                        params![batch_id, old_id], |row| row.get(0),
                    ).optional()?.flatten();
                    let actual = Self::consolidation_record_revision(tx, old_id)?;
                    if expected.as_deref() != Some(actual.as_str()) { unchanged = false; break; }
                }
                if !unchanged { continue; }
                reverted.push(replacement_id.clone());
                for (old_id, raw_metadata) in old_records {
                    let metadata = serde_json::from_str::<Value>(&raw_metadata)
                        .unwrap_or_else(|_| json!({}));
                    let Some(previous) = metadata.get("consolidation_previous") else {
                        continue;
                    };
                    let previous_metadata = metadata
                        .get("consolidation_previous_metadata")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let previous_temporal_state = previous
                        .get("temporal_state")
                        .and_then(Value::as_str)
                        .unwrap_or("current");
                    let previous_archived = previous
                        .get("archived")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let previous_superseded_by = previous
                        .get("superseded_by")
                        .and_then(Value::as_str);
                    let previous_valid_until = previous
                        .get("valid_until")
                        .and_then(Value::as_str);
                    let previous_historical_reason = previous
                        .get("historical_reason")
                        .and_then(Value::as_str);
                    let mutation_sequence = if previous_archived == 0 {
                        if reactivation_sequence.is_none() {
                            reactivation_sequence =
                                Some(next_active_memory_mutation_sequence(tx)?);
                        }
                        reactivation_sequence
                    } else {
                        None
                    };
                    tx.execute(
                        "UPDATE memory_records
                         SET archived = ?1, temporal_state = ?2, superseded_by = ?3,
                             valid_until = ?4, historical_reason = ?5,
                             updated_at = ?6, metadata = ?7,
                             active_memory_mutation_sequence = COALESCE(?9, active_memory_mutation_sequence)
                         WHERE id = ?8",
                        rusqlite::params![
                            previous_archived,
                            previous_temporal_state,
                            previous_superseded_by,
                            previous_valid_until,
                            previous_historical_reason,
                            ids::now_rfc3339(),
                            previous_metadata.to_string(),
                            old_id,
                            mutation_sequence,
                        ],
                    )?;
                }
            }
            for record_id in &reverted {
            tx.execute(
                "UPDATE memory_records
                 SET archived = 1, temporal_state = 'historical',
                     historical_reason = 'governed_consolidation_undo',
                     updated_at = ?1,
                     metadata = json_set(metadata, '$.undo_batch_id', ?2)
                 WHERE json_extract(metadata, '$.batch_id') = ?2 AND id = ?3
                   AND archived = 0 AND updated_at = created_at",
                rusqlite::params![ids::now_rfc3339(), batch_id, record_id],
            )?;
            }
            tx.execute(
                "UPDATE consolidation_proposals SET status = 'reverted', updated_at = ?1 WHERE batch_id = ?2",
                rusqlite::params![ids::now_rfc3339(), batch_id],
            )?;
            Ok(reverted)
        })
    }

    fn apply_consolidation_supersession(
        tx: &rusqlite::Transaction<'_>,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        replacement_id: &str,
        superseded_ids: &[String],
        batch_id: &str,
        now: &str,
    ) -> Result<()> {
        let ids = superseded_ids
            .iter()
            .filter(|id| id.as_str() != replacement_id)
            .cloned()
            .collect::<BTreeSet<_>>();
        if ids.is_empty() {
            return Ok(());
        }

        for superseded_id in &ids {
            let expected: Option<String> = tx.query_row(
                "SELECT proposed_revision FROM consolidation_target_revisions WHERE batch_id = ?1 AND record_id = ?2",
                params![batch_id, superseded_id], |row| row.get(0),
            ).optional()?;
            let actual = Self::consolidation_record_revision(tx, superseded_id)?;
            if expected.as_deref() != Some(actual.as_str()) {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation supersession target revision changed before apply",
                ));
            }
            let state: Option<(i64, String)> = tx
                .query_row(
                    "SELECT archived, COALESCE(temporal_state, 'current')
                 FROM memory_records
                 WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3
                   AND repo_id IS ?4",
                    params![superseded_id, profile_id, workspace_id, repo_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if !matches!(state, Some((0, ref temporal_state)) if temporal_state == "current") {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation supersession target changed before apply",
                ));
            }
        }

        let raw: String = tx.query_row(
            "SELECT supersedes FROM memory_records
         WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3
           AND repo_id IS ?4",
            params![replacement_id, profile_id, workspace_id, repo_id],
            |row| row.get(0),
        )?;
        let mut replacement_supersedes = json_str_list(&raw);
        for superseded_id in &ids {
            if !replacement_supersedes.contains(superseded_id) {
                replacement_supersedes.push(superseded_id.clone());
            }
        }
        tx.execute(
            "UPDATE memory_records
         SET supersedes = ?1
         WHERE id = ?2 AND profile_id = ?3 AND workspace_id = ?4
           AND repo_id IS ?5",
            params![
                serde_json::to_string(&replacement_supersedes)?,
                replacement_id,
                profile_id,
                workspace_id,
                repo_id,
            ],
        )?;

        for superseded_id in &ids {
            let (
                raw,
                valid_until,
                previous_superseded_by,
                previous_historical_reason,
                previous_temporal_state,
                previous_archived,
            ): (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
                i64,
            ) = tx.query_row(
                "SELECT metadata, valid_until, superseded_by, historical_reason,
                        COALESCE(temporal_state, 'current'), archived
                 FROM memory_records
                 WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3
                   AND repo_id IS ?4",
                params![superseded_id, profile_id, workspace_id, repo_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?;
            let mut metadata = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
            if !metadata.is_object() {
                metadata = json!({});
            }
            let previous_metadata = metadata.clone();
            if let Some(object) = metadata.as_object_mut() {
                object.insert("consolidation_previous_metadata".into(), previous_metadata);
                object.insert(
                    "consolidation_previous".into(),
                    json!({
                        "valid_until": valid_until,
                        "superseded_by": previous_superseded_by,
                        "historical_reason": previous_historical_reason,
                        "temporal_state": previous_temporal_state,
                        "archived": previous_archived,
                    }),
                );
                object.insert(
                    "consolidation_batch_id".into(),
                    Value::String(batch_id.into()),
                );
                object.insert("state".into(), Value::String("superseded".into()));
                object.insert("policy_outcome".into(), Value::String("superseded".into()));
                object.insert(
                    "historical_reason".into(),
                    Value::String("superseded by governed consolidation".into()),
                );
                object.insert("archived_at".into(), Value::String(now.into()));
                object.insert("superseded_by".into(), Value::String(replacement_id.into()));
            }
            let changed = tx.execute(
                "UPDATE memory_records
             SET archived = 1, temporal_state = 'superseded', superseded_by = ?1,
                 valid_until = COALESCE(valid_until, ?2),
                 historical_reason = ?3, updated_at = ?2, metadata = ?4
             WHERE id = ?5 AND profile_id = ?6 AND workspace_id = ?7
               AND repo_id IS ?8
               AND archived = 0
               AND COALESCE(temporal_state, 'current') = 'current'",
                params![
                    replacement_id,
                    now,
                    "superseded by governed consolidation",
                    metadata.to_string(),
                    superseded_id,
                    profile_id,
                    workspace_id,
                    repo_id,
                ],
            )?;
            if changed != 1 {
                return Err(Error::new(
                    ErrorCode::BundlePlanStale,
                    "consolidation supersession target changed before apply",
                ));
            }
            let revision = Self::consolidation_record_revision(tx, superseded_id)?;
            tx.execute("UPDATE consolidation_target_revisions SET applied_revision = ?1 WHERE batch_id = ?2 AND record_id = ?3",
                params![revision, batch_id, superseded_id])?;
        }
        Ok(())
    }

    pub fn ensure_workspace_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        profile_id: &str,
        workspace_id: &str,
    ) -> Result<()> {
        let now = ids::now_rfc3339();
        tx.execute(
            "INSERT INTO profiles(id, display_name, created_at, updated_at, default_portability_policy)
             VALUES (?1, ?1, ?2, ?2, 'profile_only')
             ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at",
            params![profile_id, now],
        )?;
        tx.execute(
            "INSERT INTO workspaces(id, profile_id, display_name, created_at, updated_at)
             VALUES (?1, ?2, ?1, ?3, ?3)
             ON CONFLICT(profile_id, id) DO UPDATE SET updated_at = excluded.updated_at",
            params![workspace_id, profile_id, ids::now_rfc3339()],
        )?;
        Ok(())
    }

    pub fn ensure_session_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        profile_id: &str,
        workspace_id: &str,
        source: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO sessions(id, profile_id, workspace_id, repo_id, thread_id, source, started_at, ended_at, metadata)
             VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, NULL, '{}')
             ON CONFLICT(id) DO NOTHING",
            params![session_id, profile_id, workspace_id, source, ids::now_rfc3339()],
        )?;
        Ok(())
    }

    pub fn upsert_source_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        profile_id: &str,
        workspace_id: &str,
        kind: &str,
        source_path: Option<&str>,
        source_hash: &str,
        metadata: &Value,
    ) -> Result<(MemorySource, bool)> {
        if let Some(existing) = tx
            .query_row(
                "SELECT id, profile_id, workspace_id, kind, source_path, source_hash, created_at, ingested_at, metadata
                 FROM memory_sources
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND source_hash = ?3
                   AND (source_path IS ?4 OR source_path = ?4)",
                params![profile_id, workspace_id, source_hash, source_path],
                row_to_source,
            )
            .optional()?
        {
            return Ok((existing, false));
        }
        let now = ids::now_rfc3339();
        let source = MemorySource {
            id: ids::new_id("src"),
            profile_id: profile_id.to_string(),
            workspace_id: workspace_id.to_string(),
            kind: kind.to_string(),
            source_path: source_path.map(ToOwned::to_owned),
            source_hash: source_hash.to_string(),
            created_at: now.clone(),
            ingested_at: now,
            metadata: metadata.clone(),
        };
        tx.execute(
            "INSERT INTO memory_sources(id, profile_id, workspace_id, kind, source_path, source_hash, created_at, ingested_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8)",
            params![source.id, source.profile_id, source.workspace_id, source.kind, source.source_path, source.source_hash, source.created_at, source.metadata.to_string()],
        )?;
        Ok((source, true))
    }

    pub fn insert_visible_turn_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        turn: &VisibleTurn,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO visible_turns(id, session_id, actor, content, created_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                turn.id,
                turn.session_id,
                turn.actor,
                turn.content,
                turn.created_at,
                turn.metadata.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn record_evidence_ledger_in_transaction(
        tx: &rusqlite::Connection,
        entry: &EvidenceLedgerEntry,
    ) -> Result<()> {
        tx.execute(
            "INSERT OR IGNORE INTO evidence_ledger(
                id, event_key, profile_id, workspace_id, repo_id, subject_key,
                source_kind, source_id, source_path, source_hash, safe_summary,
                policy_state, created_at, trust_state, trust_score, metadata
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'trusted',1.0,?14)",
            params![
                ids::new_id("led"),
                evidence_ledger_event_key(entry),
                &entry.profile_id,
                &entry.workspace_id,
                &entry.repo_id,
                &entry.subject_key,
                &entry.source_kind,
                &entry.source_id,
                &entry.source_path,
                &entry.source_hash,
                &entry.safe_summary,
                &entry.policy_state,
                ids::now_rfc3339(),
                entry.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn record_policy_event_in_transaction(
        tx: &rusqlite::Connection,
        profile_id: Option<&str>,
        workspace_id: Option<&str>,
        kind: &str,
        code: &str,
        reason: &str,
        context: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO policy_events(id, profile_id, workspace_id, kind, code, reason, context, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![ids::new_id("pol"), profile_id, workspace_id, kind, code, reason, context, ids::now_rfc3339()],
        )?;
        Ok(())
    }

    /// Run migrations and probe FTS5. Idempotent.
    fn migrate(&mut self) -> Result<()> {
        let mut conn = self.conn()?;
        conn.execute_batch(MIGRATION_INIT)?;
        ensure_memory_record_ref_columns(&conn)?;

        // Record schema version in a tiny meta table.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        conn.execute_batch(MIGRATION_DREAM_RUNS)?;
        conn.execute_batch(MIGRATION_EVIDENCE_LEDGER)?;
        conn.execute_batch(MIGRATION_SUBJECTS_EPISODES)?;
        conn.execute_batch(MIGRATION_TRUST_QUARANTINE)?;
        ensure_trust_columns(&conn)?;
        conn.execute_batch(MIGRATION_PROCEDURES)?;
        conn.execute_batch(MIGRATION_PROCEDURE_LIFECYCLE)?;
        ensure_procedure_lifecycle_columns(&conn)?;
        conn.execute_batch(MIGRATION_SEMANTIC_RELATIONS)?;
        conn.execute_batch(MIGRATION_TEMPORAL_RECORDS)?;
        ensure_temporal_columns(&conn)?;
        conn.execute_batch(MIGRATION_DREAM_JOBS)?;
        conn.execute_batch(MIGRATION_PORTABLE_BUNDLES)?;
        conn.execute_batch(MIGRATION_CONSOLIDATION_PROPOSALS)?;
        conn.execute_batch(MIGRATION_SCHEDULER_MUTATION_FRONTIER)?;
        migrate_scheduler_source_rowids(&mut conn)?;
        ensure_column(
            &conn,
            "memory_records",
            "active_memory_mutation_sequence",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_memory_records_active_mutation_sequence
             ON memory_records(active_memory_mutation_sequence);",
        )?;
        ensure_column(
            &conn,
            "consolidation_proposals",
            "applied_record_ids_json",
            "TEXT",
        )?;
        conn.execute_batch(MIGRATION_REVIEWED_LIFECYCLE)?;
        ensure_instance_metadata(&conn)?;
        conn.execute(
            "INSERT INTO schema_meta(key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![STORAGE_SCHEMA_VERSION.to_string()],
        )?;

        // Probe FTS5 by attempting the virtual-table migration. If the SQLite
        // build lacks FTS5, this errors; we then fall back to LIKE search.
        match conn.execute_batch(MIGRATION_FTS) {
            Ok(()) => {
                self.fts_enabled = true;
            }
            Err(err) => {
                self.fts_enabled = false;
                self.degraded_reasons.push(format!(
                    "FTS5 unavailable, using LIKE search fallback: {err}"
                ));
            }
        }
        Ok(())
    }

    pub fn path_display(&self) -> String {
        self.path.display().to_string()
    }

    /// Public, non-secret identity for this logical store. It is stable across
    /// reopen and is copied by the existing SQLite backup path.
    pub fn instance_id(&self) -> Result<String> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT instance_id FROM instance_metadata WHERE singleton_key = 'default'",
            [],
            |row| row.get(0),
        )
        .map_err(Error::from)
    }

    pub fn portable_origin(
        &self,
        origin_instance_id: &str,
        object_kind: &str,
        origin_object_id: &str,
    ) -> Result<Option<PortableObjectOrigin>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT origin_instance_id, object_kind, origin_object_id, local_object_id,
                    imported_object_digest, canonical, first_bundle_id, imported_at
             FROM portable_object_origins
             WHERE origin_instance_id = ?1 AND object_kind = ?2 AND origin_object_id = ?3",
            params![origin_instance_id, object_kind, origin_object_id],
            row_to_portable_origin,
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn portable_origins_for_local(
        &self,
        object_kind: &str,
        local_object_id: &str,
    ) -> Result<Vec<PortableObjectOrigin>> {
        let conn = self.conn()?;
        let mut statement = conn.prepare(
            "SELECT origin_instance_id, object_kind, origin_object_id, local_object_id,
                    imported_object_digest, canonical, first_bundle_id, imported_at
             FROM portable_object_origins
             WHERE object_kind = ?1 AND local_object_id = ?2
             ORDER BY canonical DESC, origin_instance_id, origin_object_id",
        )?;
        let result = statement
            .query_map(
                params![object_kind, local_object_id],
                row_to_portable_origin,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::from);
        result
    }

    pub fn fts_enabled(&self) -> bool {
        self.fts_enabled
    }

    pub fn degraded_reasons(&self) -> &[String] {
        &self.degraded_reasons
    }

    /// Check the storage is writable by running a trivial transaction.
    pub fn backend_info(&self) -> StorageBackendInfo {
        StorageBackendInfo {
            kind: StorageBackendKind::Sqlite,
            driver: "rusqlite",
            local: true,
            remote: false,
            writable: self.writable(),
            search_mode: if self.fts_enabled {
                StorageSearchMode::Fts5
            } else {
                StorageSearchMode::LikeFallback
            },
            backup_supported: true,
            sync_supported: false,
            degraded_reasons: self.degraded_reasons.clone(),
        }
    }

    pub fn writable(&self) -> bool {
        let Ok(conn) = self.conn() else {
            return false;
        };
        conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok()
    }

    /// Run SQLite's `PRAGMA integrity_check` and report whether the database is
    /// structurally sound. Used by the backup/restore workflow and `doctor`.
    pub fn integrity_ok(&self) -> Result<bool> {
        let conn = self.conn()?;
        let result: String = conn.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
        Ok(result.eq_ignore_ascii_case("ok"))
    }

    /// Produce a self-contained backup of this database at `dest` using SQLite's
    /// online backup API. The backup checkpoints WAL content into the
    /// destination file, so the result is consistent without copying `-wal`
    /// sidecars. The source database is not mutated.
    pub fn online_backup_to(&self, dest: impl AsRef<Path>) -> Result<()> {
        let dest = dest.as_ref();
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Error::storage(format!("create backup dir {}: {e}", parent.display()))
                })?;
            }
        }
        let conn = self.conn()?;
        conn.backup(rusqlite::DatabaseName::Main, dest, None)
            .map_err(|e| Error::storage(format!("online backup to {}: {e}", dest.display())))?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Profiles & workspaces
    // ------------------------------------------------------------------

    /// Ensure a profile row exists (idempotent). Display name defaults to the id.
    pub fn ensure_profile(&self, profile_id: &str) -> Result<()> {
        let now = ids::now_rfc3339();
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO profiles(id, display_name, created_at, updated_at, default_portability_policy)
             VALUES (?1, ?1, ?2, ?2, 'profile_only')
             ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at",
            params![profile_id, now],
        )?;
        Ok(())
    }

    /// Ensure a workspace row exists within a profile (idempotent).
    pub fn ensure_workspace(&self, profile_id: &str, workspace_id: &str) -> Result<()> {
        self.ensure_profile(profile_id)?;
        let now = ids::now_rfc3339();
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO workspaces(id, profile_id, display_name, created_at, updated_at)
             VALUES (?1, ?2, ?1, ?3, ?3)
             ON CONFLICT(profile_id, id) DO UPDATE SET updated_at = excluded.updated_at",
            params![workspace_id, profile_id, now],
        )?;
        Ok(())
    }

    /// Check the exact scope without creating it or combining global lists.
    pub fn workspace_exists(&self, profile_id: &str, workspace_id: &str) -> Result<bool> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE profile_id = ?1 AND id = ?2)",
            params![profile_id, workspace_id],
            |row| row.get(0),
        )
        .map_err(Error::from)
    }

    pub fn active_profiles(&self) -> Result<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT id FROM profiles ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn active_workspaces(&self) -> Result<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT DISTINCT id FROM workspaces ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn dream_session_activity(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
    ) -> Result<SessionActivity> {
        let conn = self.conn()?;
        let mut sql = String::from(
            "SELECT MIN(s.started_at), MAX(COALESCE(t.created_at, s.started_at)), COUNT(t.id)
             FROM sessions s
             LEFT JOIN visible_turns t ON t.session_id = s.id
             WHERE s.profile_id = ?1 AND s.workspace_id = ?2",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo) = repo_id {
            sql.push_str(" AND s.repo_id = ?");
            args.push(Box::new(repo.to_string()));
        } else {
            sql.push_str(" AND s.repo_id IS NULL");
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let row = stmt.query_row(params_ref.as_slice(), |row| {
            Ok(SessionActivity {
                started_at: row.get(0)?,
                last_activity_at: row.get(1)?,
                turn_count: row.get::<_, i64>(2)? as usize,
            })
        })?;
        Ok(row)
    }

    // ------------------------------------------------------------------
    // Repos
    // ------------------------------------------------------------------

    pub fn ensure_repo(
        &self,
        repo_id: &str,
        root: Option<&str>,
        remote: Option<&str>,
        branch: Option<&str>,
        commit: Option<&str>,
        is_git: bool,
    ) -> Result<()> {
        let conn = self.conn()?;
        Self::ensure_repo_on(&conn, repo_id, root, remote, branch, commit, is_git)
    }

    pub(crate) fn ensure_repo_on(
        conn: &rusqlite::Connection,
        repo_id: &str,
        root: Option<&str>,
        remote: Option<&str>,
        branch: Option<&str>,
        commit: Option<&str>,
        is_git: bool,
    ) -> Result<()> {
        let now = ids::now_rfc3339();
        conn.execute(
            "INSERT INTO repos(repo_id, root, remote, branch, commit_sha, is_git, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(repo_id) DO UPDATE SET
                root = COALESCE(excluded.root, repos.root),
                remote = COALESCE(excluded.remote, repos.remote),
                branch = COALESCE(excluded.branch, repos.branch),
                commit_sha = COALESCE(excluded.commit_sha, repos.commit_sha),
                is_git = excluded.is_git,
                updated_at = excluded.updated_at",
            params![repo_id, root, remote, branch, commit, is_git as i64, now],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Subjects & episodes
    // ------------------------------------------------------------------

    pub fn insert_or_get_subject(&self, subject: &Subject) -> Result<(Subject, bool)> {
        let conn = self.conn()?;
        let inserted = conn.execute(
            "INSERT INTO subjects(
                id, profile_id, workspace_id, subject_key, kind, display_name,
                created_at, updated_at, metadata
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(profile_id, workspace_id, subject_key) DO NOTHING",
            params![
                subject.id,
                subject.profile_id,
                subject.workspace_id,
                subject.subject_key,
                subject.kind.as_str(),
                subject.display_name,
                subject.created_at,
                subject.updated_at,
                subject.metadata.to_string(),
            ],
        )?;
        if inserted == 1 {
            return Ok((subject.clone(), true));
        }

        let existing = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_COLS} FROM subjects
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND subject_key = ?3"
                ),
                params![
                    subject.profile_id,
                    subject.workspace_id,
                    subject.subject_key
                ],
                row_to_subject,
            )
            .optional()?
            .ok_or_else(|| {
                Error::storage(format!(
                    "subject conflict for {}/{}/{} but no existing row was visible",
                    subject.profile_id, subject.workspace_id, subject.subject_key
                ))
            })?;
        Ok((existing, false))
    }

    pub fn find_subject_by_key(
        &self,
        profile_id: &str,
        workspace_id: &str,
        subject_key: &str,
    ) -> Result<Option<Subject>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_COLS} FROM subjects
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND subject_key = ?3"
                ),
                params![profile_id, workspace_id, subject_key],
                row_to_subject,
            )
            .optional()?;
        Ok(result)
    }

    pub fn get_subject(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> Result<Option<Subject>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_COLS} FROM subjects
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3"
                ),
                params![profile_id, workspace_id, id],
                row_to_subject,
            )
            .optional()?;
        Ok(result)
    }

    pub fn list_subjects(
        &self,
        profile_id: &str,
        workspace_id: &str,
        kind: Option<SubjectKind>,
    ) -> Result<Vec<Subject>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {SUBJECT_COLS} FROM subjects WHERE profile_id = ?1 AND workspace_id = ?2"
        );
        let rows = if let Some(kind) = kind {
            sql.push_str(" AND kind = ?3 ORDER BY updated_at DESC, subject_key ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(
                    params![profile_id, workspace_id, kind.as_str()],
                    row_to_subject,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            sql.push_str(" ORDER BY updated_at DESC, subject_key ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![profile_id, workspace_id], row_to_subject)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        Ok(rows)
    }

    pub fn subject_exists_in_scope(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> Result<bool> {
        let conn = self.conn()?;
        let exists = conn
            .prepare(
                "SELECT 1 FROM subjects WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
            )?
            .exists(params![profile_id, workspace_id, id])?;
        Ok(exists)
    }

    pub fn insert_episode(&self, episode: &Episode) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO episodes(
                id, profile_id, workspace_id, subject_id, source_kind, source_ref,
                started_at, ended_at, status, summary, trust_level, source_metadata,
                created_at, updated_at, metadata
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                episode.id,
                episode.profile_id,
                episode.workspace_id,
                episode.subject_id,
                episode.source_kind,
                episode.source_ref,
                episode.started_at,
                episode.ended_at,
                episode.status,
                episode.summary,
                episode.trust_level,
                episode.source_metadata.to_string(),
                episode.created_at,
                episode.updated_at,
                episode.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn insert_subject_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        subject: &Subject,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO subjects(
                id, profile_id, workspace_id, subject_key, kind, display_name,
                created_at, updated_at, metadata
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                subject.id,
                subject.profile_id,
                subject.workspace_id,
                subject.subject_key,
                subject.kind.as_str(),
                subject.display_name,
                subject.created_at,
                subject.updated_at,
                subject.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn insert_episode_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        episode: &Episode,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO episodes(
                id, profile_id, workspace_id, subject_id, source_kind, source_ref,
                started_at, ended_at, status, summary, trust_level, source_metadata,
                created_at, updated_at, metadata
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                episode.id,
                episode.profile_id,
                episode.workspace_id,
                episode.subject_id,
                episode.source_kind,
                episode.source_ref,
                episode.started_at,
                episode.ended_at,
                episode.status,
                episode.summary,
                episode.trust_level,
                episode.source_metadata.to_string(),
                episode.created_at,
                episode.updated_at,
                episode.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn insert_source_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        source: &MemorySource,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO memory_sources(
                id, profile_id, workspace_id, kind, source_path, source_hash,
                created_at, ingested_at, metadata
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                source.id,
                source.profile_id,
                source.workspace_id,
                source.kind,
                source.source_path,
                source.source_hash,
                source.created_at,
                source.ingested_at,
                source.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn insert_record_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        record: &MemoryRecord,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO memory_records(
                id, profile_id, workspace_id, repo_id, subject_id, episode_id,
                scope, type, content, related_files, tags, sensitivity,
                portability, confidence, source_ids, content_hash, supersedes,
                created_at, updated_at, last_used_at, archived, trust_state, trust_score,
                quarantine_reason, quarantined_at, promoted_at, valid_from, valid_until,
                observed_at, invalidated_at, superseded_by, historical_reason, temporal_state,
                metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34)",
            params![
                record.id,
                record.profile_id,
                record.workspace_id,
                record.repo_id,
                record.subject_id,
                record.episode_id,
                record.scope.as_str(),
                record.record_type.as_str(),
                record.content,
                serde_json::to_string(&record.related_files)?,
                serde_json::to_string(&record.tags)?,
                record.sensitivity.as_str(),
                record.portability.as_str(),
                record.confidence,
                serde_json::to_string(&record.source_ids)?,
                record.content_hash,
                serde_json::to_string(&record.supersedes)?,
                record.created_at,
                record.updated_at,
                record.last_used_at,
                record.archived,
                record.trust_state,
                record.trust_score,
                record.quarantine_reason,
                record.quarantined_at,
                record.promoted_at,
                record.valid_from,
                record.valid_until,
                record.observed_at,
                record.invalidated_at,
                record.superseded_by,
                record.historical_reason,
                record.temporal_state.as_str(),
                record.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn list_successful_episodes(
        &self,
        profile_id: &str,
        workspace_id: &str,
        subject_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Episode>> {
        let conn = self.conn()?;
        let limit = limit.clamp(1, 200) as i64;
        let mut stmt = conn.prepare(
            "SELECT id, profile_id, workspace_id, subject_id, source_kind, source_ref,
                    started_at, ended_at, status, summary, trust_level, source_metadata,
                    created_at, updated_at, metadata
             FROM episodes
             WHERE profile_id = ?1 AND workspace_id = ?2
               AND (?3 IS NULL OR subject_id = ?3)
               AND lower(coalesce(status, '')) IN ('success', 'succeeded', 'completed', 'passed')
             ORDER BY coalesce(ended_at, created_at) DESC, id DESC LIMIT ?4",
        )?;
        let rows = stmt
            .query_map(
                params![profile_id, workspace_id, subject_id, limit],
                row_to_episode,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Subject aliases & relations
    // ------------------------------------------------------------------

    /// Explicitly apply a subject alias. This is the write path for aliases:
    /// callers must review/decide before calling it; no recall path creates
    /// aliases silently.
    pub fn insert_or_get_subject_alias(
        &self,
        alias: &SubjectAlias,
    ) -> Result<(SubjectAlias, bool)> {
        if alias.alias_key.trim().is_empty() {
            return Err(Error::invalid_request("subject alias_key is required"));
        }
        if alias.source_evidence.trim().is_empty() {
            return Err(Error::invalid_request(
                "subject alias source_evidence is required",
            ));
        }
        if !self.subject_exists_in_scope(
            &alias.profile_id,
            &alias.workspace_id,
            &alias.subject_id,
        )? {
            return Err(Error::profile_boundary(
                "subject alias endpoint is outside the profile/workspace scope",
            ));
        }

        let conn = self.conn()?;
        let inserted = conn.execute(
            "INSERT INTO subject_aliases(
                id, profile_id, workspace_id, subject_id, alias_key,
                source_evidence, created_at, metadata
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(profile_id, workspace_id, alias_key) DO NOTHING",
            params![
                alias.id,
                alias.profile_id,
                alias.workspace_id,
                alias.subject_id,
                alias.alias_key,
                alias.source_evidence,
                alias.created_at,
                alias.metadata.to_string()
            ],
        )?;
        if inserted == 1 {
            return Ok((alias.clone(), true));
        }

        let existing = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_ALIAS_COLS} FROM subject_aliases
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND alias_key = ?3"
                ),
                params![alias.profile_id, alias.workspace_id, alias.alias_key],
                row_to_subject_alias,
            )
            .optional()?
            .ok_or_else(|| Error::storage("subject alias conflict without visible row"))?;
        if existing.subject_id != alias.subject_id {
            return Err(Error::profile_boundary(
                "subject alias already resolves to a different scoped subject",
            ));
        }
        Ok((existing, false))
    }

    pub fn resolve_subject_alias(
        &self,
        profile_id: &str,
        workspace_id: &str,
        alias_key: &str,
    ) -> Result<Option<Subject>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_COLS_S}
                     FROM subject_aliases a
                     JOIN subjects s
                       ON s.id = a.subject_id
                      AND s.profile_id = a.profile_id
                      AND s.workspace_id = a.workspace_id
                     WHERE a.profile_id = ?1 AND a.workspace_id = ?2
                       AND a.alias_key = ?3"
                ),
                params![profile_id, workspace_id, alias_key],
                row_to_subject,
            )
            .optional()?;
        Ok(result)
    }

    pub fn get_subject_alias(
        &self,
        profile_id: &str,
        workspace_id: &str,
        alias_key: &str,
    ) -> Result<Option<SubjectAlias>> {
        let conn = self.conn()?;
        let alias = conn
            .query_row(
                &format!(
                    "SELECT {SUBJECT_ALIAS_COLS}
                     FROM subject_aliases
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND alias_key = ?3"
                ),
                params![profile_id, workspace_id, alias_key],
                row_to_subject_alias,
            )
            .optional()?;
        Ok(alias)
    }

    /// Explicitly apply an evidence-backed relation. Scope and evidence are
    /// checked before persistence; relation-aware recall only reads active rows.
    pub fn insert_or_get_relation(&self, relation: &Relation) -> Result<(Relation, bool)> {
        validate_relation(relation)?;
        if !self.subject_exists_in_scope(
            &relation.profile_id,
            &relation.workspace_id,
            &relation.from_subject_id,
        )? || !self.subject_exists_in_scope(
            &relation.profile_id,
            &relation.workspace_id,
            &relation.to_subject_id,
        )? {
            return Err(Error::profile_boundary(
                "relation endpoints must both be inside the same profile/workspace scope",
            ));
        }

        let conn = self.conn()?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO relations(
                id, profile_id, workspace_id, from_subject_id, relation_type,
                to_subject_id, confidence, state, source_episode_ids,
                source_evidence, created_at, retired_at, metadata
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                relation.id,
                relation.profile_id,
                relation.workspace_id,
                relation.from_subject_id,
                relation.relation_type,
                relation.to_subject_id,
                relation.confidence,
                relation.state,
                serde_json::to_string(&relation.source_episode_ids)?,
                relation.source_evidence,
                relation.created_at,
                relation.retired_at,
                relation.metadata.to_string()
            ],
        )?;
        if inserted == 1 {
            return Ok((relation.clone(), true));
        }

        let existing = conn
            .query_row(
                &format!(
                    "SELECT {RELATION_COLS} FROM relations
                     WHERE profile_id = ?1 AND workspace_id = ?2
                       AND from_subject_id = ?3 AND relation_type = ?4
                       AND to_subject_id = ?5
                       AND retired_at IS NULL AND state != 'retired'"
                ),
                params![
                    relation.profile_id,
                    relation.workspace_id,
                    relation.from_subject_id,
                    relation.relation_type,
                    relation.to_subject_id
                ],
                row_to_relation,
            )
            .optional()?
            .ok_or_else(|| Error::storage("relation conflict without visible row"))?;
        Ok((existing, false))
    }

    pub fn get_active_relation(
        &self,
        profile_id: &str,
        workspace_id: &str,
        from_subject_id: &str,
        relation_type: &str,
        to_subject_id: &str,
    ) -> Result<Option<Relation>> {
        let conn = self.conn()?;
        let relation = conn
            .query_row(
                &format!(
                    "SELECT {RELATION_COLS} FROM relations
                     WHERE profile_id = ?1 AND workspace_id = ?2
                       AND from_subject_id = ?3 AND relation_type = ?4
                       AND to_subject_id = ?5
                       AND retired_at IS NULL AND state != 'retired'"
                ),
                params![
                    profile_id,
                    workspace_id,
                    from_subject_id,
                    relation_type,
                    to_subject_id
                ],
                row_to_relation,
            )
            .optional()?;
        Ok(relation)
    }

    /// Traverse active outgoing relations within one profile/workspace. The
    /// target subject join is scope-filtered, so a malformed cross-scope row
    /// still cannot expand across the boundary.
    pub fn relation_expanded_subjects(
        &self,
        profile_id: &str,
        workspace_id: &str,
        seed_subject_ids: &[String],
        max_depth: usize,
    ) -> Result<Vec<RelationExpansion>> {
        let max_depth = max_depth.clamp(1, 3);
        let conn = self.conn()?;
        let mut seen = seed_subject_ids.iter().cloned().collect::<BTreeSet<_>>();
        let mut queue = VecDeque::new();
        for subject_id in seed_subject_ids {
            queue.push_back((
                subject_id.clone(),
                0usize,
                Vec::<String>::new(),
                Vec::<String>::new(),
            ));
        }

        let mut expansions = Vec::new();
        while let Some((subject_id, depth, via, evidence)) = queue.pop_front() {
            if depth >= max_depth || expansions.len() >= 64 {
                continue;
            }
            let mut stmt = conn.prepare(&format!(
                "SELECT {RELATION_COLS_R}
                     FROM relations r
                     JOIN subjects target
                       ON target.id = r.to_subject_id
                      AND target.profile_id = r.profile_id
                      AND target.workspace_id = r.workspace_id
                     WHERE r.profile_id = ?1 AND r.workspace_id = ?2
                       AND r.from_subject_id = ?3
                       AND r.state = 'active' AND r.retired_at IS NULL
                     ORDER BY r.confidence DESC, r.created_at DESC, r.id ASC"
            ))?;
            let rows = stmt
                .query_map(
                    params![profile_id, workspace_id, subject_id],
                    row_to_relation,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for relation in rows {
                if !seen.insert(relation.to_subject_id.clone()) {
                    continue;
                }
                let mut via_relation_ids = via.clone();
                via_relation_ids.push(relation.id.clone());
                let mut evidence_refs = evidence.clone();
                evidence_refs.extend(relation.source_episode_ids.clone());
                if let Some(source_evidence) = &relation.source_evidence {
                    evidence_refs.push(source_evidence.clone());
                }
                evidence_refs = dedupe_strings(evidence_refs);
                expansions.push(RelationExpansion {
                    subject_id: relation.to_subject_id.clone(),
                    depth: depth + 1,
                    via_relation_ids: via_relation_ids.clone(),
                    evidence_refs: evidence_refs.clone(),
                });
                queue.push_back((
                    relation.to_subject_id,
                    depth + 1,
                    via_relation_ids,
                    evidence_refs,
                ));
            }
        }
        Ok(expansions)
    }

    pub fn records_for_subjects(
        &self,
        profile_id: &str,
        workspace_id: &str,
        subject_ids: &[String],
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        if subject_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for subject_id in subject_ids {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RECORD_COLS} FROM memory_records
                 WHERE profile_id = ?1 AND workspace_id = ?2
                   AND subject_id = ?3
                   AND archived = 0
                   AND sensitivity != 'secret_blocked'
                   AND trust_state != 'quarantined'
                 ORDER BY updated_at DESC, confidence DESC, id ASC"
            ))?;
            for row in
                stmt.query_map(params![profile_id, workspace_id, subject_id], row_to_record)?
            {
                let record = row?;
                if seen.insert(record.id.clone()) {
                    rows.push(record);
                }
            }
        }
        rows.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        rows.truncate(limit);
        Ok(rows)
    }

    pub fn insert_or_get_procedure(&self, procedure: &Procedure) -> Result<(Procedure, bool)> {
        let conn = self.conn()?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO procedures(
                id, profile_id, workspace_id, subject_id, repo_id, name, activation_query,
                steps, guardrails, termination_condition, source_episode_ids, confidence,
                state, created_at, retired_at, version, first_seen, last_validated,
                superseded_by, counter_evidence_count, negative_examples, metadata
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                procedure.id,
                procedure.profile_id,
                procedure.workspace_id,
                procedure.subject_id,
                procedure.repo_id,
                procedure.name,
                procedure.activation_query,
                procedure.steps,
                procedure.guardrails,
                procedure.termination_condition,
                serde_json::to_string(&procedure.source_episode_ids)
                    .unwrap_or_else(|_| "[]".to_string()),
                procedure.confidence,
                procedure.state,
                procedure.created_at,
                procedure.retired_at,
                procedure.version,
                procedure.first_seen,
                procedure.last_validated,
                procedure.superseded_by,
                procedure.counter_evidence_count,
                serde_json::to_string(&procedure.negative_examples)
                    .unwrap_or_else(|_| "[]".to_string()),
                serde_json::to_string(&procedure.metadata).unwrap_or_else(|_| "{}".to_string())
            ],
        )?;
        if inserted == 1 {
            Ok((procedure.clone(), true))
        } else {
            let existing = conn
                .query_row(
                    &format!(
                        "SELECT {PROCEDURE_COLS}
                     FROM procedures
                     WHERE profile_id = ?1 AND workspace_id = ?2
                       AND ((subject_id IS NULL AND ?3 IS NULL) OR subject_id = ?3)
                       AND activation_query = ?4 AND steps = ?5 AND retired_at IS NULL"
                    ),
                    params![
                        procedure.profile_id,
                        procedure.workspace_id,
                        procedure.subject_id,
                        procedure.activation_query,
                        procedure.steps
                    ],
                    row_to_procedure,
                )
                .optional()?
                .ok_or_else(|| Error::storage("procedure dedupe lookup missed existing row"))?;
            Ok((existing, false))
        }
    }

    pub fn query_procedures(
        &self,
        profile_id: &str,
        workspace_id: &str,
        subject_id: Option<&str>,
        query: Option<&str>,
        include_retired: bool,
        limit: usize,
    ) -> Result<Vec<Procedure>> {
        let conn = self.conn()?;
        let limit = limit.clamp(1, 100) as i64;
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{q}%"));
        let include_retired = if include_retired { 1 } else { 0 };
        let mut stmt = conn.prepare(&format!(
            "SELECT {PROCEDURE_COLS}
             FROM procedures
             WHERE profile_id = ?1 AND workspace_id = ?2
               AND (?3 IS NULL OR subject_id = ?3)
               AND (?4 = 1 OR (state NOT IN ('retired','superseded','quarantined')
                               AND retired_at IS NULL))
               AND (?5 IS NULL OR lower(name) LIKE lower(?5)
                    OR lower(activation_query) LIKE lower(?5)
                    OR lower(steps) LIKE lower(?5))
             ORDER BY (state = 'active') DESC, confidence DESC,
                      last_validated DESC, created_at DESC, id DESC LIMIT ?6"
        ))?;
        let rows = stmt
            .query_map(
                params![
                    profile_id,
                    workspace_id,
                    subject_id,
                    include_retired,
                    pattern,
                    limit
                ],
                row_to_procedure,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetch a single procedure by id within scope.
    pub fn get_procedure(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> Result<Option<Procedure>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {PROCEDURE_COLS} FROM procedures
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3"
                ),
                params![profile_id, workspace_id, id],
                row_to_procedure,
            )
            .optional()?;
        Ok(result)
    }

    /// Transition a procedure to the `retired` state (issue #146). Historical
    /// procedures remain inspectable but drop out of default recall. Returns the
    /// updated procedure, or `None` if it is not found in scope.
    pub fn retire_procedure(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
        now: &str,
    ) -> Result<Option<Procedure>> {
        {
            let conn = self.conn()?;
            conn.execute(
                "UPDATE procedures
                    SET state = 'retired', retired_at = ?4
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3
                    AND state != 'retired'",
                params![profile_id, workspace_id, id, now],
            )?;
        }
        // Connection is released above before the follow-up read (the in-memory
        // pool has a single connection).
        self.get_procedure(profile_id, workspace_id, id)
    }

    /// Supersede `old_id` with `new_id` (issue #146). The old procedure is
    /// marked `superseded`, links to the successor, and the successor's version
    /// is bumped past the old one. Both must already exist in scope.
    pub fn supersede_procedure(
        &self,
        profile_id: &str,
        workspace_id: &str,
        old_id: &str,
        new_id: &str,
        now: &str,
    ) -> Result<Option<Procedure>> {
        {
            let mut conn = self.conn()?;
            let tx = conn.transaction()?;
            let old_version: Option<i64> = tx
                .query_row(
                    "SELECT version FROM procedures
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                    params![profile_id, workspace_id, old_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(old_version) = old_version else {
                return Ok(None);
            };
            tx.execute(
                "UPDATE procedures
                    SET state = 'superseded', retired_at = ?4, superseded_by = ?5
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                params![profile_id, workspace_id, old_id, now, new_id],
            )?;
            tx.execute(
                "UPDATE procedures
                    SET version = ?4, last_validated = ?5
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                params![profile_id, workspace_id, new_id, old_version + 1, now],
            )?;
            tx.commit()?;
        }
        self.get_procedure(profile_id, workspace_id, new_id)
    }

    /// Record counter-evidence (failed reuse / contradiction) against a
    /// procedure (issue #146). Increments the counter; once it reaches
    /// `quarantine_threshold`, the procedure is quarantined out of recall.
    /// Returns the updated procedure.
    pub fn record_procedure_counter_evidence(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
        quarantine_threshold: i64,
        now: &str,
    ) -> Result<Option<Procedure>> {
        {
            let conn = self.conn()?;
            let changed = conn.execute(
                "UPDATE procedures
                    SET counter_evidence_count = counter_evidence_count + 1
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                params![profile_id, workspace_id, id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            conn.execute(
                "UPDATE procedures
                    SET state = 'quarantined', retired_at = ?4
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3
                    AND counter_evidence_count >= ?5
                    AND state NOT IN ('retired','superseded')",
                params![profile_id, workspace_id, id, now, quarantine_threshold],
            )?;
        }
        self.get_procedure(profile_id, workspace_id, id)
    }

    /// Mark a procedure validated now (successful reuse / eval pass).
    pub fn validate_procedure(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
        now: &str,
    ) -> Result<Option<Procedure>> {
        {
            let conn = self.conn()?;
            conn.execute(
                "UPDATE procedures SET last_validated = ?4
                  WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                params![profile_id, workspace_id, id, now],
            )?;
        }
        self.get_procedure(profile_id, workspace_id, id)
    }

    pub fn find_episode_by_source(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_kind: &str,
        source_ref: &str,
    ) -> Result<Option<Episode>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {EPISODE_COLS} FROM episodes
                     WHERE profile_id = ?1 AND workspace_id = ?2
                       AND source_kind = ?3 AND source_ref = ?4"
                ),
                params![profile_id, workspace_id, source_kind, source_ref],
                row_to_episode,
            )
            .optional()?;
        Ok(result)
    }

    pub fn get_episode(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> Result<Option<Episode>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!(
                    "SELECT {EPISODE_COLS} FROM episodes
                     WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3"
                ),
                params![profile_id, workspace_id, id],
                row_to_episode,
            )
            .optional()?;
        Ok(result)
    }

    pub fn list_episodes(
        &self,
        profile_id: &str,
        workspace_id: &str,
        subject_id: Option<&str>,
    ) -> Result<Vec<Episode>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {EPISODE_COLS} FROM episodes WHERE profile_id = ?1 AND workspace_id = ?2"
        );
        let rows = if let Some(subject_id) = subject_id {
            sql.push_str(" AND subject_id = ?3 ORDER BY created_at DESC, id ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(
                    params![profile_id, workspace_id, subject_id],
                    row_to_episode,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            sql.push_str(" ORDER BY created_at DESC, id ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![profile_id, workspace_id], row_to_episode)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Memory sources
    // ------------------------------------------------------------------

    /// Insert a memory source if its (profile,workspace,path,hash) is new.
    /// Returns (source, created?). On dedupe hit, returns the existing source.
    pub fn upsert_source(
        &self,
        profile_id: &str,
        workspace_id: &str,
        kind: &str,
        source_path: Option<&str>,
        source_hash: &str,
        metadata: &Value,
    ) -> Result<(MemorySource, bool)> {
        if let Some(existing) =
            self.find_source(profile_id, workspace_id, source_path, source_hash)?
        {
            return Ok((existing, false));
        }
        let now = ids::now_rfc3339();
        let id = ids::new_id("src");
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO memory_sources(id, profile_id, workspace_id, kind, source_path, source_hash, created_at, ingested_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8)",
            params![
                id,
                profile_id,
                workspace_id,
                kind,
                source_path,
                source_hash,
                now,
                metadata.to_string()
            ],
        )?;
        let source = MemorySource {
            id,
            profile_id: profile_id.to_string(),
            workspace_id: workspace_id.to_string(),
            kind: kind.to_string(),
            source_path: source_path.map(|s| s.to_string()),
            source_hash: source_hash.to_string(),
            created_at: now.clone(),
            ingested_at: now,
            metadata: metadata.clone(),
        };
        Ok((source, true))
    }

    pub fn find_source(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_path: Option<&str>,
        source_hash: &str,
    ) -> Result<Option<MemorySource>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT id, profile_id, workspace_id, kind, source_path, source_hash, created_at, ingested_at, metadata
                 FROM memory_sources
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND source_hash = ?3
                   AND (source_path IS ?4 OR source_path = ?4)",
                params![profile_id, workspace_id, source_hash, source_path],
                row_to_source,
            )
            .optional()?;
        Ok(result)
    }

    pub fn get_source(&self, id: &str) -> Result<Option<MemorySource>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, profile_id, workspace_id, kind, source_path, source_hash,
                    created_at, ingested_at, metadata
             FROM memory_sources WHERE id = ?1",
            params![id],
            row_to_source,
        )
        .optional()
        .map_err(Error::from)
    }

    // ------------------------------------------------------------------
    // Memory records
    // ------------------------------------------------------------------

    /// Idempotent insert keyed on `content_hash`. If a record with the same
    /// content hash exists, returns `Skipped` and merges any new source ids.
    pub fn upsert_record(&self, new: &NewRecord) -> Result<UpsertOutcome> {
        self.transaction_immediate(|tx| Self::upsert_record_in_transaction(tx, new, None))
    }

    pub(crate) fn upsert_record_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        new: &NewRecord,
        conclusion: Option<(&str, &str)>,
    ) -> Result<UpsertOutcome> {
        let existing = match Self::find_by_content_hash_on(tx, &new.content_hash)? {
            Some(existing) => Some(existing),
            None => match conclusion {
                Some((target, legacy_hash)) => tx
                    .query_row(
                        &format!(
                            "SELECT {RECORD_COLS} FROM memory_records
                         WHERE profile_id = ?1 AND workspace_id = ?2 AND repo_id IS ?3
                           AND type = ?4 AND scope = ?5
                           AND json_extract(metadata, '$.origin') = 'conclusion'
                           AND json_extract(metadata, '$.target') = ?6
                           AND (content_hash = ?7 OR (content = ?8 AND archived = 0
                                AND COALESCE(temporal_state, 'current') = 'current'))
                         ORDER BY archived, updated_at DESC, id DESC LIMIT 1"
                        ),
                        params![
                            new.profile_id,
                            new.workspace_id,
                            new.repo_id,
                            new.record_type.as_str(),
                            new.scope.as_str(),
                            target,
                            legacy_hash,
                            &new.content
                        ],
                        row_to_record,
                    )
                    .optional()?,
                None => Self::find_current_by_exact_content_on(
                    tx,
                    &new.profile_id,
                    &new.workspace_id,
                    new.repo_id.as_deref(),
                    new.record_type.as_str(),
                    new.scope.as_str(),
                    &new.content,
                )?,
            },
        };
        if let Some(existing) = existing {
            // Merge source ids and only fill missing allowlisted provenance.
            // Never replace metadata owned by the existing writer.
            let original_metadata: Option<String> = if let Some(id) = existing
                .metadata
                .get("conclusion_id")
                .and_then(Value::as_str)
            {
                tx.query_row(
                    "SELECT metadata FROM conclusions WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3 AND repo_id IS ?4 AND target = ?5 AND content = ?6",
                    params![id, existing.profile_id, existing.workspace_id, existing.repo_id, existing.metadata.get("target").and_then(Value::as_str), existing.content],
                    |row| row.get(0),
                ).optional()?
            } else {
                None
            };
            let merged_metadata = original_metadata
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|value| crate::portable_bundle::safe_provenance(&value))
                .map(|original| merge_allowlisted_metadata(&existing, new, &original))
                .unwrap_or_else(|| existing.metadata.clone());
            if !new.source_ids.is_empty() || merged_metadata != existing.metadata {
                let mut merged = existing.source_ids.clone();
                for sid in &new.source_ids {
                    if !merged.contains(sid) {
                        merged.push(sid.clone());
                    }
                }
                let existing_id = existing.id.clone();
                let merged_source_ids = serde_json::to_string(&merged)?;
                let merged_metadata = merged_metadata.to_string();
                let is_scheduler_eligible: bool = tx.query_row(
                    "SELECT EXISTS(
                             SELECT 1 FROM memory_records
                             WHERE id = ?1 AND archived = 0
                               AND sensitivity != 'secret_blocked'
                               AND trust_state != 'quarantined'
                         )",
                    params![existing_id],
                    |row| row.get(0),
                )?;
                let mutation_sequence = if is_scheduler_eligible {
                    Some(next_active_memory_mutation_sequence(tx)?)
                } else {
                    None
                };
                let updated_at = if new.source_ids.is_empty() {
                    existing.updated_at.clone()
                } else {
                    ids::now_rfc3339()
                };
                tx.execute(
                        "UPDATE memory_records
                         SET source_ids = ?1, metadata = ?2, updated_at = ?3,
                             active_memory_mutation_sequence = COALESCE(?4, active_memory_mutation_sequence)
                         WHERE id = ?5",
                        params![
                            merged_source_ids,
                            merged_metadata,
                            updated_at,
                            mutation_sequence,
                            existing_id
                        ],
                    )?;
            }
            return Ok(UpsertOutcome::Skipped(existing.id));
        }

        // Retain the legacy hash for the usual user conclusion. An older
        // record with a different origin or target may already own it.
        let content_hash = match conclusion {
            Some(("user", legacy_hash))
                if Self::find_by_content_hash_on(tx, legacy_hash)?.is_none() =>
            {
                legacy_hash
            }
            _ => &new.content_hash,
        };
        let id = ids::new_id("mem");
        let now = ids::now_rfc3339();
        let (trust_state, trust_score, quarantine_reason, quarantined_at) =
            trust_defaults_for_new_record(new, &now);
        let (
            valid_from,
            valid_until,
            observed_at,
            invalidated_at,
            superseded_by,
            historical_reason,
            temporal_state,
        ) = temporal_defaults_for_new_record(new, &now);
        tx.execute(
            "INSERT INTO memory_records(
                id, profile_id, workspace_id, repo_id, subject_id, episode_id,
                scope, type, content, related_files, tags, sensitivity,
                portability, confidence, source_ids, content_hash, supersedes,
                created_at, updated_at, last_used_at, archived, trust_state, trust_score,
                quarantine_reason, quarantined_at, promoted_at, valid_from, valid_until,
                observed_at, invalidated_at, superseded_by, historical_reason, temporal_state,
                metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?18,NULL,0,?19,?20,?21,?22,NULL,?23,?24,?25,?26,?27,?28,?29,?30)",
            params![
                id,
                new.profile_id,
                new.workspace_id,
                new.repo_id,
                new.subject_id,
                new.episode_id,
                new.scope.as_str(),
                new.record_type.as_str(),
                new.content,
                serde_json::to_string(&new.related_files)?,
                serde_json::to_string(&new.tags)?,
                new.sensitivity.as_str(),
                new.portability.as_str(),
                new.confidence,
                serde_json::to_string(&new.source_ids)?,
                content_hash,
                serde_json::to_string(&new.supersedes)?,
                now,
                trust_state,
                trust_score,
                quarantine_reason,
                quarantined_at,
                valid_from,
                valid_until,
                observed_at,
                invalidated_at,
                superseded_by,
                historical_reason,
                temporal_state,
                new.metadata.to_string(),
            ],
        )?;
        Ok(UpsertOutcome::Created(id))
    }

    /// Mark records as quarantined. Quarantined records stay durable and
    /// inspectable by id, but default query/search/export paths withhold them.
    pub fn quarantine_records(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_quarantine: &[String],
        reason: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let now = ids::now_rfc3339();
        let mut quarantined = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE memory_records
                 SET trust_state = 'quarantined', trust_score = 0.0,
                     quarantine_reason = ?1, quarantined_at = ?2,
                     promoted_at = NULL, updated_at = ?2
                 WHERE id = ?3 AND trust_state != 'quarantined'",
            )?;
            for id in ids_to_quarantine {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                if stmt.execute(params![reason, now, id])? > 0 {
                    quarantined.push(id.clone());
                }
            }
        }
        tx.commit()?;
        Ok((quarantined, not_found))
    }

    /// Explicitly promote quarantined records back into default recall/export.
    pub fn promote_quarantined_records(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_promote: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut promoted = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        // Serialize mutations before reading state so this transaction cannot
        // keep a stale WAL snapshot while waiting for the mutation counter.
        tx.execute(
            "UPDATE active_memory_mutation_counter
             SET sequence = sequence
             WHERE singleton = 1",
            [],
        )?;
        let mut mutation_sequence = None;
        let mut now = None;
        {
            let mut stmt = tx.prepare(
                "UPDATE memory_records
                 SET trust_state = 'trusted', trust_score = 1.0,
                     quarantine_reason = NULL, promoted_at = ?1, updated_at = ?1,
                     active_memory_mutation_sequence = ?2
                 WHERE id = ?3 AND trust_state = 'quarantined'",
            )?;
            for id in ids_to_promote {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                if mutation_sequence.is_none() {
                    // The sequence is invisible to scheduler snapshots until
                    // this transaction commits, so it orders the eligibility
                    // change after snapshots that cannot yet observe it.
                    let sequence = next_active_memory_mutation_sequence(&tx)?;
                    mutation_sequence = Some(sequence);
                    now = Some(ids::now_rfc3339());
                }
                let changed = stmt.execute(params![
                    now.as_deref().expect("timestamp initialized with sequence"),
                    mutation_sequence.expect("sequence initialized before update"),
                    id
                ])?;
                if changed > 0 {
                    promoted.push(id.clone());
                } else {
                    not_found.push(id.clone());
                }
            }
        }
        tx.commit()?;
        Ok((promoted, not_found))
    }

    /// Archive records and annotate their metadata with historical/supersession
    /// context. Records remain recoverable via include_archived queries.
    pub fn archive_records_with_metadata(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_archive: &[String],
        state: &str,
        historical_reason: &str,
        archived_by_patch_run_id: Option<&str>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let now = ids::now_rfc3339();
        self.archive_records_with_metadata_at(
            profile_id,
            workspace_id,
            ids_to_archive,
            state,
            historical_reason,
            archived_by_patch_run_id,
            &now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn archive_records_with_metadata_at(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_archive: &[String],
        state: &str,
        historical_reason: &str,
        archived_by_patch_run_id: Option<&str>,
        now: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut archived = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut select = tx.prepare("SELECT metadata FROM memory_records WHERE id = ?1")?;
            let mut update = tx.prepare(
                "UPDATE memory_records SET archived = 1, updated_at = ?1, metadata = ?2 WHERE id = ?3 AND archived = 0",
            )?;
            for id in ids_to_archive {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                let raw: String = select.query_row(params![id], |r| r.get(0)).map_err(|e| {
                    Error::storage(format!("load metadata for archived record {id}: {e}"))
                })?;
                let mut metadata = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
                if !metadata.is_object() {
                    metadata = serde_json::json!({});
                }
                if let Some(obj) = metadata.as_object_mut() {
                    obj.insert("state".to_string(), Value::String(state.to_string()));
                    obj.insert(
                        "policy_outcome".to_string(),
                        Value::String(state.to_string()),
                    );
                    obj.insert(
                        "historical_reason".to_string(),
                        Value::String(historical_reason.to_string()),
                    );
                    obj.insert("archived_at".to_string(), Value::String(now.to_string()));
                    if state == "counter_evidence" {
                        if let Some(marker) = obj.get_mut("marker").and_then(Value::as_object_mut) {
                            marker.insert("retired_at".to_string(), Value::String(now.to_string()));
                            marker.insert(
                                "retirement_reason".to_string(),
                                Value::String("counter_evidence".to_string()),
                            );
                            marker.insert(
                                "retirement_historical_reason".to_string(),
                                Value::String(historical_reason.to_string()),
                            );
                        }
                    }
                    if let Some(run_id) = archived_by_patch_run_id {
                        obj.insert(
                            "archived_by_patch_run_id".to_string(),
                            Value::String(run_id.to_string()),
                        );
                    }
                }
                if update.execute(params![now, metadata.to_string(), id])? > 0 {
                    archived.push(id.clone());
                }
            }
        }
        tx.commit()?;
        Ok((archived, not_found))
    }

    pub fn restore_records_with_metadata(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_restore: &[String],
        patch_run_id: &str,
        reason: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut restored = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        // Serialize mutations before reading state so this transaction cannot
        // keep a stale WAL snapshot while waiting for the mutation counter.
        tx.execute(
            "UPDATE active_memory_mutation_counter
             SET sequence = sequence
             WHERE singleton = 1",
            [],
        )?;
        let mut mutation_sequence = None;
        let mut now = None;
        {
            let mut select =
                tx.prepare("SELECT metadata, archived FROM memory_records WHERE id = ?1")?;
            let mut update = tx.prepare(
                "UPDATE memory_records SET archived = 0, updated_at = ?1, metadata = ?2,
                    active_memory_mutation_sequence = ?3
                 WHERE id = ?4 AND archived = 1",
            )?;
            for id in ids_to_restore {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                let (raw, archived_flag): (String, i64) = select
                    .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| Error::storage(format!("load metadata for restore {id}: {e}")))?;
                if archived_flag == 0 {
                    not_found.push(id.clone());
                    continue;
                }
                let mut metadata = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
                if !metadata.is_object() {
                    metadata = serde_json::json!({});
                }
                let allow_restore = metadata
                    .get("archived_by_patch_run_id")
                    .and_then(|v| v.as_str())
                    .map(|value| value == patch_run_id)
                    .unwrap_or(false);
                if !allow_restore {
                    not_found.push(id.clone());
                    continue;
                }
                if mutation_sequence.is_none() {
                    // Acquire the writer lock and allocate a commit-ordered
                    // sequence before taking the mutation timestamp.
                    let sequence = next_active_memory_mutation_sequence(&tx)?;
                    mutation_sequence = Some(sequence);
                    now = Some(ids::now_rfc3339());
                }
                let updated_at = now.as_deref().expect("timestamp initialized with sequence");
                if let Some(obj) = metadata.as_object_mut() {
                    obj.insert("state".to_string(), Value::String("restored".to_string()));
                    obj.insert(
                        "policy_outcome".to_string(),
                        Value::String("restored".to_string()),
                    );
                    obj.insert(
                        "restored_at".to_string(),
                        Value::String(updated_at.to_string()),
                    );
                    obj.insert(
                        "restored_by_patch_run_id".to_string(),
                        Value::String(patch_run_id.to_string()),
                    );
                    obj.insert(
                        "restored_reason".to_string(),
                        Value::String(reason.to_string()),
                    );
                }
                if update.execute(params![
                    updated_at,
                    metadata.to_string(),
                    mutation_sequence.expect("sequence initialized before update"),
                    id
                ])? > 0
                {
                    restored.push(id.clone());
                }
            }
        }
        tx.commit()?;
        Ok((restored, not_found))
    }

    pub fn find_by_content_hash(&self, content_hash: &str) -> Result<Option<MemoryRecord>> {
        let conn = self.conn()?;
        Self::find_by_content_hash_on(&conn, content_hash)
    }

    fn find_by_content_hash_on(
        conn: &rusqlite::Connection,
        content_hash: &str,
    ) -> Result<Option<MemoryRecord>> {
        let result = conn
            .query_row(
                &format!("SELECT {RECORD_COLS} FROM memory_records WHERE content_hash = ?1"),
                params![content_hash],
                row_to_record,
            )
            .optional()?;
        Ok(result)
    }

    pub fn find_current_by_exact_content(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        record_type: &str,
        scope: &str,
        content: &str,
    ) -> Result<Option<MemoryRecord>> {
        let conn = self.conn()?;
        Self::find_current_by_exact_content_on(
            &conn,
            profile_id,
            workspace_id,
            repo_id,
            record_type,
            scope,
            content,
        )
    }

    fn find_current_by_exact_content_on(
        conn: &rusqlite::Connection,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        record_type: &str,
        scope: &str,
        content: &str,
    ) -> Result<Option<MemoryRecord>> {
        conn.query_row(
            &format!(
                "SELECT {RECORD_COLS} FROM memory_records
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND repo_id IS ?3
                   AND type = ?4 AND scope = ?5 AND content = ?6
                   AND archived = 0
                   AND COALESCE(temporal_state, 'current') = 'current'
                 ORDER BY updated_at DESC, id DESC LIMIT 1"
            ),
            params![
                profile_id,
                workspace_id,
                repo_id,
                record_type,
                scope,
                content
            ],
            row_to_record,
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn get_record(&self, id: &str) -> Result<Option<MemoryRecord>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                &format!("SELECT {RECORD_COLS} FROM memory_records WHERE id = ?1"),
                params![id],
                row_to_record,
            )
            .optional()?;
        Ok(result)
    }

    pub fn supersede_record(
        &self,
        profile_id: &str,
        workspace_id: &str,
        old_id: &str,
        new_id: &str,
        reason: &str,
        now: &str,
    ) -> Result<Option<MemoryRecord>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !self.scoped_record_exists(&tx, old_id, profile_id, Some(workspace_id))?
            || !self.scoped_record_exists(&tx, new_id, profile_id, Some(workspace_id))?
        {
            tx.commit()?;
            return Ok(None);
        }
        let mutation_sequence = next_active_memory_mutation_sequence(&tx)?;

        tx.execute(
            "UPDATE memory_records
             SET temporal_state = 'superseded',
                 superseded_by = ?4,
                 valid_until = COALESCE(valid_until, ?5),
                 historical_reason = ?6,
                 updated_at = ?5,
                 active_memory_mutation_sequence = ?7
             WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
            params![
                profile_id,
                workspace_id,
                old_id,
                new_id,
                now,
                reason,
                mutation_sequence
            ],
        )?;

        let raw: String = tx.query_row(
            "SELECT supersedes FROM memory_records
             WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
            params![profile_id, workspace_id, new_id],
            |row| row.get(0),
        )?;
        let mut supersedes = json_str_list(&raw);
        if !supersedes.iter().any(|id| id == old_id) {
            supersedes.push(old_id.to_string());
            tx.execute(
                "UPDATE memory_records
                 SET supersedes = ?4, updated_at = ?5,
                     active_memory_mutation_sequence = ?6
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
                params![
                    profile_id,
                    workspace_id,
                    new_id,
                    serde_json::to_string(&supersedes)?,
                    now,
                    mutation_sequence,
                ],
            )?;
        }

        tx.commit()?;
        drop(conn);
        self.get_record(old_id)
    }

    pub fn invalidate_record(
        &self,
        profile_id: &str,
        workspace_id: &str,
        id: &str,
        reason: &str,
        now: &str,
    ) -> Result<Option<MemoryRecord>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !self.scoped_record_exists(&tx, id, profile_id, Some(workspace_id))? {
            tx.commit()?;
            return Ok(None);
        }
        let mutation_sequence = next_active_memory_mutation_sequence(&tx)?;
        tx.execute(
            "UPDATE memory_records
             SET temporal_state = 'invalidated',
                 invalidated_at = ?4,
                 valid_until = COALESCE(valid_until, ?4),
                 historical_reason = ?5,
                 updated_at = ?4,
                 active_memory_mutation_sequence = ?6
             WHERE profile_id = ?1 AND workspace_id = ?2 AND id = ?3",
            params![profile_id, workspace_id, id, now, reason, mutation_sequence],
        )?;
        tx.commit()?;
        drop(conn);
        self.get_record(id)
    }

    pub fn records_by_patch_run_id(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        patch_run_id: &str,
        include_archived: bool,
    ) -> Result<Vec<MemoryRecord>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {RECORD_COLS} FROM memory_records WHERE profile_id = ?1 AND workspace_id = ?2"
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo_id) = repo_id {
            sql.push_str(" AND repo_id = ?");
            args.push(Box::new(repo_id.to_string()));
        }
        if !include_archived {
            sql.push_str(" AND archived = 0");
        }
        sql.push_str(" AND json_extract(metadata, '$.patch_run_id') = ?");
        args.push(Box::new(patch_run_id.to_string()));
        sql.push_str(" ORDER BY updated_at DESC, id ASC");
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn archived_records_by_patch_run_id(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        patch_run_id: &str,
    ) -> Result<Vec<MemoryRecord>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {RECORD_COLS} FROM memory_records WHERE profile_id = ?1 AND workspace_id = ?2 AND archived = 1"
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo_id) = repo_id {
            sql.push_str(" AND repo_id = ?");
            args.push(Box::new(repo_id.to_string()));
        }
        sql.push_str(" AND json_extract(metadata, '$.archived_by_patch_run_id') = ?");
        args.push(Box::new(patch_run_id.to_string()));
        sql.push_str(" ORDER BY updated_at DESC, id ASC");
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_records(&self) -> Result<i64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM memory_records", [], |r| r.get(0))?;
        Ok(n)
    }

    /// Update `last_used_at` for a batch of records (recall touch).
    pub fn touch_records(&self, ids_to_touch: &[String]) -> Result<()> {
        if ids_to_touch.is_empty() {
            return Ok(());
        }
        let now = ids::now_rfc3339();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("UPDATE memory_records SET last_used_at = ?1 WHERE id = ?2")?;
            for id in ids_to_touch {
                stmt.execute(params![now, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Archive records by id (soft delete), scoped to a profile (and optionally
    /// a workspace) so callers cannot touch records outside their boundary
    /// (SPEC §4.1.2, §10.3). Records that exist but fall outside the scope are
    /// reported as `not_found` to avoid leaking cross-profile existence.
    /// Returns (archived, not_found).
    pub fn archive_records(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_archive: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let now = ids::now_rfc3339();
        let mut archived = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE memory_records SET archived = 1, updated_at = ?1 WHERE id = ?2 AND archived = 0",
            )?;
            for id in ids_to_archive {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                if stmt.execute(params![now, id])? > 0 {
                    archived.push(id.clone());
                }
            }
        }
        tx.commit()?;
        Ok((archived, not_found))
    }

    /// Hard delete records by id, scoped to a profile (and optionally a
    /// workspace). Returns (deleted, not_found).
    pub fn delete_records(
        &self,
        profile_id: &str,
        workspace_id: Option<&str>,
        ids_to_delete: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut deleted = Vec::new();
        let mut not_found = Vec::new();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut del_stmt = tx.prepare("DELETE FROM memory_records WHERE id = ?1")?;
            for id in ids_to_delete {
                if !self.scoped_record_exists(&tx, id, profile_id, workspace_id)? {
                    not_found.push(id.clone());
                    continue;
                }
                del_stmt.execute(params![id])?;
                deleted.push(id.clone());
            }
        }
        tx.commit()?;
        Ok((deleted, not_found))
    }

    /// Does a record with `id` exist within the given profile/workspace scope?
    fn scoped_record_exists(
        &self,
        tx: &rusqlite::Transaction,
        id: &str,
        profile_id: &str,
        workspace_id: Option<&str>,
    ) -> Result<bool> {
        let exists = match workspace_id {
            Some(ws) => tx.prepare(
                "SELECT 1 FROM memory_records WHERE id = ?1 AND profile_id = ?2 AND workspace_id = ?3",
            )?
            .exists(params![id, profile_id, ws])?,
            None => tx
                .prepare("SELECT 1 FROM memory_records WHERE id = ?1 AND profile_id = ?2")?
                .exists(params![id, profile_id])?,
        };
        Ok(exists)
    }

    /// Count active (non-archived) records derived from a given local import
    /// path within a profile/workspace.
    pub fn count_active_records_for_path(
        &self,
        profile_id: &str,
        workspace_id: &str,
        local_path: &str,
    ) -> Result<i64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_records
             WHERE profile_id = ?1 AND workspace_id = ?2 AND archived = 0
               AND json_extract(metadata, '$.local_path') = ?3",
            params![profile_id, workspace_id, local_path],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Archive active records derived from `local_path` whose content_hash is
    /// NOT in `keep_hashes`. Used when a local file's content changed on
    /// re-import: prior chunks that no longer exist in the file are superseded
    /// (archived) rather than left to contradict the fresh import (SPEC §4.1.7
    /// "prefer updating or superseding old memories over duplicating").
    /// Returns the number of records archived.
    pub fn archive_stale_path_records(
        &self,
        profile_id: &str,
        workspace_id: &str,
        local_path: &str,
        keep_hashes: &[String],
    ) -> Result<usize> {
        let now = ids::now_rfc3339();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let mut archived = 0usize;
        {
            // Gather candidate ids first (can't easily bind a NOT IN list).
            let mut select = tx.prepare(
                "SELECT id, content_hash FROM memory_records
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND archived = 0
                   AND json_extract(metadata, '$.local_path') = ?3",
            )?;
            let rows = select
                .query_map(params![profile_id, workspace_id, local_path], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut update = tx
                .prepare("UPDATE memory_records SET archived = 1, updated_at = ?1 WHERE id = ?2")?;
            for (id, hash) in rows {
                if !keep_hashes.iter().any(|h| h == &hash) {
                    update.execute(params![now, id])?;
                    archived += 1;
                }
            }
        }
        tx.commit()?;
        Ok(archived)
    }

    /// Filtered listing without text search (used by export and recall
    /// candidate gathering).
    pub fn query_records(&self, query: &RecordQuery) -> Result<Vec<MemoryRecord>> {
        self.query_records_with_end(query, None, false)
    }

    /// Filtered listing with an inclusive upper timestamp for bounded Dream
    /// frontiers. General recall keeps the legacy open-ended query above.
    pub fn query_records_until(
        &self,
        query: &RecordQuery,
        until: &str,
    ) -> Result<Vec<MemoryRecord>> {
        self.query_records_with_end(query, Some(until), false)
    }

    pub(crate) fn query_records_with_end(
        &self,
        query: &RecordQuery,
        until: Option<&str>,
        exact_repo: bool,
    ) -> Result<Vec<MemoryRecord>> {
        let conn = self.conn()?;
        let mut sql = format!("SELECT {RECORD_COLS} FROM memory_records WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(p) = &query.profile_id {
            sql.push_str(" AND profile_id = ?");
            args.push(Box::new(p.clone()));
        }
        if let Some(w) = &query.workspace_id {
            sql.push_str(" AND workspace_id = ?");
            args.push(Box::new(w.clone()));
        }
        if let Some(r) = &query.repo_id {
            sql.push_str(" AND repo_id = ?");
            args.push(Box::new(r.clone()));
        } else if exact_repo {
            sql.push_str(" AND repo_id IS NULL");
        }
        if let Some(t) = &query.record_type {
            sql.push_str(" AND type = ?");
            args.push(Box::new(t.as_str().to_string()));
        }
        if let Some(s) = &query.scope {
            sql.push_str(" AND scope = ?");
            args.push(Box::new(s.as_str().to_string()));
        }
        if !query.include_archived {
            sql.push_str(" AND archived = 0");
        }
        // Never surface secret-blocked records in any query (SPEC §6.2/§6.3).
        sql.push_str(" AND sensitivity != 'secret_blocked'");
        sql.push_str(" AND trust_state != 'quarantined'");
        if let Some(cutoff) = &query.recency_cutoff {
            sql.push_str(" AND updated_at >= ?");
            args.push(Box::new(cutoff.clone()));
        }
        if let Some(until) = until {
            sql.push_str(" AND updated_at <= ?");
            args.push(Box::new(until.to_string()));
        }
        sql.push_str(" ORDER BY updated_at DESC");
        if query.limit > 0 {
            sql.push_str(&format!(" LIMIT {} OFFSET {}", query.limit, query.offset));
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn recall_omission_counts(
        &self,
        query: &RecordQuery,
        query_text: &str,
    ) -> Result<RecallOmissionCounts> {
        let conn = self.conn()?;
        let archived = count_recall_omission(&conn, query, query_text, "archived")?;
        let secret_blocked = count_recall_omission(&conn, query, query_text, "secret_blocked")?;
        let quarantined = count_recall_omission(&conn, query, query_text, "quarantined")?;
        Ok(RecallOmissionCounts {
            archived,
            secret_blocked,
            quarantined,
        })
    }

    /// Export rows and the matching `secret_blocked` count from one read
    /// transaction so the omitted count matches the exported snapshot.
    pub fn export_records(&self, query: &RecordQuery) -> Result<(Vec<MemoryRecord>, usize, usize)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;

        let omitted_secret = {
            let mut sql = "SELECT COUNT(*) FROM memory_records WHERE 1=1".to_string();
            let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            append_export_scope_filters(&mut sql, &mut args, query);
            sql.push_str(" AND sensitivity = 'secret_blocked'");

            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                args.iter().map(|b| b.as_ref()).collect();
            let count: i64 = tx.query_row(&sql, params_ref.as_slice(), |row| row.get(0))?;
            count as usize
        };

        let omitted_quarantined = {
            let mut sql = "SELECT COUNT(*) FROM memory_records WHERE 1=1".to_string();
            let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            append_export_scope_filters(&mut sql, &mut args, query);
            sql.push_str(" AND sensitivity != 'secret_blocked' AND trust_state = 'quarantined'");

            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                args.iter().map(|b| b.as_ref()).collect();
            let count: i64 = tx.query_row(&sql, params_ref.as_slice(), |row| row.get(0))?;
            count as usize
        };

        let rows = {
            let mut sql = format!("SELECT {RECORD_COLS} FROM memory_records WHERE 1=1");
            let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            append_export_scope_filters(&mut sql, &mut args, query);
            sql.push_str(" AND sensitivity != 'secret_blocked'");
            sql.push_str(" AND trust_state != 'quarantined'");
            sql.push_str(" ORDER BY updated_at DESC");
            if query.limit > 0 {
                sql.push_str(&format!(" LIMIT {} OFFSET {}", query.limit, query.offset));
            }

            let mut stmt = tx.prepare(&sql)?;
            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                args.iter().map(|b| b.as_ref()).collect();
            let rows = stmt
                .query_map(params_ref.as_slice(), row_to_record)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };

        tx.commit()?;
        Ok((rows, omitted_secret, omitted_quarantined))
    }

    /// Full-text-ish search. Uses FTS5 when available, otherwise LIKE.
    /// Returns records ranked by relevance (FTS) or recency (LIKE).
    pub fn search_records(
        &self,
        query_text: &str,
        filters: &RecordQuery,
    ) -> Result<Vec<MemoryRecord>> {
        let trimmed = query_text.trim();
        if trimmed.is_empty() {
            return self.query_records(filters);
        }
        if self.fts_enabled {
            match self.search_fts(trimmed, filters) {
                Ok(rows) => return Ok(rows),
                Err(_) => {
                    // FTS query syntax can choke on punctuation; fall back.
                }
            }
        }
        self.search_like(trimmed, filters)
    }

    fn search_fts(&self, query_text: &str, filters: &RecordQuery) -> Result<Vec<MemoryRecord>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {} FROM memory_records r
             JOIN memory_records_fts f ON f.id = r.id
             WHERE memory_records_fts MATCH ?1",
            record_cols_prefixed("r")
        );
        let match_query = fts_match_query(query_text);
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(match_query)];
        append_record_filters(&mut sql, &mut args, filters, "r");
        sql.push_str(" ORDER BY bm25(memory_records_fts)");
        if filters.limit > 0 {
            sql.push_str(&format!(" LIMIT {}", filters.limit));
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn search_like(&self, query_text: &str, filters: &RecordQuery) -> Result<Vec<MemoryRecord>> {
        let conn = self.conn()?;
        let mut sql = format!(
            "SELECT {RECORD_COLS} FROM memory_records WHERE (content LIKE ?1 OR tags LIKE ?1 OR related_files LIKE ?1)"
        );
        let like = format!("%{}%", escape_like(query_text));
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(like)];
        append_record_filters(&mut sql, &mut args, filters, "");
        sql.push_str(" ORDER BY updated_at DESC");
        if filters.limit > 0 {
            sql.push_str(&format!(" LIMIT {}", filters.limit));
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Checkpoints
    // ------------------------------------------------------------------

    pub fn insert_checkpoint(&self, cp: &Checkpoint) -> Result<()> {
        let conn = self.conn()?;
        Self::insert_checkpoint_on(&conn, cp)
    }

    pub(crate) fn insert_checkpoint_on(conn: &rusqlite::Connection, cp: &Checkpoint) -> Result<()> {
        conn.execute(
            "INSERT INTO checkpoints(
                id, session_id, profile_id, workspace_id, repo_id, summary,
                changed_files, decisions, blockers, next_steps, tests_run,
                tests_not_run, branch, commit_sha, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                cp.id,
                cp.session_id,
                cp.profile_id,
                cp.workspace_id,
                cp.repo_id,
                cp.summary,
                serde_json::to_string(&cp.changed_files)?,
                serde_json::to_string(&cp.decisions)?,
                serde_json::to_string(&cp.blockers)?,
                serde_json::to_string(&cp.next_steps)?,
                serde_json::to_string(&cp.tests_run)?,
                serde_json::to_string(&cp.tests_not_run)?,
                cp.branch,
                cp.commit,
                cp.created_at,
            ],
        )?;
        Ok(())
    }

    /// Recent checkpoints for a profile/workspace, optionally repo-scoped first.
    pub fn recent_checkpoints(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Checkpoint>> {
        let conn = self.conn()?;
        // repo-matching checkpoints sort first, then by recency.
        let mut stmt = conn.prepare(
            "SELECT id, session_id, profile_id, workspace_id, repo_id, summary,
                    changed_files, decisions, blockers, next_steps, tests_run,
                    tests_not_run, branch, commit_sha, created_at
             FROM checkpoints
             WHERE profile_id = ?1 AND workspace_id = ?2
             ORDER BY (CASE WHEN repo_id IS ?3 OR repo_id = ?3 THEN 0 ELSE 1 END), created_at DESC
             LIMIT ?4",
        )?;
        let rows = stmt
            .query_map(
                params![profile_id, workspace_id, repo_id, limit as i64],
                row_to_checkpoint,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Deterministic checkpoint listing for Dream preview evidence gathering.
    pub(crate) fn dream_checkpoints(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        limit: usize,
        exact_repo: bool,
    ) -> Result<Vec<Checkpoint>> {
        let conn = self.conn()?;
        let mut sql = "SELECT id, session_id, profile_id, workspace_id, repo_id, summary,
                changed_files, decisions, blockers, next_steps, tests_run,
                tests_not_run, branch, commit_sha, created_at
             FROM checkpoints
             WHERE profile_id = ? AND workspace_id = ?"
            .to_string();
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo_id) = repo_id {
            sql.push_str(" AND repo_id = ?");
            args.push(Box::new(repo_id.to_string()));
        } else if exact_repo {
            sql.push_str(" AND repo_id IS NULL");
        }
        if let Some(since) = since {
            sql.push_str(" AND created_at >= ?");
            args.push(Box::new(since.to_string()));
        }
        if let Some(until) = until {
            sql.push_str(" AND created_at <= ?");
            args.push(Box::new(until.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC, id ASC");
        if limit > 0 {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_checkpoint)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Conclusions
    // ------------------------------------------------------------------

    pub fn insert_conclusion(&self, c: &Conclusion) -> Result<()> {
        let conn = self.conn()?;
        Self::insert_conclusion_on(&conn, c)
    }

    pub(crate) fn insert_conclusion_on(conn: &rusqlite::Connection, c: &Conclusion) -> Result<()> {
        conn.execute(
            "INSERT INTO conclusions(id, profile_id, workspace_id, repo_id, target, content, source_id, created_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                c.id,
                c.profile_id,
                c.workspace_id,
                c.repo_id,
                c.target,
                c.content,
                c.source_id,
                c.created_at,
                c.metadata.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Deterministic conclusion listing for Dream preview evidence gathering.
    pub(crate) fn dream_conclusions(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        limit: usize,
        exact_repo: bool,
    ) -> Result<Vec<Conclusion>> {
        let conn = self.conn()?;
        let mut sql =
            "SELECT id, profile_id, workspace_id, repo_id, target, content, source_id, created_at, metadata
             FROM conclusions
             WHERE profile_id = ? AND workspace_id = ?"
                .to_string();
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo_id) = repo_id {
            sql.push_str(" AND repo_id = ?");
            args.push(Box::new(repo_id.to_string()));
        } else if exact_repo {
            sql.push_str(" AND repo_id IS NULL");
        }
        if let Some(since) = since {
            sql.push_str(" AND created_at >= ?");
            args.push(Box::new(since.to_string()));
        }
        if let Some(until) = until {
            sql.push_str(" AND created_at <= ?");
            args.push(Box::new(until.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC, id ASC");
        if limit > 0 {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_conclusion)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Visible turns
    // ------------------------------------------------------------------

    pub fn insert_visible_turn(&self, t: &VisibleTurn) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO visible_turns(id, session_id, actor, content, created_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                t.id,
                t.session_id,
                t.actor,
                t.content,
                t.created_at,
                t.metadata.to_string()
            ],
        )?;
        Ok(())
    }

    /// Deterministic visible-turn listing for Dream preview evidence gathering.
    pub(crate) fn dream_visible_turns(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        limit: usize,
        exact_repo: bool,
    ) -> Result<Vec<VisibleTurn>> {
        let conn = self.conn()?;
        let mut sql = "SELECT t.id, t.session_id, t.actor, t.content, t.created_at, t.metadata
             FROM visible_turns t
             JOIN sessions s ON s.id = t.session_id
             WHERE s.profile_id = ? AND s.workspace_id = ?"
            .to_string();
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(repo_id) = repo_id {
            sql.push_str(" AND s.repo_id = ?");
            args.push(Box::new(repo_id.to_string()));
        } else if exact_repo {
            sql.push_str(" AND s.repo_id IS NULL");
        }
        if let Some(since) = since {
            sql.push_str(" AND t.created_at >= ?");
            args.push(Box::new(since.to_string()));
        }
        if let Some(until) = until {
            sql.push_str(" AND t.created_at <= ?");
            args.push(Box::new(until.to_string()));
        }
        sql.push_str(" ORDER BY t.created_at DESC, t.id ASC");
        if limit > 0 {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_visible_turn)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Deterministic imported-source listing for Dream preview evidence gathering.
    pub fn dream_memory_sources(
        &self,
        profile_id: &str,
        workspace_id: &str,
        since: Option<&str>,
        until: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemorySource>> {
        let conn = self.conn()?;
        let mut sql =
            "SELECT id, profile_id, workspace_id, kind, source_path, source_hash, created_at, ingested_at, metadata
             FROM memory_sources
             WHERE profile_id = ? AND workspace_id = ?"
                .to_string();
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new(profile_id.to_string()),
            Box::new(workspace_id.to_string()),
        ];
        if let Some(since) = since {
            sql.push_str(" AND ingested_at >= ?");
            args.push(Box::new(since.to_string()));
        }
        if let Some(until) = until {
            sql.push_str(" AND ingested_at <= ?");
            args.push(Box::new(until.to_string()));
        }
        sql.push_str(" ORDER BY ingested_at DESC, id ASC");
        if limit > 0 {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            args.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_ref.as_slice(), row_to_source)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn ensure_session(
        &self,
        session_id: &str,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        thread_id: Option<&str>,
        source: &str,
    ) -> Result<()> {
        let conn = self.conn()?;
        Self::ensure_session_on(
            &conn,
            session_id,
            profile_id,
            workspace_id,
            repo_id,
            thread_id,
            source,
        )
    }

    pub(crate) fn ensure_session_on(
        conn: &rusqlite::Connection,
        session_id: &str,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
        thread_id: Option<&str>,
        source: &str,
    ) -> Result<()> {
        let now = ids::now_rfc3339();
        conn.execute(
            "INSERT INTO sessions(id, profile_id, workspace_id, repo_id, thread_id, source, started_at, ended_at, metadata)
             VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,'{}')
             ON CONFLICT(id) DO NOTHING",
            params![session_id, profile_id, workspace_id, repo_id, thread_id, source, now],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Dream run audit/watermarks
    // ------------------------------------------------------------------

    pub fn record_dream_run(&self, run: &DreamRunRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO dream_runs(
                run_id, profile_id, workspace_id, repo_id, mode, kind, status,
                started_at, completed_at, watermark_before, watermark_after, error,
                candidates, created, archived, limits_hit
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                run.run_id,
                run.profile_id,
                run.workspace_id,
                run.repo_id,
                run.mode,
                run.kind,
                run.status,
                run.started_at,
                run.completed_at,
                run.watermark_before,
                run.watermark_after,
                run.error,
                run.candidates as i64,
                run.created as i64,
                run.archived as i64,
                serde_json::to_string(&run.limits_hit).unwrap_or_else(|_| "[]".to_string()),
            ],
        )?;
        Ok(())
    }

    pub fn last_scheduled_dream_run(&self) -> Result<Option<ScheduledDreamRunSummary>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT run_id, status, completed_at, watermark_after, error
                 FROM dream_runs
                 WHERE kind = 'scheduled'
                 ORDER BY started_at DESC, rowid DESC
                 LIMIT 1",
                [],
                |row| {
                    let watermark_after = row.get::<_, Option<String>>(3)?.map(|state| {
                        crate::dream::scheduler_cursor_completed_watermark(&state).unwrap_or(state)
                    });
                    Ok(ScheduledDreamRunSummary {
                        run_id: row.get(0)?,
                        status: row.get(1)?,
                        completed_at: row.get(2)?,
                        watermark_after,
                        error: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }

    pub fn scheduled_dream_watermark(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(self
            .scheduled_dream_cursor(profile_id, workspace_id, repo_id)?
            .map(|cursor| {
                crate::dream::scheduler_cursor_completed_watermark(&cursor).unwrap_or(cursor)
            }))
    }

    /// Return the persisted scheduler state, including any private keyset
    /// cursor used to resume or deduplicate a completed scan.
    pub fn scheduled_dream_cursor(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.conn()?;
        let result = if let Some(repo_id) = repo_id {
            conn.query_row(
                "SELECT watermark_after
                 FROM dream_runs
                 WHERE kind = 'scheduled' AND status IN ('ok', 'ok_with_limits')
                   AND watermark_after IS NOT NULL
                   AND profile_id = ?1 AND workspace_id = ?2 AND repo_id = ?3
                 ORDER BY completed_at DESC, rowid DESC
                 LIMIT 1",
                params![profile_id, workspace_id, repo_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT watermark_after
                 FROM dream_runs
                 WHERE kind = 'scheduled' AND status IN ('ok', 'ok_with_limits')
                   AND watermark_after IS NOT NULL
                   AND profile_id = ?1 AND workspace_id = ?2 AND repo_id IS NULL
                 ORDER BY completed_at DESC, rowid DESC
                 LIMIT 1",
                params![profile_id, workspace_id],
                |row| row.get(0),
            )
            .optional()?
        };
        Ok(result)
    }

    // ------------------------------------------------------------------
    // Sync cursors
    // ------------------------------------------------------------------

    pub fn start_sync_cursor(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_root: &str,
    ) -> Result<()> {
        let now = ids::now_rfc3339();
        let id = ids::new_id("sync");
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO sync_cursors(id, profile_id, workspace_id, source_root, last_started_at, last_completed_at, last_error, metadata)
             VALUES (?1,?2,?3,?4,?5,NULL,NULL,'{}')
             ON CONFLICT(profile_id, workspace_id, source_root)
             DO UPDATE SET last_started_at = excluded.last_started_at, last_error = NULL",
            params![id, profile_id, workspace_id, source_root, now],
        )?;
        Ok(())
    }

    pub fn complete_sync_cursor(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_root: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let now = ids::now_rfc3339();
        let conn = self.conn()?;
        conn.execute(
            "UPDATE sync_cursors SET last_completed_at = ?1, last_error = ?2
             WHERE profile_id = ?3 AND workspace_id = ?4 AND source_root = ?5",
            params![now, error, profile_id, workspace_id, source_root],
        )?;
        Ok(())
    }

    pub fn get_sync_cursor(
        &self,
        profile_id: &str,
        workspace_id: &str,
        source_root: &str,
    ) -> Result<Option<SyncCursorTimes>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT last_started_at, last_completed_at, last_error FROM sync_cursors
                 WHERE profile_id = ?1 AND workspace_id = ?2 AND source_root = ?3",
                params![profile_id, workspace_id, source_root],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(result)
    }

    pub fn last_sync_completed(&self) -> Result<Option<String>> {
        let conn = self.conn()?;
        let result: Option<String> = conn
            .query_row(
                "SELECT MAX(last_completed_at) FROM sync_cursors",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(result)
    }

    // ------------------------------------------------------------------
    // Dreamer audit runs
    // ------------------------------------------------------------------

    pub fn insert_dream_run(&self, run: &DreamRunAudit) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO dream_runs(
                id, profile_id, workspace_id, repo_id, mode, status,
                started_at, completed_at, implementation_version, config_hash,
                ruleset_version, fixture_schema_version, source_window_start,
                source_window_end, source_counts, candidate_counts,
                created_count, archived_count, rejected_count, error_summary)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
            params![
                run.id,
                run.profile_id,
                run.workspace_id,
                run.repo_id,
                run.mode,
                run.status,
                run.started_at,
                run.completed_at,
                run.implementation_version,
                run.config_hash,
                run.ruleset_version,
                run.fixture_schema_version,
                run.source_window_start,
                run.source_window_end,
                run.source_counts.to_string(),
                run.candidate_counts.to_string(),
                run.created_count,
                run.archived_count,
                run.rejected_count,
                run.error_summary,
            ],
        )?;
        Ok(())
    }

    pub fn dream_provider_cost_since(
        &self,
        started_after: &str,
        exclude_run_id: Option<&str>,
    ) -> Result<u64> {
        let conn = self.conn()?;
        let mut statement = conn.prepare(
            "SELECT candidate_counts
             FROM dream_runs
             WHERE started_at >= ?1
               AND (?2 IS NULL OR id != ?2)",
        )?;
        let rows = statement.query_map(params![started_after, exclude_run_id], |row| {
            row.get::<_, String>(0)
        })?;
        let mut total = 0_u64;
        for row in rows {
            let counts = row?;
            let cost = serde_json::from_str::<serde_json::Value>(&counts)
                .ok()
                .and_then(|value| value.get("budget_usage").cloned())
                .and_then(|value| value.get("cost_micros").and_then(serde_json::Value::as_u64))
                .unwrap_or(0);
            total = total.saturating_add(cost);
        }
        Ok(total)
    }

    pub fn dream_watermark(
        &self,
        profile_id: &str,
        workspace_id: &str,
        repo_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT source_window_end FROM dream_runs
                 WHERE profile_id = ?1
                   AND workspace_id = ?2
                   AND ((repo_id IS NULL AND ?3 IS NULL) OR repo_id = ?3)
                   AND status = 'ok'
                   AND mode = 'apply'
                   AND completed_at IS NOT NULL
                   AND source_window_end IS NOT NULL
                 ORDER BY source_window_end DESC, completed_at DESC
                 LIMIT 1",
                params![profile_id, workspace_id, repo_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(result)
    }

    pub fn last_dream_run(&self) -> Result<Option<DreamRunSummary>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT id, profile_id, workspace_id, repo_id, mode, status,
                        started_at, completed_at, source_window_start,
                        source_window_end, created_count, archived_count,
                        rejected_count, error_summary
                 FROM dream_runs
                 WHERE id IS NOT NULL
                 ORDER BY started_at DESC
                 LIMIT 1",
                [],
                row_to_dream_summary,
            )
            .optional()?;
        Ok(result)
    }

    pub fn upsert_dream_job(&self, job: &DreamJobRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO dream_jobs(
                id, profile_id, workspace_id, repo_id, kind, mode, status,
                budget_json, provider_json, created_at, updated_at, last_run_id,
                last_run_at, last_error
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(id) DO UPDATE SET
                profile_id = excluded.profile_id,
                workspace_id = excluded.workspace_id,
                repo_id = excluded.repo_id,
                kind = excluded.kind,
                mode = excluded.mode,
                status = excluded.status,
                budget_json = excluded.budget_json,
                provider_json = excluded.provider_json,
                updated_at = excluded.updated_at,
                last_run_id = excluded.last_run_id,
                last_run_at = excluded.last_run_at,
                last_error = excluded.last_error",
            params![
                job.id,
                job.profile_id,
                job.workspace_id,
                job.repo_id,
                job.kind,
                job.mode,
                job.status,
                serde_json::to_string(&job.budget)?,
                serde_json::to_string(&job.provider)?,
                job.created_at,
                job.updated_at,
                job.last_run_id,
                job.last_run_at,
                job.last_error,
            ],
        )?;
        Ok(())
    }

    pub fn get_dream_job(&self, id: &str) -> Result<Option<DreamJobRecord>> {
        let conn = self.conn()?;
        let result = conn
            .query_row(
                "SELECT id, profile_id, workspace_id, repo_id, kind, mode, status,
                        budget_json, provider_json, created_at, updated_at,
                        last_run_id, last_run_at, last_error
                 FROM dream_jobs
                 WHERE id = ?1",
                params![id],
                |row| {
                    let budget_json: String = row.get(7)?;
                    let provider_json: String = row.get(8)?;
                    Ok(DreamJobRecord {
                        id: row.get(0)?,
                        profile_id: row.get(1)?,
                        workspace_id: row.get(2)?,
                        repo_id: row.get(3)?,
                        kind: row.get(4)?,
                        mode: row.get(5)?,
                        status: row.get(6)?,
                        budget: serde_json::from_str(&budget_json).unwrap_or(DreamJobBudget {
                            max_runtime_seconds: 0,
                            max_input_records: 0,
                            max_candidates: 0,
                            ..DreamJobBudget::default()
                        }),
                        provider: serde_json::from_str(&provider_json).unwrap_or_default(),
                        created_at: row.get(9)?,
                        updated_at: row.get(10)?,
                        last_run_id: row.get(11)?,
                        last_run_at: row.get(12)?,
                        last_error: row.get(13)?,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }

    // ------------------------------------------------------------------
    // Policy events
    // ------------------------------------------------------------------

    pub fn record_policy_event(
        &self,
        profile_id: Option<&str>,
        workspace_id: Option<&str>,
        kind: &str,
        code: &str,
        reason: &str,
        context: &str,
    ) -> Result<()> {
        let conn = self.conn()?;
        Self::record_policy_event_in_transaction(
            &conn,
            profile_id,
            workspace_id,
            kind,
            code,
            reason,
            context,
        )
    }

    pub fn record_evidence_ledger(&self, entry: &EvidenceLedgerEntry) -> Result<()> {
        let conn = self.conn()?;
        Self::record_evidence_ledger_in_transaction(&conn, entry)
    }

    /// List evidence rows for a source scope. Callers must apply portability
    /// and content policy before projecting these rows across an instance
    /// boundary.
    pub fn list_evidence_ledger(
        &self,
        profile_id: &str,
        workspace_id: &str,
    ) -> Result<Vec<EvidenceLedgerRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, profile_id, workspace_id, repo_id, subject_key,
                    source_kind, source_id, source_path, source_hash, safe_summary,
                    policy_state, created_at, trust_state, trust_score, metadata
             FROM evidence_ledger
             WHERE profile_id = ?1 AND workspace_id = ?2
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![profile_id, workspace_id], |row| {
                let metadata: String = row.get(14)?;
                Ok(EvidenceLedgerRecord {
                    id: row.get(0)?,
                    profile_id: row.get(1)?,
                    workspace_id: row.get(2)?,
                    repo_id: row.get(3)?,
                    subject_key: row.get(4)?,
                    source_kind: row.get(5)?,
                    source_id: row.get(6)?,
                    source_path: row.get(7)?,
                    source_hash: row.get(8)?,
                    safe_summary: row.get(9)?,
                    policy_state: row.get(10)?,
                    created_at: row.get(11)?,
                    trust_state: row.get(12)?,
                    trust_score: row.get(13)?,
                    metadata: serde_json::from_str(&metadata).unwrap_or(Value::Null),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Insert a portability-projected evidence row while preserving its
    /// sanitized source timestamp and trust state.
    pub fn insert_evidence_ledger_record_in_transaction(
        tx: &rusqlite::Transaction<'_>,
        record: &EvidenceLedgerRecord,
        source_id: Option<&str>,
        metadata: &Value,
    ) -> Result<String> {
        let event_key = ids::sha256_hex(
            format!(
                "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
                record.profile_id,
                record.workspace_id,
                record.repo_id.as_deref().unwrap_or(""),
                record.subject_key.as_deref().unwrap_or(""),
                record.source_kind,
                source_id.unwrap_or(""),
                record.source_path.as_deref().unwrap_or(""),
                record.source_hash,
                record.policy_state,
            )
            .as_bytes(),
        );
        tx.execute(
            "INSERT OR IGNORE INTO evidence_ledger(
                id, event_key, profile_id, workspace_id, repo_id, subject_key,
                source_kind, source_id, source_path, source_hash, safe_summary,
                policy_state, created_at, trust_state, trust_score, metadata
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                &record.id,
                event_key,
                &record.profile_id,
                &record.workspace_id,
                &record.repo_id,
                &record.subject_key,
                &record.source_kind,
                source_id,
                &record.source_path,
                &record.source_hash,
                &record.safe_summary,
                &record.policy_state,
                &record.created_at,
                &record.trust_state,
                record.trust_score,
                metadata.to_string(),
            ],
        )?;
        tx.query_row(
            "SELECT id FROM evidence_ledger WHERE event_key = ?1",
            params![event_key],
            |row| row.get(0),
        )
        .map_err(Error::from)
    }

    pub fn count_policy_denials(&self) -> Result<i64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM policy_events WHERE kind != 'accepted'",
            [],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Count records currently in the quarantine state across all profiles.
    /// Content-free aggregate for diagnostics.
    pub fn count_quarantined_records(&self) -> Result<i64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_records WHERE trust_state = 'quarantined'",
            [],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Count procedures grouped by lifecycle state (active, retired, …).
    /// Returns pairs sorted by state for stable diagnostics output.
    pub fn count_procedures_by_state(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT state, COUNT(*) FROM procedures GROUP BY state ORDER BY state")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Count rows in a table; returns 0 if the table does not exist (e.g. an
    /// older schema generation before that table was introduced). Used by the
    /// schema report and the upgrade-safety matrix.
    pub fn count_table_rows(&self, table: &str) -> Result<i64> {
        if !is_safe_identifier(table) {
            return Err(Error::invalid_request(format!(
                "invalid table identifier '{table}'"
            )));
        }
        let conn = self.conn()?;
        let exists: bool = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type IN ('table','view') AND name = ?1")?
            .exists(params![table])?;
        if !exists {
            return Ok(0);
        }
        let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
        Ok(n)
    }

    /// Machine-readable schema/storage report: the recorded schema version, the
    /// compiled `STORAGE_SCHEMA_VERSION`, whether they match, and row counts for
    /// the durable tables. Diagnostics never include stored content — only
    /// counts and structural facts — so this is safe to print and snapshot.
    pub fn schema_report(&self) -> Result<SchemaReport> {
        let conn = self.conn()?;
        let recorded: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let recorded_version = recorded.as_deref().and_then(|v| v.parse::<i64>().ok());
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;

        // Count inline on this connection. Do NOT call count_table_rows() here:
        // it would check out a second connection and deadlock the single-
        // connection in-memory pool.
        let mut tables = Vec::new();
        for table in DURABLE_TABLES {
            let exists: bool = conn
                .prepare(
                    "SELECT 1 FROM sqlite_master WHERE type IN ('table','view') AND name = ?1",
                )?
                .exists(params![table])?;
            let rows = if exists {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?
            } else {
                0
            };
            tables.push(TableCount { table, rows });
        }

        Ok(SchemaReport {
            recorded_version,
            user_version,
            expected_version: STORAGE_SCHEMA_VERSION,
            up_to_date: recorded_version == Some(STORAGE_SCHEMA_VERSION),
            fts_enabled: self.fts_enabled,
            tables,
        })
    }
}

/// The durable tables tracked by the schema report and upgrade-safety matrix.
/// Order is stable so the report is snapshot-friendly.
pub const DURABLE_TABLES: &[&str] = &[
    "memory_records",
    "conclusions",
    "checkpoints",
    "subjects",
    "episodes",
    "subject_aliases",
    "relations",
    "evidence_ledger",
    "procedures",
    "memory_sources",
    "dream_runs",
    "policy_events",
];

/// A table name and its row count.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TableCount {
    pub table: &'static str,
    pub rows: i64,
}

/// Structured schema/storage diagnostics. Content-free: counts and structural
/// facts only, safe to print and snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SchemaReport {
    /// Version recorded in `schema_meta` (None on a pre-meta-table DB).
    pub recorded_version: Option<i64>,
    /// SQLite `PRAGMA user_version`.
    pub user_version: i64,
    /// The version this binary writes (`STORAGE_SCHEMA_VERSION`).
    pub expected_version: i64,
    /// True when the recorded version matches the expected version.
    pub up_to_date: bool,
    /// Whether FTS5 search is active (vs. the LIKE fallback).
    pub fts_enabled: bool,
    /// Row counts for the durable tables.
    pub tables: Vec<TableCount>,
}

/// Conservative SQLite identifier guard for the few places we interpolate a
/// table name into SQL (no bound-parameter form exists for identifiers).
fn is_safe_identifier(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn saved_scheduler_rowid_highwater(conn: &rusqlite::Connection) -> Result<i64> {
    fn visit(value: &Value, key: Option<&str>, highwater: &mut i64) {
        match value {
            Value::Number(number)
                if matches!(
                    key,
                    Some(
                        "rowid"
                            | "visible_turns"
                            | "conclusions"
                            | "checkpoints"
                            | "imported_memories"
                            | "active_memory_records"
                    )
                ) =>
            {
                if let Some(value) = number.as_i64() {
                    *highwater = (*highwater).max(value);
                }
            }
            Value::Number(_) => {}
            Value::Array(values) => {
                for value in values {
                    visit(value, None, highwater);
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    visit(value, Some(key), highwater);
                }
            }
            Value::Null | Value::Bool(_) | Value::String(_) => {}
        }
    }

    let mut highwater = 0;
    let mut statement =
        conn.prepare("SELECT watermark_after FROM dream_runs WHERE watermark_after IS NOT NULL")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        let watermark = row?;
        let Some(json_start) = watermark.find('{') else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&watermark[json_start..]) {
            visit(&value, None, &mut highwater);
        }
    }
    Ok(highwater)
}

/// Installs stable scheduler row IDs once, while holding SQLite's write lock.
/// The saved-cursor scan and high-water seed share the transaction with the
/// backfill and triggers so concurrent inserts cannot receive IDs below an
/// already-persisted cursor. The marker avoids rescanning dream history on
/// ordinary store opens.
fn migrate_scheduler_source_rowids(conn: &mut rusqlite::Connection) -> Result<()> {
    migrate_scheduler_source_rowids_with_hook(conn, || {})
}

fn migrate_scheduler_source_rowids_with_hook(
    conn: &mut rusqlite::Connection,
    after_install: impl FnOnce(),
) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let already_migrated: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM schema_meta WHERE key = ?1
        )",
        params![SCHEDULER_SOURCE_ROWIDS_MIGRATION_KEY],
        |row| row.get(0),
    )?;

    if !already_migrated {
        tx.execute_batch(MIGRATION_SCHEDULER_NONREUSABLE_SOURCE_ROWIDS)?;
        after_install();
        let saved_scheduler_frontier = saved_scheduler_rowid_highwater(&tx)?;
        tx.execute(
            "UPDATE scheduler_source_rowid_counter
             SET sequence = MAX(sequence, ?1)
             WHERE singleton = 1",
            params![saved_scheduler_frontier],
        )?;
        tx.execute(
            "INSERT INTO schema_meta(key, value) VALUES (?1, '1')",
            params![SCHEDULER_SOURCE_ROWIDS_MIGRATION_KEY],
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn evidence_ledger_event_key(entry: &EvidenceLedgerEntry) -> String {
    ids::sha256_hex(
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            entry.profile_id,
            entry.workspace_id,
            entry.repo_id.as_deref().unwrap_or(""),
            entry.subject_key.as_deref().unwrap_or(""),
            entry.source_kind,
            entry.source_id.as_deref().unwrap_or(""),
            entry.source_path.as_deref().unwrap_or(""),
            entry.source_hash,
            entry.policy_state,
        )
        .as_bytes(),
    )
}

fn ensure_memory_record_ref_columns(conn: &rusqlite::Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(memory_records)")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == "subject_id") {
        conn.execute("ALTER TABLE memory_records ADD COLUMN subject_id TEXT", [])?;
    }
    if !columns.iter().any(|name| name == "episode_id") {
        conn.execute("ALTER TABLE memory_records ADD COLUMN episode_id TEXT", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_subject
         ON memory_records(subject_id)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_episode
         ON memory_records(episode_id)",
        [],
    )?;
    Ok(())
}

fn ensure_trust_columns(conn: &rusqlite::Connection) -> Result<()> {
    ensure_column(
        conn,
        "memory_records",
        "trust_state",
        "TEXT NOT NULL DEFAULT 'trusted'",
    )?;
    ensure_column(
        conn,
        "memory_records",
        "trust_score",
        "REAL NOT NULL DEFAULT 1.0",
    )?;
    ensure_column(conn, "memory_records", "quarantine_reason", "TEXT")?;
    ensure_column(conn, "memory_records", "quarantined_at", "TEXT")?;
    ensure_column(conn, "memory_records", "promoted_at", "TEXT")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_trust_state
         ON memory_records(trust_state)",
        [],
    )?;

    ensure_column(
        conn,
        "evidence_ledger",
        "trust_state",
        "TEXT NOT NULL DEFAULT 'trusted'",
    )?;
    ensure_column(
        conn,
        "evidence_ledger",
        "trust_score",
        "REAL NOT NULL DEFAULT 1.0",
    )?;
    ensure_column(conn, "evidence_ledger", "quarantine_reason", "TEXT")?;
    ensure_column(conn, "evidence_ledger", "quarantined_at", "TEXT")?;
    ensure_column(conn, "evidence_ledger", "promoted_at", "TEXT")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_evidence_ledger_trust_state
         ON evidence_ledger(trust_state)",
        [],
    )?;
    Ok(())
}

/// Back-fill procedure lifecycle columns (issue #146): versioning, validation
/// timestamps, supersession links, counter-evidence counters, and negative
/// activation examples. Idempotent; runs on every open.
fn ensure_procedure_lifecycle_columns(conn: &rusqlite::Connection) -> Result<()> {
    ensure_column(conn, "procedures", "version", "INTEGER NOT NULL DEFAULT 1")?;
    ensure_column(conn, "procedures", "first_seen", "TEXT")?;
    ensure_column(conn, "procedures", "last_validated", "TEXT")?;
    ensure_column(conn, "procedures", "superseded_by", "TEXT")?;
    ensure_column(
        conn,
        "procedures",
        "counter_evidence_count",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "procedures",
        "negative_examples",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_procedures_superseded_by
         ON procedures(superseded_by)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_procedures_last_validated
         ON procedures(profile_id, workspace_id, last_validated)",
        [],
    )?;
    Ok(())
}

fn ensure_temporal_columns(conn: &rusqlite::Connection) -> Result<()> {
    ensure_column(conn, "memory_records", "valid_from", "TEXT")?;
    ensure_column(conn, "memory_records", "valid_until", "TEXT")?;
    ensure_column(conn, "memory_records", "observed_at", "TEXT")?;
    ensure_column(conn, "memory_records", "invalidated_at", "TEXT")?;
    ensure_column(conn, "memory_records", "superseded_by", "TEXT")?;
    ensure_column(conn, "memory_records", "historical_reason", "TEXT")?;
    ensure_column(
        conn,
        "memory_records",
        "temporal_state",
        "TEXT NOT NULL DEFAULT 'current'",
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_temporal_state
         ON memory_records(profile_id, workspace_id, temporal_state)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_valid_time
         ON memory_records(profile_id, workspace_id, valid_from, valid_until)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_memory_records_superseded_by
         ON memory_records(superseded_by)",
        [],
    )?;
    Ok(())
}

fn trust_defaults_for_new_record(
    new: &NewRecord,
    now: &str,
) -> (String, f64, Option<String>, Option<String>) {
    let explicit_state = metadata_text(&new.metadata, "trust_state")
        .or_else(|| metadata_text(&new.metadata, "promotion_status"))
        .or_else(|| metadata_text(&new.metadata, "state"))
        .or_else(|| metadata_text(&new.metadata, "candidate_state"))
        .map(|value| normalized_trust_value(&value));
    let source_risk = metadata_text(&new.metadata, "source_risk")
        .or_else(|| metadata_text(&new.metadata, "risk"))
        .map(|value| normalized_trust_value(&value));

    let should_quarantine =
        matches!(
            explicit_state.as_deref(),
            Some("quarantined" | "quarantine")
        ) || matches!(source_risk.as_deref(), Some("high" | "unsafe" | "blocked"));

    if should_quarantine {
        let reason = metadata_text(&new.metadata, "quarantine_reason")
            .or_else(|| {
                source_risk
                    .as_ref()
                    .map(|risk| format!("source_risk:{risk}"))
            })
            .or_else(|| Some("explicit_quarantine".to_string()));
        return (
            "quarantined".to_string(),
            0.0,
            reason,
            Some(now.to_string()),
        );
    }

    (
        "trusted".to_string(),
        metadata_number(&new.metadata, "trust_score")
            .map(|score| score.clamp(0.0, 1.0))
            .unwrap_or(1.0),
        None,
        None,
    )
}

fn temporal_defaults_for_new_record(
    new: &NewRecord,
    now: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
) {
    let temporal_state = metadata_text(&new.metadata, "temporal_state")
        .or_else(|| metadata_text(&new.metadata, "state"))
        .and_then(|value| TemporalState::parse(&value))
        .unwrap_or(TemporalState::Current)
        .as_str()
        .to_string();

    (
        metadata_text(&new.metadata, "valid_from"),
        metadata_text(&new.metadata, "valid_until"),
        metadata_text(&new.metadata, "observed_at").or_else(|| Some(now.to_string())),
        metadata_text(&new.metadata, "invalidated_at"),
        metadata_text(&new.metadata, "superseded_by"),
        metadata_text(&new.metadata, "historical_reason"),
        temporal_state,
    )
}

fn metadata_text(metadata: &Value, key: &str) -> Option<String> {
    metadata
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

fn metadata_number(metadata: &Value, key: &str) -> Option<f64> {
    metadata.get(key).and_then(|value| value.as_f64())
}

fn normalized_trust_value(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('-', "_")
}

fn next_active_memory_mutation_sequence(tx: &rusqlite::Transaction<'_>) -> Result<i64> {
    tx.execute(
        "UPDATE active_memory_mutation_counter
         SET sequence = sequence + 1
         WHERE singleton = 1",
        [],
    )?;
    Ok(tx.query_row(
        "SELECT sequence FROM active_memory_mutation_counter WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

fn ensure_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {declaration}"),
            [],
        )?;
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Row mappers and SQL helpers
// ----------------------------------------------------------------------

pub(crate) const RECORD_COLS: &str = "id, profile_id, workspace_id, repo_id, subject_id, episode_id, scope, type, content, related_files, tags, sensitivity, portability, confidence, source_ids, content_hash, supersedes, created_at, updated_at, last_used_at, archived, trust_state, trust_score, quarantine_reason, quarantined_at, promoted_at, valid_from, valid_until, observed_at, invalidated_at, superseded_by, historical_reason, temporal_state, metadata";
const SUBJECT_COLS: &str =
    "id, profile_id, workspace_id, subject_key, kind, display_name, created_at, updated_at, metadata";
const SUBJECT_COLS_S: &str =
    "s.id, s.profile_id, s.workspace_id, s.subject_key, s.kind, s.display_name, s.created_at, s.updated_at, s.metadata";
const EPISODE_COLS: &str =
    "id, profile_id, workspace_id, subject_id, source_kind, source_ref, started_at, ended_at, status, summary, trust_level, source_metadata, created_at, updated_at, metadata";
const SUBJECT_ALIAS_COLS: &str =
    "id, profile_id, workspace_id, subject_id, alias_key, source_evidence, created_at, metadata";
const RELATION_COLS: &str = "id, profile_id, workspace_id, from_subject_id, relation_type, to_subject_id, confidence, state, source_episode_ids, source_evidence, created_at, retired_at, metadata";
const RELATION_COLS_R: &str = "r.id, r.profile_id, r.workspace_id, r.from_subject_id, r.relation_type, r.to_subject_id, r.confidence, r.state, r.source_episode_ids, r.source_evidence, r.created_at, r.retired_at, r.metadata";
const PROCEDURE_COLS: &str = "id, profile_id, workspace_id, subject_id, repo_id, name, activation_query, steps, guardrails, termination_condition, source_episode_ids, confidence, state, created_at, retired_at, version, first_seen, last_validated, superseded_by, counter_evidence_count, negative_examples, metadata";

fn record_cols_prefixed(prefix: &str) -> String {
    RECORD_COLS
        .split(", ")
        .map(|c| format!("{prefix}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn append_record_filters(
    sql: &mut String,
    args: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    filters: &RecordQuery,
    prefix: &str,
) {
    let col = |name: &str| {
        if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}.{name}")
        }
    };
    if let Some(p) = &filters.profile_id {
        sql.push_str(&format!(" AND {} = ?", col("profile_id")));
        args.push(Box::new(p.clone()));
    }
    if let Some(w) = &filters.workspace_id {
        sql.push_str(&format!(" AND {} = ?", col("workspace_id")));
        args.push(Box::new(w.clone()));
    }
    if let Some(r) = &filters.repo_id {
        sql.push_str(&format!(" AND {} = ?", col("repo_id")));
        args.push(Box::new(r.clone()));
    }
    if let Some(t) = &filters.record_type {
        sql.push_str(&format!(" AND {} = ?", col("type")));
        args.push(Box::new(t.as_str().to_string()));
    }
    if let Some(s) = &filters.scope {
        sql.push_str(&format!(" AND {} = ?", col("scope")));
        args.push(Box::new(s.as_str().to_string()));
    }
    if !filters.include_archived {
        sql.push_str(&format!(" AND {} = 0", col("archived")));
    }
    sql.push_str(&format!(" AND {} != 'secret_blocked'", col("sensitivity")));
    sql.push_str(&format!(" AND {} != 'quarantined'", col("trust_state")));
    if let Some(cutoff) = &filters.recency_cutoff {
        sql.push_str(&format!(" AND {} >= ?", col("updated_at")));
        args.push(Box::new(cutoff.clone()));
    }
}

fn count_recall_omission(
    conn: &rusqlite::Connection,
    filters: &RecordQuery,
    query_text: &str,
    reason: &str,
) -> Result<usize> {
    let mut sql = "SELECT COUNT(*) FROM memory_records WHERE 1=1".to_string();
    let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(p) = &filters.profile_id {
        sql.push_str(" AND profile_id = ?");
        args.push(Box::new(p.clone()));
    }
    if let Some(w) = &filters.workspace_id {
        sql.push_str(" AND workspace_id = ?");
        args.push(Box::new(w.clone()));
    }
    if let Some(r) = &filters.repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(Box::new(r.clone()));
    }
    if let Some(t) = &filters.record_type {
        sql.push_str(" AND type = ?");
        args.push(Box::new(t.as_str().to_string()));
    }
    if let Some(s) = &filters.scope {
        sql.push_str(" AND scope = ?");
        args.push(Box::new(s.as_str().to_string()));
    }
    if let Some(cutoff) = &filters.recency_cutoff {
        sql.push_str(" AND updated_at >= ?");
        args.push(Box::new(cutoff.clone()));
    }

    match reason {
        "archived" => sql.push_str(
            " AND archived = 1 AND sensitivity != 'secret_blocked' AND trust_state != 'quarantined'",
        ),
        "secret_blocked" => sql.push_str(" AND sensitivity = 'secret_blocked'"),
        "quarantined" => {
            sql.push_str(" AND sensitivity != 'secret_blocked' AND trust_state = 'quarantined'")
        }
        _ => return Ok(0),
    }

    let trimmed = query_text.trim();
    if !trimmed.is_empty() {
        sql.push_str(" AND (content LIKE ? OR tags LIKE ? OR related_files LIKE ?)");
        let like = format!("%{}%", escape_like(trimmed));
        args.push(Box::new(like.clone()));
        args.push(Box::new(like.clone()));
        args.push(Box::new(like));
    }

    let params_ref: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|b| b.as_ref()).collect();
    let count: i64 = conn.query_row(&sql, params_ref.as_slice(), |row| row.get(0))?;
    Ok(count as usize)
}

fn append_export_scope_filters(
    sql: &mut String,
    args: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    query: &RecordQuery,
) {
    if let Some(p) = &query.profile_id {
        sql.push_str(" AND profile_id = ?");
        args.push(Box::new(p.clone()));
    }
    if let Some(w) = &query.workspace_id {
        sql.push_str(" AND workspace_id = ?");
        args.push(Box::new(w.clone()));
    }
    if let Some(r) = &query.repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(Box::new(r.clone()));
    }
    if !query.include_archived {
        sql.push_str(" AND archived = 0");
    }
}

/// Build a safe FTS5 MATCH query: split on whitespace, quote each token, OR them.
fn fts_match_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(format!("\"{cleaned}\""))
            }
        })
        .collect();
    if tokens.is_empty() {
        "\"\"".to_string()
    } else {
        tokens.join(" OR ")
    }
}

fn escape_like(raw: &str) -> String {
    raw.replace(['%', '_'], "")
}

fn json_str_list(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn json_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

fn ensure_instance_metadata(conn: &rusqlite::Connection) -> Result<()> {
    let exists: Option<String> = conn
        .query_row(
            "SELECT instance_id FROM instance_metadata WHERE singleton_key = 'default'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        conn.execute(
            "INSERT INTO instance_metadata(singleton_key, instance_id, created_at)
             VALUES ('default', ?1, ?2)",
            params![ids::new_id("cmi"), ids::now_rfc3339()],
        )?;
    }
    Ok(())
}

fn row_to_portable_origin(row: &Row) -> rusqlite::Result<PortableObjectOrigin> {
    Ok(PortableObjectOrigin {
        origin_instance_id: row.get(0)?,
        object_kind: row.get(1)?,
        origin_object_id: row.get(2)?,
        local_object_id: row.get(3)?,
        imported_object_digest: row.get(4)?,
        canonical: row.get::<_, i64>(5)? != 0,
        first_bundle_id: row.get(6)?,
        imported_at: row.get(7)?,
    })
}

fn dedupe_strings(values: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    out
}

fn validate_relation(relation: &Relation) -> Result<()> {
    if relation.from_subject_id.trim().is_empty() || relation.to_subject_id.trim().is_empty() {
        return Err(Error::invalid_request("relation endpoints are required"));
    }
    if relation.relation_type.trim().is_empty() {
        return Err(Error::invalid_request("relation_type is required"));
    }
    if !matches!(
        relation.relation_type.as_str(),
        "uses" | "owns" | "prefers" | "works_on" | "depends_on" | "supersedes" | "blocked_by"
    ) {
        return Err(Error::invalid_request(format!(
            "unknown relation_type '{}'",
            relation.relation_type
        )));
    }
    if !matches!(relation.state.as_str(), "candidate" | "active" | "retired") {
        return Err(Error::invalid_request(format!(
            "unknown relation state '{}'",
            relation.state
        )));
    }
    if relation.source_episode_ids.is_empty()
        || relation
            .source_episode_ids
            .iter()
            .all(|value| value.trim().is_empty())
        || relation
            .source_evidence
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(Error::invalid_request(
            "relation evidence is required via source_episode_ids and source_evidence",
        ));
    }
    Ok(())
}

pub(crate) fn row_to_record(row: &Row) -> rusqlite::Result<MemoryRecord> {
    Ok(MemoryRecord {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        repo_id: row.get(3)?,
        subject_id: row.get(4)?,
        episode_id: row.get(5)?,
        scope: Scope::parse(&row.get::<_, String>(6)?).unwrap_or(Scope::Workspace),
        record_type: RecordType::parse(&row.get::<_, String>(7)?).unwrap_or(RecordType::Other),
        content: row.get(8)?,
        related_files: json_str_list(&row.get::<_, String>(9)?),
        tags: json_str_list(&row.get::<_, String>(10)?),
        sensitivity: Sensitivity::parse(&row.get::<_, String>(11)?)
            .unwrap_or(Sensitivity::Personal),
        portability: Portability::parse(&row.get::<_, String>(12)?)
            .unwrap_or(Portability::ProfileOnly),
        confidence: row.get(13)?,
        source_ids: json_str_list(&row.get::<_, String>(14)?),
        content_hash: row.get(15)?,
        supersedes: json_str_list(&row.get::<_, String>(16)?),
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        last_used_at: row.get(19)?,
        archived: row.get::<_, i64>(20)? != 0,
        trust_state: row.get(21)?,
        trust_score: row.get(22)?,
        quarantine_reason: row.get(23)?,
        quarantined_at: row.get(24)?,
        promoted_at: row.get(25)?,
        valid_from: row.get(26)?,
        valid_until: row.get(27)?,
        observed_at: row.get(28)?,
        invalidated_at: row.get(29)?,
        superseded_by: row.get(30)?,
        historical_reason: row.get(31)?,
        temporal_state: TemporalState::parse(&row.get::<_, String>(32)?)
            .unwrap_or(TemporalState::Current),
        metadata: json_value(&row.get::<_, String>(33)?),
    })
}

fn row_to_subject(row: &Row) -> rusqlite::Result<Subject> {
    Ok(Subject {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        subject_key: row.get(3)?,
        kind: SubjectKind::parse(&row.get::<_, String>(4)?).unwrap_or(SubjectKind::Other),
        display_name: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        metadata: json_value(&row.get::<_, String>(8)?),
    })
}

fn row_to_episode(row: &Row) -> rusqlite::Result<Episode> {
    Ok(Episode {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        subject_id: row.get(3)?,
        source_kind: row.get(4)?,
        source_ref: row.get(5)?,
        started_at: row.get(6)?,
        ended_at: row.get(7)?,
        status: row.get(8)?,
        summary: row.get(9)?,
        trust_level: row.get(10)?,
        source_metadata: json_value(&row.get::<_, String>(11)?),
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        metadata: json_value(&row.get::<_, String>(14)?),
    })
}

fn row_to_subject_alias(row: &Row) -> rusqlite::Result<SubjectAlias> {
    Ok(SubjectAlias {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        subject_id: row.get(3)?,
        alias_key: row.get(4)?,
        source_evidence: row.get(5)?,
        created_at: row.get(6)?,
        metadata: json_value(&row.get::<_, String>(7)?),
    })
}

fn row_to_relation(row: &Row) -> rusqlite::Result<Relation> {
    Ok(Relation {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        from_subject_id: row.get(3)?,
        relation_type: row.get(4)?,
        to_subject_id: row.get(5)?,
        confidence: row.get(6)?,
        state: row.get(7)?,
        source_episode_ids: json_str_list(&row.get::<_, String>(8)?),
        source_evidence: row.get(9)?,
        created_at: row.get(10)?,
        retired_at: row.get(11)?,
        metadata: json_value(&row.get::<_, String>(12)?),
    })
}

fn row_to_procedure(row: &Row) -> rusqlite::Result<Procedure> {
    Ok(Procedure {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        subject_id: row.get(3)?,
        repo_id: row.get(4)?,
        name: row.get(5)?,
        activation_query: row.get(6)?,
        steps: row.get(7)?,
        guardrails: row.get(8)?,
        termination_condition: row.get(9)?,
        source_episode_ids: json_str_list(&row.get::<_, String>(10)?),
        confidence: row.get(11)?,
        state: row.get(12)?,
        created_at: row.get(13)?,
        retired_at: row.get(14)?,
        version: row.get(15)?,
        first_seen: row.get(16)?,
        last_validated: row.get(17)?,
        superseded_by: row.get(18)?,
        counter_evidence_count: row.get(19)?,
        negative_examples: json_str_list(&row.get::<_, String>(20)?),
        metadata: json_value(&row.get::<_, String>(21)?),
    })
}

fn row_to_source(row: &Row) -> rusqlite::Result<MemorySource> {
    Ok(MemorySource {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        kind: row.get(3)?,
        source_path: row.get(4)?,
        source_hash: row.get(5)?,
        created_at: row.get(6)?,
        ingested_at: row.get(7)?,
        metadata: json_value(&row.get::<_, String>(8)?),
    })
}

fn row_to_dream_summary(row: &Row) -> rusqlite::Result<DreamRunSummary> {
    Ok(DreamRunSummary {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        repo_id: row.get(3)?,
        mode: row.get(4)?,
        status: row.get(5)?,
        started_at: row.get(6)?,
        completed_at: row.get(7)?,
        source_window_start: row.get(8)?,
        source_window_end: row.get(9)?,
        created_count: row.get(10)?,
        archived_count: row.get(11)?,
        rejected_count: row.get(12)?,
        error_summary: row.get(13)?,
    })
}

fn row_to_conclusion(row: &Row) -> rusqlite::Result<Conclusion> {
    Ok(Conclusion {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        workspace_id: row.get(2)?,
        repo_id: row.get(3)?,
        target: row.get(4)?,
        content: row.get(5)?,
        source_id: row.get(6)?,
        created_at: row.get(7)?,
        metadata: json_value(&row.get::<_, String>(8)?),
    })
}

fn row_to_checkpoint(row: &Row) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint {
        id: row.get(0)?,
        session_id: row.get(1)?,
        profile_id: row.get(2)?,
        workspace_id: row.get(3)?,
        repo_id: row.get(4)?,
        summary: row.get(5)?,
        changed_files: json_str_list(&row.get::<_, String>(6)?),
        decisions: json_str_list(&row.get::<_, String>(7)?),
        blockers: json_str_list(&row.get::<_, String>(8)?),
        next_steps: json_str_list(&row.get::<_, String>(9)?),
        tests_run: json_str_list(&row.get::<_, String>(10)?),
        tests_not_run: json_str_list(&row.get::<_, String>(11)?),
        branch: row.get(12)?,
        commit: row.get(13)?,
        created_at: row.get(14)?,
    })
}

fn row_to_visible_turn(row: &Row) -> rusqlite::Result<VisibleTurn> {
    Ok(VisibleTurn {
        id: row.get(0)?,
        session_id: row.get(1)?,
        actor: row.get(2)?,
        content: row.get(3)?,
        created_at: row.get(4)?,
        metadata: json_value(&row.get::<_, String>(5)?),
    })
}

/// Map a "not found" sqlite outcome to our NotFound error code.
pub fn not_found(what: &str) -> Error {
    Error::new(ErrorCode::NotFound, format!("{what} not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids;

    fn mem_store() -> Store {
        Store::open(":memory:").expect("open in-memory store")
    }

    #[test]
    fn scheduler_rowid_migration_blocks_writes_until_cursor_highwater_is_seeded() {
        let temp = tempfile::TempDir::new().expect("temporary directory");
        let db_path = temp.path().join("scheduler-rowid-atomic.db");
        let store = Store::open(&db_path).expect("initial store");
        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO dream_runs(
                        run_id, profile_id, workspace_id, mode, kind, status,
                        started_at, watermark_after
                    ) VALUES ('synthetic-cursor', 'personal', 'workspace', 'preview', 'scheduled',
                              'ok', '2030-01-01T00:00:00Z',
                              'dream-cursor-v1:{\"upper_rowids\":{\"visible_turns\":500}}')",
                    [],
                )?;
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
                     DELETE FROM schema_meta
                     WHERE key = 'scheduler_source_rowids_migrated';",
                )?;
                Ok(())
            })
            .expect("prepare a synthetic pre-migration database");
        drop(store);

        let mut migration_conn = rusqlite::Connection::open(&db_path).expect("migration db");
        let concurrent_writer = rusqlite::Connection::open(&db_path).expect("writer db");
        concurrent_writer
            .execute_batch("PRAGMA busy_timeout = 0;")
            .expect("make the competing write fail immediately");
        let mut concurrent_insert = None;

        migrate_scheduler_source_rowids_with_hook(&mut migration_conn, || {
            concurrent_insert = Some(concurrent_writer.execute(
                "INSERT INTO visible_turns(id, session_id, actor, content, created_at)
                 VALUES ('concurrent-synthetic', 'synthetic-session', 'user', 'synthetic',
                         '2029-12-31T23:59:30Z')",
                [],
            ));
        })
        .expect("atomically migrate scheduler row IDs");

        let blocked = concurrent_insert
            .expect("migration hook attempted the concurrent insert")
            .expect_err("the migration's immediate transaction must hold the write lock");
        assert!(
            matches!(
                blocked,
                rusqlite::Error::SqliteFailure(ref error, _)
                    if matches!(
                        error.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    )
            ),
            "expected a SQLite busy/locked error, got {blocked}"
        );

        concurrent_writer
            .execute(
                "INSERT INTO visible_turns(id, session_id, actor, content, created_at)
                 VALUES ('concurrent-synthetic', 'synthetic-session', 'user', 'synthetic',
                         '2029-12-31T23:59:30Z')",
                [],
            )
            .expect("write succeeds after migration commits");
        let scheduler_rowid = concurrent_writer
            .query_row(
                "SELECT scheduler_rowid FROM scheduler_source_rowids
                 WHERE stream = 'visible_turns' AND source_key = 'concurrent-synthetic'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("read concurrent row's stable scheduler ID");
        assert!(
            scheduler_rowid > 500,
            "post-migration writes must sort after the saved cursor high-water"
        );
    }

    #[test]
    fn backend_info_describes_current_sqlite_rusqlite_backend() {
        let store = mem_store();
        let info = store.backend_info();

        assert_eq!(info.kind, StorageBackendKind::Sqlite);
        assert_eq!(info.driver, "rusqlite");
        assert!(info.local);
        assert!(!info.remote);
        assert!(info.writable);
        assert!(matches!(
            info.search_mode,
            StorageSearchMode::Fts5 | StorageSearchMode::LikeFallback
        ));
        assert_eq!(
            info.search_mode == StorageSearchMode::Fts5,
            store.fts_enabled()
        );
        assert!(info.backup_supported);
        assert!(!info.sync_supported);
        assert_eq!(info.degraded_reasons.as_slice(), store.degraded_reasons());
    }

    #[test]
    fn ensure_repo_preserves_metadata_and_refreshes_git_status() {
        let store = mem_store();
        store
            .ensure_repo(
                "repo-1",
                Some("/workspace/repo"),
                Some("https://example.test/repo.git"),
                Some("main"),
                Some("abc123"),
                true,
            )
            .expect("insert repository");
        store
            .ensure_repo("repo-1", None, None, None, None, false)
            .expect("merge partial repository");
        let conn = store.conn().expect("connection");
        let metadata: (String, String, String, String, i64) = conn
            .query_row(
                "SELECT root, remote, branch, commit_sha, is_git FROM repos WHERE repo_id = 'repo-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("repository metadata");
        assert_eq!(
            metadata,
            (
                "/workspace/repo".to_string(),
                "https://example.test/repo.git".to_string(),
                "main".to_string(),
                "abc123".to_string(),
                0,
            )
        );
    }

    fn sample_record(content: &str) -> NewRecord {
        NewRecord {
            profile_id: "personal".to_string(),
            workspace_id: "ws".to_string(),
            repo_id: None,
            subject_id: None,
            episode_id: None,
            scope: Scope::Workspace,
            record_type: RecordType::Decision,
            content: content.to_string(),
            related_files: vec![],
            tags: vec!["decision".to_string()],
            sensitivity: Sensitivity::Personal,
            portability: Portability::ProfileOnly,
            confidence: 0.9,
            source_ids: vec![],
            content_hash: ids::content_hash(
                "personal",
                "ws",
                None,
                "decision",
                "workspace",
                content,
            ),
            supersedes: vec![],
            metadata: Value::Null,
        }
    }

    #[test]
    fn migrations_run_and_schema_version_set() {
        let store = mem_store();
        assert!(store.writable());
        assert_eq!(store.count_records().unwrap(), 0);
    }

    #[test]
    fn upsert_is_idempotent_on_content_hash() {
        let store = mem_store();
        store.ensure_workspace("personal", "ws").unwrap();
        let rec = sample_record("Use axum for HTTP");
        let first = store.upsert_record(&rec).unwrap();
        assert!(first.created());
        let second = store.upsert_record(&rec).unwrap();
        assert!(!second.created());
        assert_eq!(store.count_records().unwrap(), 1);
    }

    #[test]
    fn search_finds_by_content() {
        let store = mem_store();
        store.ensure_workspace("personal", "ws").unwrap();
        store
            .upsert_record(&sample_record("Use axum for the HTTP server"))
            .unwrap();
        store
            .upsert_record(&sample_record("Prefer rusqlite for storage"))
            .unwrap();
        let filters = RecordQuery {
            profile_id: Some("personal".to_string()),
            workspace_id: Some("ws".to_string()),
            limit: 10,
            ..Default::default()
        };
        let hits = store.search_records("axum", &filters).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].content.contains("axum"));
    }

    #[test]
    fn archive_hides_from_default_query() {
        let store = mem_store();
        store.ensure_workspace("personal", "ws").unwrap();
        let outcome = store
            .upsert_record(&sample_record("ephemeral note"))
            .unwrap();
        let id = outcome.id().to_string();
        let (archived, not_found) = store
            .archive_records("personal", Some("ws"), std::slice::from_ref(&id))
            .unwrap();
        assert_eq!(archived, vec![id]);
        assert!(not_found.is_empty());
        let filters = RecordQuery {
            profile_id: Some("personal".to_string()),
            workspace_id: Some("ws".to_string()),
            limit: 10,
            ..Default::default()
        };
        let visible = store.query_records(&filters).unwrap();
        assert!(
            visible.is_empty(),
            "archived record must not appear by default"
        );
    }

    #[test]
    fn source_dedupe_returns_existing() {
        let store = mem_store();
        store.ensure_workspace("personal", "ws").unwrap();
        let hash = ids::source_hash("personal", "ws", "a.md", "content");
        let (s1, created1) = store
            .upsert_source(
                "personal",
                "ws",
                "ad_hoc_note",
                Some("a.md"),
                &hash,
                &Value::Null,
            )
            .unwrap();
        assert!(created1);
        let (s2, created2) = store
            .upsert_source(
                "personal",
                "ws",
                "ad_hoc_note",
                Some("a.md"),
                &hash,
                &Value::Null,
            )
            .unwrap();
        assert!(!created2);
        assert_eq!(s1.id, s2.id);
    }

    #[test]
    fn transaction_rolls_back_all_writes_when_the_import_fails() {
        let store = mem_store();
        let result: Result<()> = store.transaction(|tx| {
            tx.execute("INSERT INTO profiles(id, display_name, created_at, updated_at, default_portability_policy) VALUES ('p', 'p', 'now', 'now', 'profile_only')", [])?;
            Err(Error::storage("injected import failure"))
        });

        assert!(result.is_err());
        assert!(store.active_profiles().unwrap().is_empty());
    }
}
