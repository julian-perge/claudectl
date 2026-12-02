//! Soft leases on shared folders, for the plugin's `lease-hook.sh`.
//!
//! A repo lists its shared folders in `.claudectl/shared-paths`, one
//! repo-relative folder per line. `claudectl coord lease-hook <event>` reads
//! the Claude Code hook payload on stdin and:
//!
//! - `pre` (PreToolUse on Write, Edit and NotebookEdit): when the file is under
//!   a shared folder, claims a fleet lease on that folder without waiting and
//!   warns when another session holds it. It also fetches at most once per 5
//!   minutes per repo, and warns when the upstream branch has commits that
//!   touch the folder and are not in `HEAD`.
//! - `post` (PostToolUse): records the last edit time of a held folder. After a
//!   successful `git push`, it releases the leases on folders whose changes are
//!   all on the upstream branch. It releases a lease whose folder the session
//!   has not edited for 30 minutes.
//! - `end` (SessionEnd): releases every fleet lease the session holds.
//!
//! The hook only advises. It never blocks a tool call, prints nothing on any
//! error, and the caller always exits 0.
//!
//! The lease resource is the `origin` URL without its scheme, user and `.git`,
//! plus the folder, for example `github.com/owner/repo/sdk/`. Two checkouts of
//! one repo on different machines then contend for the same lease.
//!
//! Releases go through the authority's lease list, filtered to this session,
//! and not only through the lease ids in the state file. Two hooks of one
//! session that run at the same time can each claim a folder, and the state
//! file keeps only one of the two ids.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The folder list, relative to the repo root.
pub const SHARED_PATHS_FILE: &str = ".claudectl/shared-paths";

/// The hook fetches a repo at most this often.
const FETCH_INTERVAL_SECS: u64 = 300;
/// A fetch that takes longer than this is stopped, and the git check skipped.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// A lease whose folder the session has not edited for this long is released.
pub const IDLE_RELEASE_SECS: u64 = 1800;
/// A held lease is claimed again with its own id after this many seconds, to
/// find out that it expired. It is shorter than the default 300 s TTL.
const RECHECK_SECS: u64 = 240;
/// After the authority did not answer, the hook does not ask it again for
/// this long, so that every edit does not wait for a dead relay.
const RELAY_BACKOFF_SECS: u64 = 120;

const EDIT_TOOLS: &[&str] = &["Write", "Edit", "NotebookEdit"];

// ── Authority ───────────────────────────────────────────────────────────

/// The authority's answer to a claim. Only the relay builds one, and the
/// tests' fake.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(feature = "relay"), allow(dead_code))]
pub enum ClaimReply {
    Granted,
    /// Another session holds an overlapping lease. `reason` is empty when the
    /// authority runs a claudectl that does not send it.
    Conflict {
        holder: String,
        reason: String,
    },
    /// The authority answered with an error, for example because the lease id
    /// belongs to a lease that is no longer active.
    Refused(String),
}

/// One fleet lease, as the authority lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetLease {
    pub id: String,
    /// `<session>@<peer>`.
    pub owner: String,
    pub resource: String,
}

/// The fleet lease calls the hook makes. Tests use a fake. `Err` means that
/// no answer came, so the hook does not know whether the request took effect.
pub trait Authority {
    fn claim(
        &self,
        lease_id: &str,
        session: &str,
        resource: &str,
        reason: &str,
    ) -> Result<ClaimReply, String>;
    /// `Ok` when the lease is released or was already gone.
    fn release(&self, lease_id: &str, session: &str) -> Result<(), String>;
    fn list(&self) -> Result<Vec<FleetLease>, String>;
}

// ── State ───────────────────────────────────────────────────────────────

/// What one session's hook remembers between calls, at
/// `~/.claudectl/coord/lease-hook/<session>.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub leases: Vec<HeldLease>,
    /// The last fetch per repo root.
    #[serde(default)]
    pub fetches: BTreeMap<String, FetchMark>,
    /// When the authority last failed to answer.
    #[serde(default)]
    pub relay_failed_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeldLease {
    pub resource: String,
    /// The repo root as `git rev-parse --show-toplevel` prints it.
    pub repo_root: String,
    /// The folder as the shared-paths file lists it, with a trailing `/`.
    pub folder: String,
    pub lease_id: String,
    /// When the authority last confirmed the lease. Zero when a claim got no
    /// answer, so the next edit asks again with the same id.
    pub checked_at: u64,
    pub last_edit: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FetchMark {
    pub at: u64,
    pub ok: bool,
}

impl State {
    fn relay_backed_off(&self, now: u64) -> bool {
        self.relay_failed_at
            .is_some_and(|t| now < t.saturating_add(RELAY_BACKOFF_SECS))
    }
}

/// `~/.claudectl/coord/lease-hook/`.
pub fn state_dir() -> Option<PathBuf> {
    claudectl_core::sys::home_dir().map(|h| h.join(".claudectl").join("coord").join("lease-hook"))
}

/// A session id that is safe in a file name and in a fleet owner.
pub fn valid_session(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 128
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn state_file(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("{session}.json"))
}

/// The session's state. A missing or unreadable file is an empty state.
pub fn load_state(dir: &Path, session: &str) -> State {
    std::fs::read_to_string(state_file(dir, session))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Write the state through a temporary file and a rename, so a reader never
/// sees half a file.
pub fn save_state(dir: &Path, session: &str, state: &State) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{session}.{}.tmp", std::process::id()));
    let body = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, state_file(dir, session)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

// ── Shared folders ──────────────────────────────────────────────────────

/// The folders in a shared-paths file, normalized to `a/b/`. A `#` starts a
/// comment. A line that leaves the repo (`..`) is dropped.
pub fn parse_shared_paths(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| normalize_folder(line.split('#').next().unwrap_or("")))
        .collect()
}

fn normalize_folder(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw
        .trim()
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return None;
    }
    Some(format!("{}/", parts.join("/")))
}

