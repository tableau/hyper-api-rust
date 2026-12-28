# hyperdb-mcp Roadmap

Forward-looking design sketches for features that aren't bugs or tech debt but are worth keeping on the radar. Ordered roughly by expected value vs. implementation effort.

For the current codebase (architecture, design decisions, how to add a tool, known tech debt) see [DEVELOPMENT.md](DEVELOPMENT.md). This file is the inverse: things that **don't exist yet** but we'd like to think about before starting.

Each section follows a loose template: Motivation → Architecture sketch → Estimated size → Risks / open questions → Verdict.

---

## Remote attachments (`kind="tcp"` / `kind="grpc"`)

`attach_database`, `detach_database`, `list_attached_databases`, `copy_query`,
and `describe`'s `database` parameter have already shipped for
`kind="local_file"`. Remaining future work is extending `attach_database` to
`"tcp"` (remote `hyperd`) and `"grpc"` (Data 360) sources.

---

## `switch_workspace` mid-session tool

Conceptually clean: a `switch_workspace(path)` MCP tool that tears down the current Engine and re-instantiates against a different `.hyper` file without a process restart. Also resets the saved-queries store (back to ephemeral/persistent pick), subscription registry, and active watchers.

Useful if you'd rather "flip between N workspaces in one chat" than "have N MCP servers in the sidebar". Feasible as ~100 LOC in `server.rs` but introduces subtleties: what happens to in-flight subscriptions, watcher threads with state, and saved queries whose results reference the old workspace's tables. Probably gated behind a CLI flag so it's opt-in.

Scratched for now — the two-MCP-server pattern (`HyperDB` + `HyperDB-persistent`) covers this use case without adding a new failure mode.

---

## Catalog awareness for attached databases (follow-up to cross-database tools)

The [Cross-database tools](#cross-database-tools) shipped the core
ATTACH / DETACH / copy surface. The remaining piece is teaching the
catalog views about attached databases so the LLM can discover
tables without issuing raw `pg_catalog` SQL:

- `describe` grows an optional `database` parameter to enumerate
  tables under a specific alias (default: primary only).
- `hyper://databases/{alias}/tables` resource — per-attachment
  schema catalog that mirrors the existing `hyper://tables` shape.
- `list_attached_databases()`'s `tables_visible` grows from a count
  into a full name list (cheap because attachments are small and
  queries will rerun `pg_catalog` anyway).

Also punts: remote kinds (`"tcp"` / `"grpc"`) on `attach_database`.
Those need credential-profile infrastructure (auth tokens, key
material) that doesn't exist yet — the shared-daemon work landed
already, but it covers only the local-`hyperd` case.
