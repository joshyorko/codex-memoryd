//! Status assembly (SPEC §6.1). Builds the `/v1/status` payload from the store,
//! config, and metrics. Never exposes secrets.

use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::Duration;
use time::OffsetDateTime;

use crate::config::adjacent_runtime_conflicts;
use crate::config::parse_local_http_endpoint;
use crate::config::Config;
use crate::error::Result;
use crate::metrics::Metrics;
use crate::protocol::AdjacentOwnershipStatus;
use crate::protocol::AdjacentRuntimeStatus;
use crate::protocol::DreamRunStatus;
use crate::protocol::DreamWorkerLimits;
use crate::protocol::DreamWorkerStatus;
use crate::protocol::LocalImportStatus;
use crate::protocol::ScheduledDreamStatus;
use crate::protocol::StatusResponse;
use crate::protocol::StorageStatus;
use crate::store::Store;
use crate::store::STORAGE_SCHEMA_VERSION;
use crate::API_VERSION;
use crate::PROVIDER_NAME;
use crate::PROVIDER_VERSION;

const AUTH_MISSING_REASON: &str =
    "non-loopback bind has no built-in auth; remote /v1 exposure is unsupported";

/// Build the status response. `degraded_reasons` from the store (e.g. FTS5
/// fallback) downgrade the status to `degraded`.
pub fn build_status(store: &Store, config: &Config, metrics: &Metrics) -> Result<StatusResponse> {
    let writable = store.writable();
    let mut degraded_reasons: Vec<String> = store.degraded_reasons().to_vec();
    // Treat an operator-declared loopback-only publish (e.g. Docker
    // 127.0.0.1:8787->8787) the same as a direct loopback bind for exposure
    // reporting. The process may bind 0.0.0.0 inside a container, but the
    // reachable boundary is loopback. Opt-in via declare_loopback_publish.
    let loopback_only = config.effective_loopback_only();

    let active_profiles = store.active_profiles().unwrap_or_default();
    let active_workspaces = store.active_workspaces().unwrap_or_default();
    let last_sync = store.last_sync_completed().unwrap_or(None);
    let last_dream = store.last_dream_run().unwrap_or(None);
    let pending_writes = 0; // writes are synchronous in the MVP
    let dream_scheduler = dream_scheduler_status(store, config)?;
    let mut dream_worker = dream_worker_status(config, &dream_scheduler);
    dream_worker.automatic_apply &= !store.owner_approval_required();
    let adjacent_runtime = adjacent_runtime_status(config);

    if !writable {
        degraded_reasons.push("storage is not writable".to_string());
    } else if !loopback_only {
        degraded_reasons.push(AUTH_MISSING_REASON.to_string());
    }
    if let Some(run) = &last_dream {
        if run.status == "error" {
            degraded_reasons.push(match &run.error_summary {
                Some(summary) if !summary.is_empty() => {
                    format!("last Dreamer run failed: {summary}")
                }
                _ => "last Dreamer run failed".to_string(),
            });
        }
    }

    let status = if !writable {
        "unavailable"
    } else if !loopback_only {
        "auth_missing"
    } else if degraded_reasons.is_empty() {
        "local_only"
    } else {
        "degraded"
    };

    // Local import status: derive from sync cursor presence.
    let local_import = LocalImportStatus {
        status: if last_sync.is_some() {
            "synced".to_string()
        } else {
            "unknown".to_string()
        },
        last_preview_at: None,
        last_apply_at: last_sync.clone(),
        unsynced_count: 0,
    };

    let features = json!({
        "fts5": store.fts_enabled(),
        "search_mode": if store.fts_enabled() { "fts5" } else { "like" },
        "recall": true,
        "import_local": true,
        "search": true,
        "checkpoints": true,
        "export": true,
        "metrics": metrics.snapshot(),
        "dream_scheduler": dream_scheduler,
        "cross_profile_policy": config.cross_profile_policy,
        "max_recall_tokens": config.max_recall_tokens,
        "exposure": if loopback_only { "local_only" } else { "auth_missing" },
        "auth": "none",
        "configured_scope": {
            "profile": config.default_profile,
            "workspace": config.default_workspace,
            "available": store.workspace_exists(&config.default_profile, &config.default_workspace)?,
        },
    });

    Ok(StatusResponse {
        provider_name: PROVIDER_NAME.to_string(),
        provider_version: PROVIDER_VERSION.to_string(),
        api_version: API_VERSION.to_string(),
        storage_schema_version: STORAGE_SCHEMA_VERSION,
        status: status.to_string(),
        storage: StorageStatus {
            kind: config.storage_kind.clone(),
            path: store.path_display(),
            writable,
        },
        active_profiles,
        active_workspaces,
        last_sync,
        last_dream: last_dream.map(|run| DreamRunStatus {
            run_id: run.id,
            profile: run.profile_id,
            workspace: run.workspace_id,
            repo_id: run.repo_id,
            mode: run.mode,
            status: run.status,
            started_at: run.started_at,
            completed_at: run.completed_at,
            source_window_start: run.source_window_start,
            source_window_end: run.source_window_end,
            created: run.created_count,
            archived: run.archived_count,
            rejected: run.rejected_count,
            error_summary: run.error_summary,
        }),
        dream_worker,
        pending_writes,
        local_import,
        adjacent_runtime,
        features,
        degraded_reasons,
    })
}

