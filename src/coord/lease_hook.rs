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
//! - `end` (SessionEnd): starts `end-worker` as a detached process and returns
//!   at once, because Claude Code gives SessionEnd hooks 1.5 s in total and a
//!   plugin hook cannot raise that. The worker releases every fleet lease the
//!   authority lists for the session, and then deletes the session's state.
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
/// After the hook could not reach the authority, it does not ask it again for
/// this long, so that every edit does not wait for a dead relay.
const RELAY_BACKOFF_SECS: u64 = 120;
/// After this many calls in a row were sent and got no answer, the hook does
/// not ask for `NO_ANSWER_BACKOFF_SECS`. One call without an answer is normal
/// when two requests from this machine meet at the authority. A run of them
/// means that the authority accepts connections and does not answer.
const NO_ANSWER_STREAK: u32 = 2;
const NO_ANSWER_BACKOFF_SECS: u64 = 60;
/// The most one authority call may take, connection included.
pub const CALL_BUDGET: Duration = Duration::from_secs(5);
/// Each event's time limit. `pre` stays under its 10 s hook timeout, `post`
/// under its 15 s.
const PRE_BUDGET: Duration = Duration::from_secs(7);
const POST_BUDGET: Duration = Duration::from_secs(10);
const END_WORKER_BUDGET: Duration = Duration::from_secs(60);
/// How long a hook waits for another hook of its session to finish with the
/// state file, and when it takes over a lock file that a killed hook left.
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STALE: Duration = Duration::from_secs(20);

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

/// Why an authority call has no answer. In both cases the hook does not know
/// whether the request took effect. Only the relay builds one, and the tests'
/// fake.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(feature = "relay"), allow(dead_code))]
pub enum CallError {
    /// The authority could not be reached, or no authority is set up.
    Unreachable(String),
    /// The request was sent and no answer came. The authority keeps one reply
    /// handle per peer, so another request from this machine can take the
    /// answer. This does not mean that the relay is down.
    NoAnswer,
}

/// The fleet lease calls the hook makes. Tests use a fake.
pub trait Authority {
    fn claim(
        &self,
        lease_id: &str,
        session: &str,
        resource: &str,
        reason: &str,
    ) -> Result<ClaimReply, CallError>;
    /// `Ok` when the authority answered that the lease is released, was
    /// already gone, or is not this session's.
    fn release(&self, lease_id: &str, session: &str) -> Result<(), CallError>;
    fn list(&self) -> Result<Vec<FleetLease>, CallError>;
}

// ── State ───────────────────────────────────────────────────────────────

/// What one session's hook remembers between calls, at
/// `~/.claudectl/coord/lease-hook/<session>.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub leases: Vec<HeldLease>,
    /// The last fetch per repo root, keyed by `root_key`.
    #[serde(default)]
    pub fetches: BTreeMap<String, FetchMark>,
    /// When the hook last could not reach the authority.
    #[serde(default)]
    pub relay_failed_at: Option<u64>,
    /// How many calls in a row were sent and got no answer.
    #[serde(default)]
    pub no_answer_streak: u32,
    /// When the last streak of `NO_ANSWER_STREAK` calls without an answer
    /// ended.
    #[serde(default)]
    pub no_answer_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeldLease {
    pub resource: String,
    /// The repo root from `root_from_cdup`.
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
            || self
                .no_answer_at
                .is_some_and(|t| now < t.saturating_add(NO_ANSWER_BACKOFF_SECS))
    }

    /// Record how an authority call ended: answered, sent without an
    /// answer, or not sent.
    fn record_call<T>(&mut self, result: &Result<T, CallError>, now: u64) {
        match result {
            Ok(_) => {
                self.relay_failed_at = None;
                self.no_answer_streak = 0;
                self.no_answer_at = None;
            }
            Err(CallError::NoAnswer) => {
                self.no_answer_streak += 1;
                if self.no_answer_streak >= NO_ANSWER_STREAK {
                    self.no_answer_at = Some(now);
                }
            }
            Err(CallError::Unreachable(_)) => self.relay_failed_at = Some(now),
        }
    }

    fn relay_health(&self) -> (Option<u64>, u32, Option<u64>) {
        (
            self.relay_failed_at,
            self.no_answer_streak,
            self.no_answer_at,
        )
    }

    fn set_relay_health(
        &mut self,
        (failed_at, streak, no_answer_at): (Option<u64>, u32, Option<u64>),
    ) {
        self.relay_failed_at = failed_at;
        self.no_answer_streak = streak;
        self.no_answer_at = no_answer_at;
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

/// A lock file that keeps two hooks of one session from saving over each
/// other's change. It holds a token unique to its taker. Dropping it removes
/// the file only while the file still holds that token, so a hook whose stale
/// lock another hook took over does not remove the new lock.
struct StateLock {
    path: PathBuf,
    token: String,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).is_ok_and(|t| t == self.token) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn unique_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut random = [0u8; 8];
    let _ = claudectl_core::sys::fill_random(&mut random);
    let random: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{nanos}-{random}", std::process::id())
}

fn is_stale(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > LOCK_STALE)
}

