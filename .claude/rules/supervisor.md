---
paths:
  - "src/coord/**"
  - "src/ingest.rs"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Supervisor** (`src/coord/{supervisor,actuator,verify,resume,tasks,session_policy,hook_events,events,exporter,supervisor_cli}.rs`, `src/ingest.rs`): Durable, verified task lifecycles on top of the bus (see `docs/AGENT_BUS.md#13-longevity-persistence-across-team-teardown-the-differentiated-layer` and README §Supervisor).
- `placement.rs` — Where a task runs (#571). `policy.toml` (`[local]`, `[peers]`, `[peers.<id>]` slot limits, hand-rolled reader that rejects unknown keys), `PeerView`, and a pure `place()`: eligible machine with the most free memory after this pass's planned tasks. `requires` matches a tag or a probed tool; a name that is neither is unmet. The reconciler places across every machine (`Action::Delegate` for a peer); a retry keeps to the machine its worktree is on; role tasks and brain/agent verifiers stay here; a task that fits nowhere is held with a reason (`Action::Hold`). This supervisor's own in-flight count per machine overrides a lagging measurement
- `route.rs` — Which bound role a task with no `role` goes to, once placement has put it on this machine (#596 follow-up; `bus` feature). Pure given its inputs: targets are the task's `paths` under its `cwd` (or the `cwd`), canonicalized through a passed `canon`; owners are the live roles on the longest canonical stem covering every target; focus (`claudectl-core::focus`) breaks a tie between roles on one selector. `None` means spawn, as before. Opt-in via `auto_route = true` at the top of `policy.toml`, re-read each pass; `LiveSensors::roles` in `spawn.rs` builds the canonical roster, lazily, only when a roleless task is about to start here
- `remote.rs` — A task run on a relay peer (#571). The attempt id is the relay task id, so `relay/tasks/<attempt>.json` (written before the send, updated by this machine's `relay serve`) is what the sensor reads. The `DelegateTask` context carries `supervised` (worktree key, branch, `run =` verifiers), sent only over links that agreed `supervised-task`; the worker runs the verifiers on a thread and returns verdicts in the handoff, and a declared verifier with no verdict is a FAIL. A worker's refusal comes back `refused` and is re-placed without using a retry (`attempts_that_ran`)
- `tasks.rs` — `tasks` / `task_attempts` / `task_verifications` / `task_transitions` CRUD + state machine. Every transition writes state + log in one transaction so the ledger invariant "every state has a cause" holds.
- `supervisor.rs` — **pure** reconciler. Reads desired state from coord, observed state from `Sensors`, returns `Vec<Action>`. No I/O. Health-check → `HealthAction` mapping table. `Unknown` observed status is the no-actuation backstop (RFC §6).
- `actuator.rs` — Carries out `Action`s. Three-step: insert attempt → perform side effect → log transition. Side-effect failure stops *before* the transition is recorded, so the next tick re-emits.
- `verify.rs` — `Verifier` enum (Run/Brain/Agent) + `run_verifier` dispatch. Fail-closed on missing PASS/FAIL marker. `build_retry_prompt` composes original + failure output + "fix these issues" feedback.
- `resume.rs` — Tree-state hash (git when available, mtime fallback) + recovery-prompt builder. Resume the *task*, not the session.
- `session_policy.rs` — Atomic per-session policy file at `~/.claudectl/coord/session-policy/<session>.json`. Brain-gate hook reads it on every tool call; fail-open to `Inherit` keeps the manual-upgrade gap non-breaking.
- `hook_events.rs` — `hook_events` table (latency-only signal path; JSONL tail stays authoritative).
- `events.rs` — v1 NDJSON event schema (frozen). Three families: `task.transition`, `task.verification`, `task.escalated`.
- `exporter.rs` — Hand-rolled HTTP `/metrics` server (no web framework dep). Worker thread per scrape so the tick loop never blocks. Exposes `claudectl_tasks_by_state`, `claudectl_fleet_cost_usd_total`, `claudectl_retries_total`, `claudectl_verifier_pass_rate`.
- `supervisor_cli.rs` — `claudectl supervisor` subcommand (run / submit / status / logs / cancel / drain / undrain). Hand-rolled TOML reader for the `tasks.toml` subset.
- `src/ingest.rs` — `claudectl ingest --hook <name>` subcommand. Bash hooks call `claudectl ingest --hook PostToolUse 2>/dev/null || true`. Best-effort by construction.

Coord schema is gated on `PRAGMA user_version` (`EXPECTED_COORD_SCHEMA_VERSION = 8` today; v4 added lease TTLs and the `lease_waiters` queue, #569; v5 added task worktrees, #570; v6 added `tasks.requires` and `tasks.peer`, v7 `task_attempts.peer`, #571; v8 `tasks.paths`, the #596 follow-up). A binary that meets a newer schema refuses to start with the exact `init --upgrade` remediation in the error.
