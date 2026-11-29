//! Deterministic Dreamer heuristics for staleness, state transitions, and
//! supersession. This module is intentionally policy/store-backed and does not
//! call an LLM.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Instant;

use once_cell::sync::Lazy;
use regex::Regex;
use rusqlite::types::ToSql;
use rusqlite::Row;
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::Duration;
use time::OffsetDateTime;

use crate::domain::Checkpoint;
use crate::domain::Conclusion;
use crate::domain::MemoryRecord;
use crate::domain::MemorySource;
use crate::domain::Profile;
use crate::domain::TemporalState;
use crate::domain::VisibleTurn;
use crate::error::Result;
use crate::ids;
use crate::policy;
use crate::policy::PolicyDecision;
use crate::protocol::DreamCandidate;
use crate::protocol::DreamEvidenceSource;
use crate::protocol::DreamEvidenceStream;
use crate::protocol::DreamEvidenceWindow;
use crate::protocol::DreamObservation;
use crate::protocol::DreamRejection;
use crate::protocol::DreamResponse;
use crate::protocol::DreamStaleRecord;
use crate::store::ledger_safe_summary;
use crate::store::row_to_record;
use crate::store::EvidenceLedgerEntry;
use crate::store::NewRecord;
use crate::store::RecordQuery;
use crate::store::Store;
use crate::store::UpsertOutcome;
use crate::store::RECORD_COLS;

pub const DREAM_IMPLEMENTATION_VERSION: &str = "heuristic-v1";
pub const DREAM_RULESET_VERSION: &str = "dreamer-heuristics-v1";
pub const DREAM_FIXTURE_SCHEMA_VERSION: Option<&str> = None;

const SCHEDULER_CURSOR_PREFIX: &str = "dream-cursor-v1:";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DreamSourceCursor {
    timestamp: String,
    id: String,
    #[serde(default)]
    rowid: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DreamRowidFrontier {
    visible_turns: i64,
    conclusions: i64,
    checkpoints: i64,
    imported_memories: i64,
    active_memory_records: i64,
    #[serde(default)]
    active_memory_mutation_sequence: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DreamSchedulerCursor {
    #[serde(default)]
    lower_bound: Option<String>,
    #[serde(default)]
    lower_bound_exclusive: bool,
    #[serde(default)]
    lower_rowid_strict: bool,
    #[serde(default)]
    include_post_frontier_rowids: bool,
    #[serde(default)]
    upper_bound: Option<String>,
    #[serde(default)]
    upper_unbounded: bool,
    #[serde(default)]
    lower_rowids: Option<DreamRowidFrontier>,
    #[serde(default)]
    upper_rowids: Option<DreamRowidFrontier>,
    #[serde(default)]
    active_memory_mutation_lower: Option<i64>,
    #[serde(default)]
    active_memory_mutation_upper: Option<i64>,
    #[serde(default)]
    visible_turns: Option<DreamSourceCursor>,
    #[serde(default)]
    conclusions: Option<DreamSourceCursor>,
    #[serde(default)]
    checkpoints: Option<DreamSourceCursor>,
    #[serde(default)]
    imported_memories: Option<DreamSourceCursor>,
    #[serde(default)]
    active_memory_records: Option<DreamSourceCursor>,
}

impl DreamSchedulerCursor {
    fn has_source_position(&self) -> bool {
        self.visible_turns.is_some()
            || self.conclusions.is_some()
            || self.checkpoints.is_some()
            || self.imported_memories.is_some()
            || self.active_memory_records.is_some()
    }

    fn clear_source_positions(&mut self) {
        self.visible_turns = None;
        self.conclusions = None;
        self.checkpoints = None;
        self.imported_memories = None;
        self.active_memory_records = None;
    }

    fn has_legacy_position(&self) -> bool {
        [
            self.visible_turns.as_ref(),
            self.conclusions.as_ref(),
            self.checkpoints.as_ref(),
            self.imported_memories.as_ref(),
            self.active_memory_records.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|position| position.rowid.is_none())
    }
}

static RELATIVE_TIME: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(today|tomorrow|tonight|this week|next week|this weekend|currently|right now|soon|as of now|going to|planning to|will\s+(add|build|complete|deploy|fix|implement|merge|migrate|patch|release|remove|replace|resolve|run|ship|switch|test|update|write))\b",
    )
    .expect("relative-time regex")
});

const SUBJECT_NOISE_WORDS: &[&str] = &[
    "about",
    "after",
    "again",
    "and",
    "being",
    "blocked",
    "completed",
    "currently",
    "decision",
    "deploy",
    "deployed",
    "earlier",
    "done",
    "evaluating",
    "fix",
    "fixed",
    "going",
    "implement",
    "implemented",
    "into",
    "is",
    "later",
    "longer",
    "merge",
    "merged",
    "new",
    "no",
    "not",
    "now",
    "old",
    "options",
    "planned",
    "planning",
    "please",
    "proposal",
    "resolved",
    "resolve",
    "right",
    "run",
    "soon",
    "still",
    "state",
    "summary",
    "superseding",
    "that",
    "this",
    "the",
    "then",
    "there",
    "these",
    "those",
    "though",
    "tbd",
    "today",
    "tomorrow",
    "tonight",
    "week",
    "use",
    "uses",
    "using",
    "will",
    "with",
    "yes",
    "next",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceClass {
    UserVisibleTurn,
    AdoptedAssistantProposal,
    AssistantVisibleTurn,
    AssistantMemory,
    UnknownConclusion,
    MemorydDerived,
    Checkpoint,
    ImportedMemory,
    ActiveMemory,
}

impl EvidenceClass {
    fn is_primary(self) -> bool {
        matches!(
            self,
            Self::UserVisibleTurn | Self::AdoptedAssistantProposal | Self::Checkpoint
        )
    }

    fn as_str(self) -> &'static str {
        match self {
            EvidenceClass::UserVisibleTurn => "user_visible_turn",
            EvidenceClass::AdoptedAssistantProposal => "adopted_assistant_proposal",
            EvidenceClass::AssistantVisibleTurn => "assistant_visible_turn",
            EvidenceClass::AssistantMemory => "assistant_memory",
            EvidenceClass::UnknownConclusion => "unknown_conclusion",
            EvidenceClass::MemorydDerived => "memoryd_derived",
            EvidenceClass::Checkpoint => "checkpoint",
            EvidenceClass::ImportedMemory => "imported_memory",
            EvidenceClass::ActiveMemory => "active_memory",
        }
    }

    fn weight(self) -> f64 {
        match self {
            EvidenceClass::UserVisibleTurn => 1.0,
            EvidenceClass::AdoptedAssistantProposal => 1.25,
            EvidenceClass::AssistantVisibleTurn => 0.25,
            EvidenceClass::AssistantMemory => 0.25,
            EvidenceClass::UnknownConclusion | EvidenceClass::MemorydDerived => 0.0,
            EvidenceClass::Checkpoint => 1.5,
            EvidenceClass::ImportedMemory => 0.5,
            EvidenceClass::ActiveMemory => 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    BattleScar,
    ComfortPath,
    Surprise,
    RecoveryPattern,
    ConfidenceDelta,
}

impl MarkerKind {
    fn as_str(self) -> &'static str {
        match self {
            MarkerKind::BattleScar => "battle_scar",
            MarkerKind::ComfortPath => "comfort_path",
            MarkerKind::Surprise => "surprise",
            MarkerKind::RecoveryPattern => "recovery_pattern",
            MarkerKind::ConfidenceDelta => "confidence_delta",
        }
    }
}

#[derive(Debug, Clone)]
struct EvidenceScore {
    classes: Vec<EvidenceClass>,
    weight: f64,
    reason: String,
    candidate_state: String,
    apply_eligible: bool,
}

#[derive(Debug, Clone)]
struct MarkerValence {
    marker_type: &'static str,
    operational_valence: &'static str,
    intensity: f64,
    confidence_delta: f64,
    decay_half_life_days: f64,
}

impl MarkerValence {
    fn for_kind(kind: MarkerKind) -> Self {
        match kind {
            MarkerKind::BattleScar => Self {
                marker_type: "operational_valence",
                operational_valence: "negative",
                intensity: 0.9,
                confidence_delta: -0.2,
                decay_half_life_days: 30.0,
            },
            MarkerKind::ComfortPath => Self {
                marker_type: "operational_valence",
                operational_valence: "positive",
                intensity: 0.7,
                confidence_delta: 0.15,
                decay_half_life_days: 45.0,
            },
            MarkerKind::Surprise => Self {
                marker_type: "operational_valence",
                operational_valence: "mixed",
                intensity: 0.5,
                confidence_delta: 0.0,
                decay_half_life_days: 30.0,
            },
            MarkerKind::RecoveryPattern => Self {
                marker_type: "operational_valence",
                operational_valence: "positive",
                intensity: 0.6,
                confidence_delta: 0.1,
                decay_half_life_days: 45.0,
            },
            MarkerKind::ConfidenceDelta => Self {
                marker_type: "operational_valence",
                operational_valence: "mixed",
                intensity: 0.4,
                confidence_delta: 0.05,
                decay_half_life_days: 30.0,
            },
        }
    }
}

pub struct DreamParams<'a> {
    pub profile: Profile,
    pub workspace: &'a str,
    pub repo_id: Option<&'a str>,
    pub mode: &'a str,
    pub now: &'a str,
    /// Inclusive source frontier, which may differ from the logical clock.
    pub source_window_end: Option<&'a str>,
    /// Inclusive RFC3339 cutoff or an internal scheduler keyset cursor.
    pub recency_cutoff: Option<&'a str>,
    pub include_archived_sources: bool,
    pub max_records: usize,
    pub max_candidates: Option<usize>,
    pub patch_run_id: Option<&'a str>,
    pub deadline: Option<Instant>,
}

pub fn run(store: &Store, params: &DreamParams) -> Result<(DreamResponse, bool)> {
    run_in_scope(store, params, false)
}

pub(crate) fn run_review_preview(
    store: &Store,
    params: &DreamParams,
) -> Result<(DreamResponse, bool)> {
    debug_assert_eq!(params.mode, "preview");
    run_in_scope(store, params, true)
}

