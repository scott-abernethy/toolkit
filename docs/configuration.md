# Configuration

All tools share a single config file at `/var/lib/toolkit/.config/toolkit/config.yaml`, owned by the `_toolkit` daemon user. The config is plaintext (mode 0600, readable only by `_toolkit`).

The config file path can be overridden with the `TOOLKIT_CONFIG` environment variable (used by the daemon process).

If only one connection is configured for a tool, `--conn` can be omitted. If multiple connections exist, `--conn` is required — the tool will list available connections if it is missing.

## Setup

Run `toolkit config edit` to open the daemon config in `$EDITOR` via sudo. Use `toolkit config template <app>` to see example config for each tool.

## tkpsql

`tkpsql` supports multiple named connections:

```yaml
psql:
  local:
    host: localhost
    port: 5432
    database: mydb
    user: readonly
    password: secret

  prod:
    host: prod.example.com
    port: 5432
    database: mydb
    user: readonly
    password: secret
    tls: true   # enable TLS (default: false)

  # Connection with selective write access — only the listed tables can be mutated.
  # The database user should also be granted the corresponding privileges.
  migration:
    host: localhost
    port: 5432
    database: mydb
    user: migrationuser
    password: secret
    writable_tables:
      - migration_fc_aggregate_ids
      - migration_fc_party_ids
```

## tkmsql

`tkmsql` supports multiple named connections to MS SQL Server:

```yaml
msql:
  onprem:
    host: sql-server.internal
    port: 1433
    database: mydb
    user: readonly
    password: secret
    tls: true          # enable TLS (default: true)
    trust_cert: false  # trust self-signed certs (default: false)

  # Azure SQL Managed Instance / availability group replica that only accepts
  # read-intent connections. `readonly_intent` sets ApplicationIntent=ReadOnly
  # on the connection; without it the server rejects the login with error 978
  # ("...accessible for connections when the application intent is set to read only").
  # It also routes reads to a readable secondary where one exists, so leave it
  # off for connections that need writes.
  sqlmi:
    host: myinstance.public.abc123.database.windows.net
    port: 3342
    database: mydb
    user: readonly
    password: secret
    readonly_intent: true

  # Connection with selective write access — only the listed tables can be mutated.
  # The database user should also have the corresponding privileges (e.g. db_datawriter role).
  # For read-only connections, use a user with only the db_datareader role.
  migration:
    host: sql-server.internal
    port: 1433
    database: mydb
    user: migrationuser
    password: secret
    tls: true
    trust_cert: true
    writable_tables:
      - migration_status
```

## tkdbr

`tkdbr` supports multiple named Databricks connections. Credentials are stored in `config.yaml` under an `env:` map and injected as environment variables when invoking the Databricks CLI — no `~/.databrickscfg` file is needed.

```yaml
dbr:
  dev:
    env:
      DATABRICKS_HOST: https://dbc-abc123.cloud.databricks.com
      DATABRICKS_AUTH_TYPE: pat
      DATABRICKS_TOKEN: dapi...          # personal access token
      DATABRICKS_WAREHOUSE_ID: abc123    # default SQL warehouse for queries
    allow_job_runs: false                # permit jobs trigger (default: false)
    allow_bundles: false                 # permit bundle commands; exposes the token (default: false)
    bundle_target: dev                   # bundle target (default: "local")

  # Connection with selective write access via `tkdbr query` — writes/DDL
  # (INSERT, CREATE TABLE, DROP TABLE, ...) are only permitted against the
  # listed tables. If absent or empty, `query` is read-only.
  migration:
    env:
      DATABRICKS_HOST: https://dbc-abc123.cloud.databricks.com
      DATABRICKS_AUTH_TYPE: pat
      DATABRICKS_TOKEN: dapi...
      DATABRICKS_WAREHOUSE_ID: abc123
    writable_tables:
      - dit_subjects2
```

Bundle commands run the Databricks CLI as the caller, inside the caller's project, so `allow_bundles: true` lets the agent read that connection's token. Give such a connection its own token with only the access bundles need, and keep production bundle deploys in CI if you can.

## Write rules

`tkpsql`, `tkmsql` and `tkdbr query` check every statement before it is sent. Each table, view or procedure written to must be in `writable_tables`, and statements toolkit doesn't recognise are refused.

- A bare entry (`orders`) matches that name in any schema. A qualified entry (`sales.orders`) doesn't match `hr.orders`.
- On SQL Server, a write that names another database (`archive.dbo.orders`) needs an entry with the same three parts.
- Allowing a procedure name allows everything that procedure does.
- On SQL Server, local temp tables (`#t`) and table variables (`@t`) are always writable.
- Name the table itself in `UPDATE` and `DELETE`, not an alias.

This check catches mistakes. The database login's own permissions are the real boundary.

## tkop

`tkop` lets an agent find 1Password items and their `op://` references. It has no operation that returns a field value. The daemon runs `op`, so the service account token never reaches the agent.

```yaml
op:
  dev:
    command: /usr/local/bin/op
    env:
      OP_SERVICE_ACCOUNT_TOKEN: ops_...
```

