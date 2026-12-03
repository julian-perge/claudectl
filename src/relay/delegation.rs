// Remote task delegation: context payloads and message builders.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{MessageType, RelayMessage, epoch_ms, gen_msg_id};

/// Maximum size for relevant_files payload (50 KB).
const MAX_FILES_PAYLOAD: usize = 50 * 1024;

// ────────────────────────────────────────────────────────────────────────────
// Context sent with a delegated task
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DelegationContext {
    /// Git remote URL for the project (worker clones/pulls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    /// Branch or tag to check out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// Commit hash for exact reproducibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    /// Relevant file snippets (path -> content), max 50 KB total.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub relevant_files: HashMap<String, String>,
    /// Summary of the controller's brain context for this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain_context: Option<BrainContextSummary>,
    /// What this task blocks / is blocked by.
    #[serde(default)]
    pub dependency_graph: DependencyGraph,
    /// Set when the supervisor placed this task here (#571). Sent only to a
    /// peer that agreed `features::SUPERVISED_TASK`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervised: Option<SupervisedSpec>,
}

/// How a supervisor task runs on the peer it was placed on (#571).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SupervisedSpec {
    /// Names the worktree, so every attempt of one task reuses it: a retry
    /// fixes the work where the last attempt left it.
    pub worktree_key: String,
    /// The worktree's branch, chosen by the supervisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `run =` verifiers, run in order in the worktree after a successful
    /// session; the first failure stops the rest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verify_run: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One verifier's verdict, as the worker runs it and the handoff carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteVerdict {
    pub command: String,
    pub passed: bool,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainContextSummary {
    pub project_preferences: String,
    #[serde(default)]
    pub recent_insights: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DependencyGraph {
    #[serde(default)]
    pub blocks: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
}

impl DelegationContext {
    /// Total size of relevant_files content.
    pub fn files_payload_size(&self) -> usize {
        self.relevant_files.values().map(|v| v.len()).sum()
    }

    /// Validate that the context is within size limits.
    pub fn validate(&self) -> Result<(), String> {
        let size = self.files_payload_size();
        if size > MAX_FILES_PAYLOAD {
            return Err(format!(
                "relevant_files payload too large: {size} bytes (max {MAX_FILES_PAYLOAD})"
            ));
        }
        Ok(())
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Task stats reported by the worker
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStats {
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub context_pct: u8,
    #[serde(default)]
    pub files_modified: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
}

// ────────────────────────────────────────────────────────────────────────────
// Message builders
// ────────────────────────────────────────────────────────────────────────────

/// Build a DelegateTask message.
///
/// A `cwd` inside this machine's home folder also goes as `cwd_home`, the
/// same folder relative to the home folder. The worker then looks for it under
/// its own home folder, so a repo kept at `~/code/x` on both machines is found
/// when the user names or the operating systems differ.
pub fn build_delegate_message(
    task_id: &str,
    prompt: &str,
    cwd: Option<&str>,
    context: &DelegationContext,
    identity: &str,
) -> Result<RelayMessage, String> {
    context.validate()?;

    let mut payload = serde_json::json!({
        "task_id": task_id,
        "prompt": prompt,
        "cwd": cwd,
        "context": context,
    });
    if let Some(rel) = cwd.and_then(cwd_under_home) {
        payload["cwd_home"] = serde_json::json!(rel);
    }
    Ok(RelayMessage {
        id: gen_msg_id(),
        msg_type: MessageType::DelegateTask,
        from_peer: identity.to_string(),
        timestamp: epoch_ms(),
        payload,
    })
}

/// Parse a DelegateTask message payload. The cwd it returns is the folder the
/// task runs in on this machine, as `resolve_cwd` chooses it.
pub fn parse_delegate_message(
    msg: &RelayMessage,
) -> Result<(String, String, Option<String>, DelegationContext), String> {
    let task_id = msg
        .payload
        .get("task_id")
        .and_then(|v| v.as_str())
        .ok_or("missing task_id")?
        .to_string();
    let prompt = msg
        .payload
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or("missing prompt")?
        .to_string();
    let cwd = resolve_cwd(
        msg.payload.get("cwd").and_then(|v| v.as_str()),
        msg.payload.get("cwd_home").and_then(|v| v.as_str()),
        claudectl_core::sys::home_dir().as_deref(),
        Path::is_dir,
    );
    let context: DelegationContext = msg
        .payload
        .get("context")
        .map(|v| serde_json::from_value(v.clone()).unwrap_or_default())
        .unwrap_or_default();
    Ok((task_id, prompt, cwd, context))
}

/// `cwd` relative to this machine's home folder, or `None` when it is not
/// inside it. Both paths are first resolved on disk when they exist, so a path
/// written through a symlink or with other slashes still matches.
fn cwd_under_home(cwd: &str) -> Option<String> {
    let home = claudectl_core::sys::home_dir()?;
    home_relative(&on_disk(Path::new(cwd)), &on_disk(&home))
}

fn on_disk(p: &Path) -> PathBuf {
    p.canonicalize()
        .map(claudectl_core::paths::strip_verbatim)
        .unwrap_or_else(|_| p.to_path_buf())
}

/// The part of `path` below `home`, as names joined with `/`, or `None`
/// when `path` is not inside `home`. On Windows and macOS the names compare
/// without case, because their usual file systems ignore case.
pub fn home_relative(path: &Path, home: &Path) -> Option<String> {
    let mut parts = path.components();
    for h in home.components() {
        let p = parts.next()?;
        if !same_name(p.as_os_str(), h.as_os_str()) {
            return None;
        }
    }
    let rest = parts
        .map(|c| match c {
            Component::Normal(name) => name.to_str().map(str::to_string),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(rest.join("/"))
}

fn same_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// The folder a delegated task runs in on this machine. The sender's
/// `cwd_home` under this machine's `home` comes first. The `cwd` as sent is
/// used when that folder is missing here and the sent one exists, and it is
/// all that an older sender gives. When neither folder exists, the result is
/// the one under `home`, so the refusal names the folder this machine lacks.
pub fn resolve_cwd(
    cwd: Option<&str>,
    cwd_home: Option<&str>,
    home: Option<&Path>,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<String> {
    let Some(mapped) = home.zip(cwd_home).and_then(|(h, rel)| under_home(h, rel)) else {
        return cwd.map(str::to_string);
    };
    if !is_dir(&mapped) && cwd.is_some_and(|c| is_dir(Path::new(c))) {
        return cwd.map(str::to_string);
    }
    Some(mapped.to_string_lossy().into_owned())
}

/// `home` joined with a `cwd_home` value, or `None` when a name in it could
/// leave the home folder or name a drive.
fn under_home(home: &Path, rel: &str) -> Option<PathBuf> {
    let mut path = home.to_path_buf();
    for name in rel.split('/').filter(|n| !n.is_empty()) {
        if name == "." || name == ".." || name.contains(['\\', ':']) {
            return None;
        }
        path.push(name);
    }
    Some(path)
}

/// Build a TaskStatus message (periodic update from worker).
pub fn build_status_message(
    task_id: &str,
    state: &str,
    stats: &TaskStats,
    identity: &str,
) -> RelayMessage {
    RelayMessage {
        id: gen_msg_id(),
        msg_type: MessageType::TaskStatus,
        from_peer: identity.to_string(),
        timestamp: epoch_ms(),
        payload: serde_json::json!({
            "task_id": task_id,
            "state": state,
            "stats": stats,
        }),
    }
}

/// What a delegated run cost and produced, as the worker reports it (#493).
///
/// The older two-builder split — one for success, one for failure — forced the
/// cost and token arguments to be positional alongside five others, and had no
/// room for the model or the usage breakdown. One struct names them instead.
pub struct TaskReport {
    pub failed: bool,
    pub summary: String,
    pub total_cost_usd: f64,
    pub total_tokens: u64,
    /// Which model ran it. Otherwise unknowable from the delegating side.
    pub model: Option<String>,
    /// The `usage` object verbatim, so the token breakdown survives the trip.
    pub usage: serde_json::Value,
    /// The branch the work is on, when the task ran in a worktree (#570).
    pub branch: Option<String>,
    /// A supervised task's verifier verdicts, in the order they ran (#571).
    pub verifications: Vec<RemoteVerdict>,
    /// The worker never started it (full, no such directory, no claude):
    /// nothing of the task ran, so the supervisor places it again without
    /// counting an attempt (#571).
    pub refused: bool,
}

/// Build the TaskHandoff for a finished task, either way it went.
pub fn build_report_message(task_id: &str, report: &TaskReport, identity: &str) -> RelayMessage {
    let mut payload = serde_json::json!({
        "task_id": task_id,
        "state": if report.failed { "failed" } else { "completed" },
        "summary": report.summary,
        "artifacts": [],
        "total_cost_usd": report.total_cost_usd,
        "total_tokens": report.total_tokens,
        "model": report.model,
        "usage": report.usage,
    });
    // `git_ref` was read by the delegator and never sent (#570): where the
    // delegated work is, so it can be fetched. Omitted when there's none.
    if let Some(b) = &report.branch {
        payload["git_ref"] = serde_json::json!(b);
    }
    // #571: a supervised task's verdicts. Omitted when none ran.
    if !report.verifications.is_empty() {
        payload["verifications"] = serde_json::json!(report.verifications);
    }
    if report.refused {
        payload["refused"] = serde_json::json!(true);
    }
    RelayMessage {
        id: gen_msg_id(),
        msg_type: MessageType::TaskHandoff,
        from_peer: identity.to_string(),
        timestamp: epoch_ms(),
        payload,
    }
}

/// Build a TaskInterrupt message (controller to worker).
pub fn build_interrupt_message(
    task_id: &str,
    interrupt_type: &str,
    reason: &str,
    identity: &str,
) -> RelayMessage {
    RelayMessage {
        id: gen_msg_id(),
        msg_type: MessageType::TaskInterrupt,
        from_peer: identity.to_string(),
        timestamp: epoch_ms(),
        payload: serde_json::json!({
            "task_id": task_id,
            "interrupt_type": interrupt_type,
            "reason": reason,
        }),
    }
}

/// Parse a TaskInterrupt message payload.
pub fn parse_interrupt_message(msg: &RelayMessage) -> Result<(String, String, String), String> {
    let task_id = msg
        .payload
        .get("task_id")
        .and_then(|v| v.as_str())
        .ok_or("missing task_id")?
        .to_string();
    let interrupt_type = msg
        .payload
        .get("interrupt_type")
        .and_then(|v| v.as_str())
        .ok_or("missing interrupt_type")?
        .to_string();
    let reason = msg
        .payload
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok((task_id, interrupt_type, reason))
}

// ────────────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(base: &str, rel: &[&str]) -> String {
        let mut p = PathBuf::from(base);
        p.extend(rel);
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn home_relative_takes_whole_names_below_home() {
        let home = Path::new("/home/a");
        let rel = |p: &str| home_relative(Path::new(p), home);
        assert_eq!(rel("/home/a/code/x").as_deref(), Some("code/x"));
        assert_eq!(rel("/home/a").as_deref(), Some(""));
        assert_eq!(rel("/home/ab/code"), None);
        assert_eq!(rel("/opt/x"), None);
        assert_eq!(rel("code/x"), None);
    }

    #[cfg(windows)]
    #[test]
    fn home_relative_ignores_case_and_slash_style_on_windows() {
        let rel = home_relative(
            Path::new("c:/users/jules/code/x"),
            Path::new(r"C:\Users\Jules"),
        );
        assert_eq!(rel.as_deref(), Some("code/x"));
    }

    #[test]
    fn delegate_message_carries_cwd_relative_to_home() {
        let Some(home) = claudectl_core::sys::home_dir() else {
            return;
        };
        let cwd = on_disk(&home).join("code").join("x");
        let ctx = DelegationContext::default();
        let msg = build_delegate_message("t_1", "p", cwd.to_str(), &ctx, "peer-a").unwrap();
        assert_eq!(msg.payload["cwd_home"], "code/x");

        let msg = build_delegate_message("t_1", "p", None, &ctx, "peer-a").unwrap();
        assert!(msg.payload.get("cwd_home").is_none());
    }

    #[test]
    fn resolve_cwd_prefers_the_same_folder_under_this_home() {
        let here = joined("/home/b", &["code", "x"]);
        let got = resolve_cwd(
            Some("/Users/a/code/x"),
            Some("code/x"),
            Some(Path::new("/home/b")),
            |p| p == Path::new(&here),
        );
        assert_eq!(got.as_deref(), Some(here.as_str()));
    }

    #[test]
    fn resolve_cwd_keeps_the_sent_cwd_when_only_that_exists() {
        let got = resolve_cwd(
            Some("/srv/x"),
            Some("code/x"),
            Some(Path::new("/home/b")),
            |p| p == Path::new("/srv/x"),
        );
        assert_eq!(got.as_deref(), Some("/srv/x"));
    }

    #[test]
    fn resolve_cwd_names_the_home_folder_when_neither_exists() {
        let got = resolve_cwd(
            Some("/Users/a/code/x"),
            Some("code/x"),
            Some(Path::new("/home/b")),
            |_| false,
        );
        assert_eq!(got, Some(joined("/home/b", &["code", "x"])));
    }

    #[test]
    fn resolve_cwd_uses_the_sent_cwd_without_a_usable_cwd_home() {
        let home = Some(Path::new("/home/b"));
        let all = |_: &Path| true;
        assert_eq!(
            resolve_cwd(Some("/p"), None, home, all).as_deref(),
            Some("/p")
        );
        assert_eq!(
            resolve_cwd(Some("/p"), Some("x"), None, all).as_deref(),
            Some("/p")
        );
        for bad in ["../x", "code/../../x", "C:/x", "a\\b", "./x"] {
            assert_eq!(
                resolve_cwd(Some("/p"), Some(bad), home, all).as_deref(),
                Some("/p"),
                "{bad}"
            );
        }
        assert_eq!(resolve_cwd(None, None, home, all), None);
    }

    #[test]
    fn delegate_message_roundtrip() {
        let ctx = DelegationContext {
            git_remote: Some("git@github.com:team/project.git".into()),
            git_ref: Some("feat/auth".into()),
            ..Default::default()
        };
        let msg = build_delegate_message("t_1", "Fix the tests", Some("/project"), &ctx, "peer-a")
            .unwrap();
        assert_eq!(msg.msg_type, MessageType::DelegateTask);

        let (task_id, prompt, cwd, parsed_ctx) = parse_delegate_message(&msg).unwrap();
        assert_eq!(task_id, "t_1");
        assert_eq!(prompt, "Fix the tests");
        assert_eq!(cwd.as_deref(), Some("/project"));
        assert_eq!(
            parsed_ctx.git_remote.as_deref(),
            Some("git@github.com:team/project.git")
        );
        assert_eq!(parsed_ctx.git_ref.as_deref(), Some("feat/auth"));
    }

    #[test]
    fn delegate_rejects_oversized_files() {
        let mut files = HashMap::new();
        files.insert("big.txt".into(), "x".repeat(60_000));
        let ctx = DelegationContext {
            relevant_files: files,
            ..Default::default()
        };
        assert!(ctx.validate().is_err());
    }

    #[test]
    fn status_message_roundtrip() {
        let stats = TaskStats {
            tokens_used: 8000,
            cost_usd: 0.42,
            context_pct: 35,
            files_modified: vec!["src/auth.rs".into()],
            ..Default::default()
        };
        let msg = build_status_message("t_1", "running", &stats, "peer-b");
        assert_eq!(msg.msg_type, MessageType::TaskStatus);

        // Through the consumer the serve loop uses, rather than a parser that
        // existed only to match this builder (#465).
        let (task_id, report) = crate::relay::tasks::parse_report(false, &msg.payload)
            .expect("the serve loop can read a status message");
        assert_eq!(task_id, "t_1");
        match report {
            crate::relay::tasks::Report::Progress { state, stats } => {
                assert_eq!(state, "running");
                assert_eq!(
                    stats.get("tokens_used").and_then(|v| v.as_u64()),
                    Some(8000)
                );
                assert_eq!(stats.get("context_pct").and_then(|v| v.as_u64()), Some(35));
            }
            other => panic!("a TaskStatus should read as progress, got {other:?}"),
        }
    }

    fn report(failed: bool, summary: &str) -> TaskReport {
        TaskReport {
            failed,
            summary: summary.to_string(),
            total_cost_usd: 1.23,
            total_tokens: 50000,
            model: Some("claude-opus-5".into()),
            usage: serde_json::json!({"input_tokens": 10, "output_tokens": 20}),
            branch: None,
            verifications: Vec::new(),
            refused: false,
        }
    }

    /// The branch goes out as `git_ref`, the key the delegator already reads
    /// (#570), and only when the task ran in a worktree.
    #[test]
    fn a_handoff_names_the_branch_only_when_there_is_one() {
        let without = build_report_message("t1", &report(false, "done"), "w");
        assert!(without.payload.get("git_ref").is_none());
        let with = TaskReport {
            branch: Some("claudectl/delegated-t1".into()),
            ..report(false, "done")
        };
        let msg = build_report_message("t1", &with, "w");
        assert_eq!(msg.payload["git_ref"], "claudectl/delegated-t1");
    }

    /// A finished task, read back by the arm that records it.
    #[test]
    fn a_completed_report_reaches_the_ledger_intact() {
        let msg = build_report_message("t_1", &report(false, "Tests pass"), "peer-b");
        assert_eq!(msg.msg_type, MessageType::TaskHandoff);

        let (task_id, parsed) = crate::relay::tasks::parse_report(true, &msg.payload)
            .expect("the serve loop can read a handoff");
        assert_eq!(task_id, "t_1");
        match parsed {
            crate::relay::tasks::Report::Settled {
                state,
                summary,
                total_cost_usd,
                total_tokens,
                model,
                ..
            } => {
                assert_eq!(state, "completed");
                assert_eq!(summary, "Tests pass");
                assert_eq!(total_cost_usd, 1.23);
                assert_eq!(total_tokens, 50000);
                assert_eq!(model.as_deref(), Some("claude-opus-5"));
            }
            other => panic!("a TaskHandoff should read as settled, got {other:?}"),
        }
    }

    #[test]
    fn interrupt_message_roundtrip() {
        let msg = build_interrupt_message("t_1", "nudge", "dependency resolved", "peer-a");
        let (task_id, itype, reason) = parse_interrupt_message(&msg).unwrap();
        assert_eq!(task_id, "t_1");
        assert_eq!(itype, "nudge");
        assert_eq!(reason, "dependency resolved");
    }

    /// A failed task says so, and still carries what it spent.
    #[test]
    fn a_failed_report_is_settled_as_failed() {
        let msg = build_report_message("t_2", &report(true, "exit code 1"), "peer-b");
        let (_, parsed) = crate::relay::tasks::parse_report(true, &msg.payload).unwrap();
        match parsed {
            crate::relay::tasks::Report::Settled {
                state,
                summary,
                total_cost_usd,
                ..
            } => {
                assert_eq!(state, "failed");
                assert_eq!(summary, "exit code 1");
                assert_eq!(total_cost_usd, 1.23, "a failure still reports its cost");
            }
            other => panic!("expected settled, got {other:?}"),
        }
    }

    #[test]
    fn default_context_validates() {
        let ctx = DelegationContext::default();
        assert!(ctx.validate().is_ok());
    }
}
