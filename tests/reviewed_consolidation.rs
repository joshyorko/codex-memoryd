//! HTTP acceptance coverage for authenticated, Ed25519-approved consolidation.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use codex_memoryd::config::Config;
use codex_memoryd::consolidation::{ConsolidationDecision, ConsolidationMode, ConsolidationPolicy};
use codex_memoryd::ids;
use codex_memoryd::server::router;
use codex_memoryd::service::Service;
use codex_memoryd::store::Store;
use reqwest::blocking::{Client, Response};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::TempDir;

const TOKEN: &str = "synthetic-reviewed-writer-token";
const PRINCIPAL: &str = "reviewer-one";
const SEED: [u8; 32] = [19; 32];

fn keypair() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&SEED).expect("synthetic Ed25519 key")
}

fn config() -> Config {
    let mut principals = BTreeMap::new();
    principals.insert(
        PRINCIPAL.into(),
        ids::sha256_hex(TOKEN.as_bytes())
            .trim_start_matches("sha256:")
            .to_string(),
    );
    Config {
        default_profile: "personal".into(),
        default_workspace: "reviewed-fixture".into(),
        native_write_principals: principals,
        review_approval_public_key: Some(
            keypair()
                .public_key()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ),
        ..Default::default()
    }
}

struct TestServer {
    base: String,
    db_path: PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    _dir: TempDir,
}

impl TestServer {
    fn start() -> Self {
        let dir = TempDir::new().expect("temporary directory");
        let db_path = dir.path().join("reviewed.sqlite3");
        seed(&db_path);
        let (address_tx, address_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let path = db_path.clone();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let store = Store::open(path.to_str().expect("UTF-8 path")).expect("store");
                let app = router(Service::new(store, config()));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind test listener");
                let address: SocketAddr = listener.local_addr().expect("listener address");
                address_tx
                    .send(format!("http://127.0.0.1:{}", address.port()))
                    .expect("send address");
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .expect("serve test app");
            });
        });
        let base = address_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("listener ready");
        Self {
            base,
            db_path,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
            _dir: dir,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join().expect("server thread exits");
        }
    }
}

fn seed(path: &std::path::Path) {
    let service = Service::new(Store::open(path).expect("seed store"), config());
    let seed = |repo: Option<&str>| {
        let response = service
            .conclusions(
                serde_json::from_value(json!({
                    "target": "user",
                    "type": "decision",
                    "repo": repo.map(|id| json!({"repo_id": id})),
                    "conclusions": ["I will patch the daemon tomorrow."],
                }))
                .unwrap(),
            )
            .expect("native conclusion and record");
        let db = Connection::open(path).unwrap();
        for (table, id) in [
            ("conclusions", &response.created[0]),
            ("memory_records", &response.record_ids[0]),
        ] {
            db.execute(
                &format!("UPDATE {table} SET created_at = '2026-05-01T00:00:00Z' WHERE id = ?1"),
                [id],
            )
            .unwrap();
        }
        db.execute(
            "UPDATE memory_records SET updated_at = created_at WHERE id = ?1",
            [&response.record_ids[0]],
        )
        .unwrap();
    };
    seed(None);
    seed(Some("unrelated-repo"));
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client")
}

fn post(http: &Client, base: &str, endpoint: &str, body: &Value, auth: bool) -> Response {
    let request = http.post(format!("{base}{endpoint}")).json(body);
    let request = if auth {
        request.bearer_auth(TOKEN)
    } else {
        request
    };
    request.send().expect("HTTP request")
}

fn json_body(response: Response) -> Value {
    response.json().expect("JSON response")
}

