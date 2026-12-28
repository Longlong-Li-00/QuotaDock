//! Locating and running the user's Antigravity CLI (`agy`). Only three invocations exist and none
//! reaches a model: `--version`, `login --status`, and `usage --json`.
//!
//! Every run: no shell, cleaned environment, fixed working directory inside QuotaDock's data
//! folder, stdin closed, a timeout, and (Windows) a job object so nothing outlives the call.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    /// Explicit override via `QUOTADOCK_AGY_PATH` (used in tests and custom setups).
    EnvOverride,
    /// Official Windows installer (`%LOCALAPPDATA%\agy\bin\agy.exe`) or Antigravity bin folder.
    Native,
    /// Found on PATH.
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyInstallation {
    pub path: PathBuf,
    pub kind: InstallKind,
}

const STRIPPED_PREFIXES: [&str; 4] = ["CLAUDE", "ANTHROPIC", "MCP_", "OTEL_"];

fn stripped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    STRIPPED_PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// Turns off `agy`'s self-update for QuotaDock's own calls. Every 15 minutes `agy` starts a detached
/// updater, whose child opens a console window on the user's desktop; the job object then ends it in
/// mid-download, so it never updated anything. `agy` accepts "true" here and ignores "1" (observed
/// 2026-12-28). The user's own `agy` runs still update.
const DISABLE_AUTO_UPDATE: (&str, &str) = ("AGY_CLI_DISABLE_AUTO_UPDATE", "true");

/// Child environment for `agy`: the user's environment minus unrelated agent session vars, with
/// `agy`'s self-update off.
pub fn agy_child_env() -> Vec<(String, String)> {
    child_env_from(std::env::vars())
}

fn child_env_from(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let (name, value) = DISABLE_AUTO_UPDATE;
    vars.filter(|(k, _)| !stripped(k) && !k.eq_ignore_ascii_case(name)).chain([(name.to_string(), value.to_string())]).collect()
}

/// Finds `agy.exe` (or `agy` on non-Windows) without running anything.
pub fn locate(env: &[(String, String)]) -> Option<AgyInstallation> {
    let var = |name: &str| env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    if let Some(explicit) = var("QUOTADOCK_AGY_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(AgyInstallation { path: p, kind: InstallKind::EnvOverride });
        }
    }

    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };

    if let Some(local) = var("LOCALAPPDATA") {
        let p = Path::new(&local).join("agy").join("bin").join(bin_name);
        if p.is_file() {
            return Some(AgyInstallation { path: p, kind: InstallKind::Native });
        }
    }
    if let Some(home) = var("USERPROFILE").or_else(|| var("HOME")) {
        let candidates = [
            Path::new(&home).join(".gemini").join("antigravity").join("bin").join(bin_name),
            Path::new(&home).join(".local").join("bin").join(bin_name),
        ];
        for p in candidates {
            if p.is_file() {
                return Some(AgyInstallation { path: p, kind: InstallKind::Native });
            }
        }
    }
    if let Some(appdata) = var("APPDATA") {
        let p = Path::new(&appdata).join("Antigravity").join("bin").join(bin_name);
        if p.is_file() {
            return Some(AgyInstallation { path: p, kind: InstallKind::Native });
        }
    }

    let sep = if cfg!(windows) { ';' } else { ':' };
    for dir in var("PATH").unwrap_or_default().split(sep).filter(|d| !d.trim().is_empty()) {
        let exe = Path::new(dir.trim()).join(bin_name);
        if exe.is_file() {
            return Some(AgyInstallation { path: exe, kind: InstallKind::Path });
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct CliOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    Spawn(String),
    Timeout,
    Io(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "could not start agy: {e}"),
            Self::Timeout => write!(f, "agy did not finish in time"),
            Self::Io(e) => write!(f, "agy output error: {e}"),
        }
    }
}

/// Runs `agy` once (no shell) and captures its output.
pub async fn run(exe: &Path, args: &[&str], cwd: &Path, env: &[(String, String)], timeout: Duration) -> Result<CliOutput, CliError> {
    std::fs::create_dir_all(cwd).map_err(|e| CliError::Spawn(e.to_string()))?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::codex::discovery::CREATE_NO_WINDOW);
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| CliError::Spawn(e.to_string()))?;
    #[cfg(windows)]
    let _job = child.raw_handle().and_then(|h| crate::codex::process::job::JobHandle::contain(h).ok());
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let work = async {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (a, b) = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        a.and(b).map_err(|e| CliError::Io(e.to_string()))?;
        let status = child.wait().await.map_err(|e| CliError::Io(e.to_string()))?;
        Ok::<_, CliError>((status.code(), out, err))
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(Ok((code, out, err))) => Ok(CliOutput {
            code,
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
            duration_ms: started.elapsed().as_millis() as i64,
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(CliError::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_env_turns_off_the_agy_self_update_once() {
        let vars = [("PATH", "C:\\x"), ("CLAUDECODE", "1"), ("agy_cli_disable_auto_update", "false")];
        let env = child_env_from(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let expected = [("PATH", "C:\\x"), ("AGY_CLI_DISABLE_AUTO_UPDATE", "true")];
        assert_eq!(env, expected.map(|(k, v)| (k.to_string(), v.to_string())));
    }
}
