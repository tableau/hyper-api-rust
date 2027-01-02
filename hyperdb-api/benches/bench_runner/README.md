# `bench_runner`

Generic, config-driven SQL benchmark runner for `hyper-api-rust` (registered as `[[example]] name = "bench_runner"`).

## Design Goals

- **Suite-agnostic:** All benchmark specifics (setup SQL, query list, optional remote URLs, Hyper parameters, compression, query index base, categories, expected results) live in an external `suite.toml` passed via `--config <PATH>`.
- **Offline by default:** No network requests happen unless `--download` is explicitly passed. Local files and pre-populated `<work-dir>/` folders run air-gapped.
- **License isolation:** Third-party benchmark SQL and datasets stay outside this repository. Only the self-contained MIT/Apache-2.0 synthetic suites live under `hyperdb-api/benches/bench_runner/suites/` (`sample` and `measurements`).
- **Zero public API coupling:** Implemented as an example binary using `hyperdb-api`'s public surface and existing workspace dev-dependencies (`toml`, `sha2`, `zip`, `sysinfo`).

## Quick Start

Build in release mode once:

```bash
cargo build --release -p hyperdb-api --example bench_runner
```

> **Linux build note:** the workspace linker config (`x86_64-unknown-linux-gnu`) requires both
> `clang` and `mold`. If either is missing you will see a linker error at link time. Install them
> via your package manager, or override for the build:
>
> ```bash
> export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=cc RUSTFLAGS=""
> ```

Run the built-in synthetic sample suite (or `suites/measurements/suite.toml`, which mirrors the canonical `measurements` schema and query shapes from `benches/benchmark.rs` and `benches/benchmark_suite.rs`):

```bash
./target/release/examples/bench_runner \
  --config hyperdb-api/benches/bench_runner/suites/sample/suite.toml

./target/release/examples/bench_runner \
  --config hyperdb-api/benches/bench_runner/suites/measurements/suite.toml \
  --rows 10000000
```

A/B compare two released `hyperd` versions (fetched from PyPI on demand and SHA-256 verified):

```bash
./target/release/examples/bench_runner \
  --config /path/to/my-suite/suite.toml \
  --download \
  --hyperd-version old=0.0.26479 \
  --hyperd-version new=0.0.27579 \
  --machine-id linux-x64-ci \
  --verify \
  --markdown comparison.md
```

Compare local/custom binaries (mixes freely with `--hyperd-version`):

```bash
./target/release/examples/bench_runner \
  --config /path/to/my-suite/suite.toml \
  --hyperd old=/path/to/hyperd-old \
  --hyperd new=/path/to/hyperd-new
```

Inspect history and diff two saved runs offline (no `hyperd` started):

```bash
./target/release/examples/bench_runner --config /path/to/my-suite/suite.toml --list-runs
./target/release/examples/bench_runner --config /path/to/my-suite/suite.toml --diff old new --markdown report.md
```

## Workspace Layout

Starting from a folder containing `suite.toml`, `bench_runner` lazily populates `<work-dir>/` (defaults to the directory containing `suite.toml`):

```text
<work-dir>/
├── sql/     # Downloaded remote SQL files (only with --download)
├── data/    # Downloaded datasets and the cached .hyper database
├── hyperd/  # Cached hyperd releases fetched via --hyperd-version (<version>/hyperd[.exe])
└── runs/
    ├── <timestamp>-<label>.json   # Full immutable per-run archive (linked by batch_id)
    ├── runs.jsonl                 # Flat ledger: 1 row per run
    ├── query_results.jsonl        # Flat ledger: 1 row per (run_id, query_index)
    └── query_iterations.jsonl     # Flat ledger: 1 row per (run_id, query_index, stream_id, iteration)
```

`--hyperd-version` checks `<repo>/.hyperd/<version>/` (read-only) before `<work-dir>/hyperd/<version>/`, and **never** modifies `.hyperd/current/`.

