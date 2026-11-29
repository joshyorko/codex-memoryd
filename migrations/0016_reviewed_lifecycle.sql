CREATE TABLE IF NOT EXISTS native_write_receipts (
    principal TEXT NOT NULL,
    operation TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    repo_key TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (principal, operation, profile_id, workspace_id, repo_key, operation_id)
);

CREATE TABLE IF NOT EXISTS consolidation_review_snapshots (
    batch_id TEXT PRIMARY KEY REFERENCES consolidation_proposals(batch_id) ON DELETE CASCADE,
    snapshot_json TEXT NOT NULL
);

-- Detect concurrent evidence changes while a preview reads across pooled
-- connections. Apply validates only the frozen proposal's own dependencies.
CREATE TABLE IF NOT EXISTS consolidation_review_generation (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    generation INTEGER NOT NULL
);
INSERT OR IGNORE INTO consolidation_review_generation VALUES (1, 0);

CREATE TRIGGER IF NOT EXISTS review_memory_records_insert AFTER INSERT ON memory_records
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_memory_records_update AFTER UPDATE OF
    id, profile_id, workspace_id, repo_id, subject_id, episode_id, scope, type,
    content, related_files, tags, sensitivity, portability, confidence, source_ids,
    content_hash, supersedes, created_at, updated_at, archived, trust_state,
    trust_score, quarantine_reason, quarantined_at, promoted_at, valid_from,
    valid_until, observed_at, invalidated_at, superseded_by, historical_reason,
    temporal_state, metadata ON memory_records
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_memory_records_delete AFTER DELETE ON memory_records
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_memory_sources_insert AFTER INSERT ON memory_sources
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_memory_sources_update AFTER UPDATE ON memory_sources
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_memory_sources_delete AFTER DELETE ON memory_sources
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_visible_turns_insert AFTER INSERT ON visible_turns
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_visible_turns_update AFTER UPDATE ON visible_turns
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_visible_turns_delete AFTER DELETE ON visible_turns
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_sessions_insert AFTER INSERT ON sessions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_sessions_update AFTER UPDATE ON sessions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_sessions_delete AFTER DELETE ON sessions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_conclusions_insert AFTER INSERT ON conclusions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_conclusions_update AFTER UPDATE ON conclusions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_conclusions_delete AFTER DELETE ON conclusions
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_checkpoints_insert AFTER INSERT ON checkpoints
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_checkpoints_update AFTER UPDATE ON checkpoints
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_checkpoints_delete AFTER DELETE ON checkpoints
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_evidence_ledger_insert AFTER INSERT ON evidence_ledger
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_evidence_ledger_update AFTER UPDATE ON evidence_ledger
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
CREATE TRIGGER IF NOT EXISTS review_evidence_ledger_delete AFTER DELETE ON evidence_ledger
BEGIN UPDATE consolidation_review_generation SET generation = generation + 1; END;
