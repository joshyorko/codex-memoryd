//! Local stdin adapter. Use the same atomic evidence boundary as the export importer.
use anyhow::{ensure, Result};
use codex_memoryd::{
    config::{CliOverrides, Config},
    domain::VisibleTurn,
    ids,
    policy::{screen_content, PolicyDecision},
    store::{ledger_safe_summary, EvidenceLedgerEntry, Store},
};
use serde::Deserialize;
use serde_json::json;
use std::{io::BufRead, path::Path};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const PROFILE: &str = "personal";
const WORKSPACE: &str = "dakota-codex-only";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    source: String,
    thread: String,
    event: String,
    actor: String,
    timestamp: String,
    text: String,
}

fn persist(store: &Store, m: &Message, content: &str) -> Result<bool> {
    let session = format!("dakota-{}-{}", m.source, m.thread);
    let key = format!("{session}/{}/{}", m.event, m.actor);
    let id = format!("turn_{}", ids::sha256_hex(key.as_bytes()));
    let path = format!("turn:{id}");
    let hash = ids::source_hash(PROFILE, WORKSPACE, &path, content);
    let metadata = json!({"session_id":session,"turn_id":id,"origin":m.source,
        "origin_thread":m.thread,"origin_event":m.event,"actor":m.actor});
    let inserted = store.transaction_immediate(|tx| {
        if tx
            .prepare("SELECT 1 FROM visible_turns WHERE id=?1")?
            .exists([&id])?
        {
            return Ok(false);
        }
        Store::ensure_workspace_in_transaction(tx, PROFILE, WORKSPACE)?;
        Store::ensure_session_in_transaction(tx, &session, PROFILE, WORKSPACE, &m.source)?;
        if !tx
            .prepare(
                "SELECT 1 FROM sessions WHERE id=?1 AND profile_id=?2
             AND workspace_id=?3 AND source=?4 AND repo_id IS NULL",
            )?
            .exists([session.as_str(), PROFILE, WORKSPACE, &m.source])?
        {
            return Err(codex_memoryd::error::Error::invalid_request(
                "session scope mismatch",
            ));
        }
        Store::insert_visible_turn_in_transaction(
            tx,
            &VisibleTurn {
                id,
                session_id: session,
                actor: m.actor.clone(),
                content: content.into(),
                created_at: m.timestamp.clone(),
                metadata: metadata.clone(),
            },
        )?;
        let (source, _) = Store::upsert_source_in_transaction(
            tx,
            PROFILE,
            WORKSPACE,
            "visible_turn",
            Some(&path),
            &hash,
            &metadata,
        )?;
        Store::record_evidence_ledger_in_transaction(
            tx,
            &EvidenceLedgerEntry {
                profile_id: PROFILE.into(),
                workspace_id: WORKSPACE.into(),
                repo_id: None,
                subject_key: None,
                source_kind: "visible_turn".into(),
                source_id: Some(source.id),
                source_path: Some(path),
                source_hash: hash,
                safe_summary: ledger_safe_summary(content),
                policy_state: "accepted".into(),
                metadata,
            },
        )?;
        Ok(true)
    })?;
    Ok(inserted)
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(args.len() == 4 && matches!(args[1].as_str(), "preview" | "apply"));
    let file = Path::new(&args[2]);
    let cfg = Config::load(Some(file), &CliOverrides::default())?;
    let db = file.parent().unwrap().join("memory.db");
    ensure!(
        cfg.default_profile == PROFILE
            && cfg.default_workspace == WORKSPACE
            && cfg.storage_kind == "sqlite"
            && cfg.storage_path == db
            && db.is_file()
            && db.canonicalize()? == db
    );
    let since = OffsetDateTime::parse(&args[3], &Rfc3339)?;
    let mut store = None;
    let mut counts = [[0usize; 4]; 2];
    for line in std::io::stdin().lock().lines() {
        let m: Message = serde_json::from_str(&line?)?;
        let n = match m.source.as_str() {
            "codex" => 0,
            "t3" => 1,
            _ => anyhow::bail!("source"),
        };
        ensure!(matches!(m.actor.as_str(), "assistant" | "user"));
        for s in [&m.thread, &m.event] {
            ensure!(s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()));
        }
        let ts = OffsetDateTime::parse(&m.timestamp, &Rfc3339)?;
        ensure!(ts >= since && ts <= OffsetDateTime::now_utc());
        let PolicyDecision::Accept(content) = screen_content(&m.text, cfg.max_record_chars) else {
            counts[n][0] += 1;
            continue;
        };
        counts[n][1] += 1;
        if args[1] == "apply" {
            if store.is_none() {
                store = Some(Store::open(&db)?);
            }
            let inserted = persist(store.as_ref().unwrap(), &m, &content)?;
            counts[n][if inserted { 2 } else { 3 }] += 1;
        }
    }
    println!(
        "{}",
        json!({"mode":args[1],"columns":["rejected","eligible","inserted","duplicate"],"codex":counts[0],"t3":counts[1]})
    );
    Ok(())
}

fn main() {
    if run().is_err() {
        eprintln!("Scoped turn adapter failed");
        std::process::exit(1);
    }
}
