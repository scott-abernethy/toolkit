use common::error::Result as ToolkitResult;
use common::protocol::{Request, Response, PROTOCOL_VERSION};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

/// Hard ceiling for a single MS SQL operation. The Tiberius driver doesn't
/// expose a server-side `statement_timeout` equivalent, so we cap the whole
/// future at the daemon edge — a stuck query can't pin a daemon task forever.
const MSQL_OP_TIMEOUT: Duration = Duration::from_secs(60);

/// Dispatch a request to the appropriate library function and return a Response.
///
/// All psql/dbr functions are synchronous; they must be called inside
/// `tokio::task::block_in_place` to avoid blocking the async runtime thread.
/// msql functions are async and can be awaited directly.
pub async fn dispatch(req: Request) -> Response {
    if req.version > PROTOCOL_VERSION {
        return Response::err_class(
            format!(
                "unsupported wire protocol version {} (this daemon supports up to {}); upgrade the daemon",
                req.version, PROTOCOL_VERSION
            ),
            "version_unsupported",
        );
    }
    match req.tool.as_str() {
        "psql" => dispatch_psql(req).await,
        "msql" => dispatch_msql(req).await,
        "dbr" => dispatch_dbr(req).await,
        "op" => dispatch_op(req).await,
        "auth0" => dispatch_auth0(req).await,
        "guard" => dispatch_guard(req).await,
        "meta" => dispatch_meta(req).await,
        other => Response::err_class(format!("unknown tool: {other}"), "unknown_tool"),
    }
}

// ---------------------------------------------------------------------------
// meta dispatch — daemon self-introspection (version, etc.)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum MetaOp {
    Version,
    #[serde(rename = "log/append")]
    LogAppend {
        context: String,
        message: String,
    },
}

// The wire shape of `meta/version` must remain stable across protocol
// versions so a newer CLI can always discover an older daemon's version.
async fn dispatch_meta(req: Request) -> Response {
    let op: MetaOp = match parse_op("meta", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };
    match op {
        MetaOp::Version => Response::ok(serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
        })),
        // Relay target for clients (e.g. `tkdbr bundle deploy`) that run a
        // subprocess locally and can't write `common::errorlog` themselves —
        // the daemon has the `_toolkit` privileges needed to do so.
        MetaOp::LogAppend { context, message } => {
            common::errorlog::append(&context, &message);
            Response::ok(serde_json::json!({"ok": true}))
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Decode a typed Op enum from `(op, params)` by injecting the op tag into
/// params and letting serde validate against the enum's `#[serde(tag = "op")]`.
fn parse_op<T: serde::de::DeserializeOwned>(
    tool: &str,
    op: &str,
    params: &Value,
) -> Result<T, String> {
    let mut payload = match params {
        Value::Object(_) => params.clone(),
        Value::Null => serde_json::json!({}),
        _ => return Err(format!("{tool}: params must be an object")),
    };
    if let Value::Object(ref mut m) = payload {
        m.insert("op".into(), Value::String(op.to_string()));
    }
    serde_json::from_value(payload).map_err(|e| format!("{tool}: {e}"))
}

fn to_value_result(r: ToolkitResult<impl serde::Serialize>) -> Response {
    match r {
        Ok(v) => match serde_json::to_value(v) {
            Ok(jv) => Response::ok(jv),
            Err(e) => Response::err_class(format!("serialisation error: {e}"), "internal"),
        },
        Err(e) => Response::err_class(e.message(), e.class()),
    }
}

fn default_psql_schema() -> String {
    "public".into()
}

fn default_msql_schema() -> String {
    "dbo".into()
}

fn default_runs_limit() -> u32 {
    10
}

fn default_jobs_limit() -> u32 {
    25
}

fn default_unity_limit() -> u32 {
    100
}

// ---------------------------------------------------------------------------
// psql dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum PsqlOp {
    Query {
        sql: String,
    },
    Tables {
        #[serde(default = "default_psql_schema")]
        schema: String,
    },
    Describe {
        table: String,
    },
}

async fn dispatch_psql(req: Request) -> Response {
    let op: PsqlOp = match parse_op("psql", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };

    let config = match tkpsql::load_config(req.conn.as_deref()) {
        Ok(c) => c,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };

    tokio::task::block_in_place(|| match op {
        PsqlOp::Query { sql } => to_value_result(tkpsql::run_query(&config, &sql)),
        PsqlOp::Tables { schema } => to_value_result(tkpsql::list_tables(&config, &schema)),
        PsqlOp::Describe { table } => to_value_result(tkpsql::describe_table(&config, &table)),
    })
}

