---
paths:
  - "claude-plugin/**"
  - "src/init/plugin_assets.rs"
  - "src/coord/lease_hook.rs"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Claude Code Plugin** (`claude-plugin/`): Integrates the brain directly into Claude Code sessions.
- `hooks/scripts/brain-gate.sh` — PreToolUse hook: queries brain for approve/deny on Bash/Write/Edit calls
- `hooks/scripts/budget-check.sh` — PreToolUse hook: enforces spend limits
- `hooks/scripts/lease-hook.sh` — PreToolUse, PostToolUse and SessionEnd hook: soft fleet leases on the folders in a repo's `.claudectl/shared-paths`, plus a "pull first" git check. A thin wrapper over the hidden `claudectl coord lease-hook <pre|post|end>` (`src/coord/lease_hook.rs`)
- `commands/` — Slash commands: `/sessions`, `/spend`, `/brain-stats`, `/brain`, `/auto-insights`
- `agents/supervisor.md` — Session health triage agent
- `skills/session-monitoring/` — Auto-activated session awareness skill
- `skills/hive/` — Start, invite, join and troubleshoot a hive across machines
