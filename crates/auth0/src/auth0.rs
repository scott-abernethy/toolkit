//! Auth0 tenant inspection, read-only.
//!
//! Every call is `auth0 api get <path>`, with the path built here from a fixed
//! set of resources. There is no way to pass a method, path or body. The real
//! limit is the scopes on the machine-to-machine app; redaction backs that up in
//! case the app was granted more than it needs.

use clap::ValueEnum;
use common::cli::{check_arg, run_json, CliConn};
use common::{load_named_section, Result, ToolkitError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Auth0 rejects larger pages.
const MAX_PER_PAGE: u32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    Actions,
    Apis,
    Apps,
    Connections,
    Logs,
    Orgs,
    Roles,
    Users,
}

impl Resource {
    fn path(self) -> &'static str {
        match self {
            Self::Actions => "actions/actions",
            Self::Apis => "resource-servers",
            Self::Apps => "clients",
            Self::Connections => "connections",
            Self::Logs => "logs",
            Self::Orgs => "organizations",
            Self::Roles => "roles",
            Self::Users => "users",
        }
    }

    /// Keys kept in list output; `get` returns the whole (redacted) object.
    fn summary_keys(self) -> &'static [&'static str] {
        match self {
            Self::Actions => &["id", "name", "status", "updated_at"],
            Self::Apis => &["id", "name", "identifier"],
            Self::Apps => &["client_id", "name", "app_type"],
            Self::Connections => &["id", "name", "strategy"],
            Self::Logs => &[
                "log_id",
                "date",
                "type",
                "description",
                "client_name",
                "user_id",
            ],
            Self::Orgs => &["id", "name", "display_name"],
            Self::Roles => &["id", "name", "description"],
            Self::Users => &["user_id", "email", "name", "last_login", "blocked"],
        }
    }
}

pub fn load_config(conn: Option<&str>) -> Result<CliConn> {
    let config: CliConn = load_named_section("auth0", conn)?;
    let has_credential = config.has_env("AUTH0_API_TOKEN")
        || (config.has_env("AUTH0_CLIENT_ID") && config.has_env("AUTH0_CLIENT_SECRET"));
    if !config.has_env("AUTH0_DOMAIN") || !has_credential {
        return Err(ToolkitError::config(
            "auth0 connection needs AUTH0_DOMAIN and AUTH0_CLIENT_ID + AUTH0_CLIENT_SECRET in env",
        ));
    }
    Ok(config)
}

fn api_get(config: &CliConn, path: String, query: &[String]) -> Result<Value> {
    let mut args = vec![
        "api".into(),
        "get".into(),
        path,
        "--json-compact".into(),
        "--no-input".into(),
        "--no-color".into(),
    ];
    args.extend(query.iter().map(|q| format!("--query={q}")));
    // Env auth never touches a saved login or the keychain. Set here so that a
    // connection can't be configured without it.
    let env = [
        ("AUTH0_CLI_AUTH_MODE", "env"),
        ("AUTH0_CLI_ANALYTICS", "false"),
    ];
    run_json("auth0", "auth0", config, &env, &args, TIMEOUT)
}

pub fn list(
    config: &CliConn,
    resource: Resource,
    query: Option<&str>,
    limit: u32,
    page: u32,
) -> Result<Value> {
    let limit = limit.clamp(1, MAX_PER_PAGE);
    let mut params = vec![format!("per_page={limit}"), format!("page={page}")];
    if let Some(q) = query {
        if !matches!(resource, Resource::Users | Resource::Logs) {
            return Err(ToolkitError::other(
                "--query is only supported for users and logs",
            ));
        }
        params.push(format!("q={q}"));
        if resource == Resource::Users {
            params.push("search_engine=v3".into());
        }
    }
    let mut raw = api_get(config, resource.path().into(), &params)?;
    redact(&mut raw);
    Ok(summarise(resource, &raw))
}

pub fn get(config: &CliConn, resource: Resource, id: &str) -> Result<Value> {
    let path = format!("{}/{}", resource.path(), encode_id(id)?);
    let mut raw = api_get(config, path, &[])?;
    redact(&mut raw);
    Ok(raw)
}