/// The most specific listed folder that holds `rel_file`, a repo-relative
/// path. Windows separators count as `/`; `case_insensitive` is for Windows
/// and macOS file systems.
pub fn match_folder<'a>(
    rel_file: &str,
    folders: &'a [String],
    case_insensitive: bool,
) -> Option<&'a str> {
    let rel: Vec<&str> = rel_file
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let mut rel = rel.join("/");
    if case_insensitive {
        rel = rel.to_lowercase();
    }
    folders
        .iter()
        .filter(|f| {
            if case_insensitive {
                rel.starts_with(&f.to_lowercase())
            } else {
                rel.starts_with(f.as_str())
            }
        })
        .max_by_key(|f| f.len())
        .map(String::as_str)
}

/// The machine-independent name of a repo, from its `origin` URL: host and
/// path, without scheme, user, port and `.git`, in lower case.
/// `https://github.com/Owner/Repo.git` and `git@github.com:owner/repo` both
/// give `github.com/owner/repo`.
pub fn repo_identity(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let joined = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            rest.to_string()
        } else {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?.split(':').next()?;
            format!("{host}/{path}")
        }
    } else if let Some((authority, path)) = scp_form(url) {
        let host = authority.rsplit('@').next()?;
        format!("{host}/{path}")
    } else {
        url.to_string()
    };
    let mut id = joined
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase();
    if let Some(stripped) = id.strip_suffix(".git") {
        id = stripped.to_string();
    }
    let id = id.trim_end_matches('/').to_string();
    (!id.is_empty()).then_some(id)
}

/// `user@host:path`, as opposed to a local path. A one-letter part before the
/// colon is a Windows drive, not a host.
fn scp_form(url: &str) -> Option<(&str, &str)> {
    let (before, after) = url.split_once(':')?;
    if before.len() <= 1 || before.contains('/') || before.contains('\\') {
        return None;
    }
    Some((before, after.trim_start_matches('/')))
}

// ── Push detection ──────────────────────────────────────────────────────

/// Whether a shell command runs `git push`, in any part of a chain.
pub fn is_git_push(command: &str) -> bool {
    command
        .split([';', '&', '|', '\n', '(', ')'])
        .any(|segment| {
            let mut tokens = segment
                .split_whitespace()
                .map(|t| t.trim_matches(|c| c == '"' || c == '\''));
            while let Some(t) = tokens.by_ref().next() {
                let base = t.rsplit(['/', '\\']).next().unwrap_or(t).to_lowercase();
                if base != "git" && base != "git.exe" {
                    continue;
                }
                while let Some(arg) = tokens.next() {
                    match arg {
                        "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                            tokens.next();
                        }
                        a if a.starts_with('-') => {}
                        sub => return sub == "push",
                    }
                }
                return false;
            }
            false
        })
}

/// Whether a Bash tool response shows that the command succeeded. Git prints
/// progress on stderr even when a push succeeds, so only its failure lines
/// count.
pub fn push_succeeded(response: &Value) -> bool {
    let flag = |k: &str| response.get(k).and_then(Value::as_bool) == Some(true);
    if flag("interrupted") || flag("is_error") || flag("isError") {
        return false;
    }
    for key in ["exit_code", "exitCode", "returnCode"] {
        if response
            .get(key)
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0)
        {
            return false;
        }
    }
    let text = match response {
        Value::String(s) => s.clone(),
        _ => ["stdout", "stderr", "output"]
            .iter()
            .filter_map(|k| response.get(*k).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    ![
        "! [rejected]",
        "! [remote rejected]",
        "error: failed to push",
        "fatal:",
    ]
    .iter()
    .any(|m| text.contains(m))
}

// ── Git ─────────────────────────────────────────────────────────────────

fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

/// Stdout of a git command that succeeded.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_command(dir)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_command(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `git fetch`, stopped after `timeout`. True when it finished and succeeded.
fn git_fetch(dir: &Path, timeout: Duration) -> bool {
    let Ok(mut child) = git_command(dir)
        .args(["fetch", "--quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// A file's repo and its path inside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Located {
    pub repo_root: String,
    pub rel: String,
}

/// Find the repo that holds `file`. The file and its folder may not exist
/// yet, so git runs in the nearest folder that does.
pub fn locate(file: &Path) -> Option<Located> {
    let mut dir = file.parent()?;
    while !dir.is_dir() {
        dir = dir.parent()?;
    }
    let out = git(dir, &["rev-parse", "--show-toplevel", "--show-prefix"])?;
    let mut lines = out.lines();
    let repo_root = lines.next()?.trim().to_string();
    let prefix = lines.next().unwrap_or("").trim();
    let rest: Vec<String> = file
        .strip_prefix(dir)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(Located {
        repo_root,
        rel: format!("{prefix}{}", rest.join("/")),
    })
}

/// The shared folder an edit touches.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedTarget {
    pub repo_root: String,
    pub folder: String,
}

fn shared_target(file: &Path, case_insensitive: bool) -> Option<SharedTarget> {
    let loc = locate(file)?;
    let text = std::fs::read_to_string(Path::new(&loc.repo_root).join(SHARED_PATHS_FILE)).ok()?;
    let folders = parse_shared_paths(&text);
    let folder = match_folder(&loc.rel, &folders, case_insensitive)?.to_string();
    Some(SharedTarget {
        repo_root: loc.repo_root,
        folder,
    })
}

/// The "pull first" notice: commits on the upstream of the current branch
/// that touch `folder` and are not in `HEAD`. `None` when there are none or
/// the branch has no upstream.
pub fn pull_first_notice(repo_root: &Path, folder: &str) -> Option<String> {
    let out = git(
        repo_root,
        &["log", "HEAD..@{u}", "--format=%h", "--", folder],
    )?;
    let shas: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let newest = shas.first()?;
    Some(if shas.len() == 1 {
        format!("pull first: {newest} changed {folder}")
    } else {
        format!(
            "pull first: {newest} changed {folder} ({} upstream commits touch it)",
            shas.len()
        )
    })
}

/// Whether every change to `folder` is on the upstream branch: no difference
/// between the upstream and `HEAD`, and nothing uncommitted.
pub fn folder_pushed(repo_root: &Path, folder: &str) -> bool {
    git_ok(
        repo_root,
        &["diff", "--quiet", "@{u}", "HEAD", "--", folder],
    ) && git(repo_root, &["status", "--porcelain", "--", folder])
        .is_some_and(|s| s.trim().is_empty())
}

// ── Events ──────────────────────────────────────────────────────────────

/// What a hook call needs besides its input.
pub struct Ctx<'a> {
    pub state_dir: PathBuf,
    pub now: u64,
    /// `None` when no lease authority is configured: the hook then only runs
    /// the git check.
    pub authority: Option<&'a dyn Authority>,
    pub host: String,
    pub fetch_timeout: Duration,
    pub case_insensitive: bool,
}

fn session_of(input: &Value) -> Option<&str> {
    input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| valid_session(s))
}

