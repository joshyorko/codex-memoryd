//! HTTP idempotency coverage for native conclusion and checkpoint writes.

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use codex_memoryd::config::Config;
use codex_memoryd::server::router;
use codex_memoryd::service::Service;
use codex_memoryd::store::Store;
use reqwest::blocking::{Client, Response};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const PRINCIPAL_ONE: &str = "synthetic-bearer-token-one";
const PRINCIPAL_TWO: &str = "synthetic-bearer-token-two";

fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn test_config() -> Config {
    Config {
        bind: "127.0.0.1:0".to_string(),
        default_workspace: "synthetic-workspace".to_string(),
        native_write_principals: [
            ("principal-one".to_string(), token_hash(PRINCIPAL_ONE)),
            ("principal-two".to_string(), token_hash(PRINCIPAL_TWO)),
        ]
        .into_iter()
        .collect(),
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
    fn start(dir: TempDir) -> Self {
        let db_path = dir.path().join("synthetic.sqlite3");
        let (base, shutdown, thread) = Self::start_existing(db_path.clone());
        Self {
            base,
            db_path,
            shutdown: Some(shutdown),
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn start_existing(
        db_path: PathBuf,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let (addr_tx, addr_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let store = Store::open(db_path.to_str().expect("UTF-8 test path"))
                    .expect("reopen synthetic database");
                let config = test_config();
                let app = router(Service::new(store, config));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind restarted test listener");
                let address: SocketAddr = listener.local_addr().expect("listener address");
                addr_tx
                    .send(format!("http://127.0.0.1:{}", address.port()))
                    .expect("send listener address");
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .expect("serve restarted test app");
            });
        });
        let base = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("restarted test listener ready");
        (base, shutdown_tx, thread)
    }

    fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join().expect("server thread exits");
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client")
}

fn post(client: &Client, base: &str, endpoint: &str, key: &str, body: &Value) -> Response {
    post_as(client, base, endpoint, key, body, Some(PRINCIPAL_ONE))
}

fn post_as(
    client: &Client,
    base: &str,
    endpoint: &str,
    key: &str,
    body: &Value,
    token: Option<&str>,
) -> Response {
    let mut request = client
        .post(format!("{base}{endpoint}"))
        .header("Idempotency-Key", key)
        .json(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().expect("HTTP write request")
}

fn count_rows(db_path: &Path, table: &str) -> i64 {
    let db = Connection::open(db_path).expect("open synthetic database");
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("count rows")
}

fn count_conclusions_for_target(db_path: &Path, target: &str) -> i64 {
    let db = Connection::open(db_path).expect("open synthetic database");
    db.query_row(
        "SELECT COUNT(*) FROM conclusions WHERE target = ?1",
        [target],
        |row| row.get(0),
    )
    .expect("count conclusions by target")
}

fn conclusions_body(profile: &str, workspace: &str, target: &str, content: &str) -> Value {
    json!({
        "profile": profile,
        "workspace": workspace,
        "target": target,
        "conclusions": [content]
    })
}

#[test]
fn conclusions_replay_conflict_scope_and_role_attribution() {
    let server = TestServer::start(TempDir::new().expect("temporary directory"));
    let http = client();
    let body = conclusions_body(
        "personal",
        "synthetic-workspace",
        "user",
        "Preference: preserve this synthetic conclusion.",
    );

    let first = post(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &body,
    );
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let first: Value = first.json().expect("first response");
    assert_eq!(first["data"]["created"].as_array().unwrap().len(), 1);

    let replay = post(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &body,
    );
    assert_eq!(replay.status(), reqwest::StatusCode::OK);
    let replay: Value = replay.json().expect("replay response");
    assert_eq!(replay["data"], first["data"]);
    assert_eq!(count_rows(&server.db_path, "conclusions"), 1);

    let changed = conclusions_body(
        "personal",
        "synthetic-workspace",
        "user",
        "Preference: changed synthetic conclusion.",
    );
    let conflict = post(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &changed,
    );
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        conflict.json::<Value>().unwrap()["error"]["code"],
        json!("operation_conflict")
    );
    assert_eq!(count_rows(&server.db_path, "conclusions"), 1);

    // The key scope includes the resolved profile/workspace, so identical bytes
    // can be used independently in another workspace.
    let other_scope = conclusions_body(
        "personal",
        "other-synthetic-workspace",
        "user",
        "Preference: preserve this synthetic conclusion.",
    );
    let scoped = post(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &other_scope,
    );
    assert_eq!(scoped.status(), reqwest::StatusCode::OK);
    let scoped: Value = scoped.json().unwrap();
    assert_ne!(scoped["data"]["created"], first["data"]["created"]);
    assert_eq!(count_rows(&server.db_path, "conclusions"), 2);

    let other_principal = post_as(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &body,
        Some(PRINCIPAL_TWO),
    );
    assert_eq!(other_principal.status(), reqwest::StatusCode::OK);
    let other_principal: Value = other_principal.json().unwrap();
    assert_ne!(other_principal["data"]["created"], first["data"]["created"]);
    assert_eq!(count_rows(&server.db_path, "conclusions"), 3);
    let principal_two_replay = post_as(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &body,
        Some(PRINCIPAL_TWO),
    );
    assert_eq!(principal_two_replay.status(), reqwest::StatusCode::OK);
    assert_eq!(
        principal_two_replay.json::<Value>().unwrap()["data"],
        other_principal["data"]
    );

    let unauthenticated = post_as(
        &http,
        &server.base,
        "/v1/conclusions",
        "unauthenticated-1",
        &body,
        None,
    );
    assert!(!unauthenticated.status().is_success());
    assert_eq!(count_rows(&server.db_path, "conclusions"), 3);

    // Same bytes and key cannot cause the assistant-target write to replay the
    // user-target receipt: target is part of the persisted write payload.
    let assistant = conclusions_body(
        "personal",
        "synthetic-workspace",
        "assistant",
        "Preference: preserve this synthetic conclusion.",
    );
    let role_conflict = post(
        &http,
        &server.base,
        "/v1/conclusions",
        "conclusion-1",
        &assistant,
    );
    assert_eq!(role_conflict.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(count_rows(&server.db_path, "conclusions"), 3);
    assert_eq!(count_conclusions_for_target(&server.db_path, "user"), 3);
    assert_eq!(
        count_conclusions_for_target(&server.db_path, "assistant"),
        0
    );
}

#[test]
fn checkpoint_replay_and_parallel_replay_create_one_record() {
    let server = TestServer::start(TempDir::new().expect("temporary directory"));
    let body = json!({
        "profile": "personal",
        "workspace": "synthetic-workspace",
        "summary": "Synthetic checkpoint for idempotency coverage.",
        "changed_files": ["src/synthetic.rs"],
        "decisions": ["Keep the test isolated"]
    });
    let first = post(
        &client(),
        &server.base,
        "/v1/checkpoints",
        "checkpoint-1",
        &body,
    );
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let first: Value = first.json().unwrap();
    assert!(first["data"]["record_id"].as_str().is_some());

    // The same principal may reuse a key on another endpoint; endpoint is part
    // of receipt scope, so this must create a conclusion rather than conflict.
    let conclusion = conclusions_body(
        "personal",
        "synthetic-workspace",
        "user",
        "Preference: same key on a separate endpoint.",
    );
    let cross_endpoint = post(
        &client(),
        &server.base,
        "/v1/conclusions",
        "checkpoint-1",
        &conclusion,
    );
    assert_eq!(cross_endpoint.status(), reqwest::StatusCode::OK);
    assert_eq!(count_rows(&server.db_path, "conclusions"), 1);

    let worker_count = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(worker_count));
    let mut workers = Vec::new();
    for _ in 0..worker_count {
        let base = server.base.clone();
        let body = body.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            let http = client();
            barrier.wait();
            let response = post(&http, &base, "/v1/checkpoints", "checkpoint-1", &body);
            let status = response.status();
            let json: Value = response.json().unwrap();
            (status, json)
        }));
    }
    for worker in workers {
        let (status, replay) = worker.join().unwrap();
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(replay["data"], first["data"]);
    }
    assert_eq!(count_rows(&server.db_path, "checkpoints"), 1);
}