fn dream_scheduler_status(store: &Store, config: &Config) -> Result<ScheduledDreamStatus> {
    let last = store.last_scheduled_dream_run()?;
    let (last_run_at, last_status, last_error, last_run_id, last_watermark) = match last {
        Some(summary) => (
            summary.completed_at.clone(),
            Some(summary.status.clone()),
            summary.error.clone(),
            Some(summary.run_id.clone()),
            summary.watermark_after.clone(),
        ),
        None => (None, None, None, None, None),
    };
    let next_eligible_run = if config.dream_scheduler.enabled {
        last_run_at
            .as_deref()
            .and_then(|last| add_seconds(last, config.dream_scheduler.interval_seconds as i64))
            .or_else(|| Some("now".to_string()))
    } else {
        None
    };
    Ok(ScheduledDreamStatus {
        enabled: config.dream_scheduler.enabled,
        last_run_at,
        last_status: last_status.clone(),
        last_error: last_error.clone(),
        last_run_id,
        last_watermark,
        next_eligible_run,
        degraded: matches!(last_status.as_deref(), Some("error")) || last_error.is_some(),
    })
}

fn dream_worker_status(
    config: &Config,
    dream_scheduler: &ScheduledDreamStatus,
) -> DreamWorkerStatus {
    let configured_adapter =
        crate::protocol::DreamProviderAdapter::parse(&config.dream_provider.adapter)
            .unwrap_or(crate::protocol::DreamProviderAdapter::Provider);
    let model_enabled = config.dream_provider.enabled;
    let mode = if model_enabled {
        configured_adapter.as_str()
    } else {
        "deterministic"
    };
    let command_configured = model_enabled
        && configured_adapter == crate::protocol::DreamProviderAdapter::Command
        && !config.dream_provider.command.is_empty();
    let command_ready = cfg!(target_os = "linux")
        && command_configured
        && executable_file(&config.dream_provider.command[0])
        && !config.dream_provider.model.trim().is_empty();
    let local_provider_configured = model_enabled
        && (configured_adapter == crate::protocol::DreamProviderAdapter::LocalModel
            || command_configured);
    let provider_configured =
        model_enabled && configured_adapter == crate::protocol::DreamProviderAdapter::Provider;
    let endpoint_configured = !config.dream_provider.endpoint.trim().is_empty();
    let local_provider_ready = command_ready
        || (local_provider_configured
            && endpoint_configured
            && !config.dream_provider.model.trim().is_empty()
            && parse_local_http_endpoint(&config.dream_provider.endpoint).is_some());
    let provider_ready = provider_configured
        && endpoint_configured
        && !config.dream_provider.model.trim().is_empty()
        && (config.dream_provider.endpoint.starts_with("http://")
            || config.dream_provider.endpoint.starts_with("https://"))
        && !config.dream_provider.endpoint.contains('@');
    DreamWorkerStatus {
        enabled: dream_scheduler.enabled,
        mode: mode.to_string(),
        configured: !model_enabled || endpoint_configured || command_configured,
        active: false,
        preview_only: true,
        automatic_apply: config.dream_scheduler.automatic_apply,
        local_provider_configured,
        local_provider_ready,
        provider_configured,
        provider_ready,
        paid_provider_configured: provider_configured,
        paid_provider_ready: provider_ready,
        last_run_at: dream_scheduler.last_run_at.clone(),
        last_status: dream_scheduler.last_status.clone(),
        last_error: dream_scheduler.last_error.clone(),
        last_run_id: dream_scheduler.last_run_id.clone(),
        last_watermark: dream_scheduler.last_watermark.clone(),
        next_eligible_run: dream_scheduler.next_eligible_run.clone(),
        limits: DreamWorkerLimits {
            interval_seconds: config.dream_scheduler.interval_seconds,
            idle_window_seconds: config.dream_scheduler.idle_window_seconds,
            min_session_age_seconds: config.dream_scheduler.min_session_age_seconds,
            min_turn_count: config.dream_scheduler.min_turn_count,
            max_batch_size: config.dream_scheduler.max_batch_size,
            max_candidates: config.dream_scheduler.max_candidates,
            max_runtime_seconds: config.dream_scheduler.max_runtime_seconds,
            max_input_tokens: if command_configured { 8000 } else { 0 },
            max_output_tokens: if command_configured { 2048 } else { 0 },
            max_input_bytes: if command_configured { 32000 } else { 0 },
            max_output_bytes: if command_configured {
                config.dream_provider.max_response_bytes.min(262_144)
            } else {
                config.dream_provider.max_response_bytes
            },
            max_provider_calls: 1,
            max_retries: 0,
            max_cost_micros: 0,
            daily_cost_ceiling_micros: config.dream_provider.daily_cost_ceiling_micros,
        },
    }
}

fn executable_file(path: &str) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return metadata.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn add_seconds(value: &str, seconds: i64) -> Option<String> {
    let parsed = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    (parsed + Duration::seconds(seconds)).format(&Rfc3339).ok()
}

