import json
import os
import sqlite3
import subprocess
import tempfile
import unittest
from pathlib import Path

import feed

STAMP = "2026-12-13T16:10:52.000Z"
OLD = "2026-12-13T16:10:49.000Z"
WRITER = Path(os.getenv("DAKOTA_WRITER", "target/debug/examples/dakota_turns")).resolve()


def line(kind, **kw):
    return json.dumps(dict(timestamp=STAMP, type="event_msg", payload=dict(
        type=kind, thread_id="native", turn_id="turn", **kw)), separators=(",", ":")) + "\n"


class Feed(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = h = Path(temp.name)
        self.file = h / ".codex/sessions/rollout-native.jsonl"
        self.file.parent.mkdir(parents=True)
        self.file.write_text(
            line("task_started", root_turn_id="turn", turn_attribution={"turn_trigger": "user"})
            + line("item_completed", item=dict(type="UserMessage", id="a", content=[
                dict(type="text", text="A synthetic question"), dict(type="image", image_url="omit")]))
            + line("item_completed", item=dict(type="AgentMessage", phase="commentary"))
            + line("item_completed", item=dict(type="Reasoning"))
            + line("item_completed", item=dict(type="AgentMessage", phase="final_answer",
                                              content=[dict(type="Text", text="A synthetic answer")])))
        with feed.closing(sqlite3.connect(h / ".codex/state_5.sqlite")) as db, db:
            db.execute("CREATE TABLE threads(id,rollout_path,updated_at,originator,thread_source,source,memory_mode,attached_thread_parent_id)")
            for origin in ("codex-tui", "T3 Code"):
                db.execute("INSERT INTO threads VALUES('native',?,2000000000,?,'user','vscode','enabled',NULL)",
                           (str(self.file), origin))
        td = h / ".t3/userdata"
        td.mkdir(parents=True)
        self.db = sqlite3.connect(td / "statev2.sqlite")
        self.addCleanup(self.db.close)
        self.db.executescript(f"""
          CREATE TABLE orchestration_v2_projection_runs(thread_id,run_id,status,requested_at,completed_at,payload_json);
          INSERT INTO orchestration_v2_projection_runs VALUES('t','r','completed','{STAMP}','{STAMP}',
            '{{"userMessageId":"u","activeAttemptId":"a","rootNodeId":"n"}}');
          CREATE TABLE orchestration_v2_projection_messages(thread_id,run_id,message_id,role,created_at,streaming,payload_json);
          INSERT INTO orchestration_v2_projection_messages VALUES
            ('t','r','u','user','{STAMP}',0,'{{"createdBy":"user","creationSource":"web","attachments":[],"text":"Synthetic user"}}'),
            ('t','r','m','assistant','{STAMP}',0,'{{"creationSource":"provider","text":"Synthetic reply"}}');
          CREATE TABLE orchestration_v2_projection_turn_items(thread_id,run_id,provider_turn_id,type,status,parent_item_id,ordinal,payload_json);
          INSERT INTO orchestration_v2_projection_turn_items VALUES('t','r','p','assistant_message','completed',NULL,1,
            '{{"messageId":"m","phase":"final_answer","streaming":false,"text":"Synthetic reply"}}');
          CREATE TABLE orchestration_v2_projection_provider_turns(thread_id,provider_turn_id,run_attempt_id,node_id,status);
          INSERT INTO orchestration_v2_projection_provider_turns VALUES('t','p','a','n','completed');
        """)

    def test_partial_and_restart(self):
        state = {}
        with self.file.open("a") as f:
            f.write(line("task_complete", last_agent_message="A synthetic answer").rstrip())
        self.assertEqual(len(list(feed.collect(self.home, state))), 2)
        with self.file.open("a") as f:
            f.write("\n")
        rows = list(feed.collect(self.home, json.loads(json.dumps(state)) | {"since":feed.SINCE}))
        self.assertEqual([r["source"] for r in rows], ["t3", "t3", "codex", "codex"])
        self.assertNotIn("omit", str(rows))

    def test_exclusions(self):
        for sql in ["messages SET streaming=1", "messages SET payload_json=replace(payload_json,'web','mobile')",
                    "messages SET payload_json=replace(payload_json,'user','agent')",
                    "turn_items SET payload_json=replace(payload_json,'final_answer','commentary')",
                    "provider_turns SET run_attempt_id='old'", "runs SET status='running'"]:
            self.db.execute("UPDATE orchestration_v2_projection_"+sql)
            self.assertEqual(list(feed.t3(self.db, feed.SINCE)), [])
            self.db.rollback()
        for text in ["password=example", "[T3 Code: internal]", "memory_recall(data)", "<instructions>"]:
            self.assertIsNone(feed.message("codex","t","e","user",STAMP,text))
        self.assertIsNone(feed.message("codex","t","e","user",OLD,"too early"))

    def test_redaction_and_clock(self):
        row = feed.message("t3", "thread", "run", "assistant", STAMP, "See " + "a"*64)
        self.assertEqual(row["text"], "See [redacted]")
        self.assertIsNone(feed.message("t3", "thread", "run", "assistant", STAMP, "a"*64))
        with self.file.open("a") as f:
            f.write(line("task_complete", last_agent_message="A synthetic answer"))
        self.file.write_text(self.file.read_text().replace(STAMP, OLD))
        self.assertEqual(list(feed.collect(self.home, {"since": "2099-01-01T00:00:00Z"})), [])

    def test_store(self):
        with self.file.open("a") as f:
            f.write(line("task_complete", last_agent_message="A synthetic answer"))
        rows = list(feed.collect(self.home, {}))
        self.assertEqual(len(rows), 4)
        rows.append(dict(rows[0], text="-----BEGIN PRIVATE KEY-----"))
        config = self.home / "config.toml"
        db = self.home / "memory.db"
        db.touch()
        config.write_text(f'[storage]\nkind="sqlite"\npath="{db}"\n[policy]\ndefault_profile="personal"\ndefault_workspace="dakota-codex-only"\n')

        def run(mode):
            return json.loads(subprocess.check_output(
                [WRITER, mode, config, feed.SINCE], env={"HOME":str(self.home)},
                input="\n".join(map(json.dumps, rows)), text=True))

        self.assertEqual(run("preview")["t3"], [1,2,0,0])
        self.assertEqual(db.stat().st_size, 0)
        self.assertEqual(run("apply")["codex"], [0,2,2,0])
        self.assertEqual(run("apply")["t3"], [1,2,0,2])
        with feed.closing(sqlite3.connect(db)) as conn:
            for table in ["visible_turns", "memory_sources", "evidence_ledger"]:
                self.assertEqual(conn.execute("SELECT count(*) FROM "+table).fetchone()[0], 4)
            self.assertEqual(conn.execute("""SELECT count(*) FROM visible_turns t JOIN sessions s
                ON s.id=t.session_id WHERE profile_id='personal' AND workspace_id='dakota-codex-only'
                AND t.created_at=? AND s.repo_id IS NULL""", (STAMP,)).fetchone()[0], 4)


if __name__ == "__main__":
    unittest.main()
