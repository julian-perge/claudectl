use crate::session::ClaudeSession;

pub fn launch(cwd: &str, prompt: Option<&str>, resume: Option<&str>) -> Result<String, String> {
    let mut cmd = std::process::Command::new("wezterm");
    cmd.args(["cli", "spawn", "--cwd", cwd, "--"]);
    // On Windows a bare `claude` misses an npm install, which is `claude.cmd`.
    if cfg!(windows) {
        cmd.arg(crate::helpers::claude_bin());
    } else {
        cmd.arg("claude");
    }
    for arg in super::build_claude_args(prompt, resume) {
        cmd.arg(arg);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("wezterm cli spawn failed: {e}"))?;

    if output.status.success() {
        Ok("wezterm pane".into())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

pub fn switch(session: &ClaudeSession) -> Result<(), String> {
    let pane = pane_id(session)?;
    run_cli(&["activate-pane", "--pane-id", &pane.to_string()])
}

/// Types `text` into the session's pane. A trailing newline becomes a carriage
/// return, which is the Enter key in a terminal.
#[cfg(windows)]
pub fn send_input(session: &ClaudeSession, text: &str) -> Result<(), String> {
    let pane = pane_id(session)?.to_string();
    run_cli(&["send-text", "--pane-id", &pane, "--no-paste", &keys(text)])
}

#[cfg(windows)]
pub fn approve(session: &ClaudeSession) -> Result<(), String> {
    send_input(session, "\n")
}

#[cfg(any(windows, test))]
fn keys(text: &str) -> String {
    match text.strip_suffix('\n') {
        Some(body) => format!("{}\r", body.trim_end_matches('\r')),
        None => text.to_string(),
    }
}

fn run_cli(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("wezterm")
        .arg("cli")
        .args(args)
        .output()
        .map_err(|e| format!("wezterm cli {} failed: {e}", args[0]))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// The pane that runs the session. WezTerm sets `WEZTERM_PANE` in each pane,
/// and the session's `claude` process inherits it, so on Windows, where a
/// process's environment can be read, the pane is known exactly.
#[cfg(windows)]
fn pane_id(session: &ClaudeSession) -> Result<u64, String> {
    crate::sys::env_var_of(session.pid, "WEZTERM_PANE")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| {
            format!(
                "Session {} is not running in a WezTerm pane (no WEZTERM_PANE)",
                session.pid
            )
        })
}

/// The pane that runs the session, found in `wezterm cli list` by its TTY, or
/// else by a cwd that contains the project name.
#[cfg(not(windows))]
fn pane_id(session: &ClaudeSession) -> Result<u64, String> {
    let output = std::process::Command::new("wezterm")
        .args(["cli", "list", "--format", "json"])
        .output()
        .map_err(|e| format!("wezterm cli failed: {e}"))?;

    if !output.status.success() {
        return Err("wezterm cli list failed".into());
    }

    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Failed to parse wezterm output: {e}"))?;

    for pane in json.as_array().into_iter().flatten() {
        let pane_cwd = pane.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
        let pane_tty = pane.get("tty_name").and_then(|v| v.as_str()).unwrap_or("");
        // An empty TTY is contained in every string, so it must not match.
        let tty_matches = !session.tty.is_empty() && pane_tty.contains(&session.tty);
        if pane_cwd.contains(&session.project_name) || tty_matches {
            if let Some(pane_id) = pane.get("pane_id").and_then(|v| v.as_u64()) {
                return Ok(pane_id);
            }
        }
    }

    Err("Session not found in WezTerm pane list".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_newline_is_sent_as_enter() {
        assert_eq!(keys("yes\n"), "yes\r");
        assert_eq!(keys("yes\r\n"), "yes\r");
        assert_eq!(keys("\n"), "\r");
        assert_eq!(keys("no newline"), "no newline");
    }
}