fn signature(batch: &Value, principal: &str) -> String {
    let message = serde_json::to_vec(&json!([
        "codex-memoryd.reviewed-apply.v1",
        batch["instance_id"],
        principal,
        batch["batch"]["batch_id"],
        batch["digest"],
    ]))
    .expect("approval message");
    keypair()
        .sign(&message)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn row_count(path: &std::path::Path, table: &str) -> i64 {
    Connection::open(path)
        .expect("open synthetic db")
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

#[test]
fn reviewed_preview_is_frozen_and_only_signed_scoped_apply_mutates_once() {
    let server = TestServer::start();
    let http = client();
    let records_before = row_count(&server.db_path, "memory_records");
    let dreams_before = row_count(&server.db_path, "dream_runs");

    let unauthenticated = post(
        &http,
        &server.base,
        "/v1/consolidation/review/preview",
        &json!({"now":"2026-06-02T00:00:00Z"}),
        false,
    );
    assert!(unauthenticated.status().is_client_error());

    let preview_response = post(
        &http,
        &server.base,
        "/v1/consolidation/review/preview",
        &json!({"now":"2026-06-02T00:00:00Z"}),
        true,
    );
    assert!(
        preview_response.status().is_success(),
        "preview failed: {}",
        preview_response.text().unwrap_or_default()
    );
    let preview = json_body(preview_response);
    assert_eq!(preview["ok"], true);
    let data = &preview["data"];
    assert_eq!(data["status"], "review_required");
    assert!(!data["actions"].as_array().expect("actions").is_empty());
    assert!(!data["decisions"].as_array().expect("decisions").is_empty());
    let batch_id = data["batch"]["batch_id"].as_str().expect("batch id");
    assert!(!data["digest"].as_str().expect("digest").is_empty());

    // Automatic store authority cannot consume a manual proposal even
    // with the exact decision list. The scheduler remains disabled.
    let store = Store::open(&server.db_path).unwrap();
    let decisions =
        serde_json::from_value::<Vec<ConsolidationDecision>>(data["decisions"].clone()).unwrap();
    let mut automatic =
        serde_json::from_value::<ConsolidationPolicy>(data["policy"].clone()).unwrap();
    automatic.mode = ConsolidationMode::Automatic;
    let bypass = store
        .apply_consolidation_proposal(batch_id, &automatic, &decisions)
        .unwrap_err();
    assert_eq!(
        bypass.message,
        "reviewed consolidation requires proposal-bound approval"
    );

    // Persisted review is read-only with respect to memory and scheduler progress.
    assert_eq!(row_count(&server.db_path, "memory_records"), records_before);
    assert_eq!(row_count(&server.db_path, "dream_runs"), dreams_before);

    let get_body = json!({"batch_id": batch_id});
    let get_response = post(
        &http,
        &server.base,
        "/v1/consolidation/review/get",
        &get_body,
        true,
    );
    assert!(get_response.status().is_success());
    let persisted = json_body(get_response);
    assert_eq!(persisted["data"]["digest"], data["digest"]);
    assert_eq!(persisted["data"]["batch"], data["batch"]);
    assert_eq!(persisted["data"]["decisions"], data["decisions"]);

    let wrong_scope = post(
        &http,
        &server.base,
        "/v1/consolidation/review/get",
        &json!({"profile":"personal","workspace":"other","batch_id":batch_id}),
        true,
    );
    assert!(wrong_scope.status().is_client_error());

    let unsigned = json!({"batch_id":batch_id,"digest":data["digest"],"approval":"00"});
    assert!(post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &unsigned,
        true,
    )
    .status()
    .is_client_error());
    let wrong_digest =
        json!({"batch_id":batch_id,"digest":"00","approval":signature(data, PRINCIPAL)});
    assert!(post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &wrong_digest,
        true,
    )
    .status()
    .is_client_error());

    // Legacy apply and Dream paths cannot bypass review approval.
    assert!(post(
        &http,
        &server.base,
        "/v1/consolidation/apply",
        &json!({"batch_id":batch_id}),
        true,
    )
    .status()
    .is_client_error());
    assert!(post(
        &http,
        &server.base,
        "/v1/dream",
        &json!({"profile":"personal","workspace":"reviewed-fixture","now":"2026-06-02T00:00:00Z","mode":"apply"}),
        false,
    )
    .status()
    .is_client_error());

    let apply_body = json!({
        "batch_id": batch_id,
        "digest": data["digest"],
        "approval": signature(data, PRINCIPAL),
    });
    let wrong_apply_scope = json!({
        "profile":"personal",
        "workspace":"other",
        "batch_id":batch_id,
        "digest":data["digest"],
        "approval":signature(data, PRINCIPAL),
    });
    assert!(post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &wrong_apply_scope,
        true,
    )
    .status()
    .is_client_error());
    let db = Connection::open(&server.db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_reviewed_receipt BEFORE UPDATE OF status ON consolidation_proposals
         WHEN NEW.status = 'applied' BEGIN SELECT RAISE(ABORT, 'synthetic receipt failure'); END;",
    )
    .unwrap();
    let failed_apply = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &apply_body,
        true,
    );
    assert_eq!(
        failed_apply.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(row_count(&server.db_path, "memory_records"), records_before);
    db.execute_batch("DROP TRIGGER fail_reviewed_receipt")
        .unwrap();

    let applied = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &apply_body,
        true,
    );
    let status = applied.status();
    let applied_body = json_body(applied);
    assert!(status.is_success(), "apply failed: {applied_body}");
    assert_eq!(
        applied_body["data"]["record_ids"][0],
        data["actions"][0]["record_id"]
    );
    assert_eq!(applied_body["data"]["status"], "applied");
    assert_eq!(
        row_count(&server.db_path, "memory_records"),
        records_before + 1
    );

    let replay = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &apply_body,
        true,
    );
    assert!(replay.status().is_success());
    assert_eq!(json_body(replay)["data"], applied_body["data"]);
    for body in [&unsigned, &wrong_apply_scope, &wrong_digest] {
        assert!(post(
            &http,
            &server.base,
            "/v1/consolidation/review/apply",
            body,
            true
        )
        .status()
        .is_client_error());
    }
    assert!(post(
        &http,
        &server.base,
        "/v1/consolidation/apply",
        &json!({"batch_id":batch_id}),
        true,
    )
    .status()
    .is_client_error());
    assert_eq!(
        row_count(&server.db_path, "memory_records"),
        records_before + 1
    );
}