struct Daemon {
    address: SocketAddr,
    child: Child,
}

impl Daemon {
    fn start(dir: &Path) -> Self {
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = port.local_addr().unwrap();
        drop(port);
        let config = dir.join("memoryd.toml");
        std::fs::write(
            &config,
            format!(
                "[server.native_write_principals]\nprincipal-one = \"{}\"\n",
                token_hash(PRINCIPAL_ONE),
            ),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_codex-memoryd"))
            .env_clear()
            .current_dir(dir)
            .args(["--config", config.to_str().unwrap(), "--db"])
            .arg(dir.join("synthetic.sqlite3"))
            .args(["serve", "--bind", &address.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { address, child };
        wait_for(|| TcpStream::connect(address).is_ok());
        daemon
    }

    fn base(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.child.wait().expect("reap synthetic daemon");
    }
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "synthetic daemon timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn lost_response_survives_killed_daemon_and_failed_receipt_rolls_back() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("synthetic.sqlite3");
    let daemon = Daemon::start(dir.path());
    let http = client();
    let body = conclusions_body(
        "personal",
        "synthetic-workspace",
        "user",
        "Decision: synthetic restart receipt.",
    );
    let payload = body.to_string();
    let mut connection = TcpStream::connect(daemon.address).unwrap();
    write!(
        connection,
        "POST /v1/conclusions HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {PRINCIPAL_ONE}\r\nIdempotency-Key: restart-1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        daemon.address, payload.len(),
    ).unwrap();
    // Never consume the response. Kill the daemon once the commit appears.
    // Only the on-disk receipt can answer the retry.
    wait_for(|| count_rows(&db_path, "native_write_receipts") == 1);
    let original_id: String = Connection::open(&db_path)
        .unwrap()
        .query_row("SELECT id FROM conclusions", [], |row| row.get(0))
        .unwrap();
    drop(daemon);
    drop(connection);

    let daemon = Daemon::start(dir.path());
    let base = daemon.base();
    let replay = post(&http, &base, "/v1/conclusions", "restart-1", &body);
    assert_eq!(replay.status(), reqwest::StatusCode::OK);
    let replay: Value = replay.json().unwrap();
    assert_eq!(replay["data"]["created"], json!([original_id]));
    assert_eq!(count_rows(&db_path, "conclusions"), 1);

    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_synthetic_receipt
         BEFORE INSERT ON native_write_receipts
         BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
    )
    .unwrap();
    let failed_body = conclusions_body(
        "personal",
        "synthetic-workspace",
        "user",
        "Decision: simulated failed transaction.",
    );
    let failed = post(&http, &base, "/v1/conclusions", "rollback-1", &failed_body);
    assert_eq!(failed.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    for table in [
        "conclusions",
        "memory_records",
        "evidence_ledger",
        "native_write_receipts",
    ] {
        assert_eq!(count_rows(&db_path, table), 1, "partial state in {table}");
    }

    db.execute_batch("DROP TRIGGER fail_synthetic_receipt")
        .unwrap();
    let recovered = post(&http, &base, "/v1/conclusions", "rollback-1", &failed_body);
    assert_eq!(recovered.status(), reqwest::StatusCode::OK);
    assert_eq!(count_rows(&db_path, "conclusions"), 2);
}