// ---------------------------------------------------------------------------
// msql dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum MsqlOp {
    Query {
        sql: String,
    },
    Tables {
        #[serde(default = "default_msql_schema")]
        schema: String,
    },
    Describe {
        table: String,
    },
}

async fn dispatch_msql(req: Request) -> Response {
    let op: MsqlOp = match parse_op("msql", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };

    let config = match tkmsql::load_config(req.conn.as_deref()) {
        Ok(c) => c,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };

    match op {
        MsqlOp::Query { sql } => with_msql_timeout(tkmsql::run_query(&config, &sql), "query").await,
        MsqlOp::Tables { schema } => {
            with_msql_timeout(tkmsql::list_tables(&config, &schema), "tables").await
        }
        MsqlOp::Describe { table } => {
            with_msql_timeout(tkmsql::describe_table(&config, &table), "describe").await
        }
    }
}

/// Wrap an msql future with a daemon-side timeout. On expiry the future is
/// dropped, which closes the underlying TLS/TCP socket and unblocks the caller.
async fn with_msql_timeout<T: serde::Serialize>(
    fut: impl std::future::Future<Output = ToolkitResult<T>>,
    op: &str,
) -> Response {
    match tokio::time::timeout(MSQL_OP_TIMEOUT, fut).await {
        Ok(result) => to_value_result(result),
        Err(_) => Response::err_class(
            format!("msql {op} timed out after {}s", MSQL_OP_TIMEOUT.as_secs()),
            "timeout",
        ),
    }
}

// ---------------------------------------------------------------------------
// dbr dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op")]
enum DbrOp {
    #[serde(rename = "jobs/list")]
    JobsList {
        #[serde(default = "default_jobs_limit")]
        limit: u32,
    },
    #[serde(rename = "jobs/get")]
    JobsGet { job_id: i64 },
    #[serde(rename = "jobs/trigger")]
    JobsTrigger { job_id: i64 },
    #[serde(rename = "runs/list")]
    RunsList {
        job_id: i64,
        #[serde(default = "default_runs_limit")]
        limit: u32,
    },
    #[serde(rename = "runs/get")]
    RunsGet { run_id: i64 },
    #[serde(rename = "runs/output")]
    RunsOutput { run_id: i64 },
    #[serde(rename = "clusters/list")]
    ClustersList,
    #[serde(rename = "clusters/get")]
    ClustersGet { cluster_id: String },
    #[serde(rename = "warehouses/list")]
    WarehousesList,
    #[serde(rename = "warehouses/get")]
    WarehousesGet { warehouse_id: String },
    #[serde(rename = "catalogs/list")]
    CatalogsList {
        #[serde(default = "default_unity_limit")]
        limit: u32,
    },
    #[serde(rename = "catalogs/get")]
    CatalogsGet { catalog: String },
    #[serde(rename = "schemas/list")]
    SchemasList {
        catalog: String,
        #[serde(default = "default_unity_limit")]
        limit: u32,
    },
    #[serde(rename = "schemas/get")]
    SchemasGet { catalog: String, schema: String },
    #[serde(rename = "tables/list")]
    TablesList {
        catalog: String,
        schema: String,
        #[serde(default = "default_unity_limit")]
        limit: u32,
        #[serde(default)]
        omit_columns: bool,
    },
    #[serde(rename = "tables/get")]
    TablesGet {
        catalog: String,
        schema: String,
        table: String,
    },
    #[serde(rename = "query")]
    Query {
        sql: String,
        #[serde(default)]
        warehouse_id: Option<String>,
        #[serde(default = "default_unity_limit")]
        limit: u32,
    },
    #[serde(rename = "bundle/context")]
    BundleContext,
    #[serde(rename = "auth/store_tokens")]
    AuthStoreTokens(tkdbr::oauth::TokenPair),
    #[serde(rename = "auth/get_host")]
    AuthGetHost,
}

async fn dispatch_dbr(req: Request) -> Response {
    let op: DbrOp = match parse_op("dbr", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };

    let config = match tkdbr::load_config(req.conn.as_deref()) {
        Ok(c) => c,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };

    tokio::task::block_in_place(|| dispatch_dbr_sync(&config, op))
}

