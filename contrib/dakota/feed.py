"""Forward-only Dakota user service. Never spool message bodies."""
import hashlib
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path

HOME = Path.home()
ROOT = HOME / ".codex-memoryd/dakota-codex-only"
HERE = Path(__file__).resolve().parent
SINCE = "2026-12-13T16:10:51.115Z"
BLOCK = re.compile(
    r"(?i)<(?:environment_context|instructions|system|developer|user_instructions|"
    r"permissions instructions|oai-mem-citation|turn_aborted|image|attachment|"
    r"t3_context|untrusted_text)|# AGENTS\.md instructions|\[T3 Code:|data:[^ ]*;base64|"
    r"memory_(?:recall|search|checkpoint|conclude|create)|codex_memoryd|"
    r"\b(?:password|passphrase|secret|token|api[ _-]?key|authorization|cookie)"
    r"\s*(?:is\b|[:=])|\bbearer\s+\S+|://\S+@"
)


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def readonly(path):
    return closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=3))


def message(source, thread, event, role, stamp, text):
    if (not text or not text.strip() or len(text) > 8000 or BLOCK.search(text)
            or datetime.fromisoformat(stamp) < datetime.fromisoformat(SINCE)):
        return None
    text = re.sub(r"\b[A-Za-z0-9_+/=-]{48,}", "[redacted]", text)
    if not text.replace("[redacted]", "").strip():
        return None
    return dict(source=source, thread=digest(thread), event=digest(event),
                actor=role, timestamp=stamp, text=text)


# A run's userMessageId excludes injected context. Only the successful root
# attempt's explicit final item qualifies. T3 provider rollouts are never read.
T3 = """
SELECT r.thread_id, r.run_id, u.message_id, u.created_at,
       json_extract(u.payload_json,'$.text'), m.created_at,
       json_extract(m.payload_json,'$.text')
FROM orchestration_v2_projection_runs r
CROSS JOIN orchestration_v2_projection_messages u
  ON u.message_id=json_extract(r.payload_json,'$.userMessageId')
 AND u.thread_id=r.thread_id AND u.run_id=r.run_id
CROSS JOIN orchestration_v2_projection_turn_items i
  ON i.thread_id=r.thread_id AND i.run_id=r.run_id
CROSS JOIN orchestration_v2_projection_provider_turns v
  ON v.provider_turn_id=i.provider_turn_id AND v.thread_id=r.thread_id
CROSS JOIN orchestration_v2_projection_messages m
  ON m.message_id=json_extract(i.payload_json,'$.messageId')
 AND m.thread_id=r.thread_id AND m.run_id=r.run_id
WHERE r.status='completed' AND r.completed_at>=? AND r.requested_at>=?
 AND u.role='user' AND u.streaming=0 AND u.created_at>=?
 AND json_extract(u.payload_json,'$.createdBy')='user'
 AND json_extract(u.payload_json,'$.creationSource')='web'
 AND json_array_length(u.payload_json,'$.attachments')=0
 AND v.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
 AND v.node_id=json_extract(r.payload_json,'$.rootNodeId') AND v.status='completed'
 AND i.type='assistant_message' AND i.status='completed' AND i.parent_item_id IS NULL
 AND json_extract(i.payload_json,'$.phase')='final_answer'
 AND json_extract(i.payload_json,'$.streaming')=0
 AND m.role='assistant' AND m.streaming=0
 AND json_extract(m.payload_json,'$.creationSource')='provider'
 AND json_extract(m.payload_json,'$.text')=json_extract(i.payload_json,'$.text')
ORDER BY r.completed_at, i.ordinal DESC
"""


def t3(db, since):
    seen = set()
    for thread, run, uid, start, user, end, answer in db.execute(T3, (since, SINCE, SINCE)):
        if run in seen:
            continue
        seen.add(run)
        prompt = message("t3", thread, uid, "user", start, user)
        if prompt:
            yield prompt
            yield message("t3", thread, run, "assistant", end, answer)