fn run_in_scope(
    store: &Store,
    params: &DreamParams,
    exact_repo: bool,
) -> Result<(DreamResponse, bool)> {
    if params.mode == "apply" {
        store.require_unsigned_dream_allowed()?;
    }
    check_deadline(params)?;
    let mut scheduler_cursor = params.recency_cutoff.and_then(parse_scheduler_cursor);
    if let Some(cursor) = scheduler_cursor.as_mut() {
        // Cursors written before the fixed upper frontier was introduced can
        // only be resumed safely by rescanning their current bounded window.
        if cursor.has_source_position() && cursor.upper_bound.is_none() && !cursor.upper_unbounded {
            cursor.clear_source_positions();
        }
        // The old ID tie-break cannot be translated to SQLite insertion
        // order. Rewind legacy pages before switching the keyset to rowid.
        if cursor.has_legacy_position() {
            cursor.clear_source_positions();
            cursor.lower_bound_exclusive = false;
            cursor.lower_rowids = cursor
                .lower_bound
                .as_ref()
                .map(|_| DreamRowidFrontier::default());
        }
    }
    let source_window_end = scheduler_cursor
        .as_ref()
        .and_then(|cursor| cursor.upper_bound.as_deref())
        .or(params.source_window_end)
        .unwrap_or(params.now);
    let cursor_end = match scheduler_cursor.as_ref() {
        Some(cursor) if cursor.upper_unbounded => None,
        Some(_) => Some(source_window_end),
        None => params.source_window_end,
    };
    let source_window_start = match scheduler_cursor.as_ref() {
        Some(cursor) => cursor.lower_bound.as_deref(),
        None => params.recency_cutoff,
    };
    let query = RecordQuery {
        profile_id: Some(params.profile.as_str().to_string()),
        workspace_id: Some(params.workspace.to_string()),
        repo_id: params.repo_id.map(str::to_string),
        record_type: None,
        scope: None,
        include_archived: params.include_archived_sources,
        recency_cutoff: params.recency_cutoff.map(|s| s.to_string()),
        limit: params.max_records,
        offset: 0,
    };
    let active_memory_mutation_scan = scheduler_cursor.as_ref().and_then(|cursor| {
        let lower = cursor.active_memory_mutation_lower.unwrap_or(0);
        let upper = cursor.active_memory_mutation_upper?;
        Some(("active_memory_mutation_sequence", lower, upper))
    });
    let mut records = match scheduler_cursor.as_ref() {
        Some(cursor) => query_memory_records_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            source_window_start,
            cursor.lower_bound_exclusive,
            cursor.lower_rowid_strict,
            cursor.include_post_frontier_rowids,
            cursor_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.active_memory_records),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.active_memory_records),
            cursor.active_memory_records.as_ref(),
            params.max_records,
            params.include_archived_sources,
            active_memory_mutation_scan,
        )?,
        None => store.query_records_with_end(&query, params.source_window_end, exact_repo)?,
    };
    check_deadline(params)?;
    let imported_limit = params.max_records.saturating_sub(records.len());
    if imported_limit > 0 {
        records.extend(imported_chatgpt_candidate_records(
            store,
            params,
            imported_limit,
            source_window_start,
            cursor_end,
            scheduler_cursor.as_ref(),
            exact_repo,
        )?);
    }
    check_deadline(params)?;
    // Previously processed active records remain the comparison state for a
    // newly admitted record (for example, a correction must still supersede
    // the current fact). Keep them out of the provider evidence window, which
    // is limited to rows after the scheduler's captured source frontier.
    let mut candidate_records = if scheduler_cursor
        .as_ref()
        .is_some_and(|cursor| cursor.lower_rowid_strict)
    {
        let context_limit = params.max_records.saturating_sub(records.len());
        let mut current_records = if context_limit > 0 {
            query_memory_records_with_frontier(
                store,
                params.profile.as_str(),
                params.workspace,
                params.repo_id,
                None,
                false,
                false,
                false,
                cursor_end,
                None,
                scheduler_cursor.as_ref().and_then(|cursor| {
                    cursor
                        .upper_rowids
                        .as_ref()
                        .map(|rowids| rowids.active_memory_records)
                }),
                None,
                context_limit,
                params.include_archived_sources,
                None,
            )?
        } else {
            Vec::new()
        };
        for record in &records {
            if !current_records
                .iter()
                .any(|current| current.id == record.id)
            {
                current_records.push(record.clone());
            }
        }
        current_records
    } else {
        records.clone()
    };
    records.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    candidate_records.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let evidence_window = build_evidence_window(
        store,
        params,
        source_window_start,
        source_window_end,
        scheduler_cursor.as_ref(),
        &records,
        exact_repo,
    )?;
    let mut candidates = Vec::new();
    let mut stale = Vec::new();
    let mut rejected = Vec::new();
    let current_record_ids = records
        .iter()
        .map(|record| record.id.as_str())
        .collect::<BTreeSet<_>>();

    check_deadline(params)?;

    for record in &candidate_records {
        check_deadline(params)?;
        if !current_record_ids.contains(record.id.as_str()) {
            continue;
        }
        let state = state_for_record(record);
        let drift_prone = state != "historical" && is_drift_prone(&record.content);
        let valid_until = valid_until_for(record);
        let expired = valid_until
            .as_deref()
            .map(|until| is_after(params.now, until))
            .unwrap_or(false);
        if drift_prone {
            let historical_reason = expired.then(|| "expired relative-time content".to_string());
            stale.push(DreamStaleRecord {
                memory_id: record.id.clone(),
                drift_prone,
                state: state.clone(),
                expires_at: valid_until.clone(),
                valid_until: valid_until.clone(),
                suggested_action: if expired {
                    "rewrite_historical".to_string()
                } else {
                    "set_valid_until".to_string()
                },
                historical_reason: historical_reason.clone(),
            });
            if expired {
                let content = format!(
                    "As of {}, {}",
                    date_part(&record.created_at),
                    record.content
                );
                push_candidate(
                    &mut candidates,
                    &mut rejected,
                    record,
                    "rewrite_historical",
                    &content,
                    "historical",
                    false,
                    None,
                    historical_reason,
                    if exact_repo && is_synthetic_turn_record(record) {
                        vec![]
                    } else {
                        vec![record.id.clone()]
                    },
                );
            }
        }
    }

    check_deadline(params)?;

    for newer in &candidate_records {
        check_deadline(params)?;
        let newer_state = state_for_record(newer);
        let mut reviewed_targets = Vec::new();
        for older in &candidate_records {
            check_deadline(params)?;
            if newer.id == older.id
                || (exact_repo && is_synthetic_turn_record(older))
                || (!current_record_ids.contains(newer.id.as_str())
                    && !current_record_ids.contains(older.id.as_str()))
                || !same_boundary(newer, older)
                || newer.created_at <= older.created_at
            {
                continue;
            }
            if supersedes(newer, older, &newer_state) {
                if exact_repo {
                    reviewed_targets.push(older.id.clone());
                    continue;
                }
                let reason = format!(
                    "newer {} evidence supersedes older {} state",
                    newer_state,
                    state_for(&older.content)
                );
                push_candidate(
                    &mut candidates,
                    &mut rejected,
                    newer,
                    "supersede",
                    &newer.content,
                    &newer_state,
                    is_drift_prone(&newer.content),
                    valid_until_for(newer),
                    Some(reason),
                    vec![older.id.clone()],
                );
            }
        }
        if !reviewed_targets.is_empty() {
            reviewed_targets.sort();
            push_candidate(
                &mut candidates,
                &mut rejected,
                newer,
                "supersede",
                &newer.content,
                &newer_state,
                is_drift_prone(&newer.content),
                valid_until_for(newer),
                Some("newer settled evidence supersedes older records".to_string()),
                reviewed_targets,
            );
        }
    }

    let has_recency_lower_bound = scheduler_cursor
        .as_ref()
        .map(|cursor| cursor.lower_bound.is_some())
        .unwrap_or(params.recency_cutoff.is_some());
    if exact_repo || !has_recency_lower_bound || params.include_archived_sources {
        push_threshold_candidates(params, &candidate_records, &mut candidates, &mut rejected)?;
    }

    check_deadline(params)?;
    attach_counter_evidence_retires(params, &candidate_records, &mut candidates)?;
    dedupe_candidates(&mut candidates);
    let mut max_candidates_hit = false;
    if let Some(max) = params.max_candidates {
        max_candidates_hit =
            candidates.len() > max || rejected.len() > max.saturating_sub(candidates.len());
        candidates.truncate(max);
        rejected.truncate(max.saturating_sub(candidates.len()));
    }

    check_deadline(params)?;
    let run_id = stable_run_id(params, &evidence_window, &candidate_records);
    let mut archived = Vec::new();
    let mut created = Vec::new();
    if params.mode == "apply" {
        for candidate in &candidates {
            if !candidate.apply_eligible {
                continue;
            }
            let marker = marker_from_candidate(candidate, params.now);
            let content = match policy::screen_content(&candidate.content, policy::MAX_RECORD_CHARS)
            {
                PolicyDecision::Accept(clean) => clean,
                PolicyDecision::Reject { code, reason } => {
                    let source_hash = ids::sha256_hex(
                        format!(
                            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
                            params.profile.as_str(),
                            params.workspace,
                            candidate.subject_key,
                            code,
                            ids::sha256_hex(candidate.content.as_bytes())
                        )
                        .as_bytes(),
                    );
                    let _ = store.record_evidence_ledger(&EvidenceLedgerEntry {
                        profile_id: params.profile.as_str().to_string(),
                        workspace_id: params.workspace.to_string(),
                        repo_id: params.repo_id.map(|s| s.to_string()),
                        subject_key: Some(candidate.subject_key.clone()),
                        source_kind: "dream_apply".to_string(),
                        source_id: candidate.evidence_ids.first().cloned(),
                        source_path: Some(format!("dream:{}", candidate.subject_key)),
                        source_hash,
                        safe_summary: ledger_safe_summary(&format!(
                            "rejected dream candidate {} for {}: {}",
                            candidate.action, candidate.subject_key, reason
                        )),
                        policy_state: code.clone(),
                        metadata: json!({
                            "dream_run_id": run_id.clone(),
                            "patch_run_id": params.patch_run_id,
                            "action": candidate.action,
                            "subject_key": candidate.subject_key,
                            "reason": reason,
                        }),
                    });
                    let _ = store.record_policy_event(
                        Some(params.profile.as_str()),
                        Some(params.workspace),
                        "rejected_dream_candidate",
                        &code,
                        &reason,
                        "dream",
                    );
                    rejected.push(DreamRejection {
                        reason,
                        supersedes: candidate.supersedes.clone(),
                    });
                    continue;
                }
            };
            let record_type = crate::domain::RecordType::parse(&candidate.proposed_type)
                .unwrap_or_else(|| {
                    policy::classify(&content, params.profile, params.repo_id.is_some()).record_type
                });
            let class = policy::classify_as(
                &content,
                params.profile,
                params.repo_id.is_some(),
                record_type,
            );
            let content_hash = ids::content_hash(
                params.profile.as_str(),
                params.workspace,
                params.repo_id,
                record_type.as_str(),
                class.scope.as_str(),
                &content,
            );
            let observation = observation_from_candidate(candidate);
            let observation_id = observation.id.clone();
            let observation_refs = observation.evidence_refs.clone();
            let observation_metadata = observation_metadata_json(&observation, marker.as_ref());
            let safe_summary = ledger_safe_summary(&candidate.content);
            let source_id = candidate.evidence_ids.first().cloned();
            let mut metadata = json!({
                "origin": "dreamer",
                "dream_run_id": run_id.clone(),
                "run_id": run_id.clone(),
                "patch_run_id": params.patch_run_id,
                "policy_outcome": candidate.candidate_state,
                "subject_key": candidate.subject_key,
                "candidate_state": candidate.candidate_state,
                "threshold_reason": candidate.threshold_reason,
                "evidence_weight": candidate.evidence_weight,
                "evidence_classes": candidate.evidence_classes,
                "evidence_ids": candidate.evidence_ids,
                "evidence_refs": candidate.evidence_refs,
                "retires": candidate.retires,
                "evidence_count": candidate.evidence_count,
                "user_evidence_count": candidate.user_evidence_count,
                "assistant_evidence_count": candidate.assistant_evidence_count,
                "first_seen_at": candidate.first_seen_at,
                "last_seen_at": candidate.last_seen_at,
                "state": candidate.state,
                "drift_prone": candidate.drift_prone,
                "expires_at": candidate.expires_at,
                "valid_until": candidate.valid_until,
                "historical_reason": candidate.historical_reason,
                "supersedes": candidate.supersedes,
                "promotion_reason": candidate.promotion_reason,
                "evidence_window": {
                    "start": candidate.first_seen_at,
                    "end": candidate.last_seen_at,
                },
                "observation_id": observation_id,
                "observation_refs": observation_refs,
                "observation": observation_metadata,
            });
            if let Some(marker) = &marker {
                metadata["marker"] = json!(marker);
            }
            let outcome = store.upsert_record(&NewRecord {
                profile_id: params.profile.as_str().to_string(),
                workspace_id: params.workspace.to_string(),
                repo_id: params.repo_id.map(|s| s.to_string()),
                subject_id: None,
                episode_id: None,
                scope: class.scope,
                record_type,
                content,
                related_files: class.related_files,
                tags: class.tags,
                sensitivity: class.sensitivity,
                portability: class.portability,
                confidence: candidate.confidence,
                source_ids: candidate.evidence_ids.clone(),
                content_hash: content_hash.clone(),
                supersedes: candidate.supersedes.clone(),
                metadata,
            })?;
            store.record_evidence_ledger(&EvidenceLedgerEntry {
                profile_id: params.profile.as_str().to_string(),
                workspace_id: params.workspace.to_string(),
                repo_id: params.repo_id.map(|s| s.to_string()),
                subject_key: Some(candidate.subject_key.clone()),
                source_kind: "dream_apply".to_string(),
                source_id,
                source_path: Some(format!("dream:{}", candidate.subject_key)),
                source_hash: content_hash,
                safe_summary,
                policy_state: "accepted".to_string(),
                metadata: json!({
                    "dream_run_id": run_id.clone(),
                    "patch_run_id": params.patch_run_id,
                    "action": candidate.action,
                    "subject_key": candidate.subject_key,
                    "promotion_reason": candidate.promotion_reason,
                    "candidate_state": candidate.candidate_state,
                    "evidence_count": candidate.evidence_count,
                    "marker": marker,
                }),
            })?;
            if let UpsertOutcome::Created(id) = outcome {
                created.push(id);
            }
            if !candidate.supersedes.is_empty() {
                let reason = candidate
                    .historical_reason
                    .as_deref()
                    .unwrap_or("superseded by newer Dreamer evidence");
                let archive_state = if marker
                    .as_ref()
                    .is_some_and(|marker| !marker.counter_evidence_refs.is_empty())
                {
                    "counter_evidence"
                } else {
                    "superseded"
                };
                let (mut newly_archived, _) = store.archive_records_with_metadata_at(
                    params.profile.as_str(),
                    Some(params.workspace),
                    &candidate.supersedes,
                    archive_state,
                    reason,
                    params.patch_run_id,
                    params.now,
                )?;
                archived.append(&mut newly_archived);
            }
        }
        archived.sort();
        archived.dedup();
        created.sort();
        created.dedup();
    }
    let observations = observations_from_candidates(&candidates);
    let markers = markers_from_candidates(&candidates, params.now);

    Ok((
        DreamResponse {
            run_id,
            mode: params.mode.to_string(),
            profile: params.profile.as_str().to_string(),
            workspace: params.workspace.to_string(),
            repo_id: params.repo_id.map(|s| s.to_string()),
            now: params.now.to_string(),
            evidence_window,
            candidates,
            observations,
            markers,
            stale,
            rejected,
            archived,
            created,
            consolidation_batch_id: None,
            authority: "recall_not_authority".to_string(),
            provenance: None,
        },
        max_candidates_hit,
    ))
}

pub(crate) fn synthetic_turn_id(turn_id: &str) -> String {
    format!("dreamsrc_{}", ids::sha256_hex(turn_id.as_bytes()))
}

fn is_synthetic_turn_record(record: &MemoryRecord) -> bool {
    record.id.starts_with("dreamsrc_")
        && record
            .source_ids
            .iter()
            .any(|id| record.id == synthetic_turn_id(id))
}

fn imported_chatgpt_candidate_records(
    store: &Store,
    params: &DreamParams,
    limit: usize,
    source_window_start: Option<&str>,
    source_window_end: Option<&str>,
    scheduler_cursor: Option<&DreamSchedulerCursor>,
    exact_repo: bool,
) -> Result<Vec<MemoryRecord>> {
    let turns = match scheduler_cursor {
        Some(cursor) => query_visible_turns_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            source_window_start,
            cursor.lower_bound_exclusive,
            cursor.lower_rowid_strict,
            cursor.include_post_frontier_rowids,
            source_window_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.visible_turns),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.visible_turns),
            cursor.visible_turns.as_ref(),
            params.max_records,
        )?,
        None => store.dream_visible_turns(
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            source_window_start,
            params.source_window_end,
            params.max_records,
            exact_repo,
        )?,
    };
    let mut records = Vec::new();
    for turn in turns {
        if records.len() >= limit {
            break;
        }
        if turn.metadata.get("origin").and_then(|value| value.as_str()) != Some("chatgpt-export") {
            continue;
        }
        let mut class = policy::classify(&turn.content, params.profile, params.repo_id.is_some());
        let Some(record_type) = imported_chatgpt_record_type(&turn.content, class.record_type)
        else {
            continue;
        };
        class.record_type = record_type;
        let source_path = turn
            .metadata
            .get("message_id")
            .and_then(|value| value.as_str())
            .map(|message_id| {
                let conversation_id = turn
                    .metadata
                    .get("conversation_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown");
                format!("chatgpt:{conversation_id}:{message_id}")
            });
        let mut metadata = turn.metadata.clone();
        metadata["origin"] = json!("visible_turn");
        metadata["source"] = json!("chatgpt-export");
        metadata["source_id"] = json!(turn.id);
        metadata["source_path"] = json!(source_path);
        metadata["actor"] = json!(turn.actor);
        records.push(MemoryRecord {
            id: synthetic_turn_id(&turn.id),
            profile_id: params.profile.as_str().to_string(),
            workspace_id: params.workspace.to_string(),
            repo_id: params.repo_id.map(str::to_string),
            subject_id: None,
            episode_id: None,
            scope: class.scope,
            record_type: class.record_type,
            content: turn.content.clone(),
            related_files: class.related_files,
            tags: class.tags,
            sensitivity: class.sensitivity,
            portability: class.portability,
            confidence: class.confidence,
            source_ids: vec![turn.id.clone()],
            content_hash: ids::content_hash(
                params.profile.as_str(),
                params.workspace,
                params.repo_id,
                class.record_type.as_str(),
                class.scope.as_str(),
                &turn.content,
            ),
            supersedes: vec![],
            created_at: turn.created_at.clone(),
            updated_at: turn.created_at.clone(),
            last_used_at: None,
            archived: false,
            trust_state: "trusted".to_string(),
            trust_score: 1.0,
            quarantine_reason: None,
            quarantined_at: None,
            promoted_at: None,
            valid_from: None,
            valid_until: None,
            observed_at: Some(turn.created_at.clone()),
            invalidated_at: None,
            superseded_by: None,
            historical_reason: None,
            temporal_state: TemporalState::Current,
            metadata,
        });
    }
    Ok(records)
}