Create a service account with read access to only the vaults agents should know about. Vault access can't be changed later; create a new service account instead. Item titles, tags and field labels are visible to the agent, so don't put secrets in them.

## tkauth0

`tkauth0` reads a fixed set of Auth0 resources through `auth0 api get`. The daemon runs the CLI, so the client secret never reaches the agent. Requires Auth0 CLI v1.38 or later.

```yaml
auth0:
  dev:
    command: /usr/local/bin/auth0
    env:
      AUTH0_DOMAIN: my-tenant.us.auth0.com
      AUTH0_CLIENT_ID: ...
      AUTH0_CLIENT_SECRET: ...
```

Create a dedicated machine-to-machine app, authorised for the Management API with only the scopes you need:

| Resource | Scope |
|----------|-------|
| `actions` | `read:actions` |
| `apis` | `read:resource_servers` |
| `apps` | `read:clients` |
| `connections` | `read:connections` |
| `logs` | `read:logs` |
| `orgs` | `read:organizations` |
| `roles` | `read:roles` |
| `users` | `read:users` |

- Leave out `read:client_keys` and `read:user_idp_tokens`, so Auth0 itself never returns those secrets. `tkauth0` also redacts them, by key name.
- Leave out `read:users` and `read:logs` if the agent doesn't need personal data.
- Redaction can't see secrets hard-coded in Action source or custom database scripts, or stored under ordinary metadata keys.
- Each call exchanges the client credentials for a new token, which counts towards the tenant's machine-to-machine token quota.

## CLIs run by the daemon

`op`, `auth0`, `databricks` and any guard command with `run_in: daemon` run as `_toolkit`, which can read every credential in the config. Homebrew's `bin` directory is writable by your own user, so an agent could replace a binary there and have the daemon run it. Give the daemon a root-owned copy, and refresh it when you upgrade:

```sh
sudo install -o root -g wheel -m 755 "$(brew --prefix)/bin/op" /usr/local/bin/op
sudo install -o root -g wheel -m 755 "$(brew --prefix)/bin/auth0" /usr/local/bin/auth0
```

## toolkit guard

The guard wraps any CLI with credential injection and command rules. Connections for guarded apps must include a `command` field. If a connection sets `env`, it must also set `run_in`, which decides who can see those values:

| `run_in` | Runs as | Credentials | Limits |
|----------|---------|-------------|--------|
| `daemon` | `_toolkit` | Hidden from the agent | macOS only. Needs at least one `allow` rule. No terminal, stdin, streaming or access to the caller's working directory; 110 second limit |
| `caller` | You | **The agent can read them** | None |

With `run_in: caller`, `allow` and `deny` catch mistakes but don't contain an agent, which could use the credentials directly.

```yaml
kubectl:
  dev:
    command: kubectl
    install_path: "$HOME/.local/bin"   # optional override
    env:
      KUBECONFIG: /path/to/dev.kubeconfig
    run_in: caller
    allow:
      - "get pod|pods"
      - "get deploy|deployment|deployments"
      - "describe pod|pods"
      - "logs"
    deny:
      - "secret|secrets"
      - "exec"
      - "delete"
      - "--kubeconfig"

  prod:
    command: kubectl
    env:
      KUBECONFIG: /var/lib/toolkit/kube/prod.kubeconfig   # owned by _toolkit, mode 0600
    run_in: daemon
    allow:
      - "get pod|pods"
    deny:
      - "exec"
      - "delete"
      - "secret|secrets"
      - "--kubeconfig"
      - "--as"
      - "-f"
      - "--filename"
```

With `run_in: daemon`:

- The command can't open toolkit's own config or data directories, but it can open anything else `_toolkit` can. Deny flags that take a file path, and keep files such as a kubeconfig outside `/var/lib/toolkit/.config/toolkit`.
- Install the command where your own user can't replace it (see [above](#clis-run-by-the-daemon)).

Rules match words anywhere in the command, in any order: `get pod|pods` also allows `exec pods -- get`. Always pair `allow` with `deny` rules, and rely on the credential's own permissions.

After adding a guard connection, run `toolkit install` to generate the wrapper scripts (e.g. `tkkubectl-dev`).

## daemon


`toolkit-daemon` reads a `daemon:` section from its config. See [docs/daemon.md](daemon.md) for full setup instructions for the daemon transport.

```yaml
daemon:
  socket_path: /tmp/toolkit.sock   # default; can also be overridden with $TOOLKIT_SOCKET
  allowed_uids: [501, 502]         # UIDs permitted to connect; omit/empty = all local users
```

Resolution order for the socket path:

| Side    | Order                                              |
|---------|----------------------------------------------------|
| Daemon  | `daemon.socket_path` → `$TOOLKIT_SOCKET` → default |
| Client  | `$TOOLKIT_SOCKET` → default                        |

The CLI client never reads the daemon's config (the agent UID has no read access). If you customise `socket_path`, set `TOOLKIT_SOCKET` in the agent's environment so its CLIs find the socket.
