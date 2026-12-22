//! 1Password, metadata only.
//!
//! An agent needs to know which secrets exist and how to reference them
//! (`op://vault/item/field`), not what they contain. No function here returns a
//! field value: output is built from an explicit list of metadata keys, so a key
//! that a future `op` release adds is dropped by default.

use common::cli::{check_arg, run_json, CliConn};
use common::{load_named_section, Result, ToolkitError};
use serde_json::{json, Map, Value};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

pub fn load_config(conn: Option<&str>) -> Result<CliConn> {
    let config: CliConn = load_named_section("op", conn)?;
    if !config.has_env("OP_SERVICE_ACCOUNT_TOKEN") {
        return Err(ToolkitError::config(
            "op connection needs OP_SERVICE_ACCOUNT_TOKEN in env",
        ));
    }
    Ok(config)
}

fn run(config: &CliConn, args: Vec<String>) -> Result<Value> {
    run_json("op", "op", config, &[], &args, TIMEOUT)
}

fn args(parts: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
    out.push("--format=json".into());
    out
}

fn push_flag(args: &mut Vec<String>, name: &str, value: Option<&str>) -> Result<()> {
    if let Some(v) = value {
        check_arg(name, v)?;
        args.push(format!("--{name}={v}"));
    }
    Ok(())
}

pub fn list_vaults(config: &CliConn) -> Result<Value> {
    let raw = run(config, args(&["vault", "list"]))?;
    Ok(rows(&raw, "vaults", |v| pick(v, &["id", "name"])))
}

pub fn list_items(config: &CliConn, vault: Option<&str>, tag: Option<&str>) -> Result<Value> {
    let mut a = args(&["item", "list"]);
    push_flag(&mut a, "vault", vault)?;
    push_flag(&mut a, "tags", tag)?;
    let raw = run(config, a)?;
    Ok(rows(&raw, "items", item_summary))
}

pub fn describe_item(config: &CliConn, item: &str, vault: Option<&str>) -> Result<Value> {
    check_arg("item", item)?;
    let mut a = args(&["item", "get", item]);
    push_flag(&mut a, "vault", vault)?;
    Ok(item_detail(&run(config, a)?))
}

// ---------------------------------------------------------------------------
// Output shaping
// ---------------------------------------------------------------------------

fn rows(raw: &Value, key: &str, f: impl Fn(&Value) -> Map<String, Value>) -> Value {
    let list: Vec<_> = raw.as_array().into_iter().flatten().map(f).collect();
    json!({ key: list, "count": list.len() })
}

/// Copy only the named string keys.
fn pick(v: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| Some((k.to_string(), json!(v.get(*k)?.as_str()?))))
        .collect()
}

fn item_summary(v: &Value) -> Map<String, Value> {
    let mut out = pick(v, &["id", "title", "category", "updated_at"]);
    if let Some(vault) = v["vault"]["name"].as_str() {
        out.insert("vault".into(), json!(vault));
    }
    let tags: Vec<&str> = v["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !tags.is_empty() {
        out.insert("tags".into(), json!(tags));
    }
    out
}

fn item_detail(v: &Value) -> Value {
    let mut out = item_summary(v);
    let fields: Vec<_> = v["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let mut field = pick(f, &["label", "type"]);
            if let Some(section) = f["section"]["label"].as_str() {
                field.insert("section".into(), json!(section));
            }
            if let Some(reference) = f["reference"].as_str() {
                field.insert("ref".into(), json!(reference));
            }
            // Lets a caller spot a blank field without seeing the value.
            if f["value"].as_str().unwrap_or("").is_empty() {
                field.insert("empty".into(), json!(true));
            }
            field
        })
        .collect();
    out.insert("fields".into(), json!(fields));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_detail_never_contains_values() {
        let raw = json!({
            "id": "abc", "title": "Prod DB", "category": "DATABASE",
            "vault": {"id": "v1", "name": "Agents"}, "tags": ["db"],
            "additional_information": "LEAK-info",
            "urls": [{"href": "https://x/?token=LEAK-url"}],
            "future_key": "LEAK-future",
            "fields": [
                {"id": "password", "type": "CONCEALED", "label": "password",
                 "value": "LEAK-pw", "reference": "op://Agents/Prod DB/password",
                 "password_details": {"history": ["LEAK-old"]}},
                {"id": "notesPlain", "type": "STRING", "label": "notesPlain", "value": "LEAK-note"},
                {"id": "otp", "type": "OTP", "label": "otp", "value": "otpauth://LEAK", "totp": "LEAK"},
                {"id": "host", "type": "STRING", "label": "host", "section": {"label": "Net"}}
            ]
        });
        let out = item_detail(&raw);
        assert!(!out.to_string().contains("LEAK"), "{out}");
        assert_eq!(out["vault"], "Agents");
        assert_eq!(out["fields"][0]["ref"], "op://Agents/Prod DB/password");
        assert!(out["fields"][0].get("empty").is_none());
        assert_eq!(out["fields"][3]["empty"], true);
        assert_eq!(out["fields"][3]["section"], "Net");
    }

    #[test]
    fn item_list_drops_unlisted_keys() {
        let raw = json!([{"id": "a", "title": "T", "additional_information": "LEAK"}]);
        let out = rows(&raw, "items", item_summary);
        assert_eq!(
            out,
            json!({"items": [{"id": "a", "title": "T"}], "count": 1})
        );
    }

    #[test]
    fn flag_injection_is_rejected_before_running() {
        let config = CliConn {
            command: Some("/nonexistent/op".into()),
            ..Default::default()
        };
        for bad in ["--reveal", "--otp", "-"] {
            let err = describe_item(&config, bad, None).unwrap_err();
            assert_eq!(err.message(), "invalid item");
        }
        assert!(list_items(&config, Some("--reveal"), None).is_err());
    }
}