fn imported_chatgpt_record_type(
    content: &str,
    record_type: crate::domain::RecordType,
) -> Option<crate::domain::RecordType> {
    use crate::domain::RecordType;

    let lower = content.to_ascii_lowercase();
    let stale_task = contains_any(
        &lower,
        &[
            "yesterday",
            "last week",
            "tomorrow",
            "today",
            "next week",
            "currently",
            "will migrate",
            "completed:",
            "done:",
        ],
    );
    if stale_task {
        return None;
    }
    if lower.contains("workflow pattern:") || lower.starts_with("workflow:") {
        return Some(RecordType::WorkflowPattern);
    }
    if lower.starts_with("convention:") || lower.starts_with("repo convention:") {
        return Some(RecordType::RepoConvention);
    }
    match record_type {
        RecordType::Preference
        | RecordType::Decision
        | RecordType::Gotcha
        | RecordType::RepoConvention
        | RecordType::WorkflowPattern => Some(record_type),
        RecordType::Other => {
            if contains_any(&lower, &["update the ", "fix the ", "implement the "]) {
                return None;
            }
            let durable_fact = contains_any(
                &lower,
                &[
                    "durable fact:",
                    "fact:",
                    " is located at ",
                    " listens on port ",
                ],
            );
            durable_fact.then_some(record_type)
        }
        _ => None,
    }
}

fn parse_scheduler_cursor(value: &str) -> Option<DreamSchedulerCursor> {
    value
        .strip_prefix(SCHEDULER_CURSOR_PREFIX)
        .and_then(|payload| serde_json::from_str(payload).ok())
}

pub fn is_scheduler_cursor(value: &str) -> bool {
    parse_scheduler_cursor(value).is_some()
}

/// Return the public timestamp watermark when a completed scheduler cursor
/// retains a private rowid frontier. In-progress cursors stay opaque so
/// callers can continue a bounded scan.
pub fn scheduler_cursor_completed_watermark(value: &str) -> Option<String> {
    let cursor = parse_scheduler_cursor(value)?;
    if cursor.lower_rowid_strict
        && cursor.upper_bound.is_none()
        && !cursor.upper_unbounded
        && !cursor.has_source_position()
    {
        cursor.lower_bound
    } else {
        None
    }
}

fn scheduler_cursor_from_watermark(previous: Option<&str>) -> DreamSchedulerCursor {
    previous
        .and_then(parse_scheduler_cursor)
        .unwrap_or_else(|| DreamSchedulerCursor {
            lower_bound: previous.map(str::to_string),
            ..DreamSchedulerCursor::default()
        })
}

/// Pin a scheduled run's source bounds before selecting evidence. This keeps
/// the first page and every resumed page on the same rowid ordering/frontier.
pub fn scheduler_cursor_for_run(
    store: &Store,
    previous: Option<&str>,
    now: &str,
    upper_unbounded: bool,
) -> Result<String> {
    if let Some(previous) = previous.filter(|value| is_scheduler_cursor(value)) {
        let mut cursor = scheduler_cursor_from_watermark(Some(previous));
        if cursor.lower_rowid_strict
            && cursor.upper_bound.is_none()
            && cursor.lower_rowids.is_some()
            && !cursor.has_source_position()
        {
            // Start a new fixed band from the completed scan's timestamp and
            // rowid frontiers. Both are needed to exclude already-seen rows
            // without admitting newly inserted evidence below the watermark.
            let next_start = cursor
                .lower_bound
                .as_deref()
                .filter(|start| {
                    OffsetDateTime::parse(now, &Rfc3339)
                        .ok()
                        .zip(OffsetDateTime::parse(start, &Rfc3339).ok())
                        .is_some_and(|(now, start)| now <= start)
                })
                .unwrap_or(now);
            cursor.upper_unbounded = false;
            cursor.upper_bound = Some(next_start.to_string());
            cursor.include_post_frontier_rowids = true;
            let frontiers = scheduler_rowid_frontier(store)?;
            begin_active_memory_mutation_scan(
                &mut cursor,
                frontiers.active_memory_mutation_sequence,
            );
            cursor.upper_rowids = Some(frontiers);
            return encode_scheduler_cursor(&cursor);
        }
        if cursor.active_memory_mutation_upper.is_none() {
            // Rewind pre-sequence cursors to a single captured source snapshot.
            // Their historical rows have sequence zero; changes committed
            // after this baseline receive a greater sequence and stay eligible.
            let frontiers = scheduler_rowid_frontier(store)?;
            cursor.active_memory_mutation_lower = Some(
                cursor
                    .upper_rowids
                    .as_ref()
                    .map(|saved| saved.active_memory_mutation_sequence)
                    .unwrap_or(0),
            );
            cursor.active_memory_mutation_upper = Some(frontiers.active_memory_mutation_sequence);
            cursor.upper_rowids = Some(frontiers);
            return encode_scheduler_cursor(&cursor);
        }
        return Ok(previous.to_string());
    }
    let mut cursor = DreamSchedulerCursor {
        lower_bound: previous.map(str::to_string),
        upper_bound: (!upper_unbounded).then(|| now.to_string()),
        upper_unbounded,
        ..DreamSchedulerCursor::default()
    };
    let frontiers = scheduler_rowid_frontier(store)?;
    let mutation_baseline = if previous.is_some() {
        frontiers.active_memory_mutation_sequence
    } else {
        0
    };
    cursor.active_memory_mutation_lower = Some(mutation_baseline);
    cursor.active_memory_mutation_upper = Some(frontiers.active_memory_mutation_sequence);
    cursor.upper_rowids = Some(frontiers);
    encode_scheduler_cursor(&cursor)
}

fn begin_active_memory_mutation_scan(cursor: &mut DreamSchedulerCursor, upper: i64) {
    if cursor.active_memory_mutation_lower.is_none() {
        cursor.active_memory_mutation_lower =
            Some(cursor.active_memory_mutation_upper.unwrap_or(0));
    }
    cursor.active_memory_mutation_upper = Some(upper);
}

fn complete_active_memory_mutation_scan(cursor: &mut DreamSchedulerCursor) {
    if let Some(upper) = cursor.active_memory_mutation_upper.take() {
        cursor.active_memory_mutation_lower = Some(upper);
    }
}

fn next_active_memory_mutation_scan(
    cursor: &mut DreamSchedulerCursor,
    previous: &DreamSchedulerCursor,
    upper: i64,
) {
    cursor.active_memory_mutation_lower = Some(
        previous
            .active_memory_mutation_upper
            .or(previous.active_memory_mutation_lower)
            .unwrap_or(0),
    );
    cursor.active_memory_mutation_upper = Some(upper);
}

/// Return a bounded scheduler cursor for a window that did not cover the
/// entire input frontier. The cursor keeps one keyset position per source
/// stream because the streams are budgeted in order and can advance unevenly.
pub fn scheduler_watermark_after(
    store: &Store,
    previous: Option<&str>,
    window: &DreamEvidenceWindow,
    now: &str,
    window_full: bool,
) -> Result<Option<String>> {
    let mut cursor = scheduler_cursor_from_watermark(previous);
    if window_full {
        // Keep the original scan frontier stable while each source stream is
        // drained. Rows arriving after it are scanned in a new bounded band.
        if cursor.upper_unbounded {
            if cursor.upper_rowids.is_none() || cursor.has_legacy_position() {
                cursor.clear_source_positions();
                let frontiers = scheduler_rowid_frontier(store)?;
                begin_active_memory_mutation_scan(
                    &mut cursor,
                    frontiers.active_memory_mutation_sequence,
                );
                cursor.upper_rowids = Some(frontiers);
                if cursor.lower_bound.is_some() {
                    cursor.lower_bound_exclusive = false;
                    if !cursor.lower_rowid_strict {
                        cursor.lower_rowids = Some(DreamRowidFrontier::default());
                    }
                }
            } else {
                update_scheduler_cursor(store, &mut cursor, window)?;
            }
            return Ok(Some(encode_scheduler_cursor(&cursor)?));
        }
        if cursor.upper_bound.is_none() {
            cursor.clear_source_positions();
            cursor.upper_bound = Some(window.end.clone());
            let frontiers = scheduler_rowid_frontier(store)?;
            begin_active_memory_mutation_scan(
                &mut cursor,
                frontiers.active_memory_mutation_sequence,
            );
            cursor.upper_rowids = Some(frontiers);
            // The first bounded page used the ordinary ID ordering. Start the
            // persisted cursor at the beginning so the remaining pages use
            // the stable rowid ordering consistently.
            return Ok(Some(encode_scheduler_cursor(&cursor)?));
        }
        if cursor.upper_rowids.is_none() || cursor.has_legacy_position() {
            cursor.clear_source_positions();
            let frontiers = scheduler_rowid_frontier(store)?;
            begin_active_memory_mutation_scan(
                &mut cursor,
                frontiers.active_memory_mutation_sequence,
            );
            cursor.upper_rowids = Some(frontiers);
            if cursor.lower_bound.is_some() {
                cursor.lower_bound_exclusive = false;
                if !cursor.lower_rowid_strict {
                    cursor.lower_rowids = Some(DreamRowidFrontier::default());
                }
            }
            return Ok(Some(encode_scheduler_cursor(&cursor)?));
        }
        update_scheduler_cursor(store, &mut cursor, window)?;
        return Ok(Some(encode_scheduler_cursor(&cursor)?));
    }

    if let Some(mut previous_cursor) = previous.and_then(parse_scheduler_cursor) {
        if previous_cursor.upper_unbounded {
            if previous_cursor.upper_rowids.is_none() || previous_cursor.has_legacy_position() {
                previous_cursor.clear_source_positions();
                let frontiers = scheduler_rowid_frontier(store)?;
                begin_active_memory_mutation_scan(
                    &mut previous_cursor,
                    frontiers.active_memory_mutation_sequence,
                );
                previous_cursor.upper_rowids = Some(frontiers);
                if previous_cursor.lower_bound.is_some() {
                    previous_cursor.lower_bound_exclusive = false;
                    if !previous_cursor.lower_rowid_strict {
                        previous_cursor.lower_rowids = Some(DreamRowidFrontier::default());
                    }
                }
                return Ok(Some(encode_scheduler_cursor(&previous_cursor)?));
            }
            previous_cursor.lower_bound = Some(now.to_string());
            previous_cursor.lower_bound_exclusive = false;
            previous_cursor.lower_rowids = previous_cursor.upper_rowids.clone();
            previous_cursor.lower_rowid_strict = true;
            previous_cursor.upper_bound = None;
            previous_cursor.upper_unbounded = false;
            previous_cursor.upper_rowids = None;
            previous_cursor.clear_source_positions();
            complete_active_memory_mutation_scan(&mut previous_cursor);
            previous_cursor.include_post_frontier_rowids = false;
            return Ok(Some(encode_scheduler_cursor(&previous_cursor)?));
        }
        if previous_cursor.upper_bound.is_some()
            && (previous_cursor.upper_rowids.is_none() || previous_cursor.has_legacy_position())
        {
            previous_cursor.clear_source_positions();
            let frontiers = scheduler_rowid_frontier(store)?;
            begin_active_memory_mutation_scan(
                &mut previous_cursor,
                frontiers.active_memory_mutation_sequence,
            );
            previous_cursor.upper_rowids = Some(frontiers);
            if previous_cursor.lower_bound.is_some() {
                previous_cursor.lower_bound_exclusive = false;
                if !previous_cursor.lower_rowid_strict {
                    previous_cursor.lower_rowids = Some(DreamRowidFrontier::default());
                }
            }
            return Ok(Some(encode_scheduler_cursor(&previous_cursor)?));
        }
        if previous_cursor.lower_rowid_strict {
            if let Some(frontier) = previous_cursor.upper_bound.take() {
                let now_is_after_frontier = OffsetDateTime::parse(now, &Rfc3339)
                    .ok()
                    .zip(OffsetDateTime::parse(&frontier, &Rfc3339).ok())
                    .is_some_and(|(now, frontier)| now > frontier);
                if now_is_after_frontier {
                    let mut next = DreamSchedulerCursor {
                        lower_bound: Some(frontier),
                        lower_rowids: previous_cursor.upper_rowids.clone(),
                        lower_rowid_strict: true,
                        include_post_frontier_rowids: true,
                        upper_bound: Some(now.to_string()),
                        ..DreamSchedulerCursor::default()
                    };
                    let frontiers = scheduler_rowid_frontier(store)?;
                    next_active_memory_mutation_scan(
                        &mut next,
                        &previous_cursor,
                        frontiers.active_memory_mutation_sequence,
                    );
                    next.upper_rowids = Some(frontiers);
                    return Ok(Some(encode_scheduler_cursor(&next)?));
                }
                previous_cursor.lower_bound = Some(frontier);
                previous_cursor.lower_bound_exclusive = false;
                previous_cursor.lower_rowids = previous_cursor.upper_rowids.take();
                previous_cursor.upper_bound = None;
                previous_cursor.upper_unbounded = false;
                previous_cursor.clear_source_positions();
                complete_active_memory_mutation_scan(&mut previous_cursor);
                previous_cursor.include_post_frontier_rowids = true;
                return Ok(Some(encode_scheduler_cursor(&previous_cursor)?));
            }
        }
        if let Some(frontier) = previous_cursor.upper_bound.take() {
            let now_is_after_frontier = OffsetDateTime::parse(now, &Rfc3339)
                .ok()
                .zip(OffsetDateTime::parse(&frontier, &Rfc3339).ok())
                .is_some_and(|(now, frontier)| now > frontier);
            if now_is_after_frontier {
                let mut next = DreamSchedulerCursor {
                    lower_bound: Some(frontier),
                    lower_bound_exclusive: false,
                    lower_rowids: previous_cursor.upper_rowids.clone(),
                    lower_rowid_strict: true,
                    include_post_frontier_rowids: true,
                    upper_bound: Some(now.to_string()),
                    ..DreamSchedulerCursor::default()
                };
                let frontiers = scheduler_rowid_frontier(store)?;
                next_active_memory_mutation_scan(
                    &mut next,
                    &previous_cursor,
                    frontiers.active_memory_mutation_sequence,
                );
                next.upper_rowids = Some(frontiers);
                return Ok(Some(encode_scheduler_cursor(&next)?));
            }
            previous_cursor.lower_bound = Some(frontier);
            previous_cursor.lower_bound_exclusive = false;
            previous_cursor.lower_rowids = previous_cursor.upper_rowids.take();
            previous_cursor.lower_rowid_strict = true;
            previous_cursor.upper_bound = None;
            previous_cursor.upper_unbounded = false;
            previous_cursor.clear_source_positions();
            complete_active_memory_mutation_scan(&mut previous_cursor);
            previous_cursor.include_post_frontier_rowids = true;
            return Ok(Some(encode_scheduler_cursor(&previous_cursor)?));
        }
    }

    Ok(Some(now.to_string()))
}

fn encode_scheduler_cursor(cursor: &DreamSchedulerCursor) -> Result<String> {
    Ok(format!(
        "{SCHEDULER_CURSOR_PREFIX}{}",
        serde_json::to_string(cursor)?
    ))
}

