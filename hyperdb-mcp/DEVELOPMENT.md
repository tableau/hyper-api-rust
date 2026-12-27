# hyperdb-mcp Development Guide

Contributor-facing documentation for the `hyperdb-mcp` crate. For user-facing docs (installation, tool reference, troubleshooting), see [README.md](README.md).

---

## Architecture

The crate is layered bottom-up. Each module has a single responsibility and depends only on modules below it:

```mermaid
graph TD
    server["server — MCP tool/prompt/resource handlers"]
    chart["chart — PNG/SVG rendering via plotters"]
    export["export — CSV, Parquet, Arrow IPC, .hyper"]
    watcher["watcher — directory sentinel-file ingest"]
    ingest["ingest — JSON (row-by-row INSERT) / CSV (COPY FROM)"]
    ingest_arrow["ingest_arrow — Parquet / Arrow IPC"]
    engine["engine — HyperProcess lifecycle, connection, DDL, queries"]
    schema["schema — three-tier type inference + schema overrides"]
    stats["stats — throughput telemetry structs"]
    error["error — ErrorCode enum + McpError with suggestions"]

    server --> chart
    server --> export
    server --> watcher
    server --> ingest
    server --> ingest_arrow
    server --> engine
    chart --> engine
    export --> engine
    watcher --> ingest
    watcher --> ingest_arrow
    watcher --> engine
    ingest --> engine
    ingest --> schema
    ingest_arrow --> engine
    ingest_arrow --> schema
    engine --> error
    schema --> error
    stats -.-> server
    stats -.-> ingest
    stats -.-> export
```

### Module Map

| File | Responsibility |
|------|---------------|
| `src/main.rs` | CLI arg parsing (clap), tracing setup, tokio runtime bootstrap |
| `src/lib.rs` | Crate root — re-exports all public modules |
| `src/error.rs` | `ErrorCode` enum, `McpError` struct, `hyperdb_api::Error` → `McpError` conversion |
| `src/stats.rs` | `IngestStats`, `QueryStats`, `ExportStats` — telemetry attached to every response |
| `src/schema.rs` | Three-tier schema inference (exact/structural/heuristic), type mapping, schema overrides |
| `src/engine.rs` | `Engine` — owns `HyperProcess` + `Connection`, table CRUD, query execution, transactions |
| `src/ingest.rs` | Inline JSON/CSV ingest into Hyper tables |
| `src/ingest_arrow.rs` | Parquet and Arrow IPC file ingest |
| `src/export.rs` | Export to CSV, Parquet, Arrow IPC, `.hyper` files |
| `src/chart.rs` | SQL → chart rendering (bar/line/scatter/histogram) via `plotters` |
| `src/watcher.rs` | Directory watcher for incremental ingest via `.ready` sentinel protocol |
| `src/server.rs` | MCP server: tool definitions, prompt definitions, resource handlers |

---

## Design Decisions

### Sentinel-File Protocol for Watchers

The `watch_directory` tool uses a `.ready` companion file instead of watching for data files directly. This solves the partial-write problem: filesystem events fire during writes, not after them. The `.ready` file is a zero-byte atomic signal that the data file is complete. See `src/watcher.rs` module docs for the full protocol.

### Sync Hyper Calls in an Async Server

The `Engine` uses `hyperdb-api`'s synchronous `Connection` API. The MCP server runs on tokio, but `rmcp` dispatches tool handlers where blocking is safe. Moving to `spawn_blocking` or an async connection API is a possible future optimization but not required for correctness today. See `src/engine.rs` module docs.

### Three-Tier Schema Inference

Rather than requiring users to declare schemas, the crate infers types from the data:

1. **Exact** (Arrow/Parquet) — types from file metadata, zero guessing.
2. **Structural** (JSON) — full scan of all objects with type widening.
3. **Heuristic** (CSV) — first 1,000 rows sampled; ambiguous columns default to TEXT.

The widening chain and rules are documented in `src/schema.rs` module docs. The `schema` parameter on every tool lets callers override inference when needed.

