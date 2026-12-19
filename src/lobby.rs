//! Resolve the installed `lobby` binary, probe `lobby group`, and run
//! `lobby group ask ... --json` with argv-only execution (never a shell).

use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::validate::AskRequest;

pub const MISSING_GROUP_MESSAGE: &str = "lobby group not installed yet — build lobby-multiplayer-rs";

fn is_exec(p: &Path) -> bool {
    p.is_file()
}

/// Resolve one candidate path, also trying `.exe` on Windows (the program is
/// invoked by its bare name while the file on disk carries the extension).
fn resolve_candidate(p: &Path) -> Option<PathBuf> {
    if is_exec(p) {
        return Some(p.to_path_buf());
    }
    #[cfg(windows)]
    {
        let mut os = p.as_os_str().to_os_string();
        os.push(".exe");
        let cand = PathBuf::from(os);
        if is_exec(&cand) {
            return Some(cand);
        }
    }
    None
}

fn path_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".hermes/tools"));
    }
    if let Some(path) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path));
    }
    dirs
}

/// Resolve the lobby binary: explicit flag, then `LOBBY_BIN`, then PATH and
/// the usual home bin folders. Returns the path and whether it came from a
/// direct path (so a missing file can be reported clearly).
pub fn resolve_lobby(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return resolve_candidate(p);
    }
    if let Some(env_bin) = env::var_os("LOBBY_BIN") {
        let p = PathBuf::from(env_bin);
        return resolve_candidate(&p);
    }
    for dir in path_dirs() {
        if let Some(p) = resolve_candidate(&dir.join("lobby")) {
            return Some(p);
        }
    }
    None
}

/// Probe `lobby group --help`. True only when the installed binary has the
/// `group` subcommand and exits 0.
pub fn has_group(bin: &Path) -> bool {
    Command::new(bin)
        .args(["group", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Build the exact argv passed to the `lobby` binary.
pub fn build_args(req: &AskRequest) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "group".into(),
        "ask".into(),
        "--question".into(),
        req.question.clone(),
        "--users".into(),
        req.users.to_string(),
    ];
    if let Some(profiles) = req.profiles.as_arg() {
        args.push("--profiles".into());
        args.push(profiles);
    }
    if let Some(max) = req.max_profiles {
        args.push("--max-profiles".into());
        args.push(max.to_string());
    }
    args.push("--effort".into());
    args.push(req.effort.clone());
    args.push("--json".into());
    args
}

#[derive(Debug)]
pub struct RunOutcome {
    pub status_ok: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run `lobby group ask ... --json` with a hard timeout. The child's stdout
/// and stderr are drained on separate threads so large answers cannot block.
pub fn run_group(bin: &Path, req: &AskRequest, timeout: Duration) -> Result<RunOutcome, String> {
    let args = build_args(req);
    let mut child = Command::new(bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start {}: {e}", bin.display()))?;

    let mut out_pipe = child.stdout.take().ok_or_else(|| "lost child stdout".to_string())?;
    let mut err_pipe = child.stderr.take().ok_or_else(|| "lost child stderr".to_string())?;
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });

    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                let _ = child.kill();
                break None;
            }
        }
    };

    let out_bytes = out_thread.join().unwrap_or_default();
    let err_bytes = err_thread.join().unwrap_or_default();
    Ok(RunOutcome {
        status_ok: status.map(|s| s.success()).unwrap_or(false),
        timed_out,
        stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
    })
}

/// Truncate a diagnostic string to `max` characters, appending an ellipsis.
pub fn cap(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::{parse_ask_json, Profiles};

    #[test]
    fn args_are_exact() {
        let r = parse_ask_json(
            r#"{"question":"ship it?","users":3,"profiles":["alpha","researcher"],"effort":"high","max_profiles":2}"#,
        )
        .unwrap();
        assert_eq!(
            build_args(&r),
            vec![
                "group",
                "ask",
                "--question",
                "ship it?",
                "--users",
                "3",
                "--profiles",
                "alpha,researcher",
                "--max-profiles",
                "2",
                "--effort",
                "high",
                "--json"
            ]
        );
    }

    #[test]
    fn args_default_all_without_max() {
        let r = parse_ask_json(r#"{"question":"q"}"#).unwrap();
        assert_eq!(r.profiles, Profiles::All);
        let a = build_args(&r);
        assert!(a.windows(2).any(|w| w == ["--profiles", "all"]));
        assert!(!a.iter().any(|s| s == "--max-profiles"));
        assert_eq!(a.last().map(String::as_str), Some("--json"));
    }

    #[test]
    fn args_auto_omits_profiles() {
        let r = parse_ask_json(r#"{"question":"q","profiles":"auto","users":1}"#).unwrap();
        let a = build_args(&r);
        assert!(!a.iter().any(|s| s == "--profiles"));
        assert!(a.windows(2).any(|w| w == ["--users", "1"]));
    }

    #[test]
    fn cap_truncates() {
        assert_eq!(cap("  abc  ", 10), "abc");
        let c = cap("abcdef", 3);
        assert_eq!(c.chars().count(), 4);
        assert!(c.ends_with('…'));
    }
}