/// Percent-encode an ID as one path segment. `/` and dot segments are refused
/// because the server resolves them even when encoded, which would let an ID
/// reach a resource outside the fixed set (e.g. `../keys/signing`).
fn encode_id(id: &str) -> Result<String> {
    check_arg("id", id)?;
    if id.contains(['/', '\\']) || id == "." || id == ".." {
        return Err(ToolkitError::other("invalid id"));
    }
    Ok(id
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Output shaping
// ---------------------------------------------------------------------------

/// Most endpoints return a bare array, some an object wrapping one.
fn summarise(resource: Resource, raw: &Value) -> Value {
    let items = raw.as_array().or_else(|| {
        raw.as_object()
            .and_then(|o| o.values().find_map(Value::as_array))
    });
    let rows: Vec<Map<String, Value>> = items
        .into_iter()
        .flatten()
        .map(|item| {
            resource
                .summary_keys()
                .iter()
                .filter_map(|k| Some((k.to_string(), item.get(*k)?.clone())))
                .filter(|(_, v)| !v.is_null() && v != "")
                .collect()
        })
        .collect();
    json!({"items": rows, "count": rows.len()})
}

/// Replace secret-bearing values at any depth. Matches on key name and errs
/// towards redacting too much.
fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                match secrecy(key) {
                    Secrecy::Whole if !v.is_null() => *v = json!("[redacted]"),
                    // `refresh_token` and `client_secret` can also name settings
                    // objects or flags, which are safe once walked.
                    Secrecy::Scalar if v.is_string() || v.is_array() => *v = json!("[redacted]"),
                    _ => redact(v),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

enum Secrecy {
    Whole,
    Scalar,
    None,
}

fn secrecy(key: &str) -> Secrecy {
    // Settings whose names look secret but aren't.
    const SAFE: &[&str] = &["passwordpolicy", "secretencoded"];
    const WHOLE: &[&str] = &["signingkey", "encryptionkey", "privatekey", "credentials"];
    const SCALAR: &[&str] = &[
        "secret",
        "password",
        "passphrase",
        "apikey",
        "accesskey",
        "accesstoken",
        "refreshtoken",
        "authorization",
    ];
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if SAFE.contains(&key.as_str()) {
        Secrecy::None
    // `configuration` (exactly) holds custom-database connection settings;
    // `jwt_configuration` and friends are harmless.
    } else if key == "configuration" || WHOLE.iter().any(|w| key.contains(w)) {
        Secrecy::Whole
    } else if key.ends_with("token") || SCALAR.iter().any(|s| key.contains(s)) {
        Secrecy::Scalar
    } else {
        Secrecy::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_at_any_depth_but_keeps_settings() {
        let mut v = json!({
            "client_id": "abc", "client_secret": "LEAK",
            "signing_keys": [{"cert": "LEAK", "pkcs7": "LEAK"}],
            "encryption_key": {"pub": "LEAK"},
            "token_endpoint_auth_method": "client_secret_post",
            "jwt_configuration": {"lifetime_in_seconds": 36000, "secret_encoded": false},
            "refresh_token": {"rotation_type": "rotating"},
            "options": {
                "client_secret": "LEAK", "passwordPolicy": "good",
                "configuration": {"DB_URL": "LEAK"}, "twilio_token": "LEAK"
            },
            "identities": [{"provider": "google", "access_token": "LEAK", "refresh_token": "LEAK"}],
            "sink": {"datadogApiKey": "LEAK", "httpAuthorization": "LEAK"}
        });
        redact(&mut v);
        assert!(!v.to_string().contains("LEAK"), "{v}");
        assert_eq!(v["client_id"], "abc");
        assert_eq!(v["token_endpoint_auth_method"], "client_secret_post");
        assert_eq!(v["jwt_configuration"]["lifetime_in_seconds"], 36000);
        assert_eq!(v["refresh_token"]["rotation_type"], "rotating");
        assert_eq!(v["options"]["passwordPolicy"], "good");
        assert_eq!(v["identities"][0]["provider"], "google");
    }

    #[test]
    fn ids_cannot_escape_the_resource() {
        for bad in ["../keys/signing", "a/b", "..", ".", "", "--reveal-secrets"] {
            assert!(encode_id(bad).is_err(), "{bad:?} must be rejected");
        }
        assert_eq!(encode_id("auth0|123").unwrap(), "auth0%7C123");
        assert_eq!(
            encode_id("x?fields=a#b%2F").unwrap(),
            "x%3Ffields%3Da%23b%252F"
        );
    }

    #[test]
    fn list_summaries_unwrap_both_response_shapes() {
        let item = json!({"id": "r1", "name": "admin", "description": "", "extra": 1});
        let want = json!({"items": [{"id": "r1", "name": "admin"}], "count": 1});
        assert_eq!(summarise(Resource::Roles, &json!([item.clone()])), want);
        assert_eq!(
            summarise(Resource::Roles, &json!({"total": 1, "roles": [item]})),
            want
        );
    }
}