fn dispatch_dbr_sync(config: &tkdbr::ConnConfig, op: DbrOp) -> Response {
    match op {
        DbrOp::JobsList { limit } => to_value_result(tkdbr::jobs_list(config, limit)),
        DbrOp::JobsGet { job_id } => to_value_result(tkdbr::jobs_get(config, job_id)),
        DbrOp::JobsTrigger { job_id } => to_value_result(tkdbr::jobs_trigger(config, job_id)),
        DbrOp::RunsList { job_id, limit } => {
            to_value_result(tkdbr::runs_list(config, job_id, limit))
        }
        DbrOp::RunsGet { run_id } => to_value_result(tkdbr::runs_get(config, run_id)),
        DbrOp::RunsOutput { run_id } => to_value_result(tkdbr::runs_output(config, run_id)),
        DbrOp::ClustersList => to_value_result(tkdbr::clusters_list(config)),
        DbrOp::ClustersGet { cluster_id } => {
            to_value_result(tkdbr::clusters_get(config, &cluster_id))
        }
        DbrOp::WarehousesList => to_value_result(tkdbr::warehouses_list(config)),
        DbrOp::WarehousesGet { warehouse_id } => {
            to_value_result(tkdbr::warehouses_get(config, &warehouse_id))
        }
        DbrOp::CatalogsList { limit } => to_value_result(tkdbr::catalogs_list(config, limit)),
        DbrOp::CatalogsGet { catalog } => to_value_result(tkdbr::catalogs_get(config, &catalog)),
        DbrOp::SchemasList { catalog, limit } => {
            to_value_result(tkdbr::schemas_list(config, &catalog, limit))
        }
        DbrOp::SchemasGet { catalog, schema } => {
            to_value_result(tkdbr::schemas_get(config, &catalog, &schema))
        }
        DbrOp::TablesList {
            catalog,
            schema,
            limit,
            omit_columns,
        } => to_value_result(tkdbr::tables_list(
            config,
            &catalog,
            &schema,
            limit,
            omit_columns,
        )),
        DbrOp::TablesGet {
            catalog,
            schema,
            table,
        } => to_value_result(tkdbr::tables_get(config, &catalog, &schema, &table)),
        DbrOp::Query {
            sql,
            warehouse_id,
            limit,
        } => to_value_result(tkdbr::query(config, &sql, warehouse_id.as_deref(), limit)),
        DbrOp::BundleContext => to_value_result(tkdbr::bundle_context(config)),
        DbrOp::AuthStoreTokens(tokens) => {
            to_value_result(tkdbr::store_oauth_tokens(&config.conn_name, &tokens))
        }
        DbrOp::AuthGetHost => {
            let host = config
                .env
                .get("DATABRICKS_HOST")
                .cloned()
                .unwrap_or_default();
            Response::ok(serde_json::json!({ "host": host }))
        }
    }
}

// ---------------------------------------------------------------------------
// op dispatch (1Password) — metadata only; no op returns a field value
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum OpOp {
    Vaults,
    Items {
        #[serde(default)]
        vault: Option<String>,
        #[serde(default)]
        tag: Option<String>,
    },
    Describe {
        item: String,
        #[serde(default)]
        vault: Option<String>,
    },
}

async fn dispatch_op(req: Request) -> Response {
    let op: OpOp = match parse_op("op", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };
    let config = match tkop::load_config(req.conn.as_deref()) {
        Ok(c) => c,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };
    tokio::task::block_in_place(|| match op {
        OpOp::Vaults => to_value_result(tkop::list_vaults(&config)),
        OpOp::Items { vault, tag } => {
            to_value_result(tkop::list_items(&config, vault.as_deref(), tag.as_deref()))
        }
        OpOp::Describe { item, vault } => {
            to_value_result(tkop::describe_item(&config, &item, vault.as_deref()))
        }
    })
}

// ---------------------------------------------------------------------------
// auth0 dispatch — GET only, against a fixed set of resources
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Auth0Op {
    List {
        resource: tkauth0::Resource,
        #[serde(default)]
        query: Option<String>,
        #[serde(default = "default_jobs_limit")]
        limit: u32,
        #[serde(default)]
        page: u32,
    },
    Get {
        resource: tkauth0::Resource,
        id: String,
    },
}

async fn dispatch_auth0(req: Request) -> Response {
    let op: Auth0Op = match parse_op("auth0", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };
    let config = match tkauth0::load_config(req.conn.as_deref()) {
        Ok(c) => c,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };
    tokio::task::block_in_place(|| match op {
        Auth0Op::List {
            resource,
            query,
            limit,
            page,
        } => to_value_result(tkauth0::list(
            &config,
            resource,
            query.as_deref(),
            limit,
            page,
        )),
        Auth0Op::Get { resource, id } => to_value_result(tkauth0::get(&config, resource, &id)),
    })
}