fn edited_file(input: &Value) -> Option<PathBuf> {
    let tool = input.get("tool_name").and_then(Value::as_str)?;
    if !EDIT_TOOLS.contains(&tool) {
        return None;
    }
    let tool_input = input.get("tool_input")?;
    let raw = tool_input
        .get("file_path")
        .or_else(|| tool_input.get("notebook_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        return Some(path);
    }
    let cwd = input.get("cwd").and_then(Value::as_str)?;
    Some(Path::new(cwd).join(path))
}

fn conflict_notice(folder: &str, holder: &str, reason: &str) -> String {
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    };
    format!(
        "{folder} is being changed by {holder}{why}. Pull its branch when it is released, or work elsewhere."
    )
}

/// PreToolUse: claim the folder's lease and run the git check. Returns the
/// advice to show, if any.
pub fn pre(input: &Value, ctx: &Ctx) -> Option<String> {
    let session = session_of(input)?;
    let file = edited_file(input)?;
    let target = shared_target(&file, ctx.case_insensitive)?;
    let root = PathBuf::from(&target.repo_root);
    let mut state = load_state(&ctx.state_dir, session);

    let fetch = match state.fetches.get(&target.repo_root) {
        Some(m) if ctx.now < m.at.saturating_add(FETCH_INTERVAL_SECS) => {
            if m.ok {
                FetchPlan::UseLast
            } else {
                FetchPlan::Skip
            }
        }
        _ => FetchPlan::Fetch,
    };

    let fetch_timeout = ctx.fetch_timeout;
    let folder = target.folder.as_str();
    let (lease_notice, (pull_notice, fetched)) = std::thread::scope(|s| {
        let git_check = s.spawn(|| git_part(&root, folder, fetch, fetch_timeout));
        let lease_notice = lease_part(&mut state, ctx, session, &target);
        (lease_notice, git_check.join().unwrap_or((None, None)))
    });

    if let Some(ok) = fetched {
        state
            .fetches
            .insert(target.repo_root.clone(), FetchMark { at: ctx.now, ok });
    }
    let _ = save_state(&ctx.state_dir, session, &state);

    let notices: Vec<String> = [lease_notice, pull_notice].into_iter().flatten().collect();
    (!notices.is_empty()).then(|| notices.join("\n"))
}

#[derive(Debug, Clone, Copy)]
enum FetchPlan {
    Fetch,
    /// A fetch succeeded recently: check against the refs it left.
    UseLast,
    /// A fetch failed recently: skip the check.
    Skip,
}

/// The git check. Also returns whether a fetch ran and succeeded.
fn git_part(
    root: &Path,
    folder: &str,
    plan: FetchPlan,
    timeout: Duration,
) -> (Option<String>, Option<bool>) {
    match plan {
        FetchPlan::Skip => (None, None),
        FetchPlan::UseLast => (pull_first_notice(root, folder), None),
        FetchPlan::Fetch => {
            if git_fetch(root, timeout) {
                (pull_first_notice(root, folder), Some(true))
            } else {
                (None, Some(false))
            }
        }
    }
}