## Suite Configuration (`suite.toml`)

See [sample/suite.toml](suites/sample/suite.toml) for a working example. All unknown TOML keys are rejected (`deny_unknown_fields`).

### `[meta]`

- `suite` (required), `schema_version` (required, must be `1`)
- `upstream_repo`, `upstream_commit`, `license_notice` (printed when fetching remote URLs), `notes`
- `readme` (multi-line string, optional) — human-readable description of how the suite runs and what it needs (disk, RAM, network, tools, runtime); print it with `--readme`
- `official` (`bool`, default `false`) — CLI overrides (`--param`, `--rows`, `--data`, `--data-dir`, `--db`, `--concurrency`) or query subsets automatically mark a run unofficial
- `category` (`String`), `tags` (`Vec<String>`) — generic metadata written into JSON archives and `runs.jsonl`

### `[hyper]` and `[hyper.params]`

- `compression`: `"zstd"` | `"default"`
- `transport`: `"tcp"` | `"ipc"`
- `cold_mode`: `"none"` | `"restart"` (`restart` spawns a fresh `hyperd` per query to reset in-process caches, not the OS page cache)
- `[hyper.params]`: key/value map passed straight to `Parameters`

### `[setup]`

- `create_sql` (+ optional `create_sql_sha256`) **or** `inline_sql = [...]`
- `dataset_placeholder`: literal substring in setup SQL replaced with the single-file dataset path
- `{data_dir}`: placeholder replaced with the canonical directory of multi-file `[[dataset.files]]` (or `--data-dir`)
- `{rows}`: placeholder replaced with `[setup].rows` (or `--rows`)
- `row_count_sql`: optional query run **after** timed queries to record `row_count` without warming Q1
- `rows`: optional row count for synthetic suites
- `benchmark_load`: `bool` (default `false`) — time a fresh DB load per engine (overridden by `--skip-load`)

### `[queries]`

- Exactly one source:
  - `source` (+ optional `source_sha256`) with `format = "lines"` (default) or `"semicolon"` (uses the Hyper-aligned SQL splitter supporting `'...'`, `E'...'`, `"..."`, `$tag$...$tag$`, `--` comments, and non-nested `/* ... */`)
  - `files = [...]` (+ optional `files_sha256 = [...]`) for one file per query (supports multi-statement files)
  - `inline = [...]`
- `index_base`: starting query number (`0` or `1`, default `0`)
- `include`: `"all"` (default) or an array of query numbers
- `warmup_runs` (default `0`, discarded), `runs` (default `3`), `timeout_secs` (default `0` = none)
- `concurrency` (default `1`), `stream_order` (`"sequential"` | `"rotated"` | `"shuffled"`), `stream_seed` (default `42`)
- `hash_mode`: `"unordered"` (default) | `"ordered"`
- `[queries.categories]`: optional `"<query_num>" = "<label>"` map, validated against `index_base` and loaded query bounds
- `[queries.expected."<query_num>"]`: optional `{ rows, sha256, hash_mode }` verification expectations (`sha256` must be 64 hex chars)

> **Multi-statement note for Hyper:** Hyper disables persistent `CREATE VIEW` by default (`0A000`) and rejects `CREATE TEMP VIEW` referencing attached database tables (`42P17`). For queries that use a temporary view in other engines, rewrite using a `WITH` CTE or `CREATE TEMP TABLE ... AS ...; SELECT ...; DROP TABLE ...;` (trailing `DROP` statements run best-effort even on error).

### `[dataset]`