fn adjacent_runtime_status(config: &Config) -> AdjacentRuntimeStatus {
    let memoryd_endpoint = format!("http://{}", config.bind);
    let configured = config.adjacent_runtime.enabled;
    let url = config.adjacent_runtime.url.clone();
    let conflict_with_memoryd = url
        .as_deref()
        .is_some_and(|url| adjacent_runtime_conflicts(&config.bind, url));
    let reachable = if configured && !conflict_with_memoryd {
        url.as_deref().map(endpoint_reachable)
    } else {
        None
    };
    let status = if !configured {
        "disabled"
    } else if conflict_with_memoryd {
        "conflict"
    } else if reachable == Some(true) {
        "reachable"
    } else {
        "configured"
    };

    AdjacentRuntimeStatus {
        status: status.to_string(),
        configured,
        name: config.adjacent_runtime.name.clone(),
        url,
        reachable,
        ownership: AdjacentOwnershipStatus {
            owner: "adjacent-app".to_string(),
            memoryd_endpoint,
            conflict_with_memoryd,
        },
    }
}

fn endpoint_reachable(url: &str) -> bool {
    parse_local_http_endpoint(url).is_some_and(|endpoint| {
        let host = match endpoint.host {
            crate::config::LocalEndpointHost::Localhost => {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            }
            crate::config::LocalEndpointHost::Ip(ip) => ip,
        };
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::new(host, endpoint.port),
            std::time::Duration::from_millis(200),
        )
        .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::{adjacent_runtime_status, dream_worker_status, ScheduledDreamStatus};
    use crate::config::Config;

    #[test]
    fn wildcard_memoryd_bind_conflicts_with_loopback_adjacent_url() {
        let mut cfg = Config::default();
        cfg.bind = "0.0.0.0:8787".to_string();
        cfg.adjacent_runtime.enabled = true;
        cfg.adjacent_runtime.url = Some("http://127.0.0.1:8787".to_string());

        let status = adjacent_runtime_status(&cfg);
        assert_eq!(status.status, "conflict");
        assert!(status.ownership.conflict_with_memoryd);
    }

    #[test]
    fn dream_worker_status_reports_automatic_apply_config() {
        let mut cfg = Config::default();
        cfg.dream_scheduler.automatic_apply = true;

        let scheduler_status = ScheduledDreamStatus {
            enabled: true,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_run_id: None,
            last_watermark: None,
            next_eligible_run: None,
            degraded: false,
        };
        let status = dream_worker_status(&cfg, &scheduler_status);

        assert!(status.automatic_apply);
    }

    #[test]
    fn dream_worker_status_reports_provider_configuration_and_readiness() {
        let mut cfg = Config::default();
        cfg.dream_provider.enabled = true;
        let scheduler_status = ScheduledDreamStatus {
            enabled: true,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_run_id: None,
            last_watermark: None,
            next_eligible_run: None,
            degraded: false,
        };

        let configured = dream_worker_status(&cfg, &scheduler_status);
        assert!(configured.paid_provider_configured);
        assert!(!configured.paid_provider_ready);

        cfg.dream_provider.endpoint = "http://localhost:4000/v1".to_string();
        cfg.dream_provider.model = "remote-model".to_string();
        let ready = dream_worker_status(&cfg, &scheduler_status);
        assert!(ready.paid_provider_configured);
        assert!(ready.paid_provider_ready);
    }

    #[test]
    fn dream_worker_status_reports_local_mode_and_loopback_readiness() {
        let mut cfg = Config::default();
        cfg.dream_provider.enabled = true;
        cfg.dream_provider.adapter = "local-model".to_string();
        cfg.dream_provider.endpoint = "http://127.0.0.1:4000/v1".to_string();
        cfg.dream_provider.model = "local-runtime".to_string();
        let scheduler_status = ScheduledDreamStatus {
            enabled: false,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_run_id: None,
            last_watermark: None,
            next_eligible_run: None,
            degraded: false,
        };

        let status = dream_worker_status(&cfg, &scheduler_status);

        assert_eq!(status.mode, "local-model");
        assert!(!status.enabled);
        assert!(!status.active);
        assert!(status.preview_only);
        assert!(status.local_provider_configured);
        assert!(status.local_provider_ready);
        assert!(!status.paid_provider_configured);
    }

    #[cfg(unix)]
    #[test]
    fn command_status_reports_effective_output_limit_and_executable_readiness() {
        let mut cfg = Config::default();
        cfg.dream_provider.enabled = true;
        cfg.dream_provider.adapter = "command".into();
        cfg.dream_provider.model = "model".into();
        cfg.dream_provider.command = vec!["/bin/sh".into()];
        cfg.dream_provider.max_response_bytes = 1_000_000;
        let scheduler = ScheduledDreamStatus {
            enabled: true,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_run_id: None,
            last_watermark: None,
            next_eligible_run: None,
            degraded: false,
        };
        let status = dream_worker_status(&cfg, &scheduler);
        assert!(status.local_provider_ready);
        assert_eq!(status.limits.max_output_bytes, 262_144);
    }
}
