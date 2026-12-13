# Dakota local visible turns

The user timer runs once a minute. This deployment is specific to Dakota and the
personal/dakota-codex-only SQLite workspace. Its fixed lower bound is the local
request time in `feed.py`. Do not copy that cutoff to a fresh installation.

MCP exposes callable tools. Dream consumes existing evidence. Neither subscribes
to completed conversations. This adapter uses the transactional Store methods
in `src/store.rs` because replaying `Service::turns` generates fresh turn IDs.
A deterministic turn, source and accepted ledger entry commit together after
MemoryD content screening. There is no direct record authoring or Dream apply.
Check the visible-turn count with a scoped Dream preview. Evidence visibility
does not guarantee a candidate, an approved memory or a recall hit.

- Native Codex uses local user threads from state_5.sqlite, explicit user-triggered
  root tasks, completed user items and the final answer matching task completion.
  The cursor re-reads unfinished tasks and partial lines. T3 rollouts are excluded.
- T3 uses the local statev2.sqlite v2 projections. A completed root attempt must
  have a human web prompt and a matching non-streaming final_answer. Mobile,
  agent, attachment-bearing and unphased runs are skipped. Web identifies the
  local server's client surface and does not authenticate a physical keyboard.
  There is a five-minute overlap for projection lag. Schema changes, very late
  updates and unrecognized clients can cause omissions.
- Text filters reject common injected context, credential assignments and
  oversized messages. Long opaque strings are redacted. Detection is heuristic.
  No raw body spool or message logging is used. Only hashed identifiers, offsets
  and a time cursor are needed for replay. Preview stops at 40 messages.
- Source schemas are internal client formats. Recheck after client upgrades with
  a fresh local prompt on each path and compare aggregate evidence after replay.

From the checkout, build and test without writing to the live database.

```sh
cargo build --locked --example dakota_turns
python3 -B contrib/dakota/test_feed.py
systemd-analyze --user verify contrib/dakota/codex-memoryd-dakota-feed.*
```

The installed adapter lives under `~/.local/share/codex-memoryd/dakota-feed`.
Run the read-only preview with
`python3 -IB ~/.local/share/codex-memoryd/dakota-feed/feed.py preview`.
Before enabling, use the SQLite backup API on the configured database and
verify quick_check and checksums in a private directory. Preserve the cursor
when updating the adapter. The service runs the installed copy independently
of this checkout.

To stop collection, run
`systemctl --user disable --now codex-memoryd-dakota-feed.timer` and
`systemctl --user stop codex-memoryd-dakota-feed.service`.
This leaves Dream and existing evidence intact. A full database restore would
also discard unrelated writes since the backup. Quiesce all writers and
verify the intended recovery point before considering such a restore.
