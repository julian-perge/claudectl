---
paths:
  - "src/bus/**"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Bus** (`src/bus/`): Agent-bus MCP server, durable role directory, and mailbox (feature-gated behind `bus`; see `docs/AGENT_BUS.md`).
- `mod.rs` — module surface
- `store.rs` — SQLite (WAL) at `~/.claudectl/bus/bus.db`: roles + messages tables (with `hop_count` column), drain + peek semantics
- `roles.rs` — Role addressing, cwd-inference, ambiguity/unbound resolution. Caller may override with `CLAUDECTL_BUS_ROLE` or `--role`. An empty `CLAUDECTL_BUS_ROLE`, or an unexpanded `${...}` placeholder that Claude Code passes when the variable is unset, counts as unset, so resolution falls through to the pid chain and the cwd. A name given that way with no role bound to it is `UnboundName`: `mailbox()` still returns the name, so `bus inbox --role` and `read_inbox` read the messages `bus send` and `publish` queued for it (#13)
- `policy.rs` — Guardrails: subject grammar, type allowlist, body cap, leading-`/` neutralization (§9), hop cap (default 8), reserved-role guard (`supervisor`/`operator` cannot be bound), and `check_not_session_address`, which refuses Claude Code's own `cc-msg-…` session addresses as recipients (#13)
- `mcp.rs` — rmcp stdio server exposing `whoami`, `list_agents`, `publish` (with `parent_hop`), `read_inbox` (with `peek`), plus supervisor tools `submit_task` / `list_tasks` / `task_status`
- `cli.rs` — `claudectl bus` subcommand (stdio, role bind/list, send, inbox + `--peek`, whoami, stop-hook driver, prune)
- `forwards.rs`: storage for the bus between machines (#528), built only with the `relay` feature. `insert_forwarded` stores a message from another machine once per `origin_id`, so a resent forward reaches the inbox once. The `forwards` table holds what the bus hub could not pass on yet. `store::migrate` makes both tables. `src/relay/busfwd.rs` is the only caller
- `stop_hook.rs`: the output of the plugin's Claude Code `Stop` hook (Trigger A, spec §6). When the caller's role has mail, `build_response` returns `decision: "block"` with the messages as `additionalContext`, so the session goes on in the same turn. With no mail, an unbound cwd or any error it prints nothing and exits 0, and the turn ends normally. A `CLAUDECTL_BUS_ROLE` name with no role bound to it is still read (#13)
- `suggest.rs`: role name suggestions for a running session (#309), from its transcript and cwd. Small `from_*` analyzers each score one signal, and a merger normalizes the names and sums the scores. It never writes a binding and never queries the LLM