// ---------------------------------------------------------------------------
// guard dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum GuardOp {
    Config { app: String },
    Exec { app: String, args: Vec<String> },
    List,
}

async fn dispatch_guard(req: Request) -> Response {
    let op: GuardOp = match parse_op("guard", &req.op, &req.params) {
        Ok(o) => o,
        Err(e) => return Response::err_class(e, "invalid_request"),
    };

    match op {
        GuardOp::Config { app } => {
            let conn = req.conn.as_deref();
            tokio::task::block_in_place(|| {
                to_value_result(common::guard::config_for_caller(&app, conn))
            })
        }
        GuardOp::Exec { app, args } => {
            let conn = req.conn.as_deref();
            tokio::task::block_in_place(|| to_value_result(guard_exec(&app, conn, &args)))
        }
        GuardOp::List => tokio::task::block_in_place(list_guard_apps),
    }
}

fn guard_exec(
    app: &str,
    conn: Option<&str>,
    args: &[String],
) -> ToolkitResult<common::guard::ExecOutput> {
    let config = common::guard::load_config(app, conn)?;
    // Resolve the config file as well as its directory, in case it is a link.
    let config_file = common::config::config_path()?;
    let real_file = config_file.canonicalize().unwrap_or_default();
    let error_log = common::errorlog::path();
    let protected: Vec<_> = [&config_file, &real_file, &error_log]
        .into_iter()
        .filter_map(|p| p.parent())
        .collect();
    common::guard::run_in_daemon(&config, args, &protected)
}

