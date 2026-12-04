---
paths:
  - "src/access/**"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Access** (`src/access/`): Capability grants — scoped, expiring, revocable read-only access for a third party (#427, phase 1 of the open-cluster RFC #423; feature-gated behind `relay` because the MAC comes from `relay::crypto`). See `docs/access.md`.
- `mod.rs` — `~/.claudectl/access` layout, grant-id validation/minting, opaque `AccessError::Denied`, audit-only `DenyReason`
- `scope.rs` — `<resource>.<verb>:<qualifier>` grammar; read-only verbs, `validate_qualifier` (keeps the MAC payload unambiguous, and the gate `query::http` runs a route's project segment through), `unissuable_reason` as the single list of what `access grant` will mint
- `token.rs` — `cctl_<grant_id>_<mac>` mint/parse, canonical MAC payload, HMAC key at `access/secret` (fails closed, 0600 before first byte)
- `grant.rs` — `Grant` records, atomic per-grant JSON store, `audit.jsonl`, `verify` (parse → load → MAC → revoked/expiry → scope)
- `grant.rs` also owns the #431 accounting: `charge_daily_budget` (UTC-day rollover, typed `ChargeError` so a store failure fails closed instead of answering unmetered), `verify_detailed` (`pub(crate)`; exposes `DenyReason` so only a `missing_scope` denial charges the budget), `record_query_use` (audits the question and the cited paths)
- `cli.rs` — `claudectl access` subcommand (grant / list / audit / revoke), all with `--json`. `audit` renders a QUESTION column; `cited` is `--json`-only