fn lease_part(
    state: &mut State,
    ctx: &Ctx,
    session: &str,
    target: &SharedTarget,
) -> Option<String> {
    let authority = ctx.authority?;
    let root = Path::new(&target.repo_root);
    let identity = repo_identity(&git(root, &["remote", "get-url", "origin"])?)?;
    let resource = format!("{identity}/{}", target.folder);
    let now = ctx.now;

    if let Some(i) = state.leases.iter().position(|l| l.resource == resource) {
        state.leases[i].last_edit = now;
        if now < state.leases[i].checked_at.saturating_add(RECHECK_SECS)
            || state.relay_backed_off(now)
        {
            return None;
        }
        let reason = claim_reason(root, &ctx.host);
        let lease_id = state.leases[i].lease_id.clone();
        match authority.claim(&lease_id, session, &resource, &reason) {
            Ok(ClaimReply::Granted) => {
                state.leases[i].checked_at = now;
                state.relay_failed_at = None;
                return None;
            }
            Ok(ClaimReply::Conflict { holder, reason }) => {
                state.leases.remove(i);
                state.relay_failed_at = None;
                return Some(conflict_notice(&target.folder, &holder, &reason));
            }
            Ok(ClaimReply::Refused(_)) => {
                state.leases.remove(i);
            }
            Err(_) => {
                state.relay_failed_at = Some(now);
                return None;
            }
        }
    }
    if state.relay_backed_off(now) {
        return None;
    }

    let reason = claim_reason(root, &ctx.host);
    let lease_id = super::store::gen_id("lease");
    let held = |checked_at| HeldLease {
        resource: resource.clone(),
        repo_root: target.repo_root.clone(),
        folder: target.folder.clone(),
        lease_id: lease_id.clone(),
        checked_at,
        last_edit: now,
    };
    match authority.claim(&lease_id, session, &resource, &reason) {
        Ok(ClaimReply::Granted) => {
            state.leases.push(held(now));
            state.relay_failed_at = None;
            None
        }
        Ok(ClaimReply::Conflict { holder, reason }) => {
            state.relay_failed_at = None;
            Some(conflict_notice(&target.folder, &holder, &reason))
        }
        Ok(ClaimReply::Refused(_)) => None,
        Err(_) => {
            // The claim may have reached the authority. Keeping its id makes
            // the next edit ask again with it, which either confirms the lease
            // or creates it.
            state.leases.push(held(0));
            state.relay_failed_at = Some(now);
            None
        }
    }
}

fn claim_reason(root: &Path, host: &str) -> String {
    let branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "unknown branch".to_string());
    format!("{branch} on {host}")
}

/// PostToolUse: record edits, and release leases after a push or when idle.
pub fn post(input: &Value, ctx: &Ctx) {
    let Some(session) = session_of(input) else {
        return;
    };
    let mut state = load_state(&ctx.state_dir, session);
    if state.leases.is_empty() {
        return;
    }

    if let Some(file) = edited_file(input) {
        if let Some(target) = shared_target(&file, ctx.case_insensitive) {
            for l in state
                .leases
                .iter_mut()
                .filter(|l| l.repo_root == target.repo_root && l.folder == target.folder)
            {
                l.last_edit = ctx.now;
            }
        }
    }

    let mut to_release: BTreeSet<String> = idle_leases(&state, ctx.now);
    if pushed_now(input) {
        for l in &state.leases {
            if folder_pushed(Path::new(&l.repo_root), &l.folder) {
                to_release.insert(l.resource.clone());
            }
        }
    }

    if !to_release.is_empty() {
        if let Some(authority) = ctx.authority {
            let released = release_resources(authority, session, Some(&to_release));
            state.leases.retain(|l| !released.contains(&l.resource));
        }
    }
    let _ = save_state(&ctx.state_dir, session, &state);
}

/// The resources whose folder the session has not edited for
/// `IDLE_RELEASE_SECS`.
pub fn idle_leases(state: &State, now: u64) -> BTreeSet<String> {
    state
        .leases
        .iter()
        .filter(|l| now >= l.last_edit.saturating_add(IDLE_RELEASE_SECS))
        .map(|l| l.resource.clone())
        .collect()
}

fn pushed_now(input: &Value) -> bool {
    input.get("tool_name").and_then(Value::as_str) == Some("Bash")
        && input
            .get("tool_input")
            .and_then(|t| t.get("command"))
            .and_then(Value::as_str)
            .is_some_and(is_git_push)
        && input.get("tool_response").is_some_and(push_succeeded)
}

/// Release this session's fleet leases on `resources`, or on every resource
/// when `None`. Returns the resources this session no longer holds.
fn release_resources(
    authority: &dyn Authority,
    session: &str,
    resources: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let Ok(leases) = authority.list() else {
        return BTreeSet::new();
    };
    let mut failed = BTreeSet::new();
    for l in &leases {
        let mine = l.owner.split_once('@').map(|(s, _)| s) == Some(session);
        let wanted = resources.is_none_or(|r| r.contains(&l.resource));
        if mine && wanted && authority.release(&l.id, session).is_err() {
            failed.insert(l.resource.clone());
        }
    }
    let mut released: BTreeSet<String> = match resources {
        Some(r) => r.clone(),
        None => leases
            .iter()
            .filter(|l| l.owner.split_once('@').map(|(s, _)| s) == Some(session))
            .map(|l| l.resource.clone())
            .collect(),
    };
    released.retain(|r| !failed.contains(r));
    released
}

/// SessionEnd: release every fleet lease the session holds and forget its
/// state. A session that never touched a shared folder has no state file and
/// costs nothing here.
pub fn end(input: &Value, ctx: &Ctx) {
    let Some(session) = session_of(input) else {
        return;
    };
    let file = state_file(&ctx.state_dir, session);
    if !file.exists() {
        return;
    }
    if let Some(authority) = ctx.authority {
        release_resources(authority, session, None);
    }
    let _ = std::fs::remove_file(file);
}

// ── Entry point ─────────────────────────────────────────────────────────

/// `claudectl coord lease-hook <event>`. Prints at most one advisory hook
/// output and never fails.
pub fn run(event: &str) {
    let mut buf = String::new();
    if std::io::stdin().read_to_string(&mut buf).is_err() {
        return;
    }
    let Ok(input) = serde_json::from_str::<Value>(&buf) else {
        return;
    };
    let Some(state_dir) = state_dir() else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let authority = relay_authority::from_config();
    let ctx = Ctx {
        state_dir,
        now,
        authority: authority.as_ref().map(|a| a as &dyn Authority),
        host: host_name(),
        fetch_timeout: FETCH_TIMEOUT,
        case_insensitive: cfg!(any(windows, target_os = "macos")),
    };
    match event {
        "pre" => {
            if let Some(msg) = pre(&input, &ctx) {
                println!(
                    "{}",
                    json!({"hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "additionalContext": msg,
                    }})
                );
            }
        }
        "post" => post(&input, &ctx),
        "end" => end(&input, &ctx),
        _ => {}
    }
}