- `kind`: `"none"` | `"parquet"` | `"file"`
- Single-file: `url`, `sha256`, `filename`, `path`
- Multi-file: `[[dataset.files]]` entries with `{ url, sha256, filename, path }` (all entries must resolve to a single directory so `{data_dir}` stays unambiguous; duplicate filenames are rejected)
- `db_filename`: cached `.hyper` file name inside `<work-dir>/data/`
- `keep_downloaded`: `bool` (default `true`: downloaded files are kept so later runs and `--bench-load` A/Bs reuse them without re-downloading; set `false` to delete files freshly downloaded by the current run, only after all engines finish loading, to save disk space)
- Generated: `kind = "generator"` plus a `[dataset.generator]` table runs an external tool (e.g. `tpchgen-cli` for TPC-H) and caches its output per scale factor:

  ```toml
  [dataset]
  kind = "generator"
  db_filename = "tpch_sf{scale_factor}.hyper"   # {scale_factor} is substituted

  [dataset.generator]
  command = "tpchgen-cli"
  install_crate = "tpchgen-cli@4.0.0"   # optional: `cargo install --locked` this if `command` is missing
  scale_factor = "1"                     # default; override with --scale-factor
  args = ["parquet", "-s", "{scale_factor}", "--output-dir", "{output_dir}"]
  outputs = ["lineitem.parquet", "orders.parquet"]   # cache is complete only if all exist
  ```

  Output lands in `<work-dir>/data/sf<scale_factor>/` and `{data_dir}` in the setup SQL expands to that directory. A `.generated` marker is written only after the tool succeeds, so an interrupted run is regenerated, never reused. Cached output is reused offline; generating (and installing a missing tool) requires `--download`. The tool is looked up on `PATH`, then `$CARGO_HOME/bin` / `~/.cargo/bin`. Pin the crate version in `install_crate` when the tool's CLI can change between releases. `--data-dir` bypasses the generator entirely.

## Key Modes & Workflows

### Load-Phase Benchmarking (`--bench-load`)

Pass `--bench-load` (or set `[setup].benchmark_load = true`) to measure DB creation/loading per engine. Inputs are resolved/downloaded once before timing starts. Non-last engines load into temporary directories created inside `eff.db_path`'s parent directory so every engine writes to the same filesystem/storage tier, avoiding `tmpfs` vs. disk skew. Results include a `LOAD (s)` row in Markdown output and a `LOAD` column in `--list-runs`. `--skip-load` overrides `[setup].benchmark_load = true` to reuse an existing database safely.

> **Tip:** downloaded dataset files are kept by default (`keep_downloaded = true`), so repeat `--bench-load` runs reuse the local copy and need no `--download`. A suite that sets `keep_downloaded = false` deletes the source file after the first load; pass `--download --bench-load` together to re-fetch it for a true cold load (download → parse → write).

### Multi-Stream Throughput (`--concurrency <N>`)

When `concurrency > 1` (cannot be combined with `--cold-mode restart`), `bench_runner` spawns `N` worker threads via `std::thread::scope`, each with its own `Connection`, coordinated by deadlock-free `SyncGate` connect and warmup barriers. Each stream executes its query list in `sequential`, `rotated` (default for `concurrency > 1`), or deterministic `shuffled` (`--stream-seed`) order. Reports include `THROUGHPUT WALL (s)`, `QPS (queries/s)`, and `streams/hr`, and `query_iterations.jsonl` records `stream_id` (`0..N-1`).

### Result Verification (`--verify`, `--strict-verify`)

- Hashing runs only when `--verify` is passed or `[queries.expected."<id>"].sha256` is configured, and only on the first measured pass (`r == 0`, or `stream_id == 0 && pass == 0` in multi-stream) so hot timings are unaffected.
- `ResultHasher` streams rows with `Sha256` in O(1) memory:
  - `unordered` (default): wrapping `u64` lane sums over per-row SHA-256 digests (order-independent; preserves duplicate rows).
  - `ordered`: hashes rows sequentially in returned order.
- Cross-pass / cross-stream row-count mismatches are flagged automatically, and comparison output warns on `rows_returned` or `result_sha256` differences between engines.
- `--strict-verify` exits non-zero if any verification check fails.

### Structured History & Analysis with `hyperdb-mcp`

