---
name: tkop
description: Find 1Password items and their op:// secret references. Never returns secret values.
compatibility: opencode
---

## When to use me

Use this to find out which secret a config or script should reference, or whether an item or field exists.

```bash
tkop vaults
tkop items --vault Agents
tkop describe --item "Prod DB" --vault Agents
```

`describe` returns each field's label, type and `ref`, such as `op://Agents/Prod DB/password`. A field with `"empty": true` has no value set.

## Notes

- Values are never returned. Don't try to get them another way, such as running `op read` or `op run` directly.
- Write the `ref` into templates or env files and let the user run `op run` or `op inject`.
- Pass `--vault` if you get "a vault is required".