def first_offset(f):
    # Find the first post-start record without decoding old conversation bodies.
    f.seek(0, 2)
    pos = f.tell()
    while pos:
        pos = max(0, pos - 65536)
        f.seek(pos)
        if pos:
            f.readline()
        start = f.tell()
        line = f.readline()
        if not pos or (line and line[:14] == b'{"timestamp":"' and
                       line[14:38] < SINCE.encode()):
            f.seek(start)
            return start
    return 0


def rollout(f, thread, offset):
    if offset is None or offset > os.fstat(f.fileno()).st_size:
        offset = first_offset(f)
    f.seek(offset)
    active = None
    out = []
    while True:
        pos = f.tell()
        line = f.readline()
        if not line.endswith(b"\n"):
            return out, offset if active else pos
        if b'"event_msg"' not in line[:100]:
            continue
        x = json.loads(line)
        if x.get("type") != "event_msg" or x["timestamp"] < SINCE:
            continue
        p = x["payload"]
        kind = p.get("type")
        tid = p.get("turn_id")
        if kind == "task_started":
            active = None
            if (tid and tid == p.get("root_turn_id") and
                    (p.get("turn_attribution") or {}).get("turn_trigger") == "user"):
                active, offset, users, final = tid, pos, [], None
        elif active and tid == active:
            if kind == "item_completed" and p.get("thread_id") == thread:
                item = p["item"]
                parts = item.get("content") or []
                if item["type"] == "UserMessage":
                    text = "\n".join(a["text"] for a in parts if a["type"] == "text")
                    users.append(message("codex", thread, item.get("client_id") or item["id"],
                                         "user", x["timestamp"], text))
                elif item["type"] == "AgentMessage" and item.get("phase") == "final_answer":
                    text = "\n".join(a["text"] for a in parts if a["type"] == "Text")
                    final = message("codex", thread, tid, "assistant", x["timestamp"], text)
            elif kind == "task_complete":
                if users and all(users):
                    out.extend(users)
                    if final and final["text"] == p.get("last_agent_message"):
                        out.append(final)
                active = None
            elif kind == "turn_aborted":
                active = None


def native(db, home, offsets):
    rows = db.execute("""
        SELECT id,rollout_path FROM threads
        WHERE updated_at>=? AND thread_source='user' AND originator IN ('codex-tui','Codex Desktop')
        AND source IN ('cli','vscode') AND memory_mode='enabled'
        AND attached_thread_parent_id IS NULL
        """, (int(datetime.fromisoformat(SINCE).timestamp()),))
    for thread, name in rows:
        path = Path(name)
        if (not path.is_relative_to(home / ".codex/sessions") or
                not path.name.endswith(f"-{thread}.jsonl") or path.resolve() != path):
            continue
        try:
            with path.open("rb") as f:
                key = digest(thread)
                rows_out, offsets[key] = rollout(f, thread, offsets.get(key))
                yield from rows_out
        except FileNotFoundError:
            continue


def collect(home, state):
    now = datetime.now(timezone.utc).timestamp()
    with readonly(home / ".t3/userdata/statev2.sqlite") as db:
        yield from t3(db, state.get("since", SINCE))
    state["since"] = max(SINCE, datetime.fromtimestamp(
        now - 300, timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z"))
    with readonly(home / ".codex/state_5.sqlite") as db:
        yield from native(db, home, state.setdefault("offsets", {}))


def main(mode):
    if socket.gethostname() != "dakota" or mode not in ("apply", "preview"):
        raise ValueError()
    os.umask(0o077)
    cursor = HERE / "cursor.json"
    state = json.loads(cursor.read_text()) if cursor.exists() else {}
    data = []
    for row in collect(HOME, state):
        if row:
            data.append(json.dumps(row))
        if mode == "preview" and len(data) == 40:
            break
    subprocess.run([HERE / "dakota_turns", mode, ROOT / "config.toml", SINCE],
                   input="\n".join(data), text=True, check=True)
    if mode == "apply":
        tmp = cursor.with_suffix(".tmp")
        tmp.write_text(json.dumps(state))
        tmp.replace(cursor)


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except Exception as error:
        sys.exit("Turn feed failed: " + type(error).__name__)
