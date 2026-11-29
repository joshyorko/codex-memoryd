# Governed Dreamer consolidation

The versioned `consolidation.v1` contract defines an explicit `off`, `preview`,
`reviewed`, or `automatic` policy for declared scopes. Preview does not adopt
memory. The operator controls automatic adoption and configures the public key
for reviewed approval.

Consolidation proposals carry immutable output identity, attributed subject and
source references. Decisions are closed: adopt statement, adopt inference,
reinforce, supersede, no change, defer, or reject. Application, correction, and
undo are server-owned transactional operations; recall remains
`recall_not_authority`. Synthetic acceptance fixtures are listed in
`tests/fixtures/consolidation/manifest.json`.

Consolidation candidate identity preserves the exact claim text, including
case, punctuation, units, and negation; its deterministic ID also binds the
action, type, subject, and supersession set. The provider input budget covers
the complete serialized request envelope and schema, and all Dream evidence
streams share one bounded record budget without fixed per-stream quotas.

## Native conclusion and checkpoint receipts

The loopback MemoryD API accepts `Idempotency-Key` on
`POST /v1/conclusions` and `POST /v1/checkpoints`. Use an opaque ID of 1–128
characters from `A–Z a–z 0–9 _ . : -`. Send an authenticated bearer token with
each keyed request, including retries. In `[server.native_write_principals]`,
map each stable principal name to the 64-character lowercase SHA-256 hex
digest of its high-entropy bearer token. Keep raw tokens in the caller's
credential storage. Rotate a token under the same principal name to preserve
that principal's receipt history.

The daemon binds the key to principal, endpoint, resolved profile, workspace,
and repository. It hashes the parsed request with sorted JSON object keys and
typed defaults. Repeat the original payload for a retry. A different payload
in the same key scope returns HTTP 409 with `operation_conflict`. Successful
retries return the original response data, including event IDs and reused
record IDs. Each HTTP response has its own envelope request ID. The event,
record, evidence ledger, and receipt commit in the same SQLite transaction.
Unkeyed clients continue to use the legacy response contract. Conclusion
records retain separate user and assistant attribution even for identical text.

## Reviewed consolidation

Use the daemon's three authenticated POST routes.

| Route | Request |
| --- | --- |
| `/v1/consolidation/review/preview` | Optional `profile`, `workspace`, `repo_id`, `now`, and `since` |
| `/v1/consolidation/review/get` | Same scope as preview and `batch_id` |
| `/v1/consolidation/review/apply` | Same scope as preview, `batch_id`, `digest`, and `approval` |

Profile and workspace default to the daemon's configured values. Omit
`repo_id` for evidence with no repository. Preview stores a proposal with
status `review_required`. It binds candidate text, decisions, create or reuse
record IDs, classification, supersession targets, source and target revisions,
policy, protocol version, scope, store identity, and writer principal. It
does not change memory or a watermark. The reviewed route offers deterministic
source-backed actions and omits standalone reuse of a record in the same
proposal's supersession set. Model-backed output remains available through preview
paths and requires its existing semantic validation authority before adoption.

Configure `[server] review_approval_public_key` with the 32-byte Ed25519
public key encoded as 64 hex characters. The approval app keeps the signing
key separate from the ordinary writer credential. `approval` is the
64-byte Ed25519 signature in hex. Sign the UTF-8 bytes of this compact JSON
array, using the values returned by MemoryD and no trailing newline.

```json
["codex-memoryd.reviewed-apply.v1","<instance_id>","<principal>","<batch.batch_id>","<digest>"]
```

MemoryD verifies the current bearer principal, requested scope, stored
digest, store identity, policy, and signature before it returns any apply
receipt. For first apply it also verifies the frozen dependencies, then
commits the exact actions and applied record IDs in one transaction. A changed
or withdrawn dependency requires a fresh preview and approval. A valid replay
returns the original applied record IDs. A review key disables unsigned Dream
apply, patch apply, patch rollback, and legacy consolidation apply and undo.
Reviewed batches require signed apply regardless of the automatic policy.

### Executor approval handoff

The separate approval app must read the proposal from MemoryD and display the
stored scope, decisions, actions, and digest to the approver. Its backend must
bind the confirmed approval to that exact store, principal, batch ID, and
digest. Sign and submit apply only after the approval system confirms that
tuple. A denial must issue no signature or apply request. Keep signing access
out of the writer app, bridge tool inputs, and model context. A caller-provided
approval flag carries no authority.

Before rollout, prove the approved tuple works on a disposable database and
prove that denial, a changed tuple, and the ordinary writer token alone cannot
apply or replay. Add the private app through Executor's supported inventory
update and compare the existing read-only app's identity, tools, and access
before and after. The read app, bridge, and tunnel continue to use one daemon
and one database. [MemoryD tunnel and Executor inventory](https://github.com/joshyorko/mcp-tunnel-kit/blob/main/docs/CODEX_MEMORYD.md)

## Scheduled consolidation

Automatic adoption is off by default. When `review_approval_public_key` is
configured, scheduled Dream runs remain preview-only. The store requires a
signed proposal for consolidation apply and disables legacy undo.
On stores without an approval key, the operator can enable automatic adoption
with `[dream] automatic_apply = true` or the
`CODEX_MEMORYD_DREAM_AUTOMATIC_APPLY` environment override.
Proposal persistence freezes supersession target revisions,
including source IDs and metadata. Apply rejects changed targets; undo preserves
later edits to either side of a supersession. Proposals lacking required revision
snapshots fail closed rather than deriving fresh authority during recovery.
Identical scope/digest proposals on a later scheduler tick reuse the original
immutable batch and its decisions; a changed payload or policy is not a replay.
Scheduled model observations use that same bounded, screened window across
visible turns, conclusions, checkpoints, imported memories, and active records.
If a billed provider response exceeds the daily ceiling, its measured usage is
still recorded before the request is rejected. Rejected-inference suppression
only scans proposal history inside the active retention window.
When an operator enables it, deterministic scheduled candidates pass the
governed policy boundary and persist an immutable batch before applying. The
batch-only `/v1/consolidation/apply` and `/v1/consolidation/undo` controls
are available on stores without a review approval public key. They use the configured
automatic policy. Undo only reverses
untouched records from that batch; later edits are preserved.
For a batch-created replacement that supersedes a current record, undo restores
the recorded prior state only when the replacement and supersession link remain
untouched. If a replacement existed before the batch or a later edit changed
the link, the old record stays historical.

When a scheduled candidate supersedes a current record, the persisted decision
retains the superseded record IDs. Automatic apply validates those targets in
the same SQLite transaction, links the replacement, archives the old records as
superseded, and returns unique applied record IDs. A changed or missing target
rejects the transaction as stale.

A scheduled run that fills its bounded input window persists a per-stream
continuation cursor, including timestamp ties, rather than skipping to the run's
end. Every source stream uses that cursor's fixed upper frontier. Later ticks
consume the remaining pages before advancing the time watermark; a new time band
starts strictly after the prior frontier so boundary evidence is not selected
twice.
Runtime or candidate limits retain the previous cursor. A scheduled command's
watermark does not authorize replay of archived or withdrawn evidence.

The existing `/v1/dream` preview path remains non-adopting. Model-backed
semantic validation and FRIDAY consumer acceptance are separate gates; this
documentation does not claim live activation or production-corpus migration.