Each saved run appends to three flat, relational JSONL tables in `<work-dir>/runs/` (if any ledger file is missing, all three are rebuilt automatically from `*.json` archives):

- **`runs.jsonl`** — run metadata (`run_id`, `batch_id`, `suite`, `category`, `tags`, `notes`, `official_effective`, `unofficial_reasons`), `sysinfo` host metadata (`os`, `os_version`, `arch`, `cpus`, `physical_cpus`, `cpu_brand`, `ram_gb`, `hostname`, `machine_id`), config (`transport`, `cold_mode`, `compression`, `concurrency`, `stream_order`, `hyperd_params_json`), and summary metrics (`load_secs`, `total_*_ns`, `geomean_hot_min_ns`, `throughput_wall_secs`, `queries_per_sec`, `streams_per_hour`, `verify_failed`).
- **`query_results.jsonl`** — per `(run_id, query_index)` with `query_label`, `query_category`, `cold_ns`, `hot_min_ns`, `hot_median_ns`, `hot_max_ns`, `rows_returned`, `result_sha256`, `verified`, `verification_error`, `error`, and the hyperd log stats `compilation_time_ns`, `cpu_time_ns`, `storage_access_bytes`, `storage_access_count`, `peak_memory_mb`, `plan_cache_status` (empty when stats are unavailable). All timings are integer nanoseconds.
- **`query_iterations.jsonl`** — per `(run_id, query_index, stream_id, iteration)` with `is_cold` and `elapsed_ns`.

When aggregating runs copied from multiple machines into one `runs/` folder, regenerate the ledgers atomically with `--rebuild-tables`. Load all three files in `hyperdb-mcp` with `load_files` and query directly:

```sql
SELECT
  a.query_category,
  COUNT(*) AS queries,
  ROUND(SUM(a.hot_min_ns) / 1e9, 3) AS old_s,
  ROUND(SUM(b.hot_min_ns) / 1e9, 3) AS new_s,
  ROUND((SUM(b.hot_min_ns) - SUM(a.hot_min_ns)) / NULLIF(SUM(a.hot_min_ns), 0) * 100, 1) AS pct_delta
FROM query_results a
JOIN query_results b
  ON a.batch_id = b.batch_id AND a.query_index = b.query_index
WHERE a.label = 'old' AND b.label = 'new'
GROUP BY a.query_category
ORDER BY pct_delta DESC;
```

## CLI Reference

