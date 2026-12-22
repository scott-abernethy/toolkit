use crate::error::{Result, ToolkitError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Where a guarded CLI runs, and so who can see its credentials.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunIn {
    /// Inside the daemon. `env` never leaves it, but the CLI has no terminal, no
    /// stdin, and none of the caller's files or working directory.
    Daemon,
    /// As the caller, who can therefore read `env`.
    Caller,
}

#[derive(Default, Deserialize, Serialize)]
pub struct ConnConfig {
    /// Path or name of the CLI command to invoke (e.g. "kubectl", "/usr/local/bin/pup")
    pub command: String,
    /// Environment variables to inject when running the CLI
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Allow rules — at least one must match (unless empty, which allows all)
    #[serde(default)]
    pub allow: Vec<String>,
    /// Deny rules — if any match, the command is rejected (checked first)
    #[serde(default)]
    pub deny: Vec<String>,
    /// Required when `env` is set, so that exposing it is a deliberate choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_in: Option<RunIn>,
}

/// Sections whose credentials must never leave the daemon. `guard/config` returns
/// the injected environment to the caller, so these can't be used as guard apps.
pub const DAEMON_ONLY_SECTIONS: &[&str] = &["auth0", "dbr", "msql", "op", "psql"];

/// Load a named connection from the given app section of the shared config.
/// If `conn` is None and exactly one connection is configured, that one is used.
pub fn load_config(app: &str, conn: Option<&str>) -> Result<ConnConfig> {
    if DAEMON_ONLY_SECTIONS.contains(&app) {
        return Err(ToolkitError::permission(format!(
            "'{app}' runs inside the daemon; use the tk{app} tool"
        )));
    }
    crate::load_named_section(app, conn)
}

/// The part of a connection's config that may be sent to the caller.
pub fn config_for_caller(app: &str, conn: Option<&str>) -> Result<ConnConfig> {
    let mut config = load_config(app, conn)?;
    match config.run_in {
        None if !config.env.is_empty() => Err(ToolkitError::config(format!(
            "'{app}' sets env, so it also needs `run_in: daemon` (credentials stay hidden) \
             or `run_in: caller` (the agent can read them)"
        ))),
        Some(RunIn::Daemon) => {
            config.env.clear();
            Ok(config)
        }
        _ => Ok(config),
    }
}

// ---------------------------------------------------------------------------
// Rule engine
// ---------------------------------------------------------------------------

/// Check whether a rule matches the given args.
///
/// A rule is a space-separated list of token groups. Each group can contain
/// `|`-separated alternatives. The rule matches if **every** group has at
/// least one alternative present as an exact token in the args.
///
/// Examples:
///   "get pod|pods"  matches  ["get", "pods", "-o", "json"]
///   "get pod|pods"  fails    ["get", "deployments"]
///   "--as"          matches  ["get", "pods", "--as", "admin"]
fn rule_matches(rule: &str, args: &[&str]) -> bool {
    rule.split_whitespace()
        .all(|group| group.split('|').any(|alt| args.contains(&alt)))
}

/// Split `--flag=value` arguments into `["--flag", "value"]` so that rules
/// written against the space-separated form (`--as admin`) also match the
/// equals form (`--as=admin`). Without this, `deny: ["--as"]` is bypassable
/// by writing `--as=admin`, since the literal token `--as` is absent.
///
/// Only flag-shaped tokens (starting with `-`) are split, so positional
/// values containing `=` (e.g. `key=value` annotations) stay intact.
fn normalize_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if arg.starts_with('-') {
            if let Some(eq_idx) = arg.find('=') {
                out.push(&arg[..eq_idx]);
                out.push(&arg[eq_idx + 1..]);
                continue;
            }
        }
        out.push(*arg);
    }
    out
}