### Lazy Engine Initialization

The `HyperProcess` (which spawns `hyperd`) is not started during the MCP handshake. It starts on the first tool call. This keeps `initialize` fast and avoids starting a database process the client may never use.

### Connection Recovery

When `hyperd` crashes or the wire protocol falls out of sync, `with_engine` in `src/server.rs` detects `ConnectionLost`, drops the engine, and the next call transparently reconnects. The classifier in `src/error.rs` (`is_connection_lost`) covers both transport failures and the `"desynchronized"` state from bounded drain exhaustion.

### Query vs Execute Split

The `query` tool only accepts read-only SQL (`SELECT`/`WITH`/`EXPLAIN`/`SHOW`/`VALUES`). The `execute` tool handles DDL/DML. This gives the LLM an explicit mutation boundary and enables `--read-only` deployment where `execute` is blocked entirely.

### Transactional Ingest Atomicity

Every ingest function (`ingest_json`, `ingest_csv`, `ingest_parquet_file`, `ingest_arrow_ipc_file`, `ingest_csv_file`, `ingest_json_file`) wraps its INSERT / COPY work inside `Engine::execute_in_transaction`. A mid-ingest failure rolls back every row from the same call so callers never see partial batches.

Three edges to this guarantee, all documented in `src/engine.rs`:

1. **DDL auto-commits.** Hyper commits `CREATE TABLE` / `DROP TABLE` immediately, regardless of the surrounding transaction. In `replace` mode the original table is already gone by the time INSERTs start, so a failed replace-mode ingest leaves an empty table rather than restoring the original. Append mode is fully atomic because it issues DDL only when the target doesn't exist and, when it does, no data is lost on failure.
2. **Panic safety, at the SQL level only.** `execute_in_transaction` holds a
   `hyperdb_api::Transaction` RAII guard and hands the closure an
   `EngineTransaction` view of it. The guard's `Drop` issues the ROLLBACK, so a
   panic inside the closure (unwrap on None, indexing OOB, arithmetic overflow)
   rolls back as the unwind passes through — no `catch_unwind` needed, and no
   exit path can forget. That is the whole of what the guard buys: the
   *session* is left clean, so no later statement hits "transaction already in
   progress" on a rolled-back transaction. Tested via
   `execute_in_transaction_rolls_back_on_panic` and
   `execute_in_transaction_never_leaks_an_open_transaction` in
   `tests/transaction_tests.rs`.

   It does **not** keep a panicking tool call from wedging the server, and neither did the `catch_unwind` it replaced — both re-raise the panic once the rollback is done.
   `with_engine` holds a `std::sync::MutexGuard` across the closure, so the unwind poisons `Arc<Mutex<Option<Engine>>>`; `ensure_engine` then returns `InternalError "Lock poisoned"` for every subsequent tool call, and nothing calls `clear_poison()`. The engine is unusable for the process lifetime.
   Recovering from poisoning — most plausibly by having `ensure_engine` drop the engine and re-spawn, as it already does for `ConnectionLost` — is a live design question, deliberately out of scope for issue #72. Note that the two tests above drive `TestEngine` directly and never cross `with_engine`, so they cannot observe the poisoning.
3. **Post-error wire-protocol quirk.** After a mid-transaction Hyper-level error (e.g. a NOT NULL violation on INSERT), the first SELECT after rollback may return an empty result set due to residual bytes on the connection. Retrying the query once restores normal behavior; the rollback itself is always correct. The `query_resilient` helper in `tests/transaction_tests.rs` is the robust pattern.

---

## Building and Testing

### Prerequisites

- Rust toolchain (see `rust-version` in `Cargo.toml`)
- `hyperd` binary — set `HYPERD_PATH` to the executable or its containing
  directory. When the variable is absent or non-UTF-8, the runtime walks upward
  through current-directory ancestors for `.hyperd/current/hyperd`; it does not
  perform a general `PATH` lookup.