| Flag | Description |
| --- | --- |
| `--config <PATH>` | Required. Path to `suite.toml` (or a directory containing `suite.toml`). |
| `--work-dir <DIR>` | Output directory for `sql/`, `data/`, `hyperd/`, `runs/` (default: config parent). |
| `--download` | Fetch remote SQL, dataset URLs, and `--hyperd-version` wheels on demand. |
| `--setup-only`, `--load-only` | Download (if `--download`), load `.hyper` DB if needed, and exit. |
| `--bench-load` | Time a fresh DB load per engine (records `load_secs`). |
| `--no-query-stats` | Skip collecting per-query hyperd log stats. Collected by default; never collected with `--concurrency > 1`, where streams share one log. |
| `--force-load` | Rebuild `.hyper` DB even if it already exists. |
| `--skip-load` | Fail if `.hyper` DB does not exist; overrides `[setup].benchmark_load = true`. |
| `--db <PATH>` | Override cached `.hyper` DB path. |
| `--data <PATH>` | Override single local dataset file path. |
| `--data-dir <DIR>` | Override directory for multi-file datasets (`{data_dir}`). |
| `--scale-factor <SF>` | Override `[dataset.generator].scale_factor` (e.g. `1`, `10`, `0.1`); also selects the cache directory and `{scale_factor}` in `db_filename`. |
| `--rows <N>` | Override `[setup].rows` for `{rows}` substitution. |
| `--hyperd [LABEL=]<PATH>` | Path to a `hyperd` binary (repeatable; defaults to `HYPERD_PATH` or `.hyperd/current/hyperd`). |
| `--hyperd-version [LABEL=]<VERSION>` | Released `hyperd` version from `.hyperd/<VERSION>/` or `<work-dir>/hyperd/<VERSION>/` (repeatable; mixes with `--hyperd`). |
| `--label <NAME>` | Run label when using a single `--hyperd`. |
| `--transport tcp\|ipc` | Override `[hyper].transport`. |
| `--cold-mode none\|restart` | Override `[hyper].cold_mode`. |
| `--compression zstd\|default` | Override `[hyper].compression`. |
| `--param <KEY=VALUE>` | Set/override a `hyperd` parameter (repeatable; `-` normalized to `_`). |
| `--queries <SPEC>` | Query subset using suite `index_base`, e.g. `0,1,10-15`. |
| `--warmup <N>` | Override `[queries].warmup_runs`. |
| `--runs <N>` | Override `[queries].runs`. |
| `--concurrency <N>` | Concurrent query streams (default `1`). |
| `--stream-order <MODE>` | `sequential` \| `rotated` \| `shuffled`. |
| `--stream-seed <U64>` | Seed for `shuffled` stream order (default `42`). |
| `--verify` | Compute result SHA-256 checksums and check `[queries.expected]`. |
| `--verify-mode <MODE>` | `unordered` (default) \| `ordered`. |
| `--strict-verify` | Exit non-zero if any query fails verification. |
| `--timeout <SECS>` | Override `[queries].timeout_secs` (`0` = no timeout). |
| `--history-dir <DIR>` | Override `<work-dir>/runs/`. |
| `--save <PATH>` | Also write JSON record to an explicit path (single engine only). |
| `--no-save` | Do not save to history directory. |
| `--compare <TARGET>` | Compare against `latest`, id, label, version, or JSON path. |
| `--diff <BASE> <CAND>` | Compare two saved runs offline and exit. |
| `--list-runs` | List saved runs in history directory and exit. |
| `--readme` | Print the suite's `[meta].readme` (how it runs, what resources it needs) and exit. |
| `--rebuild-tables` | Rebuild flat JSONL ledgers from saved `*.json` runs and exit. |
| `--tag <TAG>` | Attach a tag to the saved run (repeatable). |
| `--notes <TEXT>` | Attach a free-text note to the saved run. |
| `--machine-id <NAME>` | Canonical hardware profile name (e.g. `linux-x64-ci`). |
| `--json <PATH>` | Write report JSON to `PATH`. |
| `--markdown <PATH>` | Write comparison/summary Markdown table to `PATH`. |
| `-h`, `--help` | Show CLI help. |

## Module Layout

| File | Responsibility |
| --- | --- |
| [`main.rs`](main.rs) | CLI parsing, `print_usage`, `run_main` orchestration |
| [`config.rs`](config.rs) | `suite.toml` schema, validation, `EffectiveRunConfig` |
| [`sql.rs`](sql.rs) | Hyper-aligned SQL statement splitter, keyword/comment helpers, query loader |
| [`download.rs`](download.rs) | `curl` downloads, SHA-256 verification, datasets, PyPI `--hyperd-version` wheel extractor |
| [`runner.rs`](runner.rs) | Load planning, `execute_one_pass`, `ResultHasher`, `SyncGate`, single/multi-stream execution |
| [`history.rs`](history.rs) | `RunRecord`, `MachineInfo`, JSON archives, flat JSONL ledgers, `--rebuild-tables` |
| [`report.rs`](report.rs) | `--list-runs`, Markdown formatting, comparison mismatch warnings |

## Development & Tests

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p hyperdb-api --example bench_runner
```

All 15 unit tests live inline under `#[cfg(test)] mod tests` in the relevant submodules (`config`, `download`, `history`, `runner`, `sql`).
