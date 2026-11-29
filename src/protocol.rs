//! Wire protocol types: the typed request/response structs and the common
//! response envelope (SPEC §5, §6). These mirror the HTTP JSON contract that
//! the Codex runtime calls.

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::domain::Episode;
use crate::domain::RepoIdentity;
use crate::domain::Subject;
use crate::error::Error;

// ---------------------------------------------------------------------------
// Common envelope (SPEC §5.5)
// ---------------------------------------------------------------------------

/// Provider identity attached to responses where useful.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderTag {
    pub name: String,
    pub version: String,
}

/// The structured error body inside an envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl From<&Error> for ErrorBody {
    fn from(err: &Error) -> Self {
        ErrorBody {
            code: err.code.as_str().to_string(),
            message: err.message.clone(),
        }
    }
}

/// The universal response envelope (SPEC §5.5). `data` is present on success,
/// `error` on failure; `warnings` may accompany either.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<T: Serialize> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    pub warnings: Vec<String>,
    pub request_id: String,
    pub provider: ProviderTag,
}

impl<T: Serialize> Envelope<T> {
    pub fn success(
        data: T,
        warnings: Vec<String>,
        request_id: String,
        provider: ProviderTag,
    ) -> Self {
        Envelope {
            ok: true,
            data: Some(data),
            error: None,
            warnings,
            request_id,
            provider,
        }
    }
}

