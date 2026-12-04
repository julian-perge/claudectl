---
paths:
  - "crates/claudectl-core/**"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

### Core modules — `claudectl-core` (`crates/claudectl-core/src/`)

- `runtime.rs` — view traits + DTOs + `Runtime` + `MockRuntime`. See above.
- `session.rs` — Session data structures and formatting
- `discovery.rs` — Scans `~/.claude/sessions/*.json` and resolves JSONL paths
- `monitor.rs` — Parses JSONL conversation logs for tokens, cost, status events
- `process.rs` — Process introspection via native `ps` (not sysinfo crate) on Unix
- `sys.rs` — The Unix/Windows split for processes and the OS: pid liveness, parent pid, kill, process listing (sysinfo on Windows only), home dir, `PATHEXT` lookup, platform shell (`sh -c` / `cmd /C`), random bytes, disk, memory and CPU probes, a reusable UDP bind, and reading another process's environment. New platform-specific code goes here
- `history.rs` — Session history persistence and cost analytics
- `fleet.rs` — Cluster session view: the `~/.claudectl/relay/fleet.json` snapshot `relay serve` publishes (atomic write, staleness gates) plus a side-effect-free local session collector for advertising to peers
- `focus.rs` — Where in its worktree a session is working (#596): the deepest directory holding a strict majority of its recent edit-tool targets (`transcript::EDIT_TOOLS`), from a capped, bounded-growth tail of the transcript. Deterministic, no LLM. The bus routes by it (`roles::owner_of_path`, `publish(addressed_to_path)`, `bus route`)
- `health.rs` — Session health monitoring (cache ratio, cost spikes, loop detection, stalls, context saturation). Owns `HealthThresholds`.
- `rules.rs` — Auto-rule engine: match sessions by status/tool/command/project/cost, then approve/deny/send/terminate/route/spawn/delegate
- `models.rs` — Model pricing profiles (built-in + user overrides) for cost tracking
- `paths.rs` — `canonicalize_deep` (a path's longest existing ancestor resolved on disk with the rest re-appended, so a file that does not exist yet under a symlinked root still compares equal to a canonical selector or worktree root) and `spellings` (as given, canonical parent + name, fully resolved) for comparing a tool-given path against a canonical directory (#596)
- `transcript.rs` — JSONL transcript parser (messages, tool use, tool results, usage data)
- `theme.rs` — Color theming (dark/light/monochrome, respects NO_COLOR)
- `logger.rs` — Structured diagnostic logging
- `helpers.rs` — Shared utilities (webhook, notification, kill_process, aggregate session)
- `headroom.rs` — This machine's room for another task (#571): free memory, load per core, free disk, via `vm_stat`/`sysctl`/`df` or `/proc`, or `sys.rs` on Windows, where the CPU busy fraction stands in for the load average. Pure parsers; a failed probe leaves its field `None`, which placement never treats as plenty
- `hooks.rs` — Event hook system (shell commands fired on session events)
- `launch.rs` — Launch and resume Claude Code sessions from the TUI or CLI
- `skills.rs` — Skill registry + claude-plugin metadata
- `config.rs` — `BrainConfig` / `IdleConfig` data structs (the binary still owns TOML parsing in `src/config.rs`; only the value types live here)
- `terminals/` — Terminal backends; see below.

**Terminal backends** (`crates/claudectl-core/src/terminals/`): Ghostty, Kitty, tmux, WezTerm, Warp, iTerm2, Terminal.app, Gnome Terminal, Windows Terminal — auto-detected, used for tab switching and input sending.