#[cfg(feature = "relay")]
fn host_name() -> String {
    crate::relay::hostname_short()
}

#[cfg(not(feature = "relay"))]
fn host_name() -> String {
    "unknown".to_string()
}

#[cfg(feature = "relay")]
mod relay_authority {
    use super::*;
    use crate::coord::store;
    use crate::coord::types::{Lease, LeaseMode};
    use crate::relay::MessageType;
    use crate::relay::lease::ClaimRequest;

    /// How long one request waits for the authority's answer.
    const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
    /// The most one call may take, connection included. A dial to a machine
    /// that is off can take longer than a hook may run.
    const CALL_BUDGET: Duration = Duration::from_secs(5);

    pub struct RelayAuthority;

    /// The authority from `[relay] lease_authority`, or `None` when it is not
    /// set.
    pub fn from_config() -> Option<RelayAuthority> {
        crate::config::Config::load()
            .relay?
            .lease_authority
            .map(|_| RelayAuthority)
    }

    fn call(msg_type: MessageType, payload: Value) -> Result<Value, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let reply = crate::coord::cli::fleet_ask(msg_type, payload, 1, ANSWER_TIMEOUT)
                .map_err(|e| e.to_string());
            let _ = tx.send(reply);
        });
        rx.recv_timeout(CALL_BUDGET)
            .map_err(|_| "no answer from the lease authority in time".to_string())?
    }

    impl Authority for RelayAuthority {
        fn claim(
            &self,
            lease_id: &str,
            session: &str,
            resource: &str,
            reason: &str,
        ) -> Result<ClaimReply, String> {
            let req = ClaimRequest {
                request_id: store::gen_id("req"),
                lease_id: lease_id.to_string(),
                session: session.to_string(),
                kind: store::PATH_GLOB.to_string(),
                value: resource.to_string(),
                mode: LeaseMode::Exclusive,
                ttl_secs: store::DEFAULT_LEASE_TTL_SECS,
                reason: reason.to_string(),
                wait: false,
                waiter_id: None,
            };
            let reply = call(MessageType::LeaseClaim, req.to_payload())?;
            let text = |k: &str| reply[k].as_str().unwrap_or("").to_string();
            Ok(match reply["outcome"].as_str().unwrap_or("") {
                "granted" => ClaimReply::Granted,
                "conflict" | "queued" => ClaimReply::Conflict {
                    holder: text("holder"),
                    reason: text("reason"),
                },
                _ => ClaimReply::Refused(text("message")),
            })
        }

        fn release(&self, lease_id: &str, session: &str) -> Result<(), String> {
            let reply = call(
                MessageType::LeaseRelease,
                json!({
                    "request_id": store::gen_id("req"),
                    "lease_id": lease_id,
                    "session": session,
                }),
            )?;
            match reply["outcome"].as_str().unwrap_or("") {
                "released" | "not_found" | "not_active" => Ok(()),
                other => Err(other.to_string()),
            }
        }

        fn list(&self) -> Result<Vec<FleetLease>, String> {
            let reply = call(
                MessageType::LeaseList,
                json!({"request_id": store::gen_id("req")}),
            )?;
            if reply["outcome"] != "list" {
                return Err("the lease authority did not list its leases".to_string());
            }
            let leases: Vec<Lease> =
                serde_json::from_value(reply["leases"].clone()).map_err(|e| e.to_string())?;
            Ok(leases
                .into_iter()
                .filter(|l| l.resource_kind == store::PATH_GLOB)
                .map(|l| FleetLease {
                    id: l.id,
                    owner: l.owner_session_id,
                    resource: l.resource_value,
                })
                .collect())
        }
    }
}

#[cfg(not(feature = "relay"))]
mod relay_authority {
    /// Without the relay there is no fleet lease. The `Authority` bound makes
    /// `from_config` type-check in `run`, and it never returns a value.
    pub enum RelayAuthority {}

    impl super::Authority for RelayAuthority {
        fn claim(&self, _: &str, _: &str, _: &str, _: &str) -> Result<super::ClaimReply, String> {
            match *self {}
        }
        fn release(&self, _: &str, _: &str) -> Result<(), String> {
            match *self {}
        }
        fn list(&self) -> Result<Vec<super::FleetLease>, String> {
            match *self {}
        }
    }

    pub fn from_config() -> Option<RelayAuthority> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    // ── Parsing and matching ──

    #[test]
    fn shared_paths_skip_comments_and_blank_lines_and_normalize() {
        let text = "# shared folders\n\nsdk/\n  generated  \nsrc\\render\\ # the renderer\n./tools//gen/\n../outside/\n/abs/\n";
        assert_eq!(
            parse_shared_paths(text),
            vec!["sdk/", "generated/", "src/render/", "tools/gen/", "abs/"]
        );
    }

    #[test]
    fn shared_paths_accept_crlf_line_ends() {
        assert_eq!(parse_shared_paths("sdk/\r\ngen/\r\n"), vec!["sdk/", "gen/"]);
    }