// ---------------------------------------------------------------------------
// Status (SPEC §6.1)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStatus {
    pub kind: String,
    pub path: String,
    pub writable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalImportStatus {
    /// `unknown` | `not_found` | `unsynced` | `synced` | `error`
    pub status: String,
    pub last_preview_at: Option<String>,
    pub last_apply_at: Option<String>,
    pub unsynced_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdjacentOwnershipStatus {
    pub owner: String,
    pub memoryd_endpoint: String,
    pub conflict_with_memoryd: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdjacentRuntimeStatus {
    pub status: String,
    pub configured: bool,
    pub name: String,
    pub url: Option<String>,
    pub reachable: Option<bool>,
    pub ownership: AdjacentOwnershipStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub provider_name: String,
    pub provider_version: String,
    pub api_version: String,
    pub storage_schema_version: i64,
    /// `ok` | `degraded` | `unavailable` | `local_only` | `auth_required` | `auth_missing`
    pub status: String,
    pub storage: StorageStatus,
    pub active_profiles: Vec<String>,
    pub active_workspaces: Vec<String>,
    pub last_sync: Option<String>,
    pub last_dream: Option<DreamRunStatus>,
    pub dream_worker: DreamWorkerStatus,
    pub pending_writes: i64,
    pub local_import: LocalImportStatus,
    pub adjacent_runtime: AdjacentRuntimeStatus,
    pub features: Value,
    pub degraded_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamRunStatus {
    pub run_id: String,
    pub profile: String,
    pub workspace: String,
    pub repo_id: Option<String>,
    pub mode: String,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub source_window_start: Option<String>,
    pub source_window_end: Option<String>,
    pub created: i64,
    pub archived: i64,
    pub rejected: i64,
    pub error_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduledDreamStatus {
    pub enabled: bool,
    pub last_run_at: Option<String>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_run_id: Option<String>,
    pub last_watermark: Option<String>,
    pub next_eligible_run: Option<String>,
    pub degraded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamWorkerLimits {
    pub interval_seconds: u64,
    pub idle_window_seconds: i64,
    pub min_session_age_seconds: i64,
    pub min_turn_count: usize,
    pub max_batch_size: usize,
    pub max_candidates: usize,
    pub max_runtime_seconds: u64,
    pub max_input_tokens: usize,
    pub max_output_tokens: usize,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_provider_calls: usize,
    pub max_retries: usize,
    pub max_cost_micros: u64,
    pub daily_cost_ceiling_micros: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamWorkerStatus {
    pub enabled: bool,
    pub mode: String,
    pub configured: bool,
    pub active: bool,
    pub preview_only: bool,
    pub automatic_apply: bool,
    pub local_provider_configured: bool,
    pub local_provider_ready: bool,
    pub provider_configured: bool,
    pub provider_ready: bool,
    pub paid_provider_configured: bool,
    pub paid_provider_ready: bool,
    pub last_run_at: Option<String>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_run_id: Option<String>,
    pub last_watermark: Option<String>,
    pub next_eligible_run: Option<String>,
    pub limits: DreamWorkerLimits,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DreamJobBudget {
    pub max_runtime_seconds: u64,
    pub max_input_records: usize,
    pub max_candidates: usize,
    #[serde(default)]
    pub max_input_tokens: usize,
    #[serde(default)]
    pub max_output_tokens: usize,
    #[serde(default)]
    pub max_input_bytes: usize,
    #[serde(default)]
    pub max_output_bytes: usize,
    #[serde(default)]
    pub max_provider_calls: usize,
    #[serde(default)]
    pub max_retries: usize,
    #[serde(default)]
    pub max_cost_micros: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_cost_ceiling_micros: Option<u64>,
}

impl Default for DreamJobBudget {
    fn default() -> Self {
        Self {
            max_runtime_seconds: 30,
            max_input_records: 500,
            max_candidates: 50,
            max_input_tokens: 0,
            max_output_tokens: 0,
            max_input_bytes: 0,
            max_output_bytes: 0,
            max_provider_calls: 0,
            max_retries: 0,
            max_cost_micros: 0,
            daily_cost_ceiling_micros: None,
        }
    }
}

/// Reviewed adapters are the only model-backed execution boundary. The
/// deterministic adapter never performs network or subprocess work.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DreamProviderAdapter {
    Deterministic,
    LocalModel,
    Provider,
    Command,
}

impl Default for DreamProviderAdapter {
    fn default() -> Self {
        Self::Deterministic
    }
}

impl DreamProviderAdapter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::LocalModel => "local-model",
            Self::Provider => "provider",
            Self::Command => "command",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "deterministic" => Some(Self::Deterministic),
            "local-model" | "local" => Some(Self::LocalModel),
            "provider" | "remote-provider" => Some(Self::Provider),
            "command" | "native-command" => Some(Self::Command),
            _ => None,
        }
    }

    pub fn is_model_backed(self) -> bool {
        !matches!(self, Self::Deterministic)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DreamProviderCommand {
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct DreamJobProvider {
    /// The reviewed adapter name. `command` is retained only for backwards
    /// compatibility with deterministic job records and is never executed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "mode",
        alias = "type"
    )]
    pub adapter: Option<DreamProviderAdapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<DreamProviderCommand>,
}

// ---------------------------------------------------------------------------
// Recall (SPEC §6.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RecallRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    #[serde(default)]
    pub session: Option<Value>,
    pub query: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default)]
    pub pack_mode: Option<String>,
    #[serde(default)]
    pub include_types: Vec<String>,
    #[serde(default)]
    pub exclude_types: Vec<String>,
    #[serde(default)]
    pub recency_days: Option<i64>,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub include_history: bool,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallFact {
    pub id: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub scope: String,
    pub content: String,
    pub confidence: f64,
    pub repo_id: Option<String>,
    pub related_files: Vec<String>,
    pub updated_at: String,
    pub stale: bool,
    pub policy: RecallFactPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallFreshness {
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallProvenance {
    pub profile_id: String,
    pub workspace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_risk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_score: Option<f64>,
    /// Origin metadata for records whose provenance is not an external source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallFactPolicy {
    pub rank: usize,
    pub freshness: RecallFreshness,
    pub provenance: RecallProvenance,
    pub admission: RecallAdmission,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranking_signals: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallAdmission {
    pub decision: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallWithheld {
    pub reason: String,
    pub count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallPolicy {
    pub authority: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admission_gates: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranking_signals: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallPack {
    pub mode: String,
    pub template: String,
    pub template_budget_tokens: usize,
    pub max_tokens: usize,
    pub used_tokens: usize,
    pub candidate_count: usize,
    pub admitted_count: usize,
    pub withheld_count: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallCheckpoint {
    pub id: String,
    pub summary: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub next_steps: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Citation {
    pub memory_id: String,
    pub source_id: Option<String>,
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResponse {
    pub summary: Option<String>,
    pub facts: Vec<RecallFact>,
    pub checkpoints: Vec<RecallCheckpoint>,
    pub citations: Vec<Citation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<RecallWithheld>,
    pub truncated: bool,
    /// Always true: provider context is recall, not authority (SPEC §10.4).
    pub authority: String,
    pub policy: RecallPolicy,
    pub pack: RecallPack,
}

// ---------------------------------------------------------------------------
// Search (SPEC §6.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SearchRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub query: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(rename = "type", default)]
    pub record_type: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchMatch {
    pub id: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub scope: String,
    pub content: String,
    pub confidence: f64,
    pub workspace_id: String,
    pub repo_id: Option<String>,
    pub tags: Vec<String>,
    pub archived: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub matches: Vec<SearchMatch>,
    pub next_cursor: Option<String>,
}

// ---------------------------------------------------------------------------
// Card snapshots (deterministic generated views)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CardShowRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    /// `subject_summary` | `workspace_summary` | `active_preferences` | `open_questions` | `recent_scars` | `procedures_index`.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Optional for workspace summaries.
    #[serde(default)]
    pub subject_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CardRecordView {
    pub id: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub scope: String,
    pub content: String,
    pub confidence: f64,
    pub updated_at: String,
    pub freshness: RecallFreshness,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub related_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub source_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CardShowResponse {
    pub card_type: String,
    pub scope: String,
    pub profile: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    /// Deterministic snapshot generation timestamp.
    pub generated_at: String,
    /// Deterministic freshness marker (`empty_snapshot`, `stable`).
    pub freshness: String,
    pub content_hash: String,
    pub build_spec_version: String,
    pub authority: String,
    pub records: Vec<CardRecordView>,
}

// ---------------------------------------------------------------------------
// Procedures (reviewable procedural memory substrate)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct ProceduresPreviewRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub subject_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcedureCandidate {
    pub candidate_id: String,
    pub profile: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    pub name: String,
    pub activation_query: String,
    pub steps: String,
    pub guardrails: String,
    pub termination_condition: String,
    pub source_episode_ids: Vec<String>,
    pub confidence: f64,
    pub state: String,
    pub reasons: Vec<String>,
    /// Phrases on which this procedure must NOT activate (false-activation guard).
    #[serde(default)]
    pub negative_examples: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProceduresPreviewResponse {
    pub authority: String,
    pub candidates: Vec<ProcedureCandidate>,
    pub rejected: Vec<ProcedureCandidate>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProceduresApplyRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub candidates: Vec<ProcedureCandidate>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcedurePolicy {
    pub authority: String,
    pub admission: String,
    pub provenance: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcedureView {
    pub id: String,
    pub source_candidate_id: String,
    pub profile: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    pub name: String,
    pub activation_query: String,
    pub steps: String,
    pub guardrails: String,
    pub termination_condition: String,
    pub source_episode_ids: Vec<String>,
    pub confidence: f64,
    pub state: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<String>,
    /// Monotonic version (bumped on supersession).
    pub version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_seen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_validated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    pub counter_evidence_count: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative_examples: Vec<String>,
    pub policy: ProcedurePolicy,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProceduresApplyResponse {
    pub authority: String,
    pub applied: Vec<ProcedureView>,
    pub rejected: Vec<ProcedureCandidate>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProceduresRecallRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub subject_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_retired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProceduresRecallResponse {
    pub authority: String,
    pub procedures: Vec<ProcedureView>,
}

// ---------------------------------------------------------------------------
// Adapter generated views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AdapterExportRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    pub target: String,
    #[serde(default)]
    pub subject_id: Option<String>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterBudget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    pub rendered_bytes: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterContextPackBudget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    pub rendered_bytes: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterContextPackRecord {
    #[serde(rename = "type")]
    pub record_type: String,
    pub scope: String,
    pub content: String,
    pub confidence: f64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterContextPack {
    pub target: String,
    pub template: String,
    pub adapter_version: String,
    pub authority: String,
    pub profile: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub card_type: String,
    pub generated_at: String,
    pub freshness: String,
    pub budget: AdapterContextPackBudget,
    pub source_ids: Vec<String>,
    pub records: Vec<AdapterContextPackRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterExportResponse {
    pub target: String,
    pub adapter_version: String,
    pub profile: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub generated_at: String,
    pub authority: String,
    pub source_card_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_ids: Vec<String>,
    pub content_hash: String,
    pub budget: AdapterBudget,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_pack: Option<AdapterContextPack>,
    pub markdown: String,
}

// ---------------------------------------------------------------------------
// Turns (SPEC §6.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct TurnMessage {
    pub actor: String,
    pub content: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TurnSession {
    pub id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TurnsRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub session: Option<TurnSession>,
    pub messages: Option<Vec<TurnMessage>>,
    #[serde(default)]
    pub write_policy: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Rejection {
    pub index: Option<usize>,
    pub reason: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnsResponse {
    pub accepted: usize,
    pub rejected: usize,
    pub rejections: Vec<Rejection>,
    pub source_ids: Vec<String>,
    pub derived_record_ids: Vec<String>,
}

// ---------------------------------------------------------------------------
// Conclusions (SPEC §6.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConclusionsRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub target: Option<String>,
    pub conclusions: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: Option<Value>,
    #[serde(rename = "type", default)]
    pub record_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConclusionRejection {
    pub content: String,
    pub reason: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConclusionsResponse {
    pub created: Vec<String>,
    pub record_ids: Vec<String>,
    pub rejected: Vec<ConclusionRejection>,
}

// ---------------------------------------------------------------------------
// Subjects and episodes (agent-agnostic substrate)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct SubjectCreateRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub subject_key: Option<String>,
    pub kind: Option<String>,
    pub display_name: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubjectCreateResponse {
    pub subject: Subject,
    pub created: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubjectListRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubjectListResponse {
    pub subjects: Vec<Subject>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubjectGetRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubjectGetResponse {
    pub subject: Subject,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EpisodeCreateRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub subject_id: Option<String>,
    pub source_kind: Option<String>,
    pub source_ref: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    pub summary: Option<String>,
    #[serde(default)]
    pub trust_level: Option<String>,
    #[serde(default)]
    pub source_metadata: Option<Value>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EpisodeCreateResponse {
    pub episode: Episode,
    pub created: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EpisodeListRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub subject_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EpisodeListResponse {
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EpisodeGetRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EpisodeGetResponse {
    pub episode: Episode,
}

// ---------------------------------------------------------------------------
// Checkpoints (SPEC §6 addition — see SPEC §6.9)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckpointRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    #[serde(default)]
    pub session: Option<TurnSession>,
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub next_steps: Vec<String>,
    #[serde(default)]
    pub tests_run: Vec<String>,
    #[serde(default)]
    pub tests_not_run: Vec<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    pub created_at: String,
}

// ---------------------------------------------------------------------------
// Dreamer loop (preview/apply)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DreamRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    #[serde(default)]
    pub mode: Option<String>,
    /// Deterministic clock override for evals/tests.
    #[serde(default)]
    pub now: Option<String>,
    /// Explicit incremental lower bound. Overrides the stored Dreamer watermark.
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DreamJobRunRequest {
    #[serde(default)]
    pub job_id: Option<String>,
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    #[serde(default)]
    pub now: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    /// Distinguishes an explicitly empty scheduled cutoff from an omitted one.
    #[serde(default)]
    pub since_explicit: bool,
    pub kind: String,
    #[serde(default)]
    pub mode: Option<String>,
    pub budget: DreamJobBudget,
    #[serde(default)]
    pub provider: Option<DreamJobProvider>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryPatchApplyRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub run_id: String,
    #[serde(default)]
    pub now: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryPatchExplainRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub memory_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryPatchRollbackRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub run_id: String,
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub now: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchAction {
    pub op: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub subject_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub content: String,
    pub policy_outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<DreamEvidenceSource>,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchPreviewResponse {
    pub run_id: String,
    pub profile: String,
    pub workspace: String,
    pub repo_id: Option<String>,
    pub now: String,
    pub dream: DreamResponse,
    pub actions: Vec<MemoryPatchAction>,
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchApplyResponse {
    pub requested_run_id: String,
    pub preview_run_id: String,
    pub preview: MemoryPatchPreviewResponse,
    pub applied: DreamResponse,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchExplainItem {
    pub memory_id: String,
    pub run_id: Option<String>,
    pub patch_run_id: Option<String>,
    pub policy_outcome: String,
    pub state: String,
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<DreamEvidenceSource>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchExplainResponse {
    pub profile: String,
    pub workspace: String,
    pub repo_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub items: Vec<MemoryPatchExplainItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryPatchRollbackResponse {
    pub run_id: String,
    pub mode: String,
    pub profile: String,
    pub workspace: String,
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archived: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<MemoryPatchAction>,
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamEvidenceSource {
    pub id: String,
    #[serde(skip)]
    pub root_ids: Vec<String>,
    pub kind: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing, skip_deserializing)]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_index: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamEvidenceStream {
    pub count: usize,
    pub sources: Vec<DreamEvidenceSource>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamEvidenceWindow {
    pub start: Option<String>,
    pub end: String,
    pub visible_turns: DreamEvidenceStream,
    pub conclusions: DreamEvidenceStream,
    pub checkpoints: DreamEvidenceStream,
    pub imported_memories: DreamEvidenceStream,
    pub active_memory_records: DreamEvidenceStream,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DreamProviderProvenance {
    pub schema_version: String,
    pub adapter: String,
    pub adapter_version: String,
    pub provider: String,
    pub model: String,
    pub request_hash: String,
    pub input_hash: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct DreamBudgetUsage {
    pub input_records: usize,
    pub input_tokens: usize,
    pub input_bytes: usize,
    pub output_candidates: usize,
    pub output_tokens: usize,
    pub output_bytes: usize,
    pub provider_calls: usize,
    pub retries: usize,
    pub cost_micros: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamCandidate {
    pub action: String,
    #[serde(rename = "type")]
    pub proposed_type: String,
    pub content: String,
    pub confidence: f64,
    pub state: String,
    pub drift_prone: bool,
    pub expires_at: Option<String>,
    pub valid_until: Option<String>,
    pub historical_reason: Option<String>,
    pub supersedes: Vec<String>,
    pub policy: String,
    pub candidate_state: String,
    pub subject_key: String,
    pub threshold_reason: String,
    pub evidence_weight: f64,
    pub evidence_classes: Vec<String>,
    pub evidence_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<DreamEvidenceSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retires: Vec<String>,
    pub evidence_count: usize,
    pub user_evidence_count: usize,
    pub assistant_evidence_count: usize,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub promotion_reason: String,
    #[serde(skip_serializing)]
    pub apply_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DreamProviderProvenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamObservation {
    pub id: String,
    pub key: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operational_valence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intensity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decayed_intensity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_delta: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decay_half_life_days: Option<f64>,
    pub category: String,
    pub subject_key: String,
    pub summary: String,
    pub content: String,
    pub confidence: f64,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub future_guidance: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<DreamEvidenceSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retires: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counter_evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub authority: String,
    pub policy: String,
    pub apply_eligible: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamStaleRecord {
    pub memory_id: String,
    pub drift_prone: bool,
    pub state: String,
    pub expires_at: Option<String>,
    pub valid_until: Option<String>,
    pub suggested_action: String,
    pub historical_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamRejection {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamResponse {
    pub run_id: String,
    pub mode: String,
    pub profile: String,
    pub workspace: String,
    pub repo_id: Option<String>,
    pub now: String,
    pub evidence_window: DreamEvidenceWindow,
    pub candidates: Vec<DreamCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<DreamObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<DreamObservation>,
    pub stale: Vec<DreamStaleRecord>,
    pub rejected: Vec<DreamRejection>,
    pub archived: Vec<String>,
    pub created: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consolidation_batch_id: Option<String>,
    pub authority: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DreamProviderProvenance>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DreamJobRunResponse {
    pub job_id: String,
    pub run_id: String,
    pub kind: String,
    pub mode: String,
    pub status: String,
    pub limits_hit: Vec<String>,
    pub preview: DreamResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DreamProviderProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usage: Option<DreamBudgetUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduledDreamResponse {
    pub status: String,
    pub reason: Option<String>,
    pub run: Option<DreamResponse>,
    pub watermark_before: Option<String>,
    pub watermark_after: Option<String>,
    pub limits_hit: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationReviewPreviewRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub repo_id: Option<String>,
    pub now: Option<String>,
    pub since: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationReviewGetRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub repo_id: Option<String>,
    pub batch_id: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationReviewApplyRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    pub repo_id: Option<String>,
    pub batch_id: String,
    pub digest: String,
    pub approval: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationApplyRequest {
    pub batch_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsolidationApplyResponse {
    pub batch_id: String,
    pub status: String,
    pub record_ids: Vec<String>,
    pub authority: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationUndoRequest {
    pub batch_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsolidationUndoResponse {
    pub batch_id: String,
    pub status: String,
    pub record_ids: Vec<String>,
    pub authority: String,
}

// ---------------------------------------------------------------------------
// Local Codex memory sync (SPEC §6.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SyncFile {
    pub path: String,
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub modified_at: Option<String>,
    /// Codex sends an idempotency key in metadata; accept it directly too.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SyncRequest {
    pub profile: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo: Option<RepoIdentity>,
    pub source_root: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    pub files: Option<Vec<SyncFile>>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncRejection {
    pub path: String,
    pub reason: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SyncTypeBreakdown {
    pub preference: usize,
    pub command: usize,
    pub repo_convention: usize,
    pub decision: usize,
    pub gotcha: usize,
    pub task_checkpoint: usize,
    pub other: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncCursorView {
    pub source_root: String,
    pub last_started_at: Option<String>,
    pub last_completed_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResponse {
    pub mode: String,
    pub files_scanned: usize,
    pub proposed: usize,
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    pub rejected: usize,
    pub rejections: Vec<SyncRejection>,
    pub types: SyncTypeBreakdown,
    pub warnings: Vec<String>,
    pub sync_cursor: SyncCursorView,
}

// ---------------------------------------------------------------------------
// Forget (SPEC §6.7)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct ForgetRequest {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    pub ids: Option<Vec<String>>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForgetResponse {
    pub archived: Vec<String>,
    pub deleted: Vec<String>,
    pub not_found: Vec<String>,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// Export (SPEC §6.8)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct ExportQuery {
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub repo_id: Option<String>,
    #[serde(default)]
    pub include_archived: Option<bool>,
    #[serde(default)]
    pub format: Option<String>,
    /// Optional target profile for export; work->personal is denied.
    #[serde(default)]
    pub target_profile: Option<String>,
}