fn scheduler_rowid_frontier(store: &Store) -> Result<DreamRowidFrontier> {
    store.transaction(|tx| {
        Ok(DreamRowidFrontier {
            visible_turns: tx.query_row(
                "SELECT COALESCE(MAX(scheduler_rowid), 0)
                 FROM scheduler_source_rowids WHERE stream = 'visible_turns'",
                [],
                |row| row.get(0),
            )?,
            conclusions: tx.query_row(
                "SELECT COALESCE(MAX(scheduler_rowid), 0)
                 FROM scheduler_source_rowids WHERE stream = 'conclusions'",
                [],
                |row| row.get(0),
            )?,
            checkpoints: tx.query_row(
                "SELECT COALESCE(MAX(scheduler_rowid), 0)
                 FROM scheduler_source_rowids WHERE stream = 'checkpoints'",
                [],
                |row| row.get(0),
            )?,
            imported_memories: tx.query_row(
                "SELECT COALESCE(MAX(scheduler_rowid), 0)
                 FROM scheduler_source_rowids WHERE stream = 'memory_sources'",
                [],
                |row| row.get(0),
            )?,
            active_memory_records: tx.query_row(
                "SELECT COALESCE(MAX(scheduler_rowid), 0)
                 FROM scheduler_source_rowids WHERE stream = 'memory_records'",
                [],
                |row| row.get(0),
            )?,
            active_memory_mutation_sequence: tx.query_row(
                "SELECT sequence FROM active_memory_mutation_counter WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?,
        })
    })
}

fn update_scheduler_cursor(
    store: &Store,
    cursor: &mut DreamSchedulerCursor,
    window: &DreamEvidenceWindow,
) -> Result<()> {
    let mut visible_turn_ids = window
        .visible_turns
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<BTreeSet<_>>();
    for source in &window.active_memory_records.sources {
        if source.kind == "imported_chat_turn" {
            visible_turn_ids.extend(source.root_ids.iter().cloned());
        }
    }
    let visible_rowids = rowids_for_ids(store, "visible_turns", &visible_turn_ids)?;
    let conclusion_rowids = rowids_for_ids(
        store,
        "conclusions",
        &window
            .conclusions
            .sources
            .iter()
            .map(|source| source.id.clone())
            .collect(),
    )?;
    let checkpoint_rowids = rowids_for_ids(
        store,
        "checkpoints",
        &window
            .checkpoints
            .sources
            .iter()
            .map(|source| source.id.clone())
            .collect(),
    )?;
    let source_rowids = rowids_for_ids(
        store,
        "memory_sources",
        &window
            .imported_memories
            .sources
            .iter()
            .map(|source| source.id.clone())
            .collect(),
    )?;
    let active_record_ids = window
        .active_memory_records
        .sources
        .iter()
        .filter(|source| source.kind != "imported_chat_turn")
        .map(|source| source.id.clone())
        .collect();
    let record_rowids = rowids_for_ids(store, "memory_records", &active_record_ids)?;

    update_stream_cursor(
        &mut cursor.visible_turns,
        &window.visible_turns,
        false,
        &visible_rowids,
    );
    update_stream_cursor(
        &mut cursor.conclusions,
        &window.conclusions,
        false,
        &conclusion_rowids,
    );
    update_stream_cursor(
        &mut cursor.checkpoints,
        &window.checkpoints,
        false,
        &checkpoint_rowids,
    );
    update_stream_cursor(
        &mut cursor.imported_memories,
        &window.imported_memories,
        true,
        &source_rowids,
    );
    for source in &window.active_memory_records.sources {
        if source.kind == "imported_chat_turn" && !source.root_ids.is_empty() {
            for root_id in &source.root_ids {
                update_cursor_position(
                    &mut cursor.visible_turns,
                    source.created_at.clone(),
                    root_id.clone(),
                    visible_rowids.get(root_id).copied(),
                );
            }
        } else {
            update_cursor_position(
                &mut cursor.active_memory_records,
                source
                    .updated_at
                    .clone()
                    .unwrap_or_else(|| source.created_at.clone()),
                source.id.clone(),
                record_rowids.get(&source.id).copied(),
            );
        }
    }
    Ok(())
}

fn update_stream_cursor(
    slot: &mut Option<DreamSourceCursor>,
    stream: &DreamEvidenceStream,
    use_updated_at: bool,
    rowids: &BTreeMap<String, i64>,
) {
    for source in &stream.sources {
        update_cursor_position(
            slot,
            if use_updated_at {
                source
                    .updated_at
                    .clone()
                    .unwrap_or_else(|| source.created_at.clone())
            } else {
                source.created_at.clone()
            },
            source.id.clone(),
            rowids.get(&source.id).copied(),
        );
    }
}

fn update_cursor_position(
    slot: &mut Option<DreamSourceCursor>,
    timestamp: String,
    id: String,
    rowid: Option<i64>,
) {
    let candidate = DreamSourceCursor {
        timestamp,
        id,
        rowid,
    };
    if slot.as_ref().is_none_or(|current| {
        candidate.timestamp < current.timestamp
            || (candidate.timestamp == current.timestamp
                && match (candidate.rowid, current.rowid) {
                    (Some(candidate), Some(current)) => candidate > current,
                    _ => candidate.id > current.id,
                })
    }) {
        *slot = Some(candidate);
    }
}

fn rowids_for_ids(
    store: &Store,
    table: &str,
    ids: &BTreeSet<String>,
) -> Result<BTreeMap<String, i64>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    store.transaction(|tx| {
        let mut rowids = BTreeMap::new();
        for chunk in ids.iter().collect::<Vec<_>>().chunks(900) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT source_key, scheduler_rowid
                 FROM scheduler_source_rowids
                 WHERE stream = ? AND source_key IN ({placeholders})"
            );
            let mut args = vec![Box::new(table.to_string()) as Box<dyn ToSql>];
            args.extend(
                chunk
                    .iter()
                    .map(|id| Box::new((*id).clone()) as Box<dyn ToSql>),
            );
            let args_ref = args.iter().map(|arg| arg.as_ref()).collect::<Vec<_>>();
            let mut statement = tx.prepare(&sql)?;
            let rows = statement.query_map(args_ref.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (id, rowid) = row?;
                rowids.insert(id, rowid);
            }
        }
        Ok(rowids)
    })
}

fn query_dream_rows<T, F>(
    store: &Store,
    mut sql: String,
    mut args: Vec<Box<dyn ToSql>>,
    timestamp_column: &str,
    id_column: &str,
    rowid_column: &str,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    lower_rowid: Option<i64>,
    end: Option<&str>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    mutation_scan: Option<(&str, i64, i64)>,
    limit: usize,
    mapper: F,
) -> Result<Vec<T>>
where
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut start_filter = String::new();
    let mut start_args: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(start) = start {
        if let Some(lower_rowid) = lower_rowid {
            if lower_rowid_strict {
                let operator = if start_exclusive { ">" } else { ">=" };
                start_filter = format!("{timestamp_column} {operator} ? AND {rowid_column} > ?");
                start_args.push(Box::new(start.to_string()));
            } else {
                start_filter = format!(
                    "({timestamp_column} > ? OR ({timestamp_column} = ? AND {rowid_column} > ?))"
                );
                start_args.push(Box::new(start.to_string()));
                start_args.push(Box::new(start.to_string()));
            }
            start_args.push(Box::new(lower_rowid));
        } else {
            let operator = if start_exclusive { ">" } else { ">=" };
            start_filter = format!("{timestamp_column} {operator} ?");
            start_args.push(Box::new(start.to_string()));
        }
    } else if let Some(lower_rowid) = lower_rowid {
        // A cursor without a timestamp start can still resume strictly after a
        // per-source insertion frontier.
        start_filter = format!("{rowid_column} > ?");
        start_args.push(Box::new(lower_rowid));
    }

    let mut end_filter = String::new();
    let mut end_args: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(end) = end {
        if let Some(upper_rowid) = upper_rowid {
            end_filter = format!(" AND {timestamp_column} <= ? AND {rowid_column} <= ?");
            end_args.push(Box::new(end.to_string()));
            end_args.push(Box::new(upper_rowid));
        } else {
            end_filter = format!(" AND {timestamp_column} <= ?");
            end_args.push(Box::new(end.to_string()));
        }
    } else if let Some(upper_rowid) = upper_rowid {
        end_filter = format!(" AND {rowid_column} <= ?");
        end_args.push(Box::new(upper_rowid));
    }

    let post_frontier_rowids = if include_post_frontier_rowids {
        lower_rowid.zip(upper_rowid)
    } else {
        None
    };
    if mutation_scan.is_some() || post_frontier_rowids.is_some() {
        sql.push_str(" AND ((");
        if start_filter.is_empty() {
            sql.push_str("1 = 1");
        } else {
            sql.push_str(&start_filter);
        }
        sql.push_str(&end_filter);
        sql.push(')');
        args.extend(start_args);
        args.extend(end_args);
        if let Some((lower_rowid, upper_rowid)) = post_frontier_rowids {
            sql.push_str(&format!(" OR ({rowid_column} > ? AND {rowid_column} <= ?"));
            args.push(Box::new(lower_rowid));
            args.push(Box::new(upper_rowid));
            if let Some(end) = end {
                sql.push_str(&format!(" AND {timestamp_column} <= ?"));
                args.push(Box::new(end.to_string()));
            }
            sql.push(')');
        }
        if let Some((mutation_column, lower, upper)) = mutation_scan {
            sql.push_str(&format!(
                " OR ({mutation_column} > ? AND {mutation_column} <= ?)"
            ));
            args.push(Box::new(lower));
            args.push(Box::new(upper));
        }
        sql.push(')');
    } else {
        if !start_filter.is_empty() {
            sql.push_str(" AND ");
            sql.push_str(&start_filter);
            args.extend(start_args);
        }
        sql.push_str(&end_filter);
        args.extend(end_args);
    }

    if let Some(position) = position {
        if let Some(rowid) = position.rowid {
            sql.push_str(&format!(
                " AND ({timestamp_column} < ? OR ({timestamp_column} = ? AND {rowid_column} > ?))"
            ));
            args.push(Box::new(position.timestamp.clone()));
            args.push(Box::new(position.timestamp.clone()));
            args.push(Box::new(rowid));
        } else {
            sql.push_str(&format!(
                " AND ({timestamp_column} < ? OR ({timestamp_column} = ? AND {id_column} > ?))"
            ));
            args.push(Box::new(position.timestamp.clone()));
            args.push(Box::new(position.timestamp.clone()));
            args.push(Box::new(position.id.clone()));
        }
    }
    let params_ref: Vec<&dyn ToSql> = args.iter().map(|arg| arg.as_ref()).collect();
    sql.push_str(&format!(
        " ORDER BY {timestamp_column} DESC, {rowid_column} ASC LIMIT {limit}"
    ));
    store.transaction(|tx| {
        let mut statement = tx.prepare(&sql)?;
        let rows = statement
            .query_map(params_ref.as_slice(), mapper)?
            .collect::<std::result::Result<Vec<_>, _>>();
        rows.map_err(Into::into)
    })
}

fn query_visible_turns_with_frontier(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    repo_id: Option<&str>,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
) -> Result<Vec<VisibleTurn>> {
    let mut sql = "SELECT t.id, t.session_id, t.actor, t.content, t.created_at, t.metadata
         FROM visible_turns t
         JOIN sessions s ON s.id = t.session_id
         JOIN scheduler_source_rowids sr
           ON sr.stream = 'visible_turns' AND sr.source_key = t.id
         WHERE s.profile_id = ? AND s.workspace_id = ?"
        .to_string();
    let mut args: Vec<Box<dyn ToSql>> = vec![
        Box::new(profile_id.to_string()),
        Box::new(workspace_id.to_string()),
    ];
    if let Some(repo_id) = repo_id {
        sql.push_str(" AND s.repo_id = ?");
        args.push(Box::new(repo_id.to_string()));
    }
    query_dream_rows(
        store,
        sql,
        args,
        "t.created_at",
        "t.id",
        "sr.scheduler_rowid",
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        lower_rowid,
        end,
        upper_rowid,
        position,
        None,
        limit,
        |row| {
            Ok(VisibleTurn {
                id: row.get(0)?,
                session_id: row.get(1)?,
                actor: row.get(2)?,
                content: row.get(3)?,
                created_at: row.get(4)?,
                metadata: dream_json_value(&row.get::<_, String>(5)?),
            })
        },
    )
}

fn query_conclusions_with_frontier(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    repo_id: Option<&str>,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
) -> Result<Vec<Conclusion>> {
    let mut sql = "SELECT id, profile_id, workspace_id, repo_id, target, content, source_id,
            created_at, metadata
         FROM conclusions
         JOIN scheduler_source_rowids sr
           ON sr.stream = 'conclusions' AND sr.source_key = conclusions.id
         WHERE profile_id = ? AND workspace_id = ?"
        .to_string();
    let mut args: Vec<Box<dyn ToSql>> = vec![
        Box::new(profile_id.to_string()),
        Box::new(workspace_id.to_string()),
    ];
    if let Some(repo_id) = repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(Box::new(repo_id.to_string()));
    }
    query_dream_rows(
        store,
        sql,
        args,
        "created_at",
        "id",
        "sr.scheduler_rowid",
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        lower_rowid,
        end,
        upper_rowid,
        position,
        None,
        limit,
        |row| {
            Ok(Conclusion {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                workspace_id: row.get(2)?,
                repo_id: row.get(3)?,
                target: row.get(4)?,
                content: row.get(5)?,
                source_id: row.get(6)?,
                created_at: row.get(7)?,
                metadata: dream_json_value(&row.get::<_, String>(8)?),
            })
        },
    )
}

fn query_checkpoints_with_frontier(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    repo_id: Option<&str>,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
) -> Result<Vec<Checkpoint>> {
    let mut sql = "SELECT id, session_id, profile_id, workspace_id, repo_id, summary,
            changed_files, decisions, blockers, next_steps, tests_run, tests_not_run,
            branch, commit_sha, created_at
         FROM checkpoints
         JOIN scheduler_source_rowids sr
           ON sr.stream = 'checkpoints' AND sr.source_key = checkpoints.id
         WHERE profile_id = ? AND workspace_id = ?"
        .to_string();
    let mut args: Vec<Box<dyn ToSql>> = vec![
        Box::new(profile_id.to_string()),
        Box::new(workspace_id.to_string()),
    ];
    if let Some(repo_id) = repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(Box::new(repo_id.to_string()));
    }
    query_dream_rows(
        store,
        sql,
        args,
        "created_at",
        "id",
        "sr.scheduler_rowid",
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        lower_rowid,
        end,
        upper_rowid,
        position,
        None,
        limit,
        |row| {
            Ok(Checkpoint {
                id: row.get(0)?,
                session_id: row.get(1)?,
                profile_id: row.get(2)?,
                workspace_id: row.get(3)?,
                repo_id: row.get(4)?,
                summary: row.get(5)?,
                changed_files: dream_json_list(&row.get::<_, String>(6)?),
                decisions: dream_json_list(&row.get::<_, String>(7)?),
                blockers: dream_json_list(&row.get::<_, String>(8)?),
                next_steps: dream_json_list(&row.get::<_, String>(9)?),
                tests_run: dream_json_list(&row.get::<_, String>(10)?),
                tests_not_run: dream_json_list(&row.get::<_, String>(11)?),
                branch: row.get(12)?,
                commit: row.get(13)?,
                created_at: row.get(14)?,
            })
        },
    )
}

