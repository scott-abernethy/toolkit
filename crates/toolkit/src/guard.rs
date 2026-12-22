// Guard logic lives in common::guard. This module re-exports for use by the
// toolkit binary and adds the daemon-based config loader.

pub use common::guard::{check_rules, run, ConnConfig, RunIn};

use common::guard::ExecOutput;
use common::protocol::Request;
use common::Result;

/// Load guard config from the daemon via UNIX socket.
/// The daemon reads its config (inaccessible to the agent UID) and returns
/// the ConnConfig as JSON, without `env` for `run_in: daemon` connections.
pub fn load_config(app: &str, conn: Option<&str>) -> Result<ConnConfig> {
    let req = Request::new(
        "guard",
        conn.map(|s| s.to_string()),
        "config",
        serde_json::json!({ "app": app }),
    );
    let value = common::client::send(&req)?;
    serde_json::from_value(value)
        .map_err(|e| common::ToolkitError::other(format!("invalid guard config from daemon: {e}")))
}

/// Ask the daemon to run the CLI, then relay its output. Returns the exit code.
pub fn run_via_daemon(app: &str, conn: Option<&str>, args: &[String]) -> Result<i32> {
    let req = Request::new(
        "guard",
        conn.map(|s| s.to_string()),
        "exec",
        serde_json::json!({ "app": app, "args": args }),
    );
    let out: ExecOutput = serde_json::from_value(common::client::send(&req)?)
        .map_err(|e| common::ToolkitError::other(format!("invalid response from daemon: {e}")))?;
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    Ok(out.code)
}
