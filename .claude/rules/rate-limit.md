---
paths:
  - "src/rate_limit.rs"
  - "src/bus/mcp.rs"
  - "src/query/core.rs"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Rate limiter** (`src/rate_limit.rs`): In-process token bucket, shared by two callers and gated on `any(bus, relay)`. `bus/mcp.rs` keys on `sender_role` at one global capacity (60/min); `query/core.rs` keys on a *verified* grant id and passes that grant's own `rate_limit_per_min` via `try_acquire_with_capacity`. A bucket keeps the capacity it was created with, so editing a grant file moves its ceiling on the next restart, not mid-window. No eviction, deliberately — both key spaces are bounded (bound roles; grants that have presented a valid MAC). `retry_after_secs` is read-only, for the `Retry-After` header.
