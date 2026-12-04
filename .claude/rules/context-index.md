---
paths:
  - "src/context/**"
---

Moved from CLAUDE.md on 2026-12-03. Claude Code loads this file when a session reads a file under the paths above.

**Context index** (`src/context/`): The substrate a read-only project query may be answered from — open-cluster phase 2 (#428, `docs/open-cluster.md` §4.2). Gated behind `relay`, matching `src/query/`, its only consumer; the hive-unit source is additionally `#[cfg(feature = "hive")]` and yields nothing without it. There is no CLI here — the surface over it is `src/query/`.
- `mod.rs` — `ContextIndex::build(&Path)` and `build_with(root, &IndexExposure, ShareMode)`; takes a path, not a project name. Routes markdown by name and location, collects skills and hive units, `fingerprint()` is FNV-1a (`"fnv1a:<hex>"`)
- `git.rs` — `git ls-files -z --cached --full-name` is the only source of paths in the module; `repo_root`, `tracked_files` (sorted, deduped), `IndexError::{GitUnavailable, NotARepo, GitFailed}`. No git is an error, never a fallback
- `deny.rs` — the "excluded" half of "tracked and not excluded": denied names and prefixes (`.env*`, `.netrc`, ssh keys, `credentials`), extensions (`jsonl`, keys/certs, `sqlite`/`db`), and path segments (`.claude`, `.claudectl`, `target`, `node_modules`, …) at any depth. `DenyReason::{Name, Extension, Directory}` for the build stats
- `docs.rs` — splits markdown into `DocSection`s at ATX headings, each carrying its enclosing heading path; drops leading YAML frontmatter; tracks fenced code blocks, because `#` starts a comment in TOML/shell/Python and a section is the citation unit
- `module_map.rs` — `//!` headers, `///` docs and public signatures, never bodies. Separate `skip_depth` (item bodies, emit nothing) and `container_depth` (`impl` / inline `mod`, descend); `pub(crate)` and private items are dropped name and all
- `exposure.rs` — six categories (`claude_md`, `readme`, `docs`, `module_map`, `skills`, `hive_units`) persisted at `~/.claudectl/access/index-exposure.json`. Mirrors `hive::exposure` semantics with locally redefined types and identical wire values; mode comes from `Config.hive.share_mode`