/// List all guard-configured apps by scanning config for sections
/// whose connections have a "command" field.
fn list_guard_apps() -> Response {
    let path = match common::config::config_path() {
        Ok(p) => p,
        Err(e) => return Response::err_class(e.message(), e.class()),
    };
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => return Response::err_class(format!("failed to read config: {e}"), "config"),
    };
    let full: serde_yaml::Value = match serde_yaml::from_str(&contents) {
        Ok(v) => v,
        Err(e) => return Response::err_class(format!("invalid config: {e}"), "config"),
    };

    let mapping = match full.as_mapping() {
        Some(m) => m,
        None => return Response::err_class("config is not a YAML mapping", "config"),
    };

    let mut apps: Vec<Value> = Vec::new();
    for (section_key, section_val) in mapping {
        let app = match section_key.as_str() {
            Some(s) => s,
            None => continue,
        };
        if common::guard::DAEMON_ONLY_SECTIONS.contains(&app) {
            continue;
        }
        let conns = match section_val.as_mapping() {
            Some(m) => m,
            None => continue,
        };
        for (conn_key, conn_val) in conns {
            let conn = match conn_key.as_str() {
                Some(s) => s,
                None => continue,
            };
            if conn_val.get("command").and_then(|v| v.as_str()).is_some() {
                apps.push(serde_json::json!({"app": app, "conn": conn}));
            }
        }
    }

    let install_path = full
        .get("install_path")
        .and_then(|v| v.as_str())
        .unwrap_or("$HOME/.local/bin");

    Response::ok(serde_json::json!({
        "apps": apps,
        "install_path": install_path,
    }))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn psql_query_op_parses() {
        let op: PsqlOp = parse_op("psql", "query", &json!({"sql": "SELECT 1"})).unwrap();
        match op {
            PsqlOp::Query { sql } => assert_eq!(sql, "SELECT 1"),
            _ => panic!("expected Query"),
        }
    }

    #[test]
    fn psql_tables_op_defaults_schema() {
        let op: PsqlOp = parse_op("psql", "tables", &json!({})).unwrap();
        match op {
            PsqlOp::Tables { schema } => assert_eq!(schema, "public"),
            _ => panic!("expected Tables"),
        }
    }

    #[test]
    fn psql_describe_op_requires_table() {
        let err = parse_op::<PsqlOp>("psql", "describe", &json!({})).unwrap_err();
        assert!(err.contains("table"), "missing table not flagged: {err}");
    }

    #[test]
    fn psql_unknown_op_rejected() {
        let err = parse_op::<PsqlOp>("psql", "drop_table", &json!({})).unwrap_err();
        assert!(err.contains("psql"), "tool prefix missing: {err}");
    }

    #[test]
    fn dbr_slash_op_parses() {
        let op: DbrOp = parse_op("dbr", "jobs/list", &json!({"limit": 5})).unwrap();
        match op {
            DbrOp::JobsList { limit } => assert_eq!(limit, 5),
            _ => panic!("expected JobsList"),
        }
    }

    #[test]
    fn dbr_unit_variant_op_parses() {
        let op: DbrOp = parse_op("dbr", "clusters/list", &json!({})).unwrap();
        assert!(matches!(op, DbrOp::ClustersList));
    }

    #[test]
    fn dbr_bundle_commands_do_not_run_in_the_daemon() {
        // A bundle can define build commands, which would run as `_toolkit`.
        for op in [
            "bundle/validate",
            "bundle/deploy",
            "bundle/destroy",
            "bundle/run",
        ] {
            assert!(parse_op::<DbrOp>("dbr", op, &json!({"name": "x"})).is_err());
        }
    }

    #[test]
    fn dbr_bundle_context_parses() {
        let op: DbrOp = parse_op("dbr", "bundle/context", &json!({})).unwrap();
        assert!(matches!(op, DbrOp::BundleContext));
    }

    #[test]
    fn dbr_auth_store_tokens_flattens() {
        let op: DbrOp = parse_op(
            "dbr",
            "auth/store_tokens",
            &json!({
                "access_token": "abc",
                "refresh_token": "def",
                "expires_at": 1700000000_u64,
            }),
        )
        .unwrap();
        match op {
            DbrOp::AuthStoreTokens(tp) => {
                assert_eq!(tp.access_token, "abc");
                assert_eq!(tp.refresh_token.as_deref(), Some("def"));
            }
            _ => panic!("expected AuthStoreTokens"),
        }
    }

    #[test]
    fn guard_list_unit_variant_parses() {
        let op: GuardOp = parse_op("guard", "list", &json!({})).unwrap();
        assert!(matches!(op, GuardOp::List));
    }

    #[test]
    fn guard_config_requires_app() {
        let err = parse_op::<GuardOp>("guard", "config", &json!({})).unwrap_err();
        assert!(err.contains("app"));
    }

    #[test]
    fn null_params_treated_as_empty_object() {
        let op: PsqlOp = parse_op("psql", "tables", &json!(null)).unwrap();
        match op {
            PsqlOp::Tables { schema } => assert_eq!(schema, "public"),
            _ => panic!("expected Tables"),
        }
    }

    #[test]
    fn non_object_params_rejected() {
        let err = parse_op::<PsqlOp>("psql", "tables", &json!("oops")).unwrap_err();
        assert!(err.contains("must be an object"));
    }

    #[test]
    fn meta_version_op_parses() {
        let op: MetaOp = parse_op("meta", "version", &json!({})).unwrap();
        assert!(matches!(op, MetaOp::Version));
    }

    #[tokio::test]
    async fn meta_version_dispatch_returns_protocol_version() {
        let req = Request::new("meta", None, "version", json!({}));
        let resp = dispatch(req).await;
        assert!(resp.ok, "dispatch failed: {:?}", resp.error);
        let result = resp.result.expect("result missing");
        assert_eq!(result["protocol_version"], json!(PROTOCOL_VERSION));
    }

    #[tokio::test]
    async fn meta_unknown_op_rejected() {
        let req = Request::new("meta", None, "frobnicate", json!({}));
        let resp = dispatch(req).await;
        assert!(!resp.ok);
        assert_eq!(resp.error_class, Some("invalid_request"));
    }

    /// Dispatch overhead for local/meta operations should remain small so
    /// daemon-side validation doesn't become noticeable.
    #[tokio::test]
    async fn meta_dispatch_latency_budget() {
        use std::time::Instant;

        const ITERATIONS: usize = 2_000;
        #[cfg(not(debug_assertions))]
        const TARGET_US: f64 = 1_000.0;

        // Warmup
        let _ = dispatch(Request::new("meta", None, "version", json!({}))).await;

        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let resp = dispatch(Request::new("meta", None, "version", json!({}))).await;
            assert!(resp.ok, "dispatch failed: {:?}", resp.error);
        }
        let elapsed = start.elapsed();
        let avg_us = (elapsed.as_secs_f64() * 1_000_000.0) / ITERATIONS as f64;
        println!("\nmeta dispatch average latency: {avg_us:.2}us ({ITERATIONS} iterations)");

        #[cfg(not(debug_assertions))]
        assert!(
            avg_us < TARGET_US,
            "average latency {avg_us:.2}us exceeds {TARGET_US}us target"
        );
    }
}