fn query_memory_sources_with_frontier(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
) -> Result<Vec<MemorySource>> {
    let sql = "SELECT id, profile_id, workspace_id, kind, source_path, source_hash,
            created_at, ingested_at, metadata
         FROM memory_sources
         JOIN scheduler_source_rowids sr
           ON sr.stream = 'memory_sources' AND sr.source_key = memory_sources.id
         WHERE profile_id = ? AND workspace_id = ?"
        .to_string();
    let args: Vec<Box<dyn ToSql>> = vec![
        Box::new(profile_id.to_string()),
        Box::new(workspace_id.to_string()),
    ];
    query_dream_rows(
        store,
        sql,
        args,
        "ingested_at",
        "id",
        "sr.scheduler_rowid",
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        lower_rowid,
        end,
        upper_rowid,
        position,
        None,
        limit,
        |row| {
            Ok(MemorySource {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                workspace_id: row.get(2)?,
                kind: row.get(3)?,
                source_path: row.get(4)?,
                source_hash: row.get(5)?,
                created_at: row.get(6)?,
                ingested_at: row.get(7)?,
                metadata: dream_json_value(&row.get::<_, String>(8)?),
            })
        },
    )
}

fn query_memory_records_with_frontier(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    repo_id: Option<&str>,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
    include_archived: bool,
    mutation_scan: Option<(&str, i64, i64)>,
) -> Result<Vec<MemoryRecord>> {
    query_memory_records_with_frontier_after_materialization(
        store,
        profile_id,
        workspace_id,
        repo_id,
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        end,
        lower_rowid,
        upper_rowid,
        position,
        limit,
        include_archived,
        mutation_scan,
        || {},
    )
}

fn query_memory_records_with_frontier_after_materialization<F>(
    store: &Store,
    profile_id: &str,
    workspace_id: &str,
    repo_id: Option<&str>,
    start: Option<&str>,
    start_exclusive: bool,
    lower_rowid_strict: bool,
    include_post_frontier_rowids: bool,
    end: Option<&str>,
    lower_rowid: Option<i64>,
    upper_rowid: Option<i64>,
    position: Option<&DreamSourceCursor>,
    limit: usize,
    include_archived: bool,
    mutation_scan: Option<(&str, i64, i64)>,
    after_materialization: F,
) -> Result<Vec<MemoryRecord>>
where
    F: FnOnce(),
{
    let mut sql = format!(
        "SELECT {RECORD_COLS} FROM memory_records
         JOIN scheduler_source_rowids sr
           ON sr.stream = 'memory_records' AND sr.source_key = memory_records.id
         WHERE profile_id = ? AND workspace_id = ?"
    );
    let mut args: Vec<Box<dyn ToSql>> = vec![
        Box::new(profile_id.to_string()),
        Box::new(workspace_id.to_string()),
    ];
    if let Some(repo_id) = repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(Box::new(repo_id.to_string()));
    }
    if let Some((mutation_column, _, upper)) = mutation_scan {
        // Query the active-memory state as it existed at the captured
        // mutation frontier; a restore or promotion committed later must wait
        // for the next scan even if its updated_at falls inside this band.
        sql.push_str(&format!(" AND {mutation_column} <= ?"));
        args.push(Box::new(upper));
    }
    if !include_archived {
        sql.push_str(" AND archived = 0");
    }
    sql.push_str(" AND sensitivity != 'secret_blocked' AND trust_state != 'quarantined'");
    let records = query_dream_rows(
        store,
        sql,
        args,
        "updated_at",
        "id",
        "sr.scheduler_rowid",
        start,
        start_exclusive,
        lower_rowid_strict,
        include_post_frontier_rowids,
        lower_rowid,
        end,
        upper_rowid,
        position,
        mutation_scan,
        limit,
        row_to_record,
    )?;
    after_materialization();
    Ok(records)
}

fn dream_json_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

fn dream_json_list(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn build_evidence_window(
    store: &Store,
    params: &DreamParams,
    start: Option<&str>,
    end: &str,
    scheduler_cursor: Option<&DreamSchedulerCursor>,
    active_records: &[MemoryRecord],
    exact_repo: bool,
) -> Result<DreamEvidenceWindow> {
    let mut remaining = params.max_records.saturating_sub(active_records.len());
    let cursor_end = match scheduler_cursor {
        Some(cursor) if cursor.upper_unbounded => None,
        Some(_) => Some(end),
        None => params.source_window_end,
    };
    let cursor_start_exclusive =
        scheduler_cursor.is_some_and(|cursor| cursor.lower_bound_exclusive);
    let cursor_lower_rowid_strict =
        scheduler_cursor.is_some_and(|cursor| cursor.lower_rowid_strict);
    let cursor_post_frontier_rowids =
        scheduler_cursor.is_some_and(|cursor| cursor.include_post_frontier_rowids);
    let visible_turns = if remaining == 0 {
        Vec::new()
    } else if let Some(cursor) = scheduler_cursor {
        let records = query_visible_turns_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            cursor_start_exclusive,
            cursor_lower_rowid_strict,
            cursor_post_frontier_rowids,
            cursor_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.visible_turns),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.visible_turns),
            cursor.visible_turns.as_ref(),
            remaining,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    } else {
        let records = store.dream_visible_turns(
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            cursor_end,
            remaining,
            exact_repo,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    };
    let conclusions = if remaining == 0 {
        Vec::new()
    } else if let Some(cursor) = scheduler_cursor {
        let records = query_conclusions_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            cursor_start_exclusive,
            cursor_lower_rowid_strict,
            cursor_post_frontier_rowids,
            cursor_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.conclusions),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.conclusions),
            cursor.conclusions.as_ref(),
            remaining,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    } else {
        let records = store.dream_conclusions(
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            cursor_end,
            remaining,
            exact_repo,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    };
    let checkpoints = if remaining == 0 {
        Vec::new()
    } else if let Some(cursor) = scheduler_cursor {
        let records = query_checkpoints_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            cursor_start_exclusive,
            cursor_lower_rowid_strict,
            cursor_post_frontier_rowids,
            cursor_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.checkpoints),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.checkpoints),
            cursor.checkpoints.as_ref(),
            remaining,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    } else {
        let records = store.dream_checkpoints(
            params.profile.as_str(),
            params.workspace,
            params.repo_id,
            start,
            params.source_window_end,
            remaining,
            exact_repo,
        )?;
        remaining = remaining.saturating_sub(records.len());
        records
    };
    let imported_memories = if remaining == 0 || (exact_repo && params.repo_id.is_some()) {
        Vec::new()
    } else if let Some(cursor) = scheduler_cursor {
        query_memory_sources_with_frontier(
            store,
            params.profile.as_str(),
            params.workspace,
            start,
            cursor_start_exclusive,
            cursor_lower_rowid_strict,
            cursor_post_frontier_rowids,
            cursor_end,
            cursor
                .lower_rowids
                .as_ref()
                .map(|rowids| rowids.imported_memories),
            cursor
                .upper_rowids
                .as_ref()
                .map(|rowids| rowids.imported_memories),
            cursor.imported_memories.as_ref(),
            remaining,
        )?
    } else {
        store.dream_memory_sources(
            params.profile.as_str(),
            params.workspace,
            start,
            params.source_window_end,
            remaining,
        )?
    };

    Ok(DreamEvidenceWindow {
        start: start.map(str::to_string),
        end: end.to_string(),
        visible_turns: stream_from_visible_turns(&visible_turns),
        conclusions: stream_from_conclusions(&conclusions),
        checkpoints: stream_from_checkpoints(&checkpoints),
        imported_memories: stream_from_sources(&imported_memories),
        active_memory_records: stream_from_memory_records(active_records),
    })
}

fn stream_from_visible_turns(records: &[VisibleTurn]) -> DreamEvidenceStream {
    DreamEvidenceStream {
        count: records.len(),
        sources: records
            .iter()
            .map(|record| {
                let provenance = imported_chatgpt_provenance(&record.metadata);
                DreamEvidenceSource {
                    root_ids: Vec::new(),
                    id: record.id.clone(),
                    kind: provenance
                        .as_ref()
                        .map(|_| "imported_chat_turn")
                        .unwrap_or("visible_turn")
                        .to_string(),
                    created_at: record.created_at.clone(),
                    updated_at: None,
                    actor: Some(record.actor.clone()),
                    record_type: None,
                    state: None,
                    source_path: provenance
                        .as_ref()
                        .and_then(ImportedChatgptProvenance::source_path)
                        .or_else(|| Some(format!("turn:{}", record.session_id))),
                    summary: provenance
                        .as_ref()
                        .map(ImportedChatgptProvenance::summary)
                        .or_else(|| Some("visible_turn".to_string())),
                    content: Some(record.content.clone()),
                    conversation_id: provenance.as_ref().and_then(|p| p.conversation_id.clone()),
                    conversation_title: provenance
                        .as_ref()
                        .and_then(|p| p.conversation_title.clone()),
                    message_id: provenance.as_ref().and_then(|p| p.message_id.clone()),
                    turn_index: provenance.and_then(|p| p.turn_index),
                }
            })
            .collect(),
    }
}

fn stream_from_conclusions(records: &[Conclusion]) -> DreamEvidenceStream {
    DreamEvidenceStream {
        count: records.len(),
        sources: records
            .iter()
            .map(|record| DreamEvidenceSource {
                root_ids: Vec::new(),
                id: record.id.clone(),
                kind: "conclusion".to_string(),
                created_at: record.created_at.clone(),
                updated_at: None,
                actor: provenance_string(&record.metadata, "actor").map(str::to_string),
                record_type: None,
                state: None,
                source_path: record.source_id.clone(),
                summary: Some("conclusion".to_string()),
                content: Some(record.content.clone()),
                conversation_id: None,
                conversation_title: None,
                message_id: None,
                turn_index: None,
            })
            .collect(),
    }
}

fn stream_from_checkpoints(records: &[Checkpoint]) -> DreamEvidenceStream {
    DreamEvidenceStream {
        count: records.len(),
        sources: records
            .iter()
            .map(|record| DreamEvidenceSource {
                root_ids: Vec::new(),
                id: record.id.clone(),
                kind: "checkpoint".to_string(),
                created_at: record.created_at.clone(),
                updated_at: None,
                actor: None,
                record_type: Some("task_checkpoint".to_string()),
                state: None,
                source_path: record
                    .session_id
                    .as_ref()
                    .map(|session_id| format!("session:{session_id}")),
                summary: Some("checkpoint".to_string()),
                content: Some(record.summary.clone()),
                conversation_id: None,
                conversation_title: None,
                message_id: None,
                turn_index: None,
            })
            .collect(),
    }
}

fn stream_from_sources(records: &[MemorySource]) -> DreamEvidenceStream {
    DreamEvidenceStream {
        count: records.len(),
        sources: records
            .iter()
            .map(|record| DreamEvidenceSource {
                root_ids: Vec::new(),
                id: record.id.clone(),
                kind: record.kind.clone(),
                created_at: record.created_at.clone(),
                updated_at: Some(record.ingested_at.clone()),
                actor: None,
                record_type: None,
                state: None,
                source_path: record.source_path.clone(),
                summary: Some(record.kind.clone()),
                content: None,
                conversation_id: None,
                conversation_title: None,
                message_id: None,
                turn_index: None,
            })
            .collect(),
    }
}

fn stream_from_memory_records(records: &[MemoryRecord]) -> DreamEvidenceStream {
    DreamEvidenceStream {
        count: records.len(),
        sources: records
            .iter()
            .map(|record| {
                let imported_chat_turn =
                    record.metadata.get("source").and_then(Value::as_str) == Some("chatgpt-export");
                DreamEvidenceSource {
                    root_ids: record.source_ids.clone(),
                    id: record.id.clone(),
                    kind: if imported_chat_turn {
                        "imported_chat_turn"
                    } else {
                        "memory_record"
                    }
                    .to_string(),
                    created_at: record.created_at.clone(),
                    updated_at: Some(record.updated_at.clone()),
                    actor: None,
                    record_type: Some(record.record_type.as_str().to_string()),
                    state: Some(state_for_record(record)),
                    source_path: None,
                    summary: Some(format!(
                        "{}:{}",
                        record.record_type.as_str(),
                        state_for_record(record)
                    )),
                    content: Some(record.content.clone()),
                    conversation_id: None,
                    conversation_title: None,
                    message_id: None,
                    turn_index: None,
                }
            })
            .collect(),
    }
}

fn stable_run_id(
    params: &DreamParams,
    evidence_window: &DreamEvidenceWindow,
    records: &[MemoryRecord],
) -> String {
    let mut seed = String::new();
    push_seed_part(&mut seed, params.profile.as_str());
    push_seed_part(&mut seed, params.workspace);
    push_seed_part(&mut seed, params.repo_id.unwrap_or(""));
    push_seed_part(&mut seed, params.mode);
    push_seed_part(&mut seed, evidence_window.start.as_deref().unwrap_or(""));
    push_seed_part(&mut seed, &evidence_window.end);
    push_evidence_stream_seed(
        &mut seed,
        "visible_turns",
        &evidence_window.visible_turns,
        false,
    );
    push_evidence_stream_seed(
        &mut seed,
        "conclusions",
        &evidence_window.conclusions,
        false,
    );
    push_evidence_stream_seed(
        &mut seed,
        "checkpoints",
        &evidence_window.checkpoints,
        false,
    );
    push_evidence_stream_seed(
        &mut seed,
        "imported_memories",
        &evidence_window.imported_memories,
        true,
    );
    let mut ordered_records = records.iter().collect::<Vec<_>>();
    ordered_records.sort_by(|a, b| {
        a.updated_at
            .cmp(&b.updated_at)
            .then(a.id.cmp(&b.id))
            .then(a.content_hash.cmp(&b.content_hash))
    });
    for record in ordered_records {
        push_seed_part(&mut seed, &record.id);
        push_seed_part(&mut seed, &record.updated_at);
        push_seed_part(&mut seed, &record.content_hash);
    }
    let hash = ids::sha256_hex(seed.as_bytes());
    format!("dream_{}", &hash["sha256:".len()..39])
}

fn push_seed_part(seed: &mut String, value: &str) {
    seed.push('\x1f');
    seed.push_str(value);
}

fn push_evidence_stream_seed(
    seed: &mut String,
    label: &str,
    stream: &DreamEvidenceStream,
    include_updated_at: bool,
) {
    push_seed_part(seed, label);
    push_seed_part(seed, &stream.count.to_string());
    let mut sources = stream.sources.iter().collect::<Vec<_>>();
    sources.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then(a.created_at.cmp(&b.created_at))
            .then(a.updated_at.cmp(&b.updated_at))
    });
    for source in sources {
        push_seed_part(seed, &source.id);
        push_seed_part(seed, &source.created_at);
        if include_updated_at {
            push_seed_part(seed, source.updated_at.as_deref().unwrap_or(""));
        }
    }
}