### Build

```bash
cargo build -p hyperdb-mcp
cargo build --release -p hyperdb-mcp
```

### Test

```bash
cargo test -p hyperdb-mcp
```

Most tests require a running `hyperd`. Set `HYPERD_PATH` before running.

For manual, tool-driven checks against a **live** MCP server (useful after a
build or before a release — they exercise real session state the unit tests
don't), see [SMOKE_TESTS.md](SMOKE_TESTS.md).

### Lint

```bash
cargo clippy -p hyperdb-mcp
cargo fmt -p hyperdb-mcp -- --check
```

### Running the Demo

The `examples/demo.rs` exercises the engine API end-to-end: ingest a synthetic CSV, describe, sample, aggregate, rank, and render charts.

```bash
HYPERD_PATH=/path/to/hyperd cargo run --example demo -p hyperdb-mcp
```

Outputs land in `hyperdb-mcp/demo_output/`:

- `coder_stats.csv` — the synthetic input dataset
- `happiness_over_time.png` — line chart
- `coffee_vs_bugs.png` — scatter chart

---

## Adding a New MCP Tool

1. **Define a parameter struct** in `src/server.rs`. Derive `Debug`, `Deserialize`, `JsonSchema`. Field doc comments become JSON Schema descriptions in the MCP `tools/list` response — write them for the LLM caller.

2. **Add the tool method** in the `#[tool_router] impl HyperMcpServer` block. Use the `#[tool(description = "...")]` attribute. Follow the existing pattern: call `self.with_engine(|engine| { ... })` for database work.

3. **Handle read-only mode** if the tool mutates state: call `self.check_writable("tool_name")` at the top.

4. **Return results** via `Self::ok_content(json_value)` for success or `Self::err_content(mcp_error)` for errors.

5. **Add telemetry**: use `StatsTimer` and include a `stats` field in the response JSON.

6. **Update README.md**: add the tool to the MCP Tools section with a parameter table.

## Adding a New MCP Prompt

1. **Define an argument struct** in `src/server.rs`. Derive `Debug`, `Deserialize`, `JsonSchema`.

2. **Add the prompt method** in the `#[prompt_router] impl HyperMcpServer` block. Use `#[prompt(name = "...", description = "...")]`.

3. **Return a `Vec<PromptMessage>`** with a user message (the analytical task) and an assistant message (acknowledging the task). Use `build_analyze_context` or `build_brief_context` to embed live schema/sample data.

4. **Update README.md**: add the prompt to the MCP Prompts table.

---

## Error Code Architecture

Every error carries a machine-readable `ErrorCode` (serialized as `SCREAMING_SNAKE_CASE`) and a human-readable message. Most codes also get a default `suggestion` string aimed at the LLM — it tells the model how to self-correct without a round-trip to the user.

The `From<hyperdb_api::Error>` impl in `src/error.rs` classifies Hyper errors by sniffing the message text. `is_connection_lost` detects both transport failures and wire-protocol desync. See the function-level docs in `src/error.rs` for the full classifier.

---

## Performance Telemetry Internals

Every tool response includes a `stats` object. The stats structs in `src/stats.rs` capture raw counters and derive throughput metrics via `to_json()`:

- **`IngestStats`** — rows, elapsed, bytes_read, bytes_stored; derives `rows_per_sec`, `ingest_throughput_mb_sec`, `compression_ratio`.
- **`QueryStats`** — rows_returned, rows_scanned, elapsed; derives `scan_rate_rows_sec`.
- **`ExportStats`** — rows, elapsed, file_size_bytes; derives `rows_per_sec`.

Derived fields are merged into the serialized JSON so callers get a self-contained stats object without computing anything.

---

## Two-Database Engine Model

Every `Engine` holds:

- **Ephemeral primary** at `$TMPDIR/hyperdb-mcp-<pid>-<seq>/scratch.hyper`. Created fresh on each `Engine::new` (`<seq>` is a process-wide atomic so parallel test runners and restart-after-ConnectionLost reconnects get distinct files). The connection is *bound* to this database — unqualified SQL routes here. `Engine::drop` always deletes the per-engine temp directory.
- **Persistent attachment** under the alias `"persistent"`. When `Engine::new(Some(path))` is called, the engine runs `CREATE DATABASE IF NOT EXISTS '<path>'` (creating the file if missing) and `ATTACH DATABASE '<path>' AS "persistent"`. Then `SET schema_search_path = '<primary_db>'` keeps unqualified resolution routing into the ephemeral primary. `Engine::new(None)` skips this step (the `--ephemeral-only` mode); `engine.has_persistent()` reflects which mode was selected.

Catalog and saved-queries meta-tables live in the persistent attachment, qualified via `"persistent"."public"."_table_catalog"` etc. When the engine has no persistent attachment, those operations no-op. See `crate::table_catalog::qualified_catalog` and `crate::saved_queries::WorkspaceStore::qualified_table` for the routing helpers.

Logs land next to the persistent file when one is supplied (so users find them in a stable per-project location); ephemeral-only sessions log to `$TMPDIR/hyperdb-mcp-<pid>/`. The `status` tool reports `ephemeral_path`, `persistent_path`, and `has_persistent` so operators can confirm where data lives.

## Daemon Mode Internals

`Engine::new` defaults to *daemon mode* — it tries
`daemon::spawn::ensure_daemon()` first, which discovers an
existing daemon via `~/.hyperdb/daemon.json` (overridable via
`HYPERDB_STATE_DIR` — see `daemon::state_perms`, which restricts that directory
and the files in it to the owning user, and which needs the override to name a
path that can carry those permissions: inside `%USERPROFILE%` on Windows, on a
mode-supporting filesystem on Unix), else auto-spawns one as a detached
background process. The Engine then connects to the daemon's shared engine —
loopback TCP (`127.0.0.1:<port>`) behind a generated password, authenticated
with strict SCRAM-SHA-256 (see `daemon::engine_auth`) — without owning any
`HyperProcess`, and records the daemon's `health_endpoint` so the server's
debounced `HEARTBEAT` targets the discovered endpoint rather than
re-resolving.

`daemon.json` is a locator, not a credential, so the `hyperd` endpoint in it is
never dialed on its own. `daemon::discovery::trusted_hyperd_endpoint` asks the
daemon for `STATUS` over the (state-directory-pinned) health endpoint and
accepts the endpoint only if the reply equals the record's value and has the
expected shape: loopback `127.0.0.1:<port>` (which also needs the
`engine_user` / `engine_password` the record carries; a TCP record without them
is unusable), or, for an older daemon, a daemon-owned IPC channel
(`<state dir>/sockets/<name>` on Unix, a local `\\.\pipe\<name>` on
Windows). Any other endpoint is refused and the engine falls back to local
mode. The password is written only to the owner-only `daemon.json` and is never
printed by `STATUS`, `doctor`, or the logs. A client too old to know the
password is refused by its own IPC-shape check and runs in local mode; an old
client's bare `STOP` is counted in `STATUS` as `rejected_clients`.

Falls back to local mode (per-session `hyperd` via `HyperProcess::new`) when the daemon can't be reached (including a state directory that is not owned by the user or is group/other-writable), or always when `--no-daemon` is passed.

**Health channel + identity.** The health channel is not a TCP port. It is
`<state dir>/daemon.sock` (Unix, mode `0600`) or a per-user named pipe
(Windows), implemented in `daemon::control` (`HealthEndpoint`,
`ControlListener`, `ControlStream`, `connect`). `daemon.json` carries it as
`health_endpoint`; a client accepts the recorded value only if
`HealthEndpoint::from_record` finds it equals the endpoint its own state
directory implies. On Unix that pins the exact socket path, so a tampered
record cannot redirect a client; the client also checks the peer uid of the
socket (`SO_PEERCRED` / `getpeereid`) equals its own. On Windows a pipe name
does not encode the state directory, so the check only pins the
`\\.\pipe\hyperdb-mcp-` prefix and character set; the trust model there is a
random per-daemon pipe name, an owner-only DACL, `FILE_FLAG_FIRST_PIPE_INSTANCE`
at creation, and a client-side check that the pipe's server process runs as the
current user (a squatter's pipe is refused with `PermissionDenied`). Neither
platform verifies the *ancestors* of the state directory: only the directory
itself is checked for ownership and write bits, so a user who can rename an
ancestor can swap the whole directory. Liveness is an
identity handshake: `health::ping_identified` sends `PING` and requires the
reply's first two tokens to be exactly `PONG` and `hyperdb-mcp` (the third is
the daemon version). `discover()` is a pure read (record + identified `PING`);
stale-record removal lives in `ensure_daemon`, under the lock.

**Single instance.** `daemon::lock::DaemonLock` is an `flock` (Windows: an
exclusive `LockFileEx` lock on the first byte, opened without
`FILE_SHARE_DELETE`; `ERROR_LOCK_VIOLATION` means held) on `<state dir>/daemon.lock`, never unlinked. `run_daemon` creates
and checks the state directory (`state_perms::verify_state_dir_trusted`: owned
by the effective user, no group/other write), takes the lock (retrying up to
`STARTUP_WAIT`; a daemon that answers an identified `PING` continuously for
`ALREADY_RUNNING_DEBOUNCE` is reported as already running), binds the endpoint,
starts `hyperd`, then writes the record. On exit it removes the record, joins
the listener, drops `hyperd`, then releases the lock. `ensure_daemon` therefore
treats a held lock with no usable record as "a daemon is starting" and waits;
it spawns only when the lock is free, after removing any stale record.

**Version takeover.** When discovery finds a running daemon, `maybe_take_over`
compares the client's `version::MCP_VERSION` against the daemon's reported
version via the pure `client_should_take_over` helper (`semver`). If the client
is *strictly newer* it sends `STOP`, then waits until the old daemon has
released the daemon lock (`wait_for_lock_release`, bounded by `STOP_WAIT` = 15 s),
and only then spawns a fresh daemon. The lock is the right signal because the
daemon releases it last, after `hyperd` has exited; the health endpoint goes
quiet within milliseconds, long before `hyperd` is gone, and a successor started
then would fail its `hyperd` socket pre-flight. If the old daemon still holds the
lock after `STOP_WAIT`, the takeover gives up and the client runs in local mode.
Equal/older/unparseable versions reuse the daemon — never a downgrade-kill.

On `STOP` the daemon acts at once: `DaemonState::request_shutdown` stores a
`tokio::sync::Notify` permit that `run_daemon`'s `select!` awaits, so the record
is removed, the listener joined, `hyperd` dropped and the lock released in that
order without waiting for the 5 s `hyperd` monitor poll. A daemon started while
its predecessor is still exiting retries the lock and the `hyperd` socket
pre-flight within `STARTUP_WAIT` (10 s); `SPAWN_TIMEOUT` (20 s) covers that wait
plus `hyperd`'s own start. `hyperdb-mcp daemon stop` waits for the same lock and
reports success only once it is free.

**Idle shutdown is opt-in.** `DaemonConfig.idle_timeout` is `Option<Duration>`,
set only when `--idle-timeout` or `HYPERDB_DAEMON_IDLE_TIMEOUT` is provided
(flag wins over env). With neither set the idle-monitor branch of the
`run_daemon` `tokio::select!` is replaced by `std::future::pending()` and never
fires — the daemon (and `hyperd`) stay resident indefinitely so clients never
pay the cold-start "restarting, please retry" round-trip.
`DaemonState::last_activity` and the debounced `HEARTBEAT` plumbing still exist
and only matter when the timeout is enabled. The hyperd restart-limit shutdown
(below) is independent and always active.

### hyperd liveness monitoring and restart

A second monitor task in `run.rs::hyperd_monitor` polls the owned `HyperProcess` every 5 seconds via `HyperProcess::has_exited` (a `Child::try_wait()` call — zero SQL, correct on Unix and Windows, reaps zombies as a side effect). When the process is detected dead — or when a client sends `REPORT_HYPERD_ERROR` to the health endpoint via `daemon::health::report_hyperd_error_to_daemon` — the monitor enters `try_restart_hyperd`:

1. Prune the rolling restart-history vector to entries within `RESTART_WINDOW` (60s); reject if `RESTART_LIMIT` (3) attempts have already happened.
2. Drop the old `HyperProcess` (its `Drop` impl waits up to 5s for graceful shutdown — near-instant for an already-exited process).
3. Spawn a replacement via `HyperProcess::new` with the same parameters as initial startup.
4. Update the shared `Arc<Mutex<DaemonInfo>>` with the new endpoint (the health listener reads through the same Arc, so `STATUS` reports the current endpoint).
5. Atomically rewrite `daemon.json` via the existing temp-and-rename in `discovery::write_discovery_file`.

After a successful restart, the monitor drains the restart-request flag once more — any `REPORT_HYPERD_ERROR` that landed *during* the restart was complaining about the now-replaced hyperd, not the freshly spawned one, and would otherwise trigger a spurious double-restart.

When the rate limit is exceeded, the monitor returns; the main task observes that the `tokio::select!` branch completed, requests shutdown, and `hyperd_state` is dropped via Arc refcount as `run_daemon` returns.

#### Liveness probe

Neither trigger above fires for a `hyperd` that is alive but not serving (stopped, or wedged in a deadlock): `try_wait()` returns `None`, and a client blocks on the read rather than seeing `ConnectionLost`, so it never reports. The blocked client holds the engine mutex, so every other tool call queues behind it. `daemon/liveness.rs` closes that gap.
Each probe is a raw TCP connect to the engine endpoint, a PostgreSQL startup packet for an unlisted user, and a wait for the first reply byte. A serving `hyperd` answers at once (an auth request or an error); a wedged one stays silent. A reset or orderly close counts as an answer.
A run of consecutive silent probes restarts `hyperd` through the same rate-limited `try_restart_hyperd` path. Killing the frozen process closes the blocked client's socket, which turns its hang into a `ConnectionLost`.

The probe checks liveness, never query duration, so long analytics are unaffected. It is tuned by four environment variables, read once when the daemon starts (the daemon inherits them from the client that spawned it, so use `hyperdb-mcp daemon stop` and reconnect to change them):

| Variable | Default | Meaning |
| --- | --- | --- |
| `HYPERDB_DAEMON_PROBE_INTERVAL` | `5` | Seconds between probes while a client is active; `0` turns probing off. Values below 5 also speed up the exit check, which shares the monitor tick. |
| `HYPERDB_DAEMON_PROBE_FAILURES` | `3` | Consecutive silent probes that trigger a restart (at least 1). |
| `HYPERDB_DAEMON_PROBE_IDLE_INTERVAL` | `60` | Seconds between probes once no client has sent a heartbeat for the active window; `0` keeps the active cadence. Never faster than the active interval. |
| `HYPERDB_DAEMON_PROBE_ACTIVE_WINDOW` | `300` | Seconds after the last client heartbeat during which the active cadence applies. A fresh daemon counts as active. |

An unparseable value falls back to its default with a warning. With the defaults a wedged `hyperd` is replaced after about 25 s (three probes, each a 5 s tick plus up to a 3 s timeout) while a client is active.

Every probe leaves about 11 lines (2.5 KB) in `hyperd`'s log, which is capped at two 100 MB files, so a fixed 5 s cadence would write about 43 MB a day and push real diagnostics out within days. The idle cadence cuts that about twelvefold for a daemon nobody is using.
The daemon sees only the clients' `HEARTBEAT` commands (at most one a minute each, sent after a call completes), so a hang that starts while idle is first probed up to 60 s later and replaced after about 85 s. A probe that goes unanswered puts the monitor back on the active cadence until the next answer, so confirmation is never slowed.

### Client-side recovery

Existing engine recovery is unchanged: `HyperMcpServer::with_engine` drops the engine on `ConnectionLost` (server.rs around line 1085); the next tool call calls `Engine::new` → `try_daemon_mode` → re-reads `daemon.json` → connects to whatever endpoint is currently published. After a hyperd restart, the discovery file has the new endpoint, so reconnection happens transparently.

Two new code paths fire `report_hyperd_error_to_daemon` (best-effort, 200ms timeouts so the user-facing tool handler isn't stalled):

- After detecting `ConnectionLost` in `with_engine`.
- When `Connection::connect` to the daemon's advertised endpoint fails in `Engine::try_daemon_mode`.

### Known limitations

- **Local (non-daemon) mode does not detect a hung-but-alive `hyperd`.** Only
  the daemon probes (see "Liveness probe" above); a session that owns its own
  `hyperd` has no monitor, so a stopped or wedged engine blocks its tool calls
  until the process is killed.
- **The probe tests responsiveness, not health.** A `hyperd` that accepts and
  answers a startup packet but cannot run queries is not caught.
- **Watchers** auto-recover from hyperd restarts: when an ingest fails with a connection-lost error, the watcher rebuilds its connection pool against the engine's current endpoint and retries the file once. Persistent failures (the second attempt also fails) fall through to the standard `failed/` move so a single broken file can't keep the watcher pinned in retry loops.

See `src/daemon/{mod,discovery,health,run,spawn}.rs` for the full implementation.

---

## Known Tech Debt / Future Work

- **Row-by-row INSERT for Parquet/Arrow**: `ingest_arrow.rs` reads Arrow batches but inserts one row at a time via SQL. Using the binary COPY protocol or an Arrow inserter would improve throughput significantly.
- **Parquet export via JSON roundtrip**: `export.rs` materializes query results as JSON, converts to Arrow, then writes Parquet. A direct Arrow-to-Parquet path would avoid the JSON intermediate.
- **No streaming for large JSON results**: `execute_query_to_json` accumulates all rows in memory. For huge results, callers should use `export` instead.
- **CSV schema inference reads entire file**: `ingest_csv_file` reads the whole file for inference, then `COPY FROM` reads it again. A single-pass approach would halve I/O.
- **No `spawn_blocking`**: Engine calls are synchronous in an async runtime. Works today because `rmcp` handles dispatch, but explicit `spawn_blocking` would be more robust.
- **Watcher thread per directory**: Each `watch_directory` call spawns a dedicated OS thread. For many concurrent watchers, a shared thread pool would be more efficient.
- **Single shared `Connection`**: `Engine` owns exactly one `Connection` to `hyperd`, and every tool call serializes on an `Arc<Mutex<Option<Engine>>>`. `hyperd` itself can handle many concurrent connections, so a `Connection` pool (or a dedicated watcher-thread `Connection`) would stop a long-running ingest from blocking unrelated tool calls.
- **`list_changed` is not fired on append-mode table creation**: Both `load_*`
  append mode and `watch_directory` auto-create the target table via
  `CREATE TABLE IF NOT EXISTS` when it doesn't exist, but neither path plumbs a
  "created vs existed" signal back from the ingest layer, so clients subscribed
  to `hyper://tables` miss the new entry until they rescan. The fix is to have
  `create_table` report whether it actually created vs. no-oped, bubble that up
  through the ingest return, and have both callers fire `notify_list_changed`
  only when a new table appears.

---

## Forward-Looking Design Notes

Feature-level ideas that aren't bugs or tech debt (which are tracked above) — cross-database tools, catalog awareness for attached databases, `switch_workspace`, and cross-workspace data-movement fallbacks — now live in [ROADMAP.md](ROADMAP.md). That split keeps this file focused on the current codebase and how to work in it, while ROADMAP.md captures the "not built yet but worth thinking about" material.

---