#[test]
fn changed_source_and_target_revisions_reject_reviewed_apply_without_writes() {
    let server = TestServer::start();
    let http = client();
    let preview = json_body(
        post(
            &http,
            &server.base,
            "/v1/consolidation/review/preview",
            &json!({"now":"2026-06-02T00:00:00Z"}),
            true,
        )
        .error_for_status()
        .expect("preview status"),
    );
    let data = &preview["data"];
    let apply_body = json!({
        "batch_id":data["batch"]["batch_id"],
        "digest":data["digest"],
        "approval":signature(data, PRINCIPAL),
    });
    let records_before = row_count(&server.db_path, "memory_records");

    // The source was reviewed as immutable evidence. Change it after preview.
    Connection::open(&server.db_path)
        .expect("open synthetic db")
        .execute(
            "UPDATE conclusions SET content = ?1 WHERE repo_id IS NULL",
            ["Decision: cargo test is no longer the supported validation command."],
        )
        .expect("mutate source revision");

    let response = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &apply_body,
        true,
    );
    assert!(response.status().is_client_error());
    assert_eq!(row_count(&server.db_path, "memory_records"), records_before);

    // Restore the source, then introduce a competing destination that would
    // turn the approved create into reuse if apply replanned.
    let db = Connection::open(&server.db_path).unwrap();
    db.execute(
        "UPDATE conclusions SET content = 'I will patch the daemon tomorrow.' WHERE repo_id IS NULL",
        [],
    ).unwrap();
    let service = Service::new(Store::open(&server.db_path).unwrap(), config());
    let candidate = &data["batch"]["candidates"][0];
    service
        .conclusions(
            serde_json::from_value(json!({
                "target": "user",
                "type": candidate["claim_class"],
                "conclusions": [candidate["claim"]],
            }))
            .unwrap(),
        )
        .unwrap();
    let result = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &apply_body,
        true,
    );
    assert_eq!(
        json_body(result)["error"]["message"],
        "reviewed destination changed before apply"
    );
    assert_eq!(
        row_count(&server.db_path, "memory_records"),
        records_before + 1
    );
    let archived: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM memory_records WHERE archived = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(archived, 0);
}

#[test]
fn reviewed_correction_freezes_both_targets_for_one_replacement() {
    let server = TestServer::start();
    let http = client();
    let service = Service::new(Store::open(&server.db_path).unwrap(), config());
    let workspace = "correction-fixture";
    let conclusion = |content: &str, time: &str| {
        let response = service
            .conclusions(
                serde_json::from_value(json!({
                    "workspace": workspace, "type": "decision", "conclusions": [content],
                }))
                .unwrap(),
            )
            .unwrap();
        let id = &response.record_ids[0];
        Connection::open(&server.db_path)
            .unwrap()
            .execute(
                "UPDATE memory_records SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                [time, id],
            )
            .unwrap();
        id.clone()
    };
    let older = conclusion(
        "Storage backend is still TBD; evaluating options.",
        "2026-06-01T00:00:00Z",
    );
    let another_old = conclusion(
        "Storage backend is still TBD; evaluating supported options.",
        "2026-06-01T01:00:00Z",
    );
    let newer = conclusion(
        "Decision: storage uses rusqlite with bundled SQLite. The backend is no longer TBD.",
        "2026-06-02T00:00:00Z",
    );
    let response = post(
        &http,
        &server.base,
        "/v1/consolidation/review/preview",
        &json!({"workspace":workspace,"now":"2026-06-03T00:00:00Z"}),
        true,
    );
    let status = response.status();
    let preview = json_body(response);
    assert!(status.is_success(), "correction preview failed: {preview}");
    let data = &preview["data"];
    let actions = data["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["record_id"], newer);
    assert!(actions[0]["supersedes"][&older].is_string());
    assert!(actions[0]["supersedes"][&another_old].is_string());
    let result = post(
        &http,
        &server.base,
        "/v1/consolidation/review/apply",
        &json!({
            "workspace":workspace, "batch_id":data["batch"]["batch_id"],
            "digest":data["digest"], "approval":signature(data, PRINCIPAL),
        }),
        true,
    );
    let status = result.status();
    let applied = json_body(result);
    assert!(status.is_success(), "correction apply failed: {applied}");
    assert_eq!(applied["data"]["record_ids"], json!([newer]));
    for id in [older, another_old] {
        let record = service.store.get_record(&id).unwrap().unwrap();
        assert!(record.archived);
        assert_eq!(record.superseded_by.as_deref(), Some(newer.as_str()));
    }
}