pub fn config_hash() -> String {
    ids::sha256_hex(format!("{DREAM_IMPLEMENTATION_VERSION}:{DREAM_RULESET_VERSION}").as_bytes())
}

pub fn source_counts(records: &[MemoryRecord]) -> serde_json::Value {
    let mut counts = BTreeMap::<String, usize>::new();
    for record in records {
        *counts
            .entry(record.record_type.as_str().to_string())
            .or_default() += 1;
    }
    json!(counts)
}

pub fn candidate_counts(response: &DreamResponse) -> serde_json::Value {
    let mut by_action = BTreeMap::<String, usize>::new();
    let mut by_policy = BTreeMap::<String, usize>::new();
    for candidate in &response.candidates {
        *by_action.entry(candidate.action.clone()).or_default() += 1;
        *by_policy.entry(candidate.policy.clone()).or_default() += 1;
    }
    json!({
        "by_action": by_action,
        "by_policy": by_policy,
    })
}

fn push_threshold_candidates(
    params: &DreamParams,
    records: &[MemoryRecord],
    candidates: &mut Vec<DreamCandidate>,
    rejected: &mut Vec<DreamRejection>,
) -> Result<()> {
    check_deadline(params)?;
    let mut boundary_groups: BTreeMap<(String, String, Option<String>), Vec<&MemoryRecord>> =
        BTreeMap::new();
    for record in records {
        check_deadline(params)?;
        boundary_groups
            .entry((
                record.profile_id.clone(),
                record.workspace_id.clone(),
                record.repo_id.clone(),
            ))
            .or_default()
            .push(record);
    }

    for mut boundary_records in boundary_groups.into_values() {
        check_deadline(params)?;
        boundary_records.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        let mut groups = subject_groups(params, &boundary_records)?;
        groups.sort_by(|a, b| {
            a.first()
                .unwrap()
                .created_at
                .cmp(&b.first().unwrap().created_at)
                .then(a.first().unwrap().id.cmp(&b.first().unwrap().id))
        });

        for evidence in groups {
            check_deadline(params)?;
            let mut score = score_evidence(&evidence);
            if score.candidate_state == "rejected" {
                continue;
            }
            // Weak context remains in the evidence window. It is not support
            // for a primary-backed adopted statement, even when it is newer.
            let support = if score.candidate_state == "accepted" {
                evidence
                    .iter()
                    .copied()
                    .zip(effective_evidence_classes(&evidence))
                    .filter_map(|(record, class)| class.is_primary().then_some(record))
                    .collect::<Vec<_>>()
            } else {
                evidence.clone()
            };
            if score.candidate_state == "accepted" {
                score = score_evidence(&support);
            }
            let anchor = if score.candidate_state == "accepted" {
                support
                    .iter()
                    .copied()
                    .filter(|record| {
                        matches!(
                            evidence_class(record),
                            EvidenceClass::UserVisibleTurn | EvidenceClass::Checkpoint
                        )
                    })
                    .max_by(|a, b| {
                        supporting_time(a)
                            .cmp(supporting_time(b))
                            .then(a.id.cmp(&b.id))
                    })
            } else {
                support.last().copied()
            };
            let Some(anchor) = anchor else {
                continue;
            };
            let subject = subject_key_for_record(anchor);
            let Some(content) = threshold_content(&subject, anchor, &score) else {
                continue;
            };
            let state = if support
                .iter()
                .any(|record| state_for_record(record) == "completed")
            {
                "completed"
            } else {
                "active"
            };
            push_candidate_with_score(
                candidates,
                rejected,
                anchor,
                "promote",
                &content,
                state,
                is_drift_prone(&content),
                None,
                None,
                vec![],
                score,
                &support,
            );
        }
    }
    Ok(())
}

fn subject_groups<'a>(
    params: &DreamParams,
    records: &'a [&'a MemoryRecord],
) -> Result<Vec<Vec<&'a MemoryRecord>>> {
    let mut groups: Vec<Vec<&'a MemoryRecord>> = Vec::new();
    for record in records {
        check_deadline(params)?;
        if let Some(group) = groups
            .iter_mut()
            .find(|group| same_subject(group[0], record))
        {
            group.push(*record);
        } else {
            groups.push(vec![*record]);
        }
    }
    Ok(groups)
}

fn score_evidence(evidence: &[&MemoryRecord]) -> EvidenceScore {
    let classes = effective_evidence_classes(evidence);
    let mut unique_classes = Vec::new();
    for class in &classes {
        if !unique_classes.contains(class) {
            unique_classes.push(*class);
        }
    }
    let weight = classes.iter().map(|class| class.weight()).sum::<f64>();
    let user_turns = classes
        .iter()
        .filter(|class| **class == EvidenceClass::UserVisibleTurn)
        .count();
    let checkpoints = classes
        .iter()
        .filter(|class| **class == EvidenceClass::Checkpoint)
        .count();
    let adopted = classes
        .iter()
        .filter(|class| **class == EvidenceClass::AdoptedAssistantProposal)
        .count();
    let assistant_only = !classes.is_empty()
        && classes.iter().all(|class| {
            matches!(
                class,
                EvidenceClass::AssistantVisibleTurn | EvidenceClass::AssistantMemory
            )
        });
    let active_only = !classes.is_empty()
        && classes
            .iter()
            .all(|class| *class == EvidenceClass::ActiveMemory);
    let self_reinforcing = !classes.is_empty()
        && classes.iter().all(|class| {
            matches!(
                class,
                EvidenceClass::ImportedMemory
                    | EvidenceClass::ActiveMemory
                    | EvidenceClass::UnknownConclusion
                    | EvidenceClass::MemorydDerived
            )
        });
    let single_unconfirmed_preference =
        evidence.len() == 1 && evidence[0].record_type == crate::domain::RecordType::Preference;
    // Weak copies can provide context but cannot accumulate into primary
    // evidence, including by appearing on different ingestion days.
    let primary_weight = classes
        .iter()
        .filter(|class| class.is_primary())
        .map(|class| class.weight())
        .sum::<f64>();

    let (candidate_state, reason, apply_eligible) = if assistant_only {
        ("quarantined", "assistant_only_proposal_quarantined", false)
    } else if active_only {
        ("rejected", "active_memory_only", false)
    } else if self_reinforcing {
        (
            "quarantined",
            "imported_or_active_memory_without_fresh_primary_evidence",
            false,
        )
    } else if single_unconfirmed_preference {
        ("quarantined", "single_unconfirmed_preference", false)
    } else if checkpoints > 0 {
        ("accepted", "checkpoint_backed_task_state", true)
    } else if adopted > 0 {
        ("accepted", "user_adopted_assistant_proposal", true)
    } else if user_turns >= 2 {
        ("accepted", "repeated_user_steering", true)
    } else if primary_weight >= 2.0 {
        ("accepted", "weighted_primary_evidence_threshold", true)
    } else {
        ("quarantined", "insufficient_primary_evidence", false)
    };

    EvidenceScore {
        classes: unique_classes,
        weight,
        reason: reason.to_string(),
        candidate_state: candidate_state.to_string(),
        apply_eligible,
    }
}

fn evidence_class(record: &MemoryRecord) -> EvidenceClass {
    let origin = record.metadata.get("origin").and_then(|v| v.as_str());
    let actor = provenance_string(&record.metadata, "actor");
    // Nested portable attribution cannot manufacture the capture-authored
    // field produced by the existing visible-turn service path.
    let capture_actor = record.metadata.get("actor").and_then(Value::as_str);
    let artifact_kind = record
        .metadata
        .get("artifact_kind")
        .and_then(|v| v.as_str());
    if provenance_labels(&record.metadata, "source_kind").any(|kind| kind == "memoryd_derived")
        || provenance_labels(&record.metadata, "write_origin")
            .any(|origin| matches!(origin, "memoryd_derived" | "memoryd_recall"))
        || ["derived_from", "derived_from_memory_ids"]
            .iter()
            .any(|key| {
                [
                    &record.metadata,
                    record.metadata.get("provenance").unwrap_or(&Value::Null),
                ]
                .iter()
                .any(|metadata| {
                    metadata
                        .get(*key)
                        .and_then(Value::as_array)
                        .is_some_and(|refs| !refs.is_empty())
                })
            })
    {
        EvidenceClass::MemorydDerived
    } else if origin == Some("codex-local-memory")
        || artifact_kind == Some("memory_summary")
        || provenance_labels(&record.metadata, "source_kind").any(|kind| {
            matches!(
                kind,
                "hermes_builtin_memory_import"
                    | "codex_native_memory_import"
                    | "host_native_recall"
            )
        })
    {
        EvidenceClass::ImportedMemory
    } else if origin == Some("visible_turn")
        && capture_actor == Some("user")
        && provenance_labels(&record.metadata, "actor").all(|actor| actor == "user")
    {
        EvidenceClass::UserVisibleTurn
    } else if origin == Some("visible_turn")
        && capture_actor == Some("assistant")
        && provenance_labels(&record.metadata, "actor").all(|actor| actor == "assistant")
    {
        EvidenceClass::AssistantVisibleTurn
    } else if origin == Some("conclusion") {
        // The endpoint and target identify a write and its destination, not
        // human adoption. Preserve known author attribution without granting
        // primary authority to caller-provided provenance or legacy gaps.
        if actor.is_some_and(|actor| actor == "assistant" || actor.starts_with("agent:")) {
            EvidenceClass::AssistantMemory
        } else {
            EvidenceClass::UnknownConclusion
        }
    } else if origin == Some("checkpoint") {
        EvidenceClass::Checkpoint
    } else {
        EvidenceClass::ActiveMemory
    }
}

fn provenance_string<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    metadata
        .get("provenance")
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .or_else(|| metadata.get(key).and_then(Value::as_str))
}

fn provenance_labels<'a>(metadata: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    [
        metadata.get(key).and_then(Value::as_str),
        metadata
            .get("provenance")
            .and_then(|value| value.get(key))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
}

fn effective_evidence_classes(evidence: &[&MemoryRecord]) -> Vec<EvidenceClass> {
    let mut classes = evidence
        .iter()
        .map(|record| evidence_class(record))
        .collect::<Vec<_>>();
    let mut proposals = Vec::new();
    for (index, record) in evidence.iter().enumerate() {
        match classes[index] {
            EvidenceClass::AssistantVisibleTurn => proposals.push(index),
            EvidenceClass::UserVisibleTurn
                if !proposals.is_empty()
                    && contains_any(
                        &record.content.to_ascii_lowercase(),
                        &["yes", "do that", "use that", "adopt", "ship it", "go with"],
                    ) =>
            {
                for proposal in proposals.drain(..) {
                    classes[proposal] = EvidenceClass::AdoptedAssistantProposal;
                }
            }
            _ => {}
        }
    }
    classes
}

fn supporting_time(record: &MemoryRecord) -> &str {
    record.observed_at.as_deref().unwrap_or(&record.created_at)
}

fn threshold_content(
    subject: &str,
    anchor: &MemoryRecord,
    score: &EvidenceScore,
) -> Option<String> {
    if score.candidate_state == "accepted" {
        return Some(anchor.content.clone());
    }
    Some(format!(
        "Quarantined Dreamer candidate for subject `{subject}`: {}",
        summarize_for_threshold(&anchor.content)
    ))
}

fn summarize_for_threshold(content: &str) -> String {
    content
        .split_whitespace()
        .take(18)
        .collect::<Vec<_>>()
        .join(" ")
}

