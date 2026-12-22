---
name: tkauth0
description: Read-only Auth0 tenant inspection. List and get apps, APIs, connections, roles, orgs, actions, users and logs.
compatibility: opencode
---

## When to use me

Use this to check Auth0 configuration (callbacks, grant types, connections) or to investigate failed logins.

```bash
tkauth0 list apps
tkauth0 get apps --id <client_id>
tkauth0 list logs --query 'type:f' --limit 10
tkauth0 list users --query 'email:"jane@example.com"'
```

Resources: `actions`, `apis`, `apps`, `connections`, `logs`, `orgs`, `roles`, `users`.

## Notes

- `list` returns summary fields; use `get` for the full object. `--limit` is capped at 100; use `--page` for more.
- `--query` works for `users` and `logs` only.
- `[redacted]` means a secret was removed. Don't try to get it another way.
- There are no write operations. Ask the user to make changes.
- `users` and `logs` contain personal data. Fetch only what the task needs.
