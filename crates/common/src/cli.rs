//! Daemon-side execution of wrapped CLIs.
//!
//! Unlike `guard`, which hands the injected environment to the caller and runs
//! the CLI under the agent's UID, tools built on this module run the CLI inside
//! the daemon. The credential never crosses the socket, and the library filters
//! the CLI's output before returning it.

use crate::error::{Result, ToolkitError};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;
use wait_timeout::ChildExt;

/// Connection config for a CLI the daemon runs itself.
#[derive(Deserialize, Default)]
pub struct CliConn {
    /// Path to the CLI. Defaults to the tool's usual name, but the daemon's PATH
    /// is minimal under launchd, so an absolute path is normally needed.
    pub command: Option<String>,
    /// Environment variables (credentials) injected into the CLI.
    #[serde(default)]
    pub env: HashMap<String, String>,
}

impl CliConn {
    /// True if `key` is configured with a non-empty value.
    pub fn has_env(&self, key: &str) -> bool {
        self.env.get(key).is_some_and(|v| !v.trim().is_empty())
    }
}

/// Reject caller-supplied values that the CLI could read as a flag, or as its
/// "read from stdin" marker. Every value taken from a request and placed in argv
/// must go through this.
pub fn check_arg(name: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(ToolkitError::other(format!("{name} must not be empty")));
    }
    if value.starts_with('-') || value.chars().any(char::is_control) {
        return Err(ToolkitError::other(format!("invalid {name}")));
    }
    Ok(())
}

/// Run a CLI that prints JSON and parse its stdout. The raw failure text goes to
/// the daemon-owned error log; the caller gets a short classified error.
pub fn run_json(
    tool: &str,
    default_command: &str,
    conn: &CliConn,
    extra_env: &[(&str, &str)],
    args: &[String],
    timeout: Duration,
) -> Result<Value> {
    let command = conn.command.as_deref().unwrap_or(default_command);
    let mut cmd = Command::new(command);
    cmd.envs(&conn.env)
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::null());

    let output = output_with_timeout(cmd, default_command, timeout)?;
    if !output.status.success() {
        let raw = failure_msg(&output);
        crate::errorlog::append(tool, &raw);
        return Err(classify_failure(default_command, &raw));
    }
    // The parse error is not relayed: serde messages can quote the input.
    serde_json::from_slice(&output.stdout)
        .map_err(|_| ToolkitError::cli(format!("{default_command} did not return valid JSON")))
}

/// Spawn a subprocess with piped output, kill it after `timeout`, and return its
/// `Output`. Reader threads drain stdout/stderr concurrently so a child that
/// produces more than the pipe buffer (~64 KiB) can't deadlock on write.
pub fn output_with_timeout(mut cmd: Command, name: &str, timeout: Duration) -> Result<Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolkitError::cli(format!("Failed to run {name} CLI: {e}")))?;

    let stdout_thread = drain(child.stdout.take().unwrap());
    let stderr_thread = drain(child.stderr.take().unwrap());

    let status = match child
        .wait_timeout(timeout)
        .map_err(|e| ToolkitError::cli(format!("wait error: {e}")))?
    {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ToolkitError::cli(format!(
                "{name} CLI timed out after {}s",
                timeout.as_secs()
            )));
        }
    };

    Ok(Output {
        status,
        stdout: stdout_thread.join().unwrap_or_default(),
        stderr: stderr_thread.join().unwrap_or_default(),
    })
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Failure text for a non-zero exit, preferring stderr.
pub fn failure_msg(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = if stderr.trim().is_empty() {
        String::from_utf8_lossy(&output.stdout)
    } else {
        stderr
    };
    text.trim().to_string()
}

fn classify_failure(name: &str, raw: &str) -> ToolkitError {
    let msg = raw.to_lowercase();
    if msg.contains("insufficient_scope") || msg.contains("insufficient scope") {
        ToolkitError::permission(format!(
            "{name}: credential lacks the scope for this operation"
        ))
    } else if msg.contains("403") || msg.contains("forbidden") || msg.contains("permission") {
        ToolkitError::permission(format!("{name}: permission denied"))
    } else if msg.contains("specify a vault") || msg.contains("vault query must be provided") {
        ToolkitError::other(format!("{name}: a vault is required; pass --vault"))
    } else if msg.contains("401") || msg.contains("unauthorized") || msg.contains("access token") {
        ToolkitError::auth(format!("{name}: authentication failed"))
    } else if msg.contains("404") || msg.contains("not found") || msg.contains("isn't a") {
        ToolkitError::not_found(format!("{name}: not found"))
    } else if msg.contains("429") || msg.contains("rate limit") || msg.contains("too many") {
        ToolkitError::cli(format!("{name}: rate limited"))
    } else {
        // Unclassified text could contain anything, so it stays in the error log.
        ToolkitError::cli(format!("{name} failed; details are in `toolkit logs`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_arg_rejects_flags_stdin_marker_and_blank() {
        for bad in ["--reveal", "-", "-r", "", "  ", "a\nb"] {
            assert!(check_arg("item", bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(check_arg("item", "Prod DB (read-only)").is_ok());
    }

    #[test]
    fn unclassified_failures_do_not_echo_cli_output() {
        let err = classify_failure("op", "unexpected: hunter2");
        assert!(!err.message().contains("hunter2"));
    }

    #[test]
    fn timeout_kills_the_child() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = std::time::Instant::now();
        let err = output_with_timeout(cmd, "sleep", Duration::from_millis(100)).unwrap_err();
        assert!(err.message().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