#[allow(clippy::too_many_arguments)]
fn push_candidate(
    candidates: &mut Vec<DreamCandidate>,
    rejected: &mut Vec<DreamRejection>,
    evidence: &MemoryRecord,
    action: &str,
    content: &str,
    state: &str,
    drift_prone: bool,
    valid_until: Option<String>,
    historical_reason: Option<String>,
    supersedes: Vec<String>,
) {
    let evidence_refs = [evidence];
    let score = score_evidence(&evidence_refs);
    push_candidate_with_score(
        candidates,
        rejected,
        evidence,
        action,
        content,
        state,
        drift_prone,
        valid_until,
        historical_reason,
        supersedes,
        score,
        &evidence_refs,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_candidate_with_score(
    candidates: &mut Vec<DreamCandidate>,
    rejected: &mut Vec<DreamRejection>,
    evidence: &MemoryRecord,
    action: &str,
    content: &str,
    state: &str,
    drift_prone: bool,
    valid_until: Option<String>,
    historical_reason: Option<String>,
    supersedes: Vec<String>,
    score: EvidenceScore,
    evidence_records: &[&MemoryRecord],
) {
    match policy::screen_content(content, policy::MAX_RECORD_CHARS) {
        PolicyDecision::Accept(clean) => {
            let evidence_ids = evidence_records
                .iter()
                .flat_map(|record| evidence_ids(record))
                .collect::<Vec<_>>();
            let evidence_refs = evidence_records
                .iter()
                .map(|record| evidence_ref(record))
                .collect::<Vec<_>>();
            let evidence_count = evidence_ids.len();
            let user_evidence_count = evidence_records
                .iter()
                .filter(|record| evidence_class(record) == EvidenceClass::UserVisibleTurn)
                .count();
            let assistant_evidence_count = evidence_records
                .iter()
                .filter(|record| {
                    matches!(
                        evidence_class(record),
                        EvidenceClass::AssistantVisibleTurn | EvidenceClass::AssistantMemory
                    )
                })
                .count();
            let promotion_reason =
                promotion_reason(action, &historical_reason, Some(score.reason.as_str()));
            let evidence_classes = score
                .classes
                .iter()
                .map(|class| class.as_str().to_string())
                .collect::<Vec<_>>();
            let candidate_supersedes = supersedes.clone();
            let retires = supersedes;
            let first_seen_at = if score.apply_eligible {
                evidence_records
                    .iter()
                    .map(|record| supporting_time(record))
                    .min()
                    .unwrap_or_else(|| supporting_time(evidence))
                    .to_string()
            } else {
                evidence_records
                    .first()
                    .map(|record| record.created_at.clone())
                    .unwrap_or_else(|| evidence.created_at.clone())
            };
            let last_seen_at = if score.apply_eligible {
                evidence_records
                    .iter()
                    .map(|record| supporting_time(record))
                    .max()
                    .unwrap_or_else(|| supporting_time(evidence))
                    .to_string()
            } else {
                evidence_records
                    .last()
                    .map(|record| record.updated_at.clone())
                    .unwrap_or_else(|| evidence.updated_at.clone())
            };
            candidates.push(DreamCandidate {
                action: action.to_string(),
                proposed_type: evidence.record_type.as_str().to_string(),
                content: clean,
                confidence: (evidence.confidence + 0.05).min(0.95),
                state: state.to_string(),
                drift_prone,
                expires_at: valid_until.clone(),
                valid_until,
                historical_reason,
                supersedes: candidate_supersedes,
                policy: "accept".to_string(),
                candidate_state: score.candidate_state,
                subject_key: subject_key_for_record(evidence),
                threshold_reason: score.reason,
                evidence_weight: score.weight,
                evidence_classes,
                evidence_ids,
                evidence_refs,
                retires,
                evidence_count,
                user_evidence_count,
                assistant_evidence_count,
                first_seen_at,
                last_seen_at,
                promotion_reason,
                apply_eligible: score.apply_eligible
                    && apply_eligible(evidence, evidence_count, assistant_evidence_count),
                provenance: None,
            })
        }
        PolicyDecision::Reject { reason, .. } => {
            rejected.push(DreamRejection { reason, supersedes })
        }
    }
}

fn evidence_ids(evidence: &MemoryRecord) -> Vec<String> {
    if evidence.source_ids.is_empty() {
        vec![evidence.id.clone()]
    } else {
        evidence.source_ids.clone()
    }
}

fn evidence_ref(record: &MemoryRecord) -> DreamEvidenceSource {
    let provenance = imported_chatgpt_provenance(&record.metadata);
    let kind = record
        .metadata
        .get("origin")
        .and_then(|value| value.as_str())
        .map(|origin| match origin {
            "visible_turn" => "visible_turn",
            "conclusion" => "conclusion",
            "checkpoint" => "checkpoint",
            "codex-local-memory" => "imported_memory",
            _ => "memory_record",
        })
        .unwrap_or("memory_record")
        .to_string();
    DreamEvidenceSource {
        root_ids: evidence_ids(record),
        id: record.id.clone(),
        kind: if provenance.is_some() {
            "imported_chat_turn".to_string()
        } else {
            kind
        },
        created_at: record.created_at.clone(),
        updated_at: Some(record.updated_at.clone()),
        content: Some(record.content.clone()),
        actor: provenance_string(&record.metadata, "actor").map(str::to_string),
        record_type: Some(record.record_type.as_str().to_string()),
        state: Some(state_for_record(record)),
        source_path: record
            .metadata
            .get("source_path")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        summary: Some(format!(
            "{}:{}",
            record.record_type.as_str(),
            state_for_record(record)
        )),
        conversation_id: provenance.as_ref().and_then(|p| p.conversation_id.clone()),
        conversation_title: provenance
            .as_ref()
            .and_then(|p| p.conversation_title.clone()),
        message_id: provenance.as_ref().and_then(|p| p.message_id.clone()),
        turn_index: provenance.and_then(|p| p.turn_index),
    }
}

#[derive(Default)]
struct ImportedChatgptProvenance {
    conversation_id: Option<String>,
    conversation_title: Option<String>,
    message_id: Option<String>,
    turn_index: Option<i64>,
}

impl ImportedChatgptProvenance {
    fn source_path(&self) -> Option<String> {
        Some(format!(
            "chatgpt:{}:{}",
            self.conversation_id.as_deref()?,
            self.message_id.as_deref()?
        ))
    }

    fn summary(&self) -> String {
        format!(
            "imported_chat:{}",
            self.conversation_title.as_deref().unwrap_or("<untitled>")
        )
    }
}

fn imported_chatgpt_provenance(metadata: &serde_json::Value) -> Option<ImportedChatgptProvenance> {
    let imported = metadata.get("origin").and_then(|value| value.as_str())
        == Some("chatgpt-export")
        || metadata.get("source").and_then(|value| value.as_str()) == Some("chatgpt-export");
    imported.then(|| ImportedChatgptProvenance {
        conversation_id: metadata
            .get("conversation_id")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        conversation_title: metadata
            .get("title")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        message_id: metadata
            .get("message_id")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        turn_index: metadata.get("turn_index").and_then(|value| value.as_i64()),
    })
}

fn observations_from_candidates(candidates: &[DreamCandidate]) -> Vec<DreamObservation> {
    candidates.iter().map(observation_from_candidate).collect()
}

fn markers_from_candidates(candidates: &[DreamCandidate], as_of: &str) -> Vec<DreamObservation> {
    candidates
        .iter()
        .filter_map(|candidate| marker_from_candidate(candidate, as_of))
        .collect()
}

fn observation_from_candidate(candidate: &DreamCandidate) -> DreamObservation {
    let id = stable_observation_id(candidate);
    DreamObservation {
        id: id.clone(),
        key: id,
        kind: "dream_observation".to_string(),
        marker_kind: None,
        marker_type: None,
        operational_valence: None,
        intensity: None,
        decayed_intensity: None,
        confidence_delta: None,
        decay_half_life_days: None,
        category: candidate.candidate_state.clone(),
        subject_key: candidate.subject_key.clone(),
        summary: ledger_safe_summary(&candidate.content),
        content: candidate.content.clone(),
        confidence: candidate.confidence,
        state: candidate.state.clone(),
        trigger: None,
        trigger_json: None,
        outcome: None,
        outcome_json: None,
        recovery: None,
        recovery_json: None,
        future_guidance: None,
        evidence_refs: candidate.evidence_refs.clone(),
        retires: candidate.supersedes.clone(),
        counter_evidence_refs: Vec::new(),
        retired_at: None,
        first_seen_at: candidate.first_seen_at.clone(),
        last_seen_at: candidate.last_seen_at.clone(),
        authority: "recall_not_authority".to_string(),
        policy: candidate.policy.clone(),
        apply_eligible: candidate.apply_eligible,
    }
}

fn marker_from_candidate(candidate: &DreamCandidate, as_of: &str) -> Option<DreamObservation> {
    let marker_kind = marker_kind_for_candidate(candidate)?;
    let id = stable_marker_id(candidate, marker_kind);
    let (trigger, outcome, recovery, future_guidance) = marker_details(marker_kind, candidate);
    let valence = MarkerValence::for_kind(marker_kind);
    let decayed_intensity = decayed_intensity(
        valence.intensity,
        valence.decay_half_life_days,
        &candidate.first_seen_at,
        as_of,
    );
    let counter_evidence_refs = if valence.operational_valence == "positive" {
        candidate.retires.clone()
    } else {
        Vec::new()
    };
    Some(DreamObservation {
        id: id.clone(),
        key: id,
        kind: "dream_observation".to_string(),
        marker_kind: Some(marker_kind.as_str().to_string()),
        marker_type: Some(valence.marker_type.to_string()),
        operational_valence: Some(valence.operational_valence.to_string()),
        intensity: Some(valence.intensity),
        decayed_intensity: Some(decayed_intensity),
        confidence_delta: Some(valence.confidence_delta),
        decay_half_life_days: Some(valence.decay_half_life_days),
        category: candidate.candidate_state.clone(),
        subject_key: candidate.subject_key.clone(),
        summary: ledger_safe_summary(&trigger),
        content: candidate.content.clone(),
        confidence: candidate.confidence,
        state: candidate.state.clone(),
        trigger: Some(trigger),
        trigger_json: Some(json!({
            "summary": ledger_safe_summary(&candidate.content),
            "subject_key": candidate.subject_key,
            "evidence_count": candidate.evidence_count,
        })),
        outcome: Some(outcome),
        outcome_json: Some(json!({
            "state": candidate.state,
            "candidate_state": candidate.candidate_state,
            "confidence": candidate.confidence,
        })),
        recovery: Some(recovery),
        recovery_json: Some(json!({
            "historical_reason": candidate.historical_reason,
            "promotion_reason": candidate.promotion_reason,
        })),
        future_guidance: Some(future_guidance),
        evidence_refs: candidate.evidence_refs.clone(),
        retires: candidate.retires.clone(),
        counter_evidence_refs,
        retired_at: None,
        first_seen_at: candidate.first_seen_at.clone(),
        last_seen_at: candidate.last_seen_at.clone(),
        authority: "recall_not_authority".to_string(),
        policy: candidate.policy.clone(),
        apply_eligible: candidate.apply_eligible,
    })
}

fn decayed_intensity(
    intensity: f64,
    half_life_days: f64,
    first_seen_at: &str,
    last_seen_at: &str,
) -> f64 {
    let elapsed_days = match (
        OffsetDateTime::parse(first_seen_at, &Rfc3339),
        OffsetDateTime::parse(last_seen_at, &Rfc3339),
    ) {
        (Ok(first), Ok(last)) => (last - first).whole_days().max(0) as f64,
        _ => 0.0,
    };
    let decayed = if half_life_days > 0.0 {
        intensity * 0.5_f64.powf(elapsed_days / half_life_days)
    } else {
        intensity
    };
    (decayed * 1000.0).round() / 1000.0
}

fn stable_observation_id(candidate: &DreamCandidate) -> String {
    ids::sha256_hex(
        format!(
            "dream_observation:{}:{}:{}:{}:{}:{}",
            candidate.subject_key,
            candidate.action,
            candidate.proposed_type,
            candidate.first_seen_at,
            candidate.last_seen_at,
            candidate.evidence_ids.join(",")
        )
        .as_bytes(),
    )
}

fn stable_marker_id(candidate: &DreamCandidate, kind: MarkerKind) -> String {
    ids::sha256_hex(
        format!(
            "dream_marker:{}:{}:{}:{}:{}:{}:{}",
            kind.as_str(),
            candidate.subject_key,
            candidate.action,
            candidate.proposed_type,
            candidate.first_seen_at,
            candidate.last_seen_at,
            candidate.evidence_ids.join(","),
        )
        .as_bytes(),
    )
}

fn marker_kind_for_candidate(candidate: &DreamCandidate) -> Option<MarkerKind> {
    let content = candidate.content.to_ascii_lowercase();
    if has_explicit_surprise_language(&content) || has_correction_with_surprise_language(&content) {
        Some(MarkerKind::Surprise)
    } else if contains_any(
        &content,
        &[
            "battle scar",
            "battle_scar",
            "failed",
            "failure",
            "broken",
            "broke",
        ],
    ) && contains_any(
        &content,
        &[
            "recover",
            "recovered",
            "recovery",
            "retry",
            "fallback",
            "resume",
            "backoff",
            "unblock",
            "switching",
        ],
    ) {
        Some(MarkerKind::BattleScar)
    } else if contains_any(
        &content,
        &[
            "confidence delta",
            "confidence_delta",
            "more confident",
            "less confident",
            "confidence increased",
            "confidence dropped",
        ],
    ) {
        Some(MarkerKind::ConfidenceDelta)
    } else if contains_any(
        &content,
        &[
            "comfort path",
            "comfort_path",
            "known good",
            "known-good",
            "default path",
            "preferred path",
            "go-to",
            "repeatable",
        ],
    ) || matches!(
        candidate.promotion_reason.as_str(),
        "repeated_user_steering" | "user_adopted_assistant_proposal"
    ) || repeated_smooth_success(candidate, &content)
    {
        Some(MarkerKind::ComfortPath)
    } else if contains_any(
        &content,
        &[
            "recovery pattern",
            "recovery_pattern",
            "recover",
            "recovered",
            "retry",
            "fallback",
            "resume",
            "backoff",
            "unblock",
        ],
    ) {
        Some(MarkerKind::RecoveryPattern)
    } else {
        None
    }
}

fn repeated_smooth_success(candidate: &DreamCandidate, content: &str) -> bool {
    candidate.evidence_count >= 2
        && contains_any(
            content,
            &[
                "passed cleanly",
                "worked smoothly",
                "stable path",
                "repeatable success",
                "smooth success",
                "green twice",
            ],
        )
}

fn has_explicit_surprise_language(content: &str) -> bool {
    contains_any(
        content,
        &[
            "surprise",
            "surprising",
            "unexpected",
            "counterintuitive",
            "turns out",
            "didn't expect",
            "unexpectedly",
        ],
    )
}

fn has_correction_with_surprise_language(content: &str) -> bool {
    contains_any(content, &["actually", "correction", "corrected", "instead"])
        && contains_any(
            content,
            &[
                "surprise",
                "surprising",
                "unexpected",
                "counterintuitive",
                "turns out",
                "didn't expect",
                "unexpectedly",
            ],
        )
}

fn marker_details(
    kind: MarkerKind,
    candidate: &DreamCandidate,
) -> (String, String, String, String) {
    let trigger = ledger_safe_summary(&candidate.content);
    match kind {
        MarkerKind::BattleScar => (
            format!("Battle scar trigger: {trigger}"),
            "This records the failure path that left a scar.".to_string(),
            candidate.historical_reason.clone().unwrap_or_else(|| {
                "Recovered by the fallback path recorded in the ledger.".to_string()
            }),
            "Keep the fallback path handy and document the failure mode.".to_string(),
        ),
        MarkerKind::ComfortPath => (
            format!("Comfort path: {trigger}"),
            "This is the known-good path that keeps working.".to_string(),
            "No special recovery required.".to_string(),
            "Use this path by default unless fresher evidence says otherwise.".to_string(),
        ),
        MarkerKind::Surprise => (
            format!("Surprise: {trigger}"),
            "The unexpected result was useful enough to keep.".to_string(),
            "Recheck if the surprise repeats under new conditions.".to_string(),
            "Treat this as a caveat and validate before depending on it.".to_string(),
        ),
        MarkerKind::RecoveryPattern => (
            format!("Recovery pattern: {trigger}"),
            "The recovery sequence restored progress.".to_string(),
            candidate
                .historical_reason
                .clone()
                .unwrap_or_else(|| "Retry or fallback got the work unstuck.".to_string()),
            "Run the recovery sequence first when the same failure returns.".to_string(),
        ),
        MarkerKind::ConfidenceDelta => (
            format!("Confidence delta: {trigger}"),
            format!("Confidence moved to {:.2}.", candidate.confidence),
            format!(
                "The evidence mix now includes {} refs.",
                candidate.evidence_refs.len()
            ),
            "Look for the same evidence mix before changing confidence again.".to_string(),
        ),
    }
}

fn observation_metadata_json(
    observation: &DreamObservation,
    marker: Option<&DreamObservation>,
) -> Value {
    let mut value = json!({
        "id": observation.id,
        "key": observation.key,
        "kind": observation.kind,
        "category": observation.category,
        "subject_key": observation.subject_key,
        "summary": observation.summary,
        "content": observation.content,
        "confidence": observation.confidence,
        "state": observation.state,
        "authority": observation.authority,
        "policy": observation.policy,
        "apply_eligible": observation.apply_eligible,
    });
    if let Some(marker) = marker {
        value["marker_kind"] = json!(marker.marker_kind);
        value["marker_type"] = json!(marker.marker_type);
        value["operational_valence"] = json!(marker.operational_valence);
        value["intensity"] = json!(marker.intensity);
        value["decayed_intensity"] = json!(marker.decayed_intensity);
        value["confidence_delta"] = json!(marker.confidence_delta);
        value["decay_half_life_days"] = json!(marker.decay_half_life_days);
        value["trigger"] = json!(marker.trigger);
        value["trigger_json"] = json!(marker.trigger_json);
        value["outcome"] = json!(marker.outcome);
        value["outcome_json"] = json!(marker.outcome_json);
        value["recovery"] = json!(marker.recovery);
        value["recovery_json"] = json!(marker.recovery_json);
        value["future_guidance"] = json!(marker.future_guidance);
        value["counter_evidence_refs"] = json!(marker.counter_evidence_refs);
        value["retired_at"] = json!(marker.retired_at);
    }
    value
}

fn apply_eligible(
    evidence: &MemoryRecord,
    evidence_count: usize,
    assistant_evidence_count: usize,
) -> bool {
    if evidence_count > 0 && assistant_evidence_count == evidence_count {
        return false;
    }
    let origin = evidence.metadata.get("origin").and_then(|v| v.as_str());
    let artifact_kind = evidence
        .metadata
        .get("artifact_kind")
        .and_then(|v| v.as_str());
    !(origin == Some("codex-local-memory") && artifact_kind == Some("memory_summary"))
}

fn promotion_reason(
    action: &str,
    historical_reason: &Option<String>,
    threshold_reason: Option<&str>,
) -> String {
    historical_reason.clone().unwrap_or_else(|| {
        match action {
            "rewrite_historical" => "expired drift-prone memory rewritten as historical fact",
            "supersede" => "newer evidence supersedes older active memory",
            "promote" => threshold_reason.unwrap_or("deterministic promotion threshold met"),
            _ => threshold_reason.unwrap_or("dreamer candidate accepted by deterministic policy"),
        }
        .to_string()
    })
}

fn dedupe_candidates(candidates: &mut Vec<DreamCandidate>) {
    let mut seen = BTreeSet::new();
    candidates.retain(|c| {
        // Candidate equality must not erase case, punctuation, units, or
        // negation. Similarity is useful for grouping evidence, but it is not
        // an identity proof for a durable memory effect.
        let key = format!(
            "{}:{}:{}:{}:{:?}",
            c.action, c.proposed_type, c.subject_key, c.content, c.supersedes
        );
        seen.insert(key)
    });
}

fn attach_counter_evidence_retires(
    params: &DreamParams,
    records: &[MemoryRecord],
    candidates: &mut [DreamCandidate],
) -> Result<()> {
    check_deadline(params)?;
    for candidate in candidates {
        check_deadline(params)?;
        let Some(kind) = marker_kind_for_candidate(candidate) else {
            continue;
        };
        let valence = MarkerValence::for_kind(kind);
        if valence.operational_valence != "positive" {
            continue;
        }
        for record in records {
            check_deadline(params)?;
            if candidate.supersedes.contains(&record.id) {
                continue;
            }
            if marker_operational_valence(record) != Some("negative") {
                continue;
            }
            if marker_retired(record) {
                continue;
            }
            if same_counter_evidence_subject(candidate, record) {
                candidate.supersedes.push(record.id.clone());
                candidate.retires.push(record.id.clone());
            }
        }
        candidate.supersedes.sort();
        candidate.supersedes.dedup();
        candidate.retires.sort();
        candidate.retires.dedup();
    }
    Ok(())
}

fn marker_operational_valence(record: &MemoryRecord) -> Option<&str> {
    record
        .metadata
        .get("marker")
        .and_then(|marker| marker.get("operational_valence"))
        .and_then(Value::as_str)
}

fn marker_retired(record: &MemoryRecord) -> bool {
    record
        .metadata
        .get("marker")
        .and_then(|marker| marker.get("retired_at"))
        .is_some_and(|value| !value.is_null())
}

fn same_counter_evidence_subject(candidate: &DreamCandidate, record: &MemoryRecord) -> bool {
    let record_subject = record
        .metadata
        .get("subject_key")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| subject_key_for_record(record));
    candidate.subject_key == record_subject
        || token_overlap(&candidate.subject_key, &record_subject) >= 2
        || token_overlap(&candidate.content, &record.content) >= 2
}

fn token_overlap(left: &str, right: &str) -> usize {
    let left = normalized_subject_tokens(left);
    let right = normalized_subject_tokens(right);
    left.intersection(&right).count()
}

fn normalized_subject_tokens(value: &str) -> BTreeSet<String> {
    normalize(value)
        .split_whitespace()
        .filter(|token| token.len() > 2 && !SUBJECT_NOISE_WORDS.contains(token))
        .map(str::to_string)
        .collect()
}

pub fn is_drift_prone(content: &str) -> bool {
    RELATIVE_TIME.is_match(content)
}

fn state_for(content: &str) -> String {
    let lower = content.to_ascii_lowercase();
    if contains_any(
        &lower,
        &[
            "completed",
            "done",
            "fixed",
            "implemented",
            "merged",
            "deployed",
            "shipped",
            "resolved",
            "no longer",
        ],
    ) {
        "completed".to_string()
    } else if contains_any(&lower, &["blocked", "stuck", "waiting on", "failing"]) {
        "blocked".to_string()
    } else if contains_any(
        &lower,
        &[
            "planned",
            "planning to",
            "going to",
            "will ",
            "todo",
            "next step",
        ],
    ) {
        "planned".to_string()
    } else {
        "active".to_string()
    }
}

fn state_for_record(record: &MemoryRecord) -> String {
    record
        .metadata
        .get("state")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| state_for(&record.content))
}