/// Take the session's lock file, waiting up to `wait`. A lock file older than
/// `LOCK_STALE` belongs to a hook that was killed, and is taken over.
fn lock_state(dir: &Path, session: &str, wait: Duration) -> Option<StateLock> {
    use std::io::Write;
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(format!("{session}.lock"));
    let token = unique_token();
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let _ = file.write_all(token.as_bytes());
                return Some(StateLock { path, token });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_stale(&path) {
                    take_over_stale(&path, &token);
                    continue;
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// Move a stale lock file aside. A rename is atomic, so when two hooks find
/// the same stale lock, only one of them moves it. Between the age check and
/// the rename, another hook can replace the stale lock with a live one. The
/// moved file is then young, and is linked back unless a third lock exists.
fn take_over_stale(path: &Path, token: &str) {
    let aside = path.with_extension(format!("lock.{token}"));
    if std::fs::rename(path, &aside).is_err() {
        return;
    }
    if !is_stale(&aside) {
        let _ = std::fs::hard_link(&aside, path);
    }
    let _ = std::fs::remove_file(&aside);
}

/// Load the state, change it and save it under the session's lock. A hook
/// decides on the state it loaded at its start and applies only its own
/// changes here, so a change another hook saved in between is kept. When the
/// lock is not free within `wait`, the change is saved without it.
fn update_state(dir: &Path, session: &str, wait: Duration, change: impl FnOnce(&mut State)) {
    let _lock = lock_state(dir, session, wait);
    let mut state = load_state(dir, session);
    change(&mut state);
    let _ = save_state(dir, session, &state);
}

/// Delete the session's state under its lock.
fn remove_state(dir: &Path, session: &str) {
    let _lock = lock_state(dir, session, LOCK_WAIT);
    let _ = std::fs::remove_file(state_file(dir, session));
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

/// A repo root in one spelling: `/` separators, a lower-case drive letter, no
/// trailing `/`. Git prints `C:/x` and a tool can give `c:\x` for one folder.
pub fn normalize_root(raw: &str) -> String {
    let mut root = raw.trim().replace('\\', "/");
    while root.len() > 1 && root.ends_with('/') && !root.ends_with(":/") {
        root.pop();
    }
    let bytes = root.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        root.replace_range(0..1, &root[0..1].to_ascii_lowercase());
    }
    root
}

/// The key of a repo root in `State::fetches`.
fn root_key(root: &str, case_insensitive: bool) -> String {
    let root = normalize_root(root);
    if case_insensitive {
        root.to_lowercase()
    } else {
        root
    }
}

fn same_root(a: &str, b: &str, case_insensitive: bool) -> bool {
    root_key(a, case_insensitive) == root_key(b, case_insensitive)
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

#[cfg(test)]
thread_local! {
    /// The git a test runs instead of the one on PATH, on its own thread.
    static TEST_GIT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn git_program() -> PathBuf {
    #[cfg(test)]
    if let Some(git) = TEST_GIT.with(|g| g.borrow().clone()) {
        return git;
    }
    PathBuf::from("git")
}

fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new(git_program());
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        // MSYS2's git expands `{`, `}`, `*`, `?` and `[` in the arguments a
        // Windows program gives it, such as a folder name or a ref. `noglob`
        // turns that off. Other git builds ignore the variable.
        .env("MSYS", "noglob")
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
///
/// The root comes from the folder git ran in and the relative `--show-cdup`,
/// because on Windows the git of MSYS2 or Git for Windows' bash prints `/c/x`
/// for `C:\x`, and a hook's bash puts that git first on PATH. Git computes
/// the cdup from the real path, so when the folder is reached through a
/// junction or a symlink, the cdup does not fit the given path. The root is
/// then the top level git prints, in Windows form.
pub fn locate(file: &Path) -> Option<Located> {
    let mut dir = file.parent()?;
    while !dir.is_dir() {
        dir = dir.parent()?;
    }
    let out = git(
        dir,
        &[
            "rev-parse",
            "--show-cdup",
            "--show-prefix",
            "--show-toplevel",
        ],
    )?;
    let mut lines = out.lines();
    let cdup = lines.next()?.trim();
    let prefix = lines.next().unwrap_or("").trim();
    let toplevel = lines.next().unwrap_or("").trim();
    let mut repo_root = root_from_cdup(dir, cdup);
    if !same_folder(&Path::new(&repo_root).join(prefix), dir) {
        if toplevel.is_empty() {
            return None;
        }
        repo_root = if cfg!(windows) {
            let msys = msys_root(&git_program()).map(|p| p.to_string_lossy().into_owned());
            normalize_root(&msys_path_to_windows(toplevel, msys.as_deref()))
        } else {
            normalize_root(toplevel)
        };
    }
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

/// Whether two paths are one folder on disk. False when either cannot be
/// resolved.
fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// A path as MSYS2 git prints it, in the form a Windows program can open.
/// `/c/Users/x` becomes `C:/Users/x`. A path inside the MSYS2 install, such
/// as `/tmp/x` for `C:\msys64\tmp\x`, becomes `msys_root` plus the path.
/// Any other path, or a path with no drive letter when `msys_root` is None,
/// is returned as it is.
pub fn msys_path_to_windows(path: &str, msys_root: Option<&str>) -> String {
    let bytes = path.as_bytes();
    let is_drive = bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/');
    if !is_drive {
        return match msys_root {
            Some(root) if path.starts_with('/') => {
                let root = root.replace('\\', "/");
                format!("{}{path}", root.trim_end_matches('/'))
            }
            _ => path.to_string(),
        };
    }
    let drive = (bytes[1] as char).to_ascii_uppercase();
    let rest = &path[2..];
    if rest.is_empty() {
        format!("{drive}:/")
    } else {
        format!("{drive}:{rest}")
    }
}

/// The MSYS2 install that `git` belongs to, such as `C:\msys64` for
/// `C:\msys64\usr\bin\git.exe`. A bare name is looked up on PATH, as
/// `Command` does. None for a git that is not in a `usr\bin` folder, such as
/// a native Windows git, which prints Windows paths.
fn msys_root(git: &Path) -> Option<PathBuf> {
    let exe = if git.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        git.to_path_buf()
    } else {
        find_on_path(git)?
    };
    let bin = exe.parent()?;
    let usr = bin.parent()?;
    let is_usr_bin = bin.file_name()?.eq_ignore_ascii_case("bin")
        && usr.file_name()?.eq_ignore_ascii_case("usr");
    if !is_usr_bin {
        return None;
    }
    usr.parent().map(Path::to_path_buf)
}

/// The first file on PATH named `name`, with `.exe` added when it has no
/// extension.
fn find_on_path(name: &Path) -> Option<PathBuf> {
    let name = if name.extension().is_none() && cfg!(windows) {
        name.with_extension("exe")
    } else {
        name.to_path_buf()
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&name))
        .find(|p| p.is_file())
}

/// The repo root, from the folder git ran in and its `--show-cdup` output,
/// which is empty at the root and `../` once per level below it.
pub fn root_from_cdup(dir: &Path, cdup: &str) -> String {
    let mut root = dir.to_path_buf();
    for part in cdup.split(['/', '\\']) {
        match part {
            ".." => {
                root.pop();
            }
            "" | "." => {}
            other => root.push(other),
        }
    }
    normalize_root(&root.to_string_lossy())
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

/// The full ref of the current branch's upstream, such as
/// `refs/remotes/origin/main`. `None` on a detached HEAD or a branch without
/// an upstream.
///
/// The hook does not write `@{u}`. The git in MSYS2's `/usr/bin`, which a
/// hook's bash puts first on PATH on Windows, expands braces in the arguments
/// a Windows program gives it, so git gets `@u`.
fn upstream_ref(repo_root: &Path) -> Option<String> {
    let branch = git(repo_root, &["symbolic-ref", "-q", "HEAD"])?;
    let upstream = git(
        repo_root,
        &["for-each-ref", "--format=%(upstream)", branch.trim()],
    )?;
    let upstream = upstream.trim();
    (!upstream.is_empty()).then(|| upstream.to_string())
}

/// The "pull first" notice: commits on the upstream of the current branch
/// that touch `folder` and are not in `HEAD`. `None` when there are none or
/// the branch has no upstream.
pub fn pull_first_notice(repo_root: &Path, folder: &str) -> Option<String> {
    let range = format!("HEAD..{}", upstream_ref(repo_root)?);
    let out = git(repo_root, &["log", &range, "--format=%h", "--", folder])?;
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
    upstream_ref(repo_root).is_some_and(|upstream| {
        git_ok(
            repo_root,
            &["diff", "--quiet", &upstream, "HEAD", "--", folder],
        )
    }) && git(repo_root, &["status", "--porcelain", "--", folder])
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
    /// No authority call starts unless it can finish by this time.
    pub deadline: Instant,
}

impl Ctx<'_> {
    fn has_time_for_a_call(&self) -> bool {
        Instant::now() + CALL_BUDGET <= self.deadline
    }

    /// How long to wait for the state lock: `LOCK_WAIT`, or less when the
    /// deadline is closer.
    fn lock_wait(&self) -> Duration {
        LOCK_WAIT.min(self.deadline.saturating_duration_since(Instant::now()))
    }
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
    let key = root_key(&target.repo_root, ctx.case_insensitive);
    let loaded = load_state(&ctx.state_dir, session);

    let fetch = match loaded.fetches.get(&key) {
        Some(m) if ctx.now < m.at.saturating_add(FETCH_INTERVAL_SECS) => {
            if m.ok {
                FetchPlan::UseLast
            } else {
                FetchPlan::Skip
            }
        }
        _ => FetchPlan::Fetch,
    };

    let mut work = loaded.clone();
    let fetch_timeout = ctx.fetch_timeout;
    let folder = target.folder.as_str();
    let ((lease_notice, resource), (pull_notice, fetched)) = std::thread::scope(|s| {
        let git_check = s.spawn(|| git_part(&root, folder, fetch, fetch_timeout));
        let lease = lease_part(&mut work, ctx, session, &target);
        (lease, git_check.join().unwrap_or((None, None)))
    });

    update_state(&ctx.state_dir, session, ctx.lock_wait(), |state| {
        if let Some(resource) = &resource {
            let entry = |s: &State| s.leases.iter().find(|l| &l.resource == resource).cloned();
            let loaded_id = entry(&loaded).map(|l| l.lease_id);
            merge_lease(state, resource, loaded_id.as_deref(), entry(&work));
        }
        if work.relay_health() != loaded.relay_health() {
            state.set_relay_health(work.relay_health());
        }
        if let Some(ok) = fetched {
            state.fetches.insert(key, FetchMark { at: ctx.now, ok });
        }
    });

    let notices: Vec<String> = [lease_notice, pull_notice].into_iter().flatten().collect();
    (!notices.is_empty()).then(|| notices.join("\n"))
}

/// Apply `pre`'s result for one resource to freshly loaded state. `loaded_id`
/// is the lease id `pre` started with, `ours` the entry it ended with.
///
/// - A new claim (a lease id `pre` did not start with) replaces the entry.
/// - A refresh of the lease `pre` started with is kept only while the fresh
///   state still has that lease: a `post` that ran in parallel may have
///   released it.
/// - A lease `pre` dropped is removed only if the fresh state still has it.
fn merge_lease(
    state: &mut State,
    resource: &str,
    loaded_id: Option<&str>,
    ours: Option<HeldLease>,
) {
    let fresh = state.leases.iter().position(|l| l.resource == resource);
    let fresh_id = fresh.map(|i| state.leases[i].lease_id.clone());
    match ours {
        Some(entry) if Some(entry.lease_id.as_str()) != loaded_id => {
            state.leases.retain(|l| l.resource != resource);
            state.leases.push(entry);
        }
        Some(entry) => {
            if let Some(i) = fresh.filter(|_| fresh_id.as_deref() == Some(entry.lease_id.as_str()))
            {
                state.leases[i] = entry;
            }
        }
        None => {
            if let Some(i) =
                fresh.filter(|_| loaded_id.is_some() && fresh_id.as_deref() == loaded_id)
            {
                state.leases.remove(i);
            }
        }
    }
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

/// Claim or confirm the folder's lease in `state`. Returns the conflict
/// notice, and the resource whose entry in `state` the caller must save.
fn lease_part(
    state: &mut State,
    ctx: &Ctx,
    session: &str,
    target: &SharedTarget,
) -> (Option<String>, Option<String>) {
    let Some(authority) = ctx.authority else {
        return (None, None);
    };
    let root = Path::new(&target.repo_root);
    let Some(identity) =
        git(root, &["remote", "get-url", "origin"]).and_then(|url| repo_identity(&url))
    else {
        return (None, None);
    };
    let resource = format!("{identity}/{}", target.folder);
    let now = ctx.now;
    let done = |notice: Option<String>| (notice, Some(resource.clone()));

    if let Some(i) = state.leases.iter().position(|l| l.resource == resource) {
        state.leases[i].last_edit = now;
        if now < state.leases[i].checked_at.saturating_add(RECHECK_SECS)
            || state.relay_backed_off(now)
        {
            return done(None);
        }
        let reason = claim_reason(root, &ctx.host);
        if !ctx.has_time_for_a_call() {
            return done(None);
        }
        let lease_id = state.leases[i].lease_id.clone();
        let result = authority.claim(&lease_id, session, &resource, &reason);
        state.record_call(&result, now);
        match result {
            Ok(ClaimReply::Granted) => {
                state.leases[i].checked_at = now;
                return done(None);
            }
            Ok(ClaimReply::Conflict { holder, reason }) => {
                state.leases.remove(i);
                return done(Some(conflict_notice(&target.folder, &holder, &reason)));
            }
            Ok(ClaimReply::Refused(_)) => {
                state.leases.remove(i);
            }
            Err(_) => return done(None),
        }
    }
    if state.relay_backed_off(now) {
        return done(None);
    }
    let reason = claim_reason(root, &ctx.host);
    if !ctx.has_time_for_a_call() {
        return done(None);
    }

    let lease_id = super::store::gen_id("lease");
    let held = |checked_at| HeldLease {
        resource: resource.clone(),
        repo_root: target.repo_root.clone(),
        folder: target.folder.clone(),
        lease_id: lease_id.clone(),
        checked_at,
        last_edit: now,
    };
    let result = authority.claim(&lease_id, session, &resource, &reason);
    state.record_call(&result, now);
    match result {
        Ok(ClaimReply::Granted) => {
            state.leases.push(held(now));
            done(None)
        }
        Ok(ClaimReply::Conflict { holder, reason }) => {
            done(Some(conflict_notice(&target.folder, &holder, &reason)))
        }
        Ok(ClaimReply::Refused(_)) => done(None),
        Err(_) => {
            // The claim may have reached the authority. Keeping its id makes
            // the next edit ask again with it, which either confirms the lease
            // or creates it.
            state.leases.push(held(0));
            done(None)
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
    let mut work = load_state(&ctx.state_dir, session);
    if work.leases.is_empty() {
        return;
    }

    let edited = edited_file(input).and_then(|f| shared_target(&f, ctx.case_insensitive));
    let is_edited = |l: &HeldLease, t: &SharedTarget| {
        same_root(&l.repo_root, &t.repo_root, ctx.case_insensitive) && l.folder == t.folder
    };
    if let Some(target) = &edited {
        for l in work.leases.iter_mut().filter(|l| is_edited(l, target)) {
            l.last_edit = ctx.now;
        }
    }

    let mut to_release: BTreeSet<String> = idle_leases(&work, ctx.now);
    if pushed_now(input) {
        for l in &work.leases {
            if folder_pushed(Path::new(&l.repo_root), &l.folder) {
                to_release.insert(l.resource.clone());
            }
        }
    }

    let released = match ctx.authority {
        Some(authority) if !to_release.is_empty() => {
            release_resources(authority, session, Some(&to_release), ctx)
        }
        _ => BTreeSet::new(),
    };
    update_state(&ctx.state_dir, session, ctx.lock_wait(), |state| {
        if let Some(target) = &edited {
            for l in state.leases.iter_mut().filter(|l| is_edited(l, target)) {
                l.last_edit = ctx.now;
            }
        }
        state.leases.retain(|l| !released.contains(&l.resource));
    });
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
/// when `None`, as long as `ctx` has time. Returns the resources this session
/// no longer holds.
fn release_resources(
    authority: &dyn Authority,
    session: &str,
    resources: Option<&BTreeSet<String>>,
    ctx: &Ctx,
) -> BTreeSet<String> {
    if !ctx.has_time_for_a_call() {
        return BTreeSet::new();
    }
    let Ok(leases) = authority.list() else {
        return BTreeSet::new();
    };
    let mine = |l: &&FleetLease| l.owner.split_once('@').map(|(s, _)| s) == Some(session);
    let mut not_released = BTreeSet::new();
    for l in leases.iter().filter(mine) {
        if !resources.is_none_or(|r| r.contains(&l.resource)) {
            continue;
        }
        if !ctx.has_time_for_a_call() || authority.release(&l.id, session).is_err() {
            not_released.insert(l.resource.clone());
        }
    }
    let mut released: BTreeSet<String> = match resources {
        Some(r) => r.clone(),
        None => leases
            .iter()
            .filter(mine)
            .map(|l| l.resource.clone())
            .collect(),
    };
    released.retain(|r| !not_released.contains(r));
    released
}

/// SessionEnd: start the end worker for the session and return. Without an
/// authority, or when the worker cannot start, only the state is deleted; a
/// lease the session still holds then expires at its TTL.
pub fn end(input: &Value, ctx: &Ctx, start_worker: impl FnOnce(&str) -> std::io::Result<()>) {
    let Some(session) = session_of(input) else {
        return;
    };
    if ctx.authority.is_some() && start_worker(session).is_ok() {
        return;
    }
    remove_state(&ctx.state_dir, session);
}

/// The end worker: delete the session's state, then release every fleet lease
/// the authority lists for the session. The state goes first, so a worker
/// that dies leaves none behind. It asks the authority even when there was no
/// state file, because a hook killed before it saved can leave a granted lease
/// that no file records.
pub fn end_worker(session: &str, ctx: &Ctx) {
    end_worker_with(session, ctx, &std::thread::sleep);
}

/// `end_worker` with the wait between tries given, so that tests do not
/// sleep.
fn end_worker_with(session: &str, ctx: &Ctx, sleep: &dyn Fn(Duration)) {
    if !valid_session(session) {
        return;
    }
    remove_state(&ctx.state_dir, session);
    let Some(authority) = ctx.authority else {
        return;
    };
    let Some(leases) = with_retries(ctx, sleep, || authority.list()) else {
        return;
    };
    for lease in leases
        .iter()
        .filter(|l| l.owner.split_once('@').map(|(s, _)| s) == Some(session))
    {
        with_retries(ctx, sleep, || authority.release(&lease.id, session));
    }
}

/// Call `call` until it gets an answer or `ctx` has no time left for another
/// try. The end worker uses it because an authority older than the
/// per-connection reply handles in `relay/transient.rs` keeps one reply
/// handle per peer: when another process on this machine asks at the same
/// moment, both requests can lose their answers, several times in a row.
fn with_retries<T>(
    ctx: &Ctx,
    sleep: &dyn Fn(Duration),
    mut call: impl FnMut() -> Result<T, CallError>,
) -> Option<T> {
    let mut tries: u32 = 0;
    loop {
        if !ctx.has_time_for_a_call() {
            return None;
        }
        if let Ok(answer) = call() {
            return Some(answer);
        }
        sleep(retry_delay(tries, jitter_millis()));
        tries += 1;
    }
}

/// The wait after try `tries` (from 0): 1 s, 2 s, 4 s, then 5 s, plus
/// `jitter_ms`. The jitter keeps two processes that failed together from
/// asking again together.
fn retry_delay(tries: u32, jitter_ms: u64) -> Duration {
    let base_ms = 1000u64.saturating_mul(1 << tries.min(3)).min(5000);
    Duration::from_millis(base_ms + jitter_ms)
}

/// 0 to 499 ms.
fn jitter_millis() -> u64 {
    let mut bytes = [0u8; 2];
    let _ = claudectl_core::sys::fill_random(&mut bytes);
    u64::from(u16::from_le_bytes(bytes)) % 500
}

/// Start `claudectl coord lease-hook end-worker <session>` as a process that
/// outlives the hook, with no console and no standard streams.
fn start_end_worker(session: &str) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let command = || {
        let mut cmd = Command::new(&exe);
        cmd.args(["coord", "lease-hook", "end-worker", session])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // A job that the hook runs in may end every process in it when the
        // hook ends. Breaking away from it fails when the job does not allow
        // that, and then the worker starts inside the job.
        command()
            .creation_flags(detached | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .or_else(|_| command().creation_flags(detached).spawn())
            .map(|_| ())
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command().process_group(0).spawn().map(|_| ())
    }
    #[cfg(not(any(windows, unix)))]
    {
        command().spawn().map(|_| ())
    }
}

// ── Entry point ─────────────────────────────────────────────────────────

/// `claudectl coord lease-hook <event> [session]`. Prints at most one
/// advisory hook output and never fails. `end-worker` takes the session as
/// an argument and reads no input.
pub fn run(event: &str, session: Option<&str>) {
    let started = Instant::now();
    let input = if event == "end-worker" {
        Value::Null
    } else {
        let mut buf = String::new();
        if std::io::stdin().read_to_string(&mut buf).is_err() {
            return;
        }
        let Ok(input) = serde_json::from_str::<Value>(&buf) else {
            return;
        };
        input
    };
    let Some(state_dir) = state_dir() else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let budget = match event {
        "pre" => PRE_BUDGET,
        "post" => POST_BUDGET,
        "end-worker" => END_WORKER_BUDGET,
        _ => Duration::ZERO,
    };
    let authority = relay_authority::from_config();
    let ctx = Ctx {
        state_dir,
        now,
        authority: authority.as_ref().map(|a| a as &dyn Authority),
        host: host_name(),
        fetch_timeout: FETCH_TIMEOUT,
        case_insensitive: cfg!(any(windows, target_os = "macos")),
        deadline: started + budget,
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
        "end" => end(&input, &ctx, start_end_worker),
        "end-worker" => {
            if let Some(session) = session {
                end_worker(session, &ctx);
            }
        }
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
    use crate::relay::lease::{ClaimRequest, NO_ANSWER};

    /// Two attempts that each wait this long for an answer fit in
    /// `CALL_BUDGET` with time left for the connections.
    const ANSWER_TIMEOUT: Duration = Duration::from_millis(1800);
    const ATTEMPTS: u32 = 2;

    pub struct RelayAuthority;

    /// The authority from `[relay] lease_authority`, or `None` when it is not
    /// set.
    pub fn from_config() -> Option<RelayAuthority> {
        crate::config::Config::load()
            .relay?
            .lease_authority
            .map(|_| RelayAuthority)
    }

    /// One request, on a thread, so that a dial to a machine that is off
    /// cannot hold the hook past `CALL_BUDGET`. When the budget runs out after
    /// the request was sent, the authority was reached and did not answer.
    ///
    /// A thread that runs out of budget keeps running, and can still get its
    /// answer later. It cannot take the answer to the next call: each call
    /// dials its own connection with its own registry, and `request_with`
    /// accepts only a reply with its own request id.
    fn call(msg_type: MessageType, payload: Value) -> Result<Value, CallError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent_by_thread = sent.clone();
        std::thread::spawn(move || {
            let reply = crate::coord::cli::fleet_ask(
                msg_type,
                payload,
                ATTEMPTS,
                ANSWER_TIMEOUT,
                &sent_by_thread,
            )
            .map_err(|e| e.to_string());
            let _ = tx.send(reply);
        });
        match rx.recv_timeout(CALL_BUDGET) {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) if e.starts_with(NO_ANSWER) => Err(CallError::NoAnswer),
            Ok(Err(e)) => Err(CallError::Unreachable(e)),
            Err(_) if sent.load(std::sync::atomic::Ordering::SeqCst) => Err(CallError::NoAnswer),
            Err(_) => Err(CallError::Unreachable(
                "could not reach the lease authority in time".to_string(),
            )),
        }
    }

    impl Authority for RelayAuthority {
        fn claim(
            &self,
            lease_id: &str,
            session: &str,
            resource: &str,
            reason: &str,
        ) -> Result<ClaimReply, CallError> {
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

        fn release(&self, lease_id: &str, session: &str) -> Result<(), CallError> {
            let reply = call(
                MessageType::LeaseRelease,
                json!({
                    "request_id": store::gen_id("req"),
                    "lease_id": lease_id,
                    "session": session,
                }),
            )?;
            match reply["outcome"].as_str().unwrap_or("") {
                "released" | "not_found" | "not_active" | "not_owner" => Ok(()),
                other => Err(CallError::Unreachable(other.to_string())),
            }
        }

        fn list(&self) -> Result<Vec<FleetLease>, CallError> {
            let reply = call(
                MessageType::LeaseList,
                json!({"request_id": store::gen_id("req")}),
            )?;
            if reply["outcome"] != "list" {
                return Err(CallError::Unreachable(
                    "the lease authority did not list its leases".to_string(),
                ));
            }
            let leases: Vec<Lease> = serde_json::from_value(reply["leases"].clone())
                .map_err(|e| CallError::Unreachable(e.to_string()))?;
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
    use super::{Authority, CallError, ClaimReply, FleetLease};

    /// Without the relay there is no fleet lease. The `Authority` bound makes
    /// `from_config` type-check in `run`, and it never returns a value.
    pub enum RelayAuthority {}

    impl Authority for RelayAuthority {
        fn claim(&self, _: &str, _: &str, _: &str, _: &str) -> Result<ClaimReply, CallError> {
            match *self {}
        }
        fn release(&self, _: &str, _: &str) -> Result<(), CallError> {
            match *self {}
        }
        fn list(&self) -> Result<Vec<FleetLease>, CallError> {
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
        /// Every call fails to connect.
        down: bool,
        /// Every claim is sent and gets no answer.
        silent: bool,
        /// How many list and release calls still get no answer.
        unanswered: RefCell<u32>,
    }

    impl Fake {
        fn answers(&self) -> Result<(), CallError> {
            let mut left = self.unanswered.borrow_mut();
            if *left > 0 {
                *left -= 1;
                return Err(CallError::NoAnswer);
            }
            Ok(())
        }
    }

    impl Authority for Fake {
        fn claim(
            &self,
            lease_id: &str,
            session: &str,
            resource: &str,
            _reason: &str,
        ) -> Result<ClaimReply, CallError> {
            *self.claims.borrow_mut() += 1;
            if self.down {
                return Err(CallError::Unreachable("down".into()));
            }
            if self.silent {
                return Err(CallError::NoAnswer);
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

        fn release(&self, lease_id: &str, _session: &str) -> Result<(), CallError> {
            self.answers()?;
            self.leases.borrow_mut().retain(|l| l.id != lease_id);
            self.released.borrow_mut().push(lease_id.to_string());
            Ok(())
        }

        fn list(&self) -> Result<Vec<FleetLease>, CallError> {
            if self.down {
                return Err(CallError::Unreachable("down".into()));
            }
            self.answers()?;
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
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), 0, None);
        let want: BTreeSet<String> = ["r/sdk/".to_string()].into();
        let released = release_resources(&fake, "me", Some(&want), &c);
        assert_eq!(released, want);
        assert_eq!(*fake.released.borrow(), vec!["l1", "l2"]);

        release_resources(&fake, "me", None, &c);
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
        repos_under("")
    }

    /// `repos`, in a folder named `sub` inside the temporary folder.
    fn repos_under(sub: &str) -> Repos {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(sub);
        let origin = base.join("origin.git");
        let a = base.join("a");
        let b = base.join("b");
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
            &base,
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
            deadline: Instant::now() + Duration::from_secs(60),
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

        end_worker("s1", &c);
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

    #[test]
    fn a_claim_without_an_answer_does_not_back_off_and_is_asked_again() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            silent: true,
            ..Fake::default()
        };
        let file = r.a.join("other/b.c");
        pre(
            &edit_input("s1", &file),
            &ctx(state.path(), 1_000, Some(&fake)),
        );
        let saved = load_state(state.path(), "s1");
        assert_eq!(saved.relay_failed_at, None);
        assert_eq!(saved.leases.len(), 1);
        assert_eq!(saved.leases[0].checked_at, 0);
        pre(
            &edit_input("s1", &file),
            &ctx(state.path(), 1_010, Some(&fake)),
        );
        assert_eq!(*fake.claims.borrow(), 2);
        assert_eq!(load_state(state.path(), "s1").leases.len(), 1);
    }

    #[test]
    fn pre_starts_no_claim_it_has_no_time_to_finish() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = ctx(state.path(), 1_000, Some(&fake));
        c.deadline = Instant::now() + CALL_BUDGET / 2;
        pre(&edit_input("s1", &r.a.join("sdk/a.h")), &c);
        assert_eq!(*fake.claims.borrow(), 0);
    }

    #[test]
    fn end_starts_the_worker_and_leaves_the_releases_to_it() {
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let c = ctx(state.path(), 1_000, Some(&fake));
        let started = RefCell::new(Vec::new());
        end(&json!({"session_id": "s1"}), &c, |s| {
            started.borrow_mut().push(s.to_string());
            Ok(())
        });
        assert_eq!(*started.borrow(), vec!["s1"]);
        assert_eq!(fake.list().unwrap().len(), 0);
    }

    #[test]
    fn end_without_an_authority_only_deletes_the_state() {
        let state = tempfile::tempdir().unwrap();
        save_state(state.path(), "s1", &State::default()).unwrap();
        end(
            &json!({"session_id": "s1"}),
            &ctx(state.path(), 1_000, None),
            |_| panic!("no worker without an authority"),
        );
        assert!(!state.path().join("s1.json").exists());
    }

    #[test]
    fn the_end_worker_asks_the_authority_even_without_a_state_file() {
        let state = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        fake.leases.borrow_mut().extend([
            FleetLease {
                id: "l1".into(),
                owner: "s1@pc".into(),
                resource: "r/sdk/".into(),
            },
            FleetLease {
                id: "l2".into(),
                owner: "s2@pc".into(),
                resource: "r/gen/".into(),
            },
        ]);
        end_worker("s1", &ctx(state.path(), 1_000, Some(&fake)));
        assert_eq!(*fake.released.borrow(), vec!["l1"]);
    }

    #[test]
    fn the_state_lock_waits_and_takes_over_a_stale_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_state(dir.path(), "s1", Duration::ZERO).unwrap();
        assert!(lock_state(dir.path(), "s1", Duration::from_millis(50)).is_none());
        drop(held);
        assert!(lock_state(dir.path(), "s1", Duration::ZERO).is_some());

        let lock = dir.path().join("s1.lock");
        let file = std::fs::File::create(&lock).unwrap();
        file.set_modified(std::time::SystemTime::now() - LOCK_STALE * 2)
            .unwrap();
        drop(file);
        assert!(lock_state(dir.path(), "s1", Duration::ZERO).is_some());
    }

    #[test]
    fn update_state_keeps_what_another_hook_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = State::default();
        first.leases.push(lease("a", 1));
        save_state(dir.path(), "s1", &first).unwrap();
        update_state(dir.path(), "s1", LOCK_WAIT, |s| {
            s.leases.push(lease("b", 2))
        });
        let resources: Vec<String> = load_state(dir.path(), "s1")
            .leases
            .into_iter()
            .map(|l| l.resource)
            .collect();
        assert_eq!(resources, vec!["a", "b"]);
        assert!(!dir.path().join("s1.lock").exists());
    }

    #[test]
    fn repo_roots_in_two_spellings_are_one_root() {
        assert_eq!(normalize_root("C:\\Users\\x\\repo\\"), "c:/Users/x/repo");
        assert_eq!(normalize_root("c:/Users/x/repo"), "c:/Users/x/repo");
        assert_eq!(normalize_root("/home/x/repo/"), "/home/x/repo");
        assert!(same_root("C:\\Users\\X\\Repo", "c:/users/x/repo", true));
        assert!(!same_root("/home/x/Repo", "/home/x/repo", false));
    }

    #[test]
    fn two_calls_in_a_row_without_an_answer_pause_the_claims() {
        let r = repos();
        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            silent: true,
            ..Fake::default()
        };
        let file = r.a.join("other/b.c");
        for now in [1_000, 1_010, 1_020] {
            pre(
                &edit_input("s1", &file),
                &ctx(state.path(), now, Some(&fake)),
            );
        }
        assert_eq!(*fake.claims.borrow(), 2);
        let saved = load_state(state.path(), "s1");
        assert_eq!(saved.no_answer_at, Some(1_010));
        assert_eq!(saved.relay_failed_at, None);
        pre(
            &edit_input("s1", &file),
            &ctx(state.path(), 1_010 + NO_ANSWER_BACKOFF_SECS, Some(&fake)),
        );
        assert_eq!(*fake.claims.borrow(), 3);
    }

    #[test]
    fn any_answer_resets_the_count_of_calls_without_one() {
        let mut state = State::default();
        state.record_call::<()>(&Err(CallError::NoAnswer), 10);
        assert_eq!((state.no_answer_streak, state.no_answer_at), (1, None));
        state.record_call::<()>(&Err(CallError::NoAnswer), 20);
        assert_eq!((state.no_answer_streak, state.no_answer_at), (2, Some(20)));
        assert!(state.relay_backed_off(20 + NO_ANSWER_BACKOFF_SECS - 1));
        assert!(!state.relay_backed_off(20 + NO_ANSWER_BACKOFF_SECS));
        state.record_call(&Ok(()), 30);
        assert_eq!(state.relay_health(), (None, 0, None));
        state.record_call::<()>(&Err(CallError::Unreachable("x".into())), 40);
        assert!(state.relay_backed_off(40 + RELAY_BACKOFF_SECS - 1));
    }

    fn held(resource: &str, id: &str) -> HeldLease {
        HeldLease {
            lease_id: id.to_string(),
            ..lease(resource, 5)
        }
    }

    fn ids(state: &State) -> Vec<String> {
        state.leases.iter().map(|l| l.lease_id.clone()).collect()
    }

    #[test]
    fn merge_keeps_a_release_that_a_parallel_post_saved() {
        let mut fresh = State::default();
        merge_lease(&mut fresh, "r", Some("l1"), Some(held("r", "l1")));
        assert!(fresh.leases.is_empty());
    }

    #[test]
    fn merge_refreshes_the_lease_it_started_with_while_it_is_there() {
        let mut fresh = State {
            leases: vec![held("r", "l1"), held("q", "l9")],
            ..State::default()
        };
        let mut ours = held("r", "l1");
        ours.checked_at = 99;
        merge_lease(&mut fresh, "r", Some("l1"), Some(ours));
        assert_eq!(fresh.leases[0].checked_at, 99);
        assert_eq!(ids(&fresh), vec!["l1", "l9"]);
    }

    #[test]
    fn merge_saves_a_new_claim_over_any_entry() {
        let mut fresh = State {
            leases: vec![held("r", "other")],
            ..State::default()
        };
        merge_lease(&mut fresh, "r", None, Some(held("r", "l2")));
        assert_eq!(ids(&fresh), vec!["l2"]);
        merge_lease(&mut fresh, "r", Some("l1"), Some(held("r", "l3")));
        assert_eq!(ids(&fresh), vec!["l3"]);
    }

    #[test]
    fn merge_drops_only_the_lease_it_started_with() {
        let mut fresh = State {
            leases: vec![held("r", "l2")],
            ..State::default()
        };
        merge_lease(&mut fresh, "r", Some("l1"), None);
        assert_eq!(ids(&fresh), vec!["l2"]);
        merge_lease(&mut fresh, "r", Some("l2"), None);
        assert!(fresh.leases.is_empty());
    }

    #[test]
    fn a_lock_is_removed_only_by_its_own_taker() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock_state(dir.path(), "s1", Duration::ZERO).unwrap();
        let path = dir.path().join("s1.lock");
        std::fs::write(&path, "another hook").unwrap();
        drop(lock);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "another hook");
    }

    #[test]
    fn a_young_lock_moved_aside_by_mistake_is_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let live = lock_state(dir.path(), "s1", Duration::ZERO).unwrap();
        let path = dir.path().join("s1.lock");
        take_over_stale(&path, "mistaken");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), live.token);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// An authority that records whether the state file existed when the
    /// worker listed the leases.
    struct Witness {
        state_file: PathBuf,
        seen: RefCell<Option<bool>>,
    }

    impl Authority for Witness {
        fn claim(&self, _: &str, _: &str, _: &str, _: &str) -> Result<ClaimReply, CallError> {
            Ok(ClaimReply::Granted)
        }
        fn release(&self, _: &str, _: &str) -> Result<(), CallError> {
            Ok(())
        }
        fn list(&self) -> Result<Vec<FleetLease>, CallError> {
            *self.seen.borrow_mut() = Some(self.state_file.exists());
            Ok(Vec::new())
        }
    }

    #[test]
    fn the_end_worker_deletes_the_state_before_it_releases() {
        let dir = tempfile::tempdir().unwrap();
        save_state(dir.path(), "s1", &State::default()).unwrap();
        let witness = Witness {
            state_file: dir.path().join("s1.json"),
            seen: RefCell::new(None),
        };
        end_worker("s1", &ctx(dir.path(), 1_000, Some(&witness)));
        assert_eq!(*witness.seen.borrow(), Some(false));
    }

    #[test]
    fn the_root_is_the_folder_git_ran_in_joined_with_the_cdup() {
        let dir = Path::new("/home/x/repo/runtime/app");
        assert_eq!(root_from_cdup(dir, "../../"), "/home/x/repo");
        assert_eq!(root_from_cdup(dir, "../.."), "/home/x/repo");
        assert_eq!(root_from_cdup(dir, ""), "/home/x/repo/runtime/app");
        assert_eq!(
            root_from_cdup(Path::new("/home/x/repo/"), ""),
            "/home/x/repo"
        );
    }

    /// MSYS2 git prints `/c/Users/...` for the top level. The cdup is relative
    /// in every git build, so the root keeps the Windows drive.
    #[cfg(windows)]
    #[test]
    fn the_root_keeps_the_windows_drive_with_any_git() {
        let dir = Path::new(r"C:\Users\Jules\code\XboxXBERecomp\runtime\app");
        assert_eq!(
            root_from_cdup(dir, "../../"),
            "c:/Users/Jules/code/XboxXBERecomp"
        );
        assert_eq!(
            root_from_cdup(
                Path::new("C:/Users/Jules/code/XboxXBERecomp/runtime"),
                r"..\"
            ),
            "c:/Users/Jules/code/XboxXBERecomp"
        );
    }

    /// The git in MSYS2's `/usr/bin` prints POSIX paths and expands braces in
    /// its arguments. When it is on this machine, `locate`, the git check and
    /// the push check must work with it as they do with any other git.
    #[cfg(windows)]
    #[test]
    fn the_git_checks_work_with_msys_git() {
        let msys_git = PathBuf::from(r"C:\msys64\usr\bin\git.exe");
        if !msys_git.exists() {
            return;
        }
        let r = repos_under("re{x}po");
        write(&r.b.join("sdk/a.h"), "changed by b\n");
        run_git(&r.b, &["commit", "-am", "b changes sdk"]);
        run_git(&r.b, &["push"]);
        let sha = run_git(&r.b, &["rev-parse", "--short", "HEAD"]);

        TEST_GIT.with(|g| *g.borrow_mut() = Some(msys_git));
        let loc = locate(&r.a.join("sdk").join("new.h"));
        let fetched = git_fetch(&r.a, Duration::from_secs(30));
        let notice = pull_first_notice(&r.a, "sdk/");
        let pushed = folder_pushed(&r.a, "other/");
        TEST_GIT.with(|g| *g.borrow_mut() = None);

        let loc = loc.unwrap();
        assert_eq!(loc.rel, "sdk/new.h");
        assert_eq!(
            std::fs::canonicalize(&loc.repo_root).unwrap(),
            std::fs::canonicalize(&r.a).unwrap()
        );
        assert!(fetched);
        assert_eq!(notice, Some(format!("pull first: {sha} changed sdk/")));
        assert!(pushed);
    }

    #[test]
    fn an_msys_path_becomes_a_windows_path() {
        let to_win = |p| msys_path_to_windows(p, None);
        assert_eq!(to_win("/c/Users/x/repo"), "C:/Users/x/repo");
        assert_eq!(to_win("/d"), "D:/");
        assert_eq!(to_win("/c/"), "C:/");
        assert_eq!(to_win("C:/Users/x"), "C:/Users/x");
        assert_eq!(to_win("/cd/x"), "/cd/x");
        assert_eq!(to_win("/home/x"), "/home/x");
        assert_eq!(to_win("/"), "/");
    }

    #[test]
    fn a_path_inside_the_msys2_install_gets_the_install_folder() {
        let root = Some(r"C:\msys64\");
        assert_eq!(msys_path_to_windows("/tmp/x", root), "C:/msys64/tmp/x");
        assert_eq!(msys_path_to_windows("/home/x", root), "C:/msys64/home/x");
        assert_eq!(msys_path_to_windows("/", root), "C:/msys64/");
        assert_eq!(msys_path_to_windows("/c/Users/x", root), "C:/Users/x");
        assert_eq!(msys_path_to_windows("C:/Users/x", root), "C:/Users/x");
    }

    #[test]
    fn the_msys2_install_is_two_folders_above_its_git() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("msys64").join("usr").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert_eq!(
            msys_root(&bin.join("git.exe")),
            Some(tmp.path().join("msys64"))
        );
        let native = tmp.path().join("Git").join("cmd").join("git.exe");
        assert_eq!(msys_root(&native), None);
    }

    /// A link to a folder inside the repo: `j` points to `r/a`. Git gives a
    /// cdup that fits `r/a/b`, not `j/b`.
    fn linked_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        linked_repo_in(tempfile::tempdir().unwrap())
    }

    fn linked_repo_in(tmp: tempfile::TempDir) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let repo = tmp.path().join("r");
        std::fs::create_dir_all(repo.join("a").join("b")).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        let link = tmp.path().join("j");
        (tmp, repo, link)
    }

    fn assert_located_through_link(repo: &Path, link: &Path) {
        let loc = locate(&link.join("b").join("x.h")).unwrap();
        assert_eq!(loc.rel, "a/b/x.h");
        assert_eq!(
            std::fs::canonicalize(&loc.repo_root).unwrap(),
            std::fs::canonicalize(repo).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn locate_finds_the_repo_through_a_symlink() {
        let (_tmp, repo, link) = linked_repo();
        std::os::unix::fs::symlink(repo.join("a"), &link).unwrap();
        assert_located_through_link(&repo, &link);
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let made = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[cfg(windows)]
    #[test]
    fn locate_finds_the_repo_through_a_junction() {
        let (_tmp, repo, link) = linked_repo();
        junction(&link, &repo.join("a"));
        assert_located_through_link(&repo, &link);

        let msys_git = PathBuf::from(r"C:\msys64\usr\bin\git.exe");
        if msys_git.exists() {
            TEST_GIT.with(|g| *g.borrow_mut() = Some(msys_git));
            let loc = locate(&link.join("b").join("x.h"));
            TEST_GIT.with(|g| *g.borrow_mut() = None);
            let loc = loc.unwrap();
            assert_eq!(loc.rel, "a/b/x.h");
            assert_eq!(
                std::fs::canonicalize(&loc.repo_root).unwrap(),
                std::fs::canonicalize(&repo).unwrap()
            );
        }
    }

    /// MSYS2 git prints a folder inside its own install as `/tmp/...`, with
    /// no drive letter (#11). The test runs only where MSYS2 is installed at
    /// `C:\msys64`.
    #[cfg(windows)]
    #[test]
    fn locate_finds_a_repo_inside_the_msys2_install_with_msys2_git() {
        let msys_git = PathBuf::from(r"C:\msys64\usr\bin\git.exe");
        if !msys_git.exists() {
            return;
        }
        let (_tmp, repo, link) = linked_repo_in(tempfile::tempdir_in(r"C:\msys64\tmp").unwrap());
        junction(&link, &repo.join("a"));
        TEST_GIT.with(|g| *g.borrow_mut() = Some(msys_git));
        let loc = locate(&link.join("b").join("x.h"));
        TEST_GIT.with(|g| *g.borrow_mut() = None);
        let loc = loc.unwrap();
        assert_eq!(loc.rel, "a/b/x.h");
        assert_eq!(
            std::fs::canonicalize(&loc.repo_root).unwrap(),
            std::fs::canonicalize(&repo).unwrap()
        );
    }

    #[test]
    fn the_end_worker_retries_until_the_authority_answers() {
        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            unanswered: RefCell::new(5),
            ..Fake::default()
        };
        fake.leases.borrow_mut().extend([
            FleetLease {
                id: "l1".into(),
                owner: "s1@pc".into(),
                resource: "r/sdk/".into(),
            },
            FleetLease {
                id: "l2".into(),
                owner: "s1@pc".into(),
                resource: "r/gen/".into(),
            },
        ]);
        let waits = RefCell::new(Vec::new());
        end_worker_with("s1", &ctx(state.path(), 1_000, Some(&fake)), &|d| {
            waits.borrow_mut().push(d)
        });
        assert_eq!(*fake.released.borrow(), vec!["l1", "l2"]);
        assert_eq!(waits.borrow().len(), 5);
    }

    #[test]
    fn the_end_worker_stops_at_its_deadline() {
        let state = tempfile::tempdir().unwrap();
        let fake = Fake {
            unanswered: RefCell::new(u32::MAX),
            ..Fake::default()
        };
        let mut c = ctx(state.path(), 1_000, Some(&fake));
        c.deadline = Instant::now() + CALL_BUDGET + Duration::from_millis(200);
        end_worker_with("s1", &c, &std::thread::sleep);
        assert!(fake.released.borrow().is_empty());
    }

    #[test]
    fn the_retry_wait_doubles_to_a_cap_of_5_s_plus_jitter() {
        let secs: Vec<u64> = (0..6).map(|t| retry_delay(t, 0).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 5, 5, 5]);
        assert_eq!(retry_delay(0, 250), Duration::from_millis(1250));
        assert!(jitter_millis() < 500);
    }
}