/// Evaluate allow/deny rules against args.
///
/// 1. Deny checked first — any match rejects
/// 2. Allow checked second — at least one must match (unless allow is empty)
pub fn check_rules(config: &ConnConfig, args: &[&str]) -> Result<()> {
    let normalized = normalize_args(args);

    for rule in &config.deny {
        if rule_matches(rule, &normalized) {
            return Err(ToolkitError::permission("command denied"));
        }
    }

    if !config.allow.is_empty()
        && !config
            .allow
            .iter()
            .any(|rule| rule_matches(rule, &normalized))
    {
        return Err(ToolkitError::permission("command denied"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Run the wrapped CLI with credential injection and raw passthrough.
/// Returns the wrapped CLI's exit code on success.
pub fn run(config: &ConnConfig, args: &[String]) -> Result<i32> {
    let mut cmd = std::process::Command::new(&config.command);

    for (k, v) in &config.env {
        cmd.env(k, v);
    }

    cmd.args(args);

    let status = cmd.status().map_err(|e| {
        let msg = e.to_string().to_lowercase();
        if msg.contains("not found") || msg.contains("no such file") {
            ToolkitError::not_found(format!("command not found: {}", config.command))
        } else if msg.contains("permission denied") {
            ToolkitError::permission(format!("permission denied: {}", config.command))
        } else {
            ToolkitError::cli(format!("failed to run {}: {}", config.command, e))
        }
    })?;

    Ok(status.code().unwrap_or(1))
}

/// Output of a CLI run by the daemon.
#[derive(Serialize, Deserialize)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// Below the client's 120s read timeout, so the caller sees this error.
const EXEC_TIMEOUT: Duration = Duration::from_secs(110);

/// Run a guarded CLI inside the daemon and capture its output.
///
/// The rules are checked here, not just by the client, because a caller can talk
/// to the socket directly. The CLI runs as `_toolkit`, whose files include every
/// credential, so it is sandboxed away from `protected` (toolkit's own files):
/// otherwise an argument such as `-f <config path>` could print them.
pub fn run_in_daemon(
    config: &ConnConfig,
    args: &[String],
    protected: &[&Path],
) -> Result<ExecOutput> {
    if config.run_in != Some(RunIn::Daemon) {
        return Err(ToolkitError::permission(
            "this connection does not set `run_in: daemon`",
        ));
    }
    if config.allow.is_empty() {
        return Err(ToolkitError::config(
            "`run_in: daemon` needs at least one allow rule",
        ));
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    check_rules(config, &arg_refs)?;

    if !cfg!(target_os = "macos") {
        return Err(ToolkitError::config(
            "`run_in: daemon` is only supported on macOS",
        ));
    }
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p")
        .arg(sandbox_profile(protected)?)
        .arg(&config.command)
        .args(args)
        .envs(&config.env)
        .current_dir("/")
        .stdin(Stdio::null());
    let output = crate::cli::output_with_timeout(cmd, &config.command, EXEC_TIMEOUT)?;
    Ok(ExecOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code().unwrap_or(1),
    })
}

/// Seatbelt profile denying all file access under `protected`.
fn sandbox_profile(protected: &[&Path]) -> Result<String> {
    let mut profile = String::from("(version 1)(allow default)");
    for path in protected {
        // Seatbelt matches real paths (/var is a link to /private/var). A path
        // that doesn't exist yet has nothing in it to protect.
        let real = match path.canonicalize() {
            Ok(real) => real,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            // The command runs as this same user, so it can't get there either.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => continue,
            Err(e) => {
                return Err(ToolkitError::other(format!(
                    "cannot protect toolkit's files: {e}"
                )))
            }
        };
        let real = real
            .to_str()
            .filter(|p| !p.contains(['"', '\\']))
            .ok_or_else(|| ToolkitError::config("unsupported character in a toolkit path"))?;
        profile.push_str(&format!("(deny file* (subpath \"{real}\"))"));
    }
    Ok(profile)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::ENV_MUTEX;

    // -- rule_matches ---------------------------------------------------------

    #[test]
    fn test_rule_matches_simple_and() {
        assert!(rule_matches("get pods", &["get", "pods", "-o", "json"]));
    }

    #[test]
    fn test_rule_matches_simple_and_fails() {
        assert!(!rule_matches("get pods", &["get", "deployments"]));
    }

    #[test]
    fn test_rule_matches_or_alternatives() {
        assert!(rule_matches("get pod|pods", &["get", "pod"]));
        assert!(rule_matches("get pod|pods", &["get", "pods"]));
    }

    #[test]
    fn test_rule_matches_or_alternatives_fail() {
        assert!(!rule_matches("get pod|pods", &["get", "services"]));
    }

    #[test]
    fn test_rule_matches_single_token() {
        assert!(rule_matches("logs", &["logs", "my-pod"]));
    }

    #[test]
    fn test_rule_matches_single_token_in_deny() {
        assert!(rule_matches("secret|secrets", &["get", "secrets"]));
    }

    #[test]
    fn test_rule_matches_flag_deny() {
        assert!(rule_matches("--as", &["get", "pods", "--as", "admin"]));
    }

    #[test]
    fn test_rule_matches_no_partial_match() {
        assert!(!rule_matches("secrets", &["get", "secrets-manager"]));
    }

    #[test]
    fn test_rule_matches_empty_rule() {
        assert!(rule_matches("", &["get", "pods"]));
    }

    #[test]
    fn test_rule_matches_multi_alternative_groups() {
        assert!(rule_matches(
            "get|list deploy|deployment|deployments",
            &["list", "deployments"]
        ));
        assert!(!rule_matches(
            "get|list deploy|deployment|deployments",
            &["delete", "deployments"]
        ));
    }

    // -- check_rules ----------------------------------------------------------

    #[test]
    fn test_check_rules_allowed() {
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec!["get pods".into()],
            deny: vec![],
            ..Default::default()
        };
        assert!(check_rules(&config, &["get", "pods"]).is_ok());
    }

    #[test]
    fn test_check_rules_empty_allow_permits_all() {
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![],
            deny: vec![],
            ..Default::default()
        };
        assert!(check_rules(&config, &["anything", "goes"]).is_ok());
    }

    #[test]
    fn test_check_rules_denied_by_deny() {
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![],
            deny: vec!["secret|secrets".into()],
            ..Default::default()
        };
        match check_rules(&config, &["get", "secrets"]) {
            Err(ToolkitError::Permission(_)) => {}
            other => panic!("expected Permission, got {:?}", other),
        }
    }

    #[test]
    fn test_check_rules_denies_equals_form_flag() {
        // Without arg normalisation, `--as=admin` would slip past a `--as`
        // deny rule because the literal token `--as` never appears.
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![],
            deny: vec!["--as".into()],
            ..Default::default()
        };
        match check_rules(&config, &["get", "pods", "--as=admin"]) {
            Err(ToolkitError::Permission(_)) => {}
            other => panic!("expected Permission, got {:?}", other),
        }
    }

    #[test]
    fn test_check_rules_denies_value_token_in_equals_form() {
        // The value half of `--token=eyJ...` should also be matchable so a
        // deny rule keyed on the secret value still triggers.
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![],
            deny: vec!["eyJsensitive".into()],
            ..Default::default()
        };
        match check_rules(&config, &["get", "pods", "--token=eyJsensitive"]) {
            Err(ToolkitError::Permission(_)) => {}
            other => panic!("expected Permission, got {:?}", other),
        }
    }

    #[test]
    fn test_check_rules_positional_with_equals_not_split() {
        // Positional `key=value` tokens (e.g. annotations) must stay intact:
        // splitting them would destroy the value half and could cause spurious
        // matches against rules that key on the literal value.
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![],
            deny: vec!["key".into()],
            ..Default::default()
        };
        // The annotation arg has `key=value` but the literal token is the
        // whole string, so a `key` deny rule must NOT match.
        assert!(check_rules(&config, &["annotate", "pod", "key=value"]).is_ok());
    }

    #[test]
    fn test_check_rules_denied_by_no_allow_match() {
        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec!["get pods".into()],
            deny: vec![],
            ..Default::default()
        };
        match check_rules(&config, &["delete", "pods"]) {
            Err(ToolkitError::Permission(_)) => {}
            other => panic!("expected Permission, got {:?}", other),
        }
    }

    // -- load_config ----------------------------------------------------------

    #[test]
    fn test_load_config_refuses_daemon_only_sections() {
        // Refused before the config is read, so no credential can be returned.
        for app in DAEMON_ONLY_SECTIONS {
            match load_config(app, None) {
                Err(ToolkitError::Permission(_)) => {}
                Err(other) => panic!("expected Permission, got {other:?}"),
                Ok(_) => panic!("{app} config must not be served to guard"),
            }
        }
    }

    fn daemon_config(command: &str, allow: &[&str]) -> ConnConfig {
        ConnConfig {
            command: command.into(),
            env: HashMap::from([("SECRET".into(), "s3cret".into())]),
            allow: allow.iter().map(|s| s.to_string()).collect(),
            run_in: Some(RunIn::Daemon),
            ..Default::default()
        }
    }

    #[test]
    fn test_config_for_caller_exposes_env_only_when_asked() {
        let file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        std::fs::write(
            file.path(),
            "app:\n\
             \x20 unset: {command: x, env: {K: s3cret}}\n\
             \x20 daemon: {command: x, env: {K: s3cret}, run_in: daemon}\n\
             \x20 caller: {command: x, env: {K: s3cret}, run_in: caller}\n\
             \x20 noenv: {command: x}\n",
        )
        .unwrap();
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("TOOLKIT_CONFIG", file.path());
        let view = |conn| config_for_caller("app", Some(conn));
        let (unset, daemon, caller, noenv) =
            (view("unset"), view("daemon"), view("caller"), view("noenv"));
        std::env::remove_var("TOOLKIT_CONFIG");

        let err = unset.err().expect("env without run_in must be refused");
        assert!(!err.message().contains("s3cret"));
        assert!(daemon.unwrap().env.is_empty());
        assert_eq!(caller.unwrap().env["K"], "s3cret");
        assert!(noenv.is_ok());
    }

    #[test]
    fn test_run_in_daemon_enforces_rules_itself() {
        let args = ["delete".to_string()];
        let run = |config: &ConnConfig| run_in_daemon(config, &args, &[]).err().unwrap();
        assert_eq!(
            run(&daemon_config("/bin/echo", &["get"])).class(),
            "permission"
        );
        assert_eq!(run(&daemon_config("/bin/echo", &[])).class(), "config");
        let caller = ConnConfig {
            run_in: Some(RunIn::Caller),
            ..daemon_config("/bin/echo", &["delete"])
        };
        assert_eq!(run(&caller).class(), "permission");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_run_in_daemon_cannot_read_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("config.yaml");
        std::fs::write(&secret, "s3cret").unwrap();
        // Through a link from an unprotected directory, as an agent might try.
        let outside = tempfile::tempdir().unwrap();
        let link = outside.path().join("link");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        let args = ["-n".to_string(), link.to_str().unwrap().to_string()];
        let config = daemon_config("/bin/cat", &["-n"]);
        let open = run_in_daemon(&config, &args, &[]).unwrap();
        assert!(open.stdout.contains("s3cret"));
        let closed = run_in_daemon(&config, &args, &[dir.path()]).unwrap();
        assert_ne!(closed.code, 0);
        assert!(!closed.stdout.contains("s3cret"));
    }

    #[test]
    fn test_load_config_single_connection() {
        let file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        std::fs::write(
            file.path(),
            "myapp:\n  only:\n    command: echo\n    env: {}\n    allow: []\n    deny: []\n",
        )
        .unwrap();

        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("TOOLKIT_CONFIG", file.path());
        let config = load_config("myapp", None).unwrap();
        std::env::remove_var("TOOLKIT_CONFIG");

        assert_eq!(config.command, "echo");
    }

    #[test]
    fn test_load_config_named_connection() {
        let file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        std::fs::write(
            file.path(),
            "myapp:\n  a:\n    command: alpha\n    env: {}\n    allow: []\n    deny: []\n  b:\n    command: beta\n    env: {}\n    allow: []\n    deny: []\n",
        )
        .unwrap();

        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("TOOLKIT_CONFIG", file.path());
        let config = load_config("myapp", Some("b")).unwrap();
        std::env::remove_var("TOOLKIT_CONFIG");

        assert_eq!(config.command, "beta");
    }

    /// Guard rule evaluation should stay fast because every wrapped command
    /// goes through this path before execution.
    #[test]
    fn test_check_rules_latency_budget() {
        use std::time::Instant;

        const ITERATIONS: usize = 5_000;
        #[cfg(not(debug_assertions))]
        const TARGET_US: f64 = 150.0;

        let config = ConnConfig {
            command: "test".into(),
            env: HashMap::new(),
            allow: vec![
                "get pod|pods".into(),
                "get deploy|deployment|deployments".into(),
                "describe pod|pods".into(),
                "logs".into(),
            ],
            deny: vec![
                "secret|secrets".into(),
                "delete".into(),
                "exec".into(),
                "--kubeconfig".into(),
                "--as".into(),
            ],
            ..Default::default()
        };

        // Warmup avoids counting one-time branch predictor/cache effects.
        let _ = check_rules(&config, &["get", "pods", "-o", "json"]);

        let start = Instant::now();
        for _ in 0..ITERATIONS {
            assert!(check_rules(&config, &["get", "pods", "-o", "json"]).is_ok());
        }
        let elapsed = start.elapsed();
        let avg_us = (elapsed.as_secs_f64() * 1_000_000.0) / ITERATIONS as f64;
        println!("\ncheck_rules average latency: {avg_us:.2}us ({ITERATIONS} iterations)");

        #[cfg(not(debug_assertions))]
        assert!(
            avg_us < TARGET_US,
            "average latency {avg_us:.2}us exceeds {TARGET_US}us target"
        );
    }
}