    fn folders(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_file_matches_the_most_specific_folder() {
        let f = folders(&["src/", "src/render/", "sdk/"]);
        assert_eq!(
            match_folder("src/render/gl.rs", &f, false),
            Some("src/render/")
        );
        assert_eq!(match_folder("src/main.rs", &f, false), Some("src/"));
        assert_eq!(match_folder("sdk/x/y.h", &f, false), Some("sdk/"));
        assert_eq!(match_folder("docs/a.md", &f, false), None);
    }

    #[test]
    fn a_folder_name_is_not_matched_as_a_prefix_of_another_name() {
        let f = folders(&["sdk/"]);
        assert_eq!(match_folder("sdk2/a.h", &f, false), None);
        assert_eq!(match_folder("sdk", &f, false), None);
    }

    #[test]
    fn windows_separators_and_case_match_when_case_insensitive() {
        let f = folders(&["src/Render/"]);
        assert_eq!(
            match_folder("src\\render\\gl.rs", &f, true),
            Some("src/Render/")
        );
        assert_eq!(
            match_folder("SRC/RENDER/gl.rs", &f, true),
            Some("src/Render/")
        );
        assert_eq!(match_folder("src\\render\\gl.rs", &f, false), None);
        assert_eq!(
            match_folder(".\\src\\Render\\gl.rs", &f, false),
            Some("src/Render/")
        );
    }

    #[test]
    fn repo_identity_is_the_same_for_https_and_ssh() {
        let want = Some("github.com/owner/repo".to_string());
        for url in [
            "https://github.com/Owner/Repo.git",
            "https://github.com/owner/repo",
            "https://user:token@github.com/owner/repo.git/",
            "git@github.com:owner/repo.git",
            "git@github.com:/owner/repo",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo.git",
            "  https://github.com/owner/repo.git\n",
        ] {
            assert_eq!(repo_identity(url), want, "{url}");
        }
    }

    #[test]
    fn repo_identity_keeps_a_local_path_and_rejects_empty() {
        assert_eq!(
            repo_identity("C:\\srv\\git\\Repo.git").as_deref(),
            Some("c:/srv/git/repo")
        );
        assert_eq!(
            repo_identity("/srv/git/repo.git").as_deref(),
            Some("/srv/git/repo")
        );
        assert_eq!(
            repo_identity("file:///srv/git/repo.git").as_deref(),
            Some("/srv/git/repo")
        );
        assert_eq!(repo_identity("  "), None);
    }

    // ── Push detection ──

    #[test]
    fn git_push_is_found_in_chains_and_with_global_options() {
        for cmd in [
            "git push",
            "git push -u origin main",
            "cargo test && git push",
            "git -C /c/code/x push origin HEAD",
            "git -c core.sshCommand=ssh push",
            "GIT_TRACE=1 git push",
            "/usr/bin/git push",
            "git.exe push",
            "git commit -m 'x'; git push",
        ] {
            assert!(is_git_push(cmd), "{cmd}");
        }
        for cmd in [
            "git status",
            "git commit -m push",
            "git log --grep push",
            "echo pushing",
            "git stash push",
            "",
        ] {
            assert!(!is_git_push(cmd), "{cmd}");
        }
    }

    #[test]
    fn push_success_reads_the_tool_response() {
        assert!(push_succeeded(&json!({
            "stdout": "",
            "stderr": "To github.com:o/r.git\n   abc..def  main -> main",
            "interrupted": false
        })));
        assert!(!push_succeeded(
            &json!({"stderr": " ! [rejected]  main -> main (fetch first)\nerror: failed to push some refs"})
        ));
        assert!(!push_succeeded(
            &json!({"stderr": "fatal: could not read from remote"})
        ));
        assert!(!push_succeeded(&json!({"stdout": "", "interrupted": true})));
        assert!(!push_succeeded(&json!({"exit_code": 1})));
        assert!(!push_succeeded(&json!({"is_error": true})));
        assert!(push_succeeded(&json!("Everything up-to-date")));
    }

    // ── State ──

    fn lease(resource: &str, last_edit: u64) -> HeldLease {
        HeldLease {
            resource: resource.to_string(),
            repo_root: "C:/code/r".to_string(),
            folder: "sdk/".to_string(),
            lease_id: format!("lease_{resource}"),
            checked_at: last_edit,
            last_edit,
        }
    }

    #[test]
    fn state_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::default();
        state.leases.push(lease("github.com/o/r/sdk/", 100));
        state
            .fetches
            .insert("C:/code/r".to_string(), FetchMark { at: 90, ok: true });
        state.relay_failed_at = Some(80);
        save_state(dir.path(), "sess-1", &state).unwrap();
        assert_eq!(load_state(dir.path(), "sess-1"), state);
        // A second save replaces the file rather than failing.
        state.leases.clear();
        save_state(dir.path(), "sess-1", &state).unwrap();
        assert_eq!(load_state(dir.path(), "sess-1"), state);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[test]
    fn a_missing_or_broken_state_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_state(dir.path(), "none"), State::default());
        std::fs::write(dir.path().join("bad.json"), "{not json").unwrap();
        assert_eq!(load_state(dir.path(), "bad"), State::default());
    }

    #[test]
    fn session_ids_that_are_unsafe_in_a_file_name_are_refused() {
        assert!(valid_session("0b6c1f2e-3a4d-4b5c-9d8e-7f6a5b4c3d2e"));
        assert!(!valid_session(""));
        assert!(!valid_session("../x"));
        assert!(!valid_session("a@b"));
        assert!(!valid_session(&"a".repeat(129)));
    }

    #[test]
    fn idle_release_picks_only_folders_not_edited_for_30_minutes() {
        let now = 10_000;
        let state = State {
            leases: vec![
                lease("old", now - IDLE_RELEASE_SECS),
                lease("older", now - IDLE_RELEASE_SECS - 1),
                lease("recent", now - IDLE_RELEASE_SECS + 1),
                lease("now", now),
            ],
            ..State::default()
        };
        let picked: Vec<String> = idle_leases(&state, now).into_iter().collect();
        assert_eq!(picked, vec!["old", "older"]);
    }

    // ── A fake authority ──

    #[derive(Default)]
    struct Fake {
        /// (id, owner, resource)
        leases: RefCell<Vec<FleetLease>>,
        /// A lease on `sdk/` held by another session: (holder, reason).
        other: Option<(String, String)>,
        released: RefCell<Vec<String>>,
        claims: RefCell<u32>,
        down: bool,
    }

    impl Authority for Fake {
        fn claim(
            &self,
            lease_id: &str,
            session: &str,
            resource: &str,
            _reason: &str,
        ) -> Result<ClaimReply, String> {
            *self.claims.borrow_mut() += 1;
            if self.down {
                return Err("down".into());
            }
            if let Some((holder, reason)) =
                self.other.as_ref().filter(|_| resource.ends_with("/sdk/"))
            {
                return Ok(ClaimReply::Conflict {
                    holder: holder.clone(),
                    reason: reason.clone(),
                });
            }
            let mut leases = self.leases.borrow_mut();
            if !leases.iter().any(|l| l.id == lease_id) {
                leases.push(FleetLease {
                    id: lease_id.to_string(),
                    owner: format!("{session}@pc-1"),
                    resource: resource.to_string(),
                });
            }
            Ok(ClaimReply::Granted)
        }

        fn release(&self, lease_id: &str, _session: &str) -> Result<(), String> {
            self.leases.borrow_mut().retain(|l| l.id != lease_id);
            self.released.borrow_mut().push(lease_id.to_string());
            Ok(())
        }

        fn list(&self) -> Result<Vec<FleetLease>, String> {
            if self.down {
                return Err("down".into());
            }
            Ok(self.leases.borrow().clone())
        }
    }

    #[test]
    fn release_takes_only_this_sessions_leases_on_the_named_resources() {
        let fake = Fake::default();
        fake.leases.borrow_mut().extend([
            FleetLease {
                id: "l1".into(),
                owner: "me@pc".into(),
                resource: "r/sdk/".into(),
            },
            FleetLease {
                id: "l2".into(),
                owner: "me@pc".into(),
                resource: "r/sdk/".into(),
            },
            FleetLease {
                id: "l3".into(),
                owner: "me@pc".into(),
                resource: "r/gen/".into(),
            },
            FleetLease {
                id: "l4".into(),
                owner: "meme@pc".into(),
                resource: "r/sdk/".into(),
            },
        ]);
        let want: BTreeSet<String> = ["r/sdk/".to_string()].into();
        let released = release_resources(&fake, "me", Some(&want));
        assert_eq!(released, want);
        assert_eq!(*fake.released.borrow(), vec!["l1", "l2"]);

        release_resources(&fake, "me", None);
        assert_eq!(*fake.released.borrow(), vec!["l1", "l2", "l3"]);
    }

    // ── Git repos ──

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A bare `origin`, clone `a` with an upstream, and clone `b`.
    struct Repos {
        _tmp: tempfile::TempDir,
        a: PathBuf,
        b: PathBuf,
    }

    fn repos() -> Repos {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&origin).unwrap();
        run_git(&origin, &["init", "--bare", "-b", "main"]);
        std::fs::create_dir_all(&a).unwrap();
        run_git(&a, &["init", "-b", "main"]);
        write(&a.join(SHARED_PATHS_FILE), "# shared\nsdk/\nother/\n");
        write(&a.join("sdk/a.h"), "a\n");
        write(&a.join("other/b.c"), "b\n");
        run_git(&a, &["add", "."]);
        run_git(&a, &["commit", "-m", "init"]);
        run_git(&a, &["remote", "add", "origin", origin.to_str().unwrap()]);
        run_git(&a, &["push", "-u", "origin", "main"]);
        run_git(
            tmp.path(),
            &["clone", origin.to_str().unwrap(), b.to_str().unwrap()],
        );
        Repos { _tmp: tmp, a, b }
    }

    fn ctx<'a>(state_dir: &Path, now: u64, authority: Option<&'a dyn Authority>) -> Ctx<'a> {
        Ctx {
            state_dir: state_dir.to_path_buf(),
            now,
            authority,
            host: "pc-1".to_string(),
            fetch_timeout: Duration::from_secs(30),
            case_insensitive: false,
        }
    }

    fn edit_input(session: &str, file: &Path) -> Value {
        json!({
            "session_id": session,
            "hook_event_name": "PreToolUse",
            "tool_name": "Edit",
            "tool_input": {"file_path": file.to_str().unwrap()},
        })
    }

    #[test]
    fn locate_finds_the_repo_path_of_a_file_that_does_not_exist_yet() {
        let r = repos();
        let loc = locate(&r.a.join("sdk").join("new").join("x.h")).unwrap();
        assert_eq!(loc.rel, "sdk/new/x.h");
        let root = std::fs::canonicalize(&loc.repo_root).unwrap();
        assert_eq!(root, std::fs::canonicalize(&r.a).unwrap());
    }

    #[test]
    fn the_git_check_reports_an_upstream_commit_that_touches_the_folder() {
        let r = repos();
        write(&r.b.join("sdk/a.h"), "changed by b\n");
        run_git(&r.b, &["commit", "-am", "b changes sdk"]);
        run_git(&r.b, &["push"]);
        let sha = run_git(&r.b, &["rev-parse", "--short", "HEAD"]);

        assert!(git_fetch(&r.a, Duration::from_secs(30)));
        assert_eq!(
            pull_first_notice(&r.a, "sdk/"),
            Some(format!("pull first: {sha} changed sdk/"))
        );
        assert_eq!(pull_first_notice(&r.a, "other/"), None);
    }

    #[test]
    fn pre_reports_the_conflict_and_the_pull_together_and_only_for_shared_folders() {
        let r = repos();
        write(&r.b.join("sdk/a.h"), "changed by b\n");
        run_git(&r.b, &["commit", "-am", "b changes sdk"]);
        run_git(&r.b, &["push"]);
        let sha = run_git(&r.b, &["rev-parse", "--short", "HEAD"]);

        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            other: Some(("mac-sess@macbook".into(), "sdk-fix on macbook".into())),
            ..Fake::default()
        };
        let c = ctx(state.path(), 1_000, Some(&fake));
        let msg = pre(&edit_input("s1", &r.a.join("sdk/a.h")), &c).unwrap();
        assert_eq!(
            msg,
            format!(
                "sdk/ is being changed by mac-sess@macbook (sdk-fix on macbook). \
                 Pull its branch when it is released, or work elsewhere.\n\
                 pull first: {sha} changed sdk/"
            )
        );
        assert_eq!(pre(&edit_input("s1", &r.a.join("other/b.c")), &c), None);
        assert_eq!(pre(&edit_input("s1", &r.a.join("README.md")), &c), None);
    }

    #[test]
    fn pre_without_an_authority_still_runs_the_git_check() {
        let r = repos();
        write(&r.b.join("sdk/a.h"), "changed by b\n");
        run_git(&r.b, &["commit", "-am", "b changes sdk"]);
        run_git(&r.b, &["push"]);
        let state = tempfile::tempdir().unwrap();
        let msg = pre(
            &edit_input("s1", &r.a.join("sdk/a.h")),
            &ctx(state.path(), 1_000, None),
        )
        .unwrap();
        assert!(msg.starts_with("pull first: "), "{msg}");
    }

    #[test]
    fn a_held_lease_is_not_claimed_again_on_every_edit() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let file = r.a.join("sdk/a.h");
        assert_eq!(
            pre(
                &edit_input("s1", &file),
                &ctx(state.path(), 1_000, Some(&fake))
            ),
            None
        );
        assert_eq!(
            pre(
                &edit_input("s1", &file),
                &ctx(state.path(), 1_010, Some(&fake))
            ),
            None
        );
        assert_eq!(*fake.claims.borrow(), 1);
        let held = load_state(state.path(), "s1");
        assert_eq!(held.leases.len(), 1);
        assert_eq!(held.leases[0].last_edit, 1_010);
        assert!(
            held.leases[0].resource.ends_with("/origin/sdk/"),
            "{held:?}"
        );

        // After the recheck interval, the same lease id is claimed again.
        pre(
            &edit_input("s1", &file),
            &ctx(state.path(), 1_000 + RECHECK_SECS, Some(&fake)),
        );
        assert_eq!(*fake.claims.borrow(), 2);
        assert_eq!(fake.leases.borrow().len(), 1);
    }

    #[test]
    fn a_dead_authority_is_not_asked_again_on_the_next_edit() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            down: true,
            ..Fake::default()
        };
        let file = r.a.join("other/b.c");
        assert_eq!(
            pre(
                &edit_input("s1", &file),
                &ctx(state.path(), 1_000, Some(&fake))
            ),
            None
        );
        assert_eq!(
            pre(
                &edit_input("s1", &file),
                &ctx(state.path(), 1_010, Some(&fake))
            ),
            None
        );
        assert_eq!(*fake.claims.borrow(), 1);
    }

    #[test]
    fn a_successful_push_releases_the_pushed_folder_only() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let c = ctx(state.path(), 1_000, Some(&fake));
        pre(&edit_input("s1", &r.a.join("sdk/a.h")), &c);
        pre(&edit_input("s1", &r.a.join("other/b.c")), &c);
        assert_eq!(fake.leases.borrow().len(), 2);

        write(&r.a.join("sdk/a.h"), "edited\n");
        run_git(&r.a, &["commit", "-am", "sdk edit"]);
        write(&r.a.join("other/b.c"), "not committed\n");
        run_git(&r.a, &["push"]);

        let push = json!({
            "session_id": "s1",
            "tool_name": "Bash",
            "tool_input": {"command": "git push"},
            "tool_response": {"stdout": "", "stderr": "To origin\n  a..b  main -> main", "interrupted": false},
        });
        post(&push, &c);
        let left: Vec<String> = fake
            .leases
            .borrow()
            .iter()
            .map(|l| l.resource.clone())
            .collect();
        assert_eq!(left.len(), 1);
        assert!(left[0].ends_with("/other/"), "{left:?}");
        assert_eq!(load_state(state.path(), "s1").leases.len(), 1);

        end(&json!({"session_id": "s1"}), &c);
        assert!(fake.leases.borrow().is_empty());
        assert!(!state.path().join("s1.json").exists());
    }

    #[test]
    fn an_idle_folder_is_released_by_any_post_event() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        pre(
            &edit_input("s1", &r.a.join("sdk/a.h")),
            &ctx(state.path(), 1_000, Some(&fake)),
        );
        let read =
            json!({"session_id": "s1", "tool_name": "Bash", "tool_input": {"command": "ls"}});
        post(
            &read,
            &ctx(state.path(), 1_000 + IDLE_RELEASE_SECS - 1, Some(&fake)),
        );
        assert_eq!(fake.leases.borrow().len(), 1);
        post(
            &read,
            &ctx(state.path(), 1_000 + IDLE_RELEASE_SECS, Some(&fake)),
        );
        assert!(fake.leases.borrow().is_empty());
        assert!(load_state(state.path(), "s1").leases.is_empty());
    }
}