fn supersedes(newer: &MemoryRecord, older: &MemoryRecord, newer_state: &str) -> bool {
    if !same_subject(newer, older) {
        return false;
    }
    let old_state = state_for_record(older);
    let old_lower = older.content.to_ascii_lowercase();
    let new_lower = newer.content.to_ascii_lowercase();
    let old_unsettled = matches!(old_state.as_str(), "planned" | "blocked" | "active")
        || (old_state != "completed"
            && contains_any(
                &old_lower,
                &["tbd", "evaluating", "not decided", "will ", "planned"],
            ));
    let new_settled = newer_state == "completed"
        || contains_any(
            &new_lower,
            &[
                "uses ",
                "decided",
                "no longer",
                "implemented",
                "fixed",
                "merged",
                "deployed",
            ],
        );
    old_unsettled && new_settled
}

fn same_boundary(a: &MemoryRecord, b: &MemoryRecord) -> bool {
    a.profile_id == b.profile_id && a.workspace_id == b.workspace_id && a.repo_id == b.repo_id
}

fn valid_until_for(record: &MemoryRecord) -> Option<String> {
    record
        .metadata
        .get("valid_until")
        .or_else(|| record.metadata.get("expires_at"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| infer_valid_until(&record.content, &record.created_at))
}

fn infer_valid_until(content: &str, created_at: &str) -> Option<String> {
    if !is_drift_prone(content) {
        return None;
    }
    let lower = content.to_ascii_lowercase();
    let base = parse_time(created_at)?;
    let days = if lower.contains("tomorrow") || lower.contains("tonight") {
        2
    } else if lower.contains("this week") || lower.contains("this weekend") {
        8
    } else if lower.contains("next week") {
        15
    } else {
        7
    };
    Some(format_time(base + Duration::days(days)))
}

fn subject_key(content: &str) -> String {
    let terms = subject_terms(content);
    if terms.is_empty() {
        normalize(content).chars().take(32).collect()
    } else {
        terms.into_iter().take(3).collect::<Vec<_>>().join("-")
    }
}

fn subject_key_for_record(record: &MemoryRecord) -> String {
    record
        .metadata
        .get("subject_key")
        .and_then(|value| value.as_str())
        .filter(|subject_key| !subject_key.is_empty())
        .map(|subject_key| subject_key.to_string())
        .unwrap_or_else(|| subject_key(&record.content))
}

fn subject_terms(content: &str) -> Vec<String> {
    let mut terms = tokens(content)
        .into_iter()
        .filter(|t| !SUBJECT_NOISE_WORDS.contains(&t.as_str()))
        .collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    terms
}

fn same_subject(a: &MemoryRecord, b: &MemoryRecord) -> bool {
    let a_subject_key = subject_key_for_record(a);
    let b_subject_key = subject_key_for_record(b);
    if !a_subject_key.is_empty() && !b_subject_key.is_empty() && a_subject_key == b_subject_key {
        return true;
    }

    let a_terms = subject_terms(&a.content);
    let b_terms = subject_terms(&b.content);
    if a_terms.is_empty() || b_terms.is_empty() {
        return false;
    }
    if subject_key(&a.content) == subject_key(&b.content) {
        return true;
    }

    let a_terms = a_terms.into_iter().collect::<BTreeSet<_>>();
    let b_terms = b_terms.into_iter().collect::<BTreeSet<_>>();
    let shared = a_terms.intersection(&b_terms).collect::<Vec<_>>();
    let meaningful_shared = shared
        .iter()
        .filter(|term| !GENERIC_SHARED_TERMS.contains(&term.as_str()))
        .count();
    if meaningful_shared >= 2 {
        return true;
    }
    if shared.len() == 1 && shared[0].as_str() == "cargo" && command_phrase_bridge(a, b) {
        return true;
    }
    if shared.iter().any(|term| term.as_str() == "storage") {
        return storage_bridge(&a_terms, &b_terms);
    }
    false
}

fn command_phrase_bridge(a: &MemoryRecord, b: &MemoryRecord) -> bool {
    let a = normalize(&a.content);
    let b = normalize(&b.content);
    COMMAND_PHRASE_HINTS
        .iter()
        .any(|phrase| a.contains(phrase) && b.contains(phrase))
}

fn storage_bridge(a_terms: &BTreeSet<String>, b_terms: &BTreeSet<String>) -> bool {
    let a_backend = a_terms.contains("backend");
    let b_backend = b_terms.contains("backend");
    let a_tech = contains_any_term(a_terms, STORAGE_TECH_HINTS);
    let b_tech = contains_any_term(b_terms, STORAGE_TECH_HINTS);
    (a_backend && b_tech) || (b_backend && a_tech)
}

fn contains_any_term(terms: &BTreeSet<String>, needles: &[&str]) -> bool {
    needles.iter().any(|needle| terms.contains(*needle))
}

const STORAGE_TECH_HINTS: &[&str] = &[
    "api", "cargo", "command", "commands", "key", "repo", "rusqlite", "script", "sqlite", "test",
    "tests", "tool", "tools", "fts5", "sqlite3", "bundle", "bundled",
];

const GENERIC_SHARED_TERMS: &[&str] = &["storage", "sync"];

const COMMAND_PHRASE_HINTS: &[&str] = &["cargo test"];

fn tokens(content: &str) -> Vec<String> {
    normalize(content)
        .split_whitespace()
        .filter(|t| t.len() > 2)
        .map(|t| t.to_string())
        .collect()
}

fn normalize(content: &str) -> String {
    content
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn is_after(a: &str, b: &str) -> bool {
    match (parse_time(a), parse_time(b)) {
        (Some(a), Some(b)) => a > b,
        _ => a > b,
    }
}

fn parse_time(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn format_time(value: OffsetDateTime) -> String {
    value
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn check_deadline(params: &DreamParams) -> Result<()> {
    if params
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(crate::error::Error::internal(
            "dream job exceeded max_runtime_seconds",
        ));
    }
    Ok(())
}

fn date_part(value: &str) -> &str {
    value.split('T').next().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate_for_dedup(content: &str) -> DreamCandidate {
        DreamCandidate {
            action: "promote".to_string(),
            proposed_type: "command".to_string(),
            content: content.to_string(),
            confidence: 0.8,
            state: "active".to_string(),
            drift_prone: false,
            expires_at: None,
            valid_until: None,
            historical_reason: None,
            supersedes: vec![],
            policy: "accept".to_string(),
            candidate_state: "accepted".to_string(),
            subject_key: "repo".to_string(),
            threshold_reason: "fixture".to_string(),
            evidence_weight: 1.0,
            evidence_classes: vec!["user_visible_turn".to_string()],
            evidence_ids: vec!["source".to_string()],
            evidence_refs: vec![],
            retires: vec![],
            evidence_count: 1,
            user_evidence_count: 1,
            assistant_evidence_count: 0,
            first_seen_at: "2026-09-11T00:00:00Z".to_string(),
            last_seen_at: "2026-09-11T00:00:00Z".to_string(),
            promotion_reason: "fixture".to_string(),
            apply_eligible: true,
            provenance: None,
        }
    }

    #[test]
    fn candidate_dedup_preserves_case_and_punctuation_meaning() {
        let mut candidates = vec![
            candidate_for_dedup("git branch -d feature"),
            candidate_for_dedup("git branch -D feature"),
            candidate_for_dedup("/srv/Alpha uses 1 GiB"),
            candidate_for_dedup("/srv/alpha uses 1024 MiB"),
        ];

        dedupe_candidates(&mut candidates);

        assert_eq!(candidates.len(), 4);
    }

    #[test]
    fn attach_counter_evidence_retires_returns_timeout_for_expired_deadline() {
        let params = DreamParams {
            profile: Profile::Personal,
            workspace: "ws",
            repo_id: None,
            mode: "preview",
            now: "2030-01-01T00:00:00Z",
            source_window_end: None,
            recency_cutoff: None,
            include_archived_sources: false,
            max_records: 0,
            max_candidates: None,
            patch_run_id: None,
            deadline: Some(
                Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .expect("instant subtraction should succeed"),
            ),
        };
        let mut candidates = Vec::<DreamCandidate>::new();

        let error = attach_counter_evidence_retires(&params, &[], &mut candidates)
            .expect_err("expired post-processing deadline should return an error");

        assert_eq!(error.message, "dream job exceeded max_runtime_seconds");
    }

    #[test]
    fn scheduler_memory_record_frontier_hydration_uses_filtered_snapshot() {
        let temp = tempfile::tempdir().expect("temporary database directory");
        let db_path = temp.path().join("memory-record-frontier-snapshot.db");
        let store = Store::open(&db_path).expect("store");
        let writer = Store::open(&db_path).expect("independent writer pool");
        let content = "Preference: content from the captured scheduler snapshot";
        let classification = policy::classify(content, Profile::Personal, false);
        let content_hash = ids::exact_content_hash(
            Profile::Personal.as_str(),
            "workspace",
            None,
            classification.record_type.as_str(),
            classification.scope.as_str(),
            content,
        );
        let id = match store
            .upsert_record(&NewRecord {
                profile_id: Profile::Personal.as_str().into(),
                workspace_id: "workspace".into(),
                repo_id: None,
                subject_id: None,
                episode_id: None,
                scope: classification.scope,
                record_type: classification.record_type,
                content: content.into(),
                related_files: classification.related_files,
                tags: classification.tags,
                sensitivity: classification.sensitivity,
                portability: classification.portability,
                confidence: classification.confidence,
                source_ids: vec![],
                content_hash,
                supersedes: vec![],
                metadata: json!({"origin": "fixture"}),
            })
            .expect("insert synthetic record")
        {
            UpsertOutcome::Created(id) | UpsertOutcome::Skipped(id) => id,
        };

        let records = query_memory_records_with_frontier_after_materialization(
            &store,
            Profile::Personal.as_str(),
            "workspace",
            None,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            10,
            false,
            None,
            || {
                writer
                    .transaction_immediate(|tx| {
                        tx.execute(
                            "UPDATE memory_records SET content = ?1, updated_at = ?2 WHERE id = ?3",
                            rusqlite::params![
                                "Preference: content updated after frontier selection",
                                "2030-01-01T00:00:00Z",
                                id,
                            ],
                        )?;
                        Ok(())
                    })
                    .expect("concurrent synthetic record update");
            },
        )
        .expect("read memory records at the scheduler frontier");

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, id);
        assert_eq!(records[0].content, content);
    }
}
