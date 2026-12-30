// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Generic, config-driven SQL benchmark runner for `hyper-api-rust`.
//!
//! All suite specifics (SQL setup, query lists, optional remote URLs, Hyper
//! parameters, compression, query index base, and warmup/measured run counts)
//! live in an external TOML suite config passed via `--config <PATH>`.
//!
//! Starting from a directory containing `suite.toml`, the runner lazily
//! populates `<work-dir>/` (defaults to the config file's parent directory):
//!   - `<work-dir>/sql/`    — downloaded remote SQL files (only with `--download`)
//!   - `<work-dir>/data/`   — downloaded datasets and the cached `.hyper` DB
//!   - `<work-dir>/hyperd/` — cached `hyperd` releases fetched via `--hyperd-version` (`--download`)
//!   - `<work-dir>/runs/`   — persistent local run history JSONs + flat relational JSONL ledgers
//!     (`runs.jsonl`, `query_results.jsonl`, `query_iterations.jsonl`)
//!
//! Network fetches never happen unless `--download` is explicitly passed.
//! Offline/air-gapped runs work cleanly with local files or a pre-populated
//! `<work-dir>/`.
//!
//! # Examples
//!
//! Run the in-repo synthetic sample suite:
//! ```bash
//! cargo run --release -p hyperdb-api --example bench_runner -- \
//!   --config hyperdb-api/benches/suites/sample/suite.toml
//! ```
//!
//! Setup/download an external suite once (clean split from running):
//! ```bash
//! cargo run --release -p hyperdb-api --example bench_runner -- \
//!   --config /path/to/my-suite/suite.toml --download --setup-only
//! ```
//!
//! A/B compare two `hyperd` binaries on the same cached `.hyper` DB:
//! ```bash
//! cargo run --release -p hyperdb-api --example bench_runner -- \
//!   --config /path/to/my-suite/suite.toml \
//!   --hyperd old=/path/to/hyperd-old \
//!   --hyperd new=/path/to/hyperd-new
//! ```
//!
//! Compare a new `hyperd` against a saved baseline (old binary not needed):
//! ```bash
//! cargo run --release -p hyperdb-api --example bench_runner -- \
//!   --config /path/to/my-suite/suite.toml \
//!   --hyperd new=/path/to/hyperd-new \
//!   --compare latest
//! ```
//!
//! Diff two saved runs offline (no `hyperd` needed):
//! ```bash
//! cargo run --release -p hyperdb-api --example bench_runner -- \
//!   --config /path/to/my-suite/suite.toml --diff v1 v2
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use hyperdb_api::{
    Connection, CreateMode, HyperProcess, Parameters, TransportMode, escape_sql_path,
    escape_string_literal,
};
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use sysinfo::System;
use tempfile::TempDir;

const HASH_CHUNK_BYTES: usize = 64 * 1024;
const EXPECTED_SCHEMA_VERSION: u32 = 1;
const RUNS_JSONL: &str = "runs.jsonl";
const QUERY_RESULTS_JSONL: &str = "query_results.jsonl";
const QUERY_ITERATIONS_JSONL: &str = "query_iterations.jsonl";

// ============================================================================
// Suite TOML Schema
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuiteConfig {
    meta: MetaSection,
    #[serde(default)]
    hyper: HyperSection,
    #[serde(default)]
    setup: SetupSection,
    queries: QueriesSection,
    #[serde(default)]
    dataset: DatasetSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaSection {
    suite: String,
    schema_version: u32,
    #[serde(default)]
    upstream_repo: String,
    #[serde(default)]
    upstream_commit: String,
    #[serde(default)]
    license_notice: String,
    #[serde(default)]
    official: bool,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "accepted in suite.toml for human-readable documentation"
    )]
    notes: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HyperSection {
    #[serde(default)]
    compression: Option<String>,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    cold_mode: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupSection {
    #[serde(default)]
    create_sql: String,
    #[serde(default)]
    create_sql_sha256: String,
    #[serde(default)]
    inline_sql: Vec<String>,
    #[serde(default)]
    dataset_placeholder: String,
    #[serde(default)]
    row_count_sql: String,
    #[serde(default)]
    rows: Option<u64>,
    #[serde(default)]
    benchmark_load: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryExpectation {
    #[serde(default)]
    rows: Option<u64>,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    hash_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueriesSection {
    #[serde(default)]
    source: String,
    #[serde(default)]
    source_sha256: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    files_sha256: Vec<String>,
    #[serde(default)]
    inline: Vec<String>,
    #[serde(default)]
    index_base: usize,
    #[serde(default)]
    include: QueryInclude,
    #[serde(default)]
    categories: BTreeMap<String, String>,
    #[serde(default = "default_one")]
    concurrency: usize,
    #[serde(default)]
    stream_order: Option<String>,
    #[serde(default)]
    stream_seed: Option<u64>,
    #[serde(default)]
    hash_mode: Option<String>,
    #[serde(default)]
    expected: BTreeMap<String, QueryExpectation>,
    #[serde(default)]
    warmup_runs: usize,
    #[serde(default = "default_runs")]
    runs: usize,
    #[serde(default)]
    timeout_secs: u64,
}

fn default_one() -> usize {
    1
}

fn default_runs() -> usize {
    3
}

#[derive(Debug, Clone, Default)]
enum QueryInclude {
    #[default]
    All,
    List(Vec<usize>),
}

impl<'de> Deserialize<'de> for QueryInclude {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct IncludeVisitor;

        impl<'de> Visitor<'de> for IncludeVisitor {
            type Value = QueryInclude;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"all\" or an array of query numbers")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value.eq_ignore_ascii_case("all") {
                    Ok(QueryInclude::All)
                } else {
                    Err(E::custom(format!(
                        "expected \"all\" or array of integers, got \"{value}\""
                    )))
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut list = Vec::new();
                while let Some(v) = seq.next_element::<usize>()? {
                    list.push(v);
                }
                Ok(QueryInclude::List(list))
            }
        }

        deserializer.deserialize_any(IncludeVisitor)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DatasetFile {
    #[serde(default)]
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    path: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DatasetSection {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    files: Vec<DatasetFile>,
    #[serde(default)]
    db_filename: String,
    #[serde(default)]
    keep_downloaded: bool,
}

// ============================================================================
// Saved Run History Schema (JSON)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunRecord {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    batch_id: String,
    #[serde(default)]
    suite: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    upstream_repo: String,
    #[serde(default)]
    upstream_commit: String,
    #[serde(default)]
    official_effective: bool,
    #[serde(default)]
    unofficial_reasons: Vec<String>,
    #[serde(default)]
    index_base: usize,
    label: String,
    hyperd_path: String,
    hyperd_version: String,
    timestamp: String,
    machine: MachineInfo,
    data_source: String,
    row_count: Option<u64>,
    db_size_bytes: u64,
    api_version: String,
    transport: String,
    #[serde(default)]
    cold_mode: String,
    #[serde(default)]
    compression: String,
    #[serde(default)]
    hyperd_params: BTreeMap<String, String>,
    #[serde(default)]
    warmup_runs: usize,
    runs_per_query: usize,
    #[serde(default = "default_one")]
    concurrency: usize,
    #[serde(default)]
    stream_order: String,
    #[serde(default)]
    timeout_secs: u64,
    load_secs: Option<f64>,
    queries: Vec<QueryRecord>,
    summary: SummaryStats,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MachineInfo {
    os: String,
    #[serde(default)]
    os_version: String,
    arch: String,
    cpus: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    physical_cpus: Option<usize>,
    #[serde(default)]
    cpu_brand: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ram_gb: Option<f64>,
    hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamTiming {
    stream_id: usize,
    iteration: usize,
    elapsed_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueryRecord {
    index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    cold_secs: f64,
    hot_min_secs: f64,
    hot_median_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hot_max_secs: Option<f64>,
    runs_secs: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stream_timings: Vec<StreamTiming>,
    rows_returned: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verification_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ============================================================================
// Flat Relational JSONL Ledger Schemas
// ============================================================================

#[derive(Debug, Serialize)]
struct RunRow {
    run_id: String,
    batch_id: String,
    timestamp: String,
    suite: String,
    category: String,
    tags: String,
    notes: String,
    official_effective: bool,
    unofficial_reasons: String,
    label: String,
    hyperd_version: String,
    api_version: String,
    os: String,
    os_version: String,
    arch: String,
    cpus: usize,
    physical_cpus: Option<usize>,
    cpu_brand: String,
    ram_gb: Option<f64>,
    hostname: String,
    machine_id: Option<String>,
    data_source: String,
    row_count: Option<u64>,
    db_size_bytes: u64,
    transport: String,
    cold_mode: String,
    compression: String,
    warmup_runs: usize,
    runs_per_query: usize,
    concurrency: usize,
    stream_order: String,
    timeout_secs: u64,
    load_secs: Option<f64>,
    throughput_wall_secs: Option<f64>,
    queries_per_sec: Option<f64>,
    streams_per_hour: Option<f64>,
    total_cold_secs: f64,
    total_hot_min_secs: f64,
    total_hot_median_secs: f64,
    geomean_hot_min_secs: f64,
    passed: usize,
    failed: usize,
    verify_failed: usize,
    hyperd_params_json: String,
}

#[derive(Debug, Serialize)]
struct QueryResultRow {
    run_id: String,
    batch_id: String,
    timestamp: String,
    suite: String,
    label: String,
    hyperd_version: String,
    hostname: String,
    machine_id: Option<String>,
    query_index: usize,
    query_label: String,
    query_category: Option<String>,
    cold_secs: f64,
    hot_min_secs: f64,
    hot_median_secs: f64,
    hot_max_secs: Option<f64>,
    rows_returned: u64,
    result_sha256: Option<String>,
    verified: Option<bool>,
    verification_error: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct QueryIterationRow {
    run_id: String,
    batch_id: String,
    suite: String,
    label: String,
    hyperd_version: String,
    query_index: usize,
    query_label: String,
    query_category: Option<String>,
    stream_id: usize,
    iteration: usize,
    is_cold: bool,
    elapsed_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SummaryStats {
    total_cold_secs: f64,
    total_hot_min_secs: f64,
    total_hot_median_secs: f64,
    geomean_hot_min_secs: f64,
    passed: usize,
    failed: usize,
    #[serde(default)]
    verify_failed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    throughput_wall_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queries_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    streams_per_hour: Option<f64>,
}

// ============================================================================
// Enums & CLI Configuration
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOrder {
    Sequential,
    Rotated,
    Shuffled,
}

impl StreamOrder {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "sequential" => Ok(StreamOrder::Sequential),
            "rotated" => Ok(StreamOrder::Rotated),
            "shuffled" => Ok(StreamOrder::Shuffled),
            other => Err(format!(
                "invalid stream_order: '{other}' (expected sequential|rotated|shuffled)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            StreamOrder::Sequential => "sequential",
            StreamOrder::Rotated => "rotated",
            StreamOrder::Shuffled => "shuffled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashMode {
    Ordered,
    Unordered,
}

impl HashMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "ordered" => Ok(HashMode::Ordered),
            "unordered" => Ok(HashMode::Unordered),
            other => Err(format!(
                "invalid hash_mode: '{other}' (expected ordered|unordered)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColdMode {
    None,
    Restart,
}

impl ColdMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Ok(ColdMode::None),
            "restart" => Ok(ColdMode::Restart),
            other => Err(format!(
                "invalid cold_mode: '{other}' (expected none|restart)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            ColdMode::None => "none",
            ColdMode::Restart => "restart",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    Zstd,
    Default,
}

impl Compression {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "zstd" => Ok(Compression::Zstd),
            "default" => Ok(Compression::Default),
            other => Err(format!(
                "invalid compression: '{other}' (expected zstd|default)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Compression::Zstd => "zstd",
            Compression::Default => "default",
        }
    }
}

fn parse_transport(s: &str) -> Result<TransportMode, String> {
    match s.to_ascii_lowercase().as_str() {
        "tcp" => Ok(TransportMode::Tcp),
        "ipc" => Ok(TransportMode::Ipc),
        other => Err(format!("invalid transport: '{other}' (expected tcp|ipc)")),
    }
}

fn transport_as_str(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::Tcp => "tcp",
        TransportMode::Ipc => "ipc",
        _ => "other",
    }
}

#[derive(Debug, Clone)]
struct HyperdSpec {
    label: Option<String>,
    path: PathBuf,
}

#[derive(Debug, Clone)]
enum EngineSpec {
    Path(HyperdSpec),
    Version {
        label: Option<String>,
        version: String,
    },
}

#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct mirrors independent boolean command-line options"
)]
struct CliArgs {
    config: PathBuf,
    work_dir: Option<PathBuf>,
    hyperds: Vec<EngineSpec>,
    single_label: Option<String>,
    db_override: Option<PathBuf>,
    data_override: Option<PathBuf>,
    data_dir_override: Option<PathBuf>,
    rows_override: Option<u64>,
    queries_override: Option<String>,
    runs_override: Option<usize>,
    warmup_override: Option<usize>,
    concurrency_override: Option<usize>,
    stream_order_override: Option<StreamOrder>,
    stream_seed_override: Option<u64>,
    verify: bool,
    verify_mode_override: Option<HashMode>,
    strict_verify: bool,
    transport_override: Option<TransportMode>,
    cold_mode_override: Option<ColdMode>,
    compression_override: Option<Compression>,
    timeout_override: Option<u64>,
    extra_params: BTreeMap<String, String>,
    download: bool,
    setup_only: bool,
    bench_load: bool,
    force_load: bool,
    skip_load: bool,
    history_dir_override: Option<PathBuf>,
    save_path: Option<PathBuf>,
    no_save: bool,
    compare: Option<String>,
    diff: Option<(String, String)>,
    list_runs: bool,
    rebuild_tables: bool,
    tags: Vec<String>,
    notes: Option<String>,
    machine_id: Option<String>,
    json_out: Option<PathBuf>,
    markdown_out: Option<PathBuf>,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "resolved configuration mirrors independent boolean options"
)]
struct EffectiveRunConfig {
    suite_dir: PathBuf,
    work_dir: PathBuf,
    history_dir: PathBuf,
    sql_dir: PathBuf,
    data_dir: PathBuf,
    db_path: PathBuf,
    transport: TransportMode,
    cold_mode: ColdMode,
    compression: Compression,
    hyperd_params: BTreeMap<String, String>,
    rows: Option<u64>,
    index_base: usize,
    warmup_runs: usize,
    runs: usize,
    concurrency: usize,
    stream_order: StreamOrder,
    stream_seed: u64,
    verify: bool,
    hash_mode: HashMode,
    strict_verify: bool,
    timeout_secs: u64,
    benchmark_load: bool,
    official_effective: bool,
    unofficial_reasons: Vec<String>,
}

fn print_usage() {
    eprintln!(
        "\
Generic config-driven SQL benchmark runner for hyper-api-rust

USAGE:
  cargo run --release -p hyperdb-api --example bench_runner -- --config <PATH> [OPTIONS]

REQUIRED:
  --config <PATH>           Path to suite.toml (or a directory containing suite.toml)

WORKSPACE & SETUP OPTIONS:
  --work-dir <DIR>          Output directory for sql/, data/, runs/
                            (default: parent directory of suite.toml)
  --download                Fetch remote SQL / dataset URLs into <work-dir>/ on demand
  --setup-only, --load-only Download (if --download), load .hyper DB if needed, and exit
  --bench-load              Time a fresh DB load per --hyperd engine (records load_secs)
  --force-load              Rebuild .hyper DB even if it already exists
  --skip-load               Fail if .hyper DB does not already exist
  --db <PATH>               Override cached .hyper DB path
  --data <PATH>             Override single local dataset file path
  --data-dir <DIR>          Override directory for multi-file datasets ({{data_dir}})
  --rows <N>                Override [setup].rows for {{rows}} substitution

ENGINE OPTIONS:
  --hyperd [LABEL=]<PATH>   Path to hyperd binary (repeatable for A/B/C runs;
                            defaults to HYPERD_PATH or upward .hyperd/current/hyperd)
  --hyperd-version [LABEL=]<VERSION>
                            Resolve a released hyperd version from .hyperd/<VERSION>/
                            or <work-dir>/hyperd/<VERSION>/, downloading the verified
                            PyPI wheel on demand with --download (repeatable; mixes
                            freely with --hyperd)
  --label <NAME>            Label for the run (when using a single --hyperd)
  --transport tcp|ipc       Override [hyper].transport
  --cold-mode none|restart  Override [hyper].cold_mode ('restart' spawns a fresh
                            hyperd per query to reset in-process caches, not OS page cache)
  --compression zstd|default
                            Override [hyper].compression
  --param <KEY=VALUE>       Set/override a hyperd parameter (repeatable; '-' -> '_')

BENCHMARK OPTIONS:
  --queries <SPEC>          Subset of queries (using suite index_base), e.g. 0,1,10-15
                            ([queries].format: 'lines' (default) or 'semicolon')
  --warmup <N>              Override [queries].warmup_runs (discarded before timing)
  --runs <N>                Override [queries].runs (measured: 1 = cold, 2..N = hot)
  --concurrency <N>         Number of concurrent query streams (default: 1; >1 runs
                            multi-stream throughput mode with one connection per stream)
  --stream-order <MODE>     Per-stream query ordering: sequential|rotated|shuffled
                            (default: rotated when concurrency > 1, else sequential)
  --stream-seed <U64>       Deterministic seed for shuffled stream order (default: 42)
  --verify                  Compute result SHA-256 checksums and check [queries.expected]
  --verify-mode <MODE>      Result hash mode: unordered|ordered (default: unordered)
  --strict-verify           Exit non-zero if any query fails verification checks
  --timeout <SECS>          Override [queries].timeout_secs (0 = no timeout)

HISTORY & COMPARISON OPTIONS:
  --history-dir <DIR>       Override <work-dir>/runs/
  --save <PATH>             Also write JSON record to an explicit path (single engine)
  --no-save                 Do not auto-save to history directory
  --compare <TARGET>        Compare against 'latest', id, label, version, or JSON path
  --diff <BASE> <CAND>      Compare two saved runs without starting hyperd and exit
  --list-runs               List saved runs in history directory and exit
  --rebuild-tables          Rebuild flat JSONL ledgers (runs.jsonl, query_results.jsonl,
                            query_iterations.jsonl) from saved *.json runs and exit
  --tag <TAG>               Attach a tag to the saved run (repeatable)
  --notes <TEXT>            Attach a free-text note to the saved run
  --machine-id <NAME>       Canonical hardware profile name (e.g. linux-x64-ci)
  --json <PATH>             Write report JSON to PATH
  --markdown <PATH>         Write comparison/summary Markdown table to PATH
  -h, --help                Show this help"
    );
}

fn parse_param_kv(raw: &str) -> Result<(String, String), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid --param '{raw}' (expected KEY=VALUE)"))?;
    let normalized = k.trim().replace('-', "_");
    if normalized.is_empty() {
        return Err(format!("invalid --param '{raw}': empty key"));
    }
    Ok((normalized, v.to_string()))
}

fn parse_hyperd_spec(raw: &str) -> HyperdSpec {
    if let Some((label, path)) = raw.split_once('=')
        && !label.is_empty()
        && !path.is_empty()
        && !label.contains('/')
        && !label.contains('\\')
    {
        return HyperdSpec {
            label: Some(label.to_string()),
            path: PathBuf::from(path),
        };
    }
    HyperdSpec {
        label: None,
        path: PathBuf::from(raw),
    }
}

fn parse_query_list(spec: &str, total: usize, index_base: usize) -> Result<Vec<usize>, String> {
    let max_num = index_base + total.saturating_sub(1);
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            let start: usize = a
                .trim()
                .parse()
                .map_err(|_| format!("invalid query number: {a}"))?;
            let end: usize = b
                .trim()
                .parse()
                .map_err(|_| format!("invalid query number: {b}"))?;
            if start < index_base || start > end || end > max_num {
                return Err(format!(
                    "query range {start}-{end} out of bounds ({index_base}..={max_num})"
                ));
            }
            for i in start..=end {
                if !out.contains(&i) {
                    out.push(i);
                }
            }
        } else {
            let num: usize = part
                .parse()
                .map_err(|_| format!("invalid query number: {part}"))?;
            if num < index_base || num > max_num {
                return Err(format!(
                    "query number {num} out of bounds ({index_base}..={max_num})"
                ));
            }
            if !out.contains(&num) {
                out.push(num);
            }
        }
    }
    if out.is_empty() {
        return Err("empty --queries selection".to_string());
    }
    Ok(out)
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = env::args().skip(1);
    let mut config: Option<PathBuf> = None;
    let mut work_dir = None;
    let mut hyperds = Vec::new();
    let mut single_label = None;
    let mut db_override = None;
    let mut data_override = None;
    let mut data_dir_override = None;
    let mut rows_override = None;
    let mut queries_override = None;
    let mut runs_override = None;
    let mut warmup_override = None;
    let mut concurrency_override = None;
    let mut stream_order_override = None;
    let mut stream_seed_override = None;
    let mut verify = false;
    let mut verify_mode_override = None;
    let mut strict_verify = false;
    let mut transport_override = None;
    let mut cold_mode_override = None;
    let mut compression_override = None;
    let mut timeout_override = None;
    let mut extra_params = BTreeMap::new();
    let mut download = false;
    let mut setup_only = false;
    let mut bench_load = false;
    let mut force_load = false;
    let mut skip_load = false;
    let mut history_dir_override = None;
    let mut save_path = None;
    let mut no_save = false;
    let mut compare = None;
    let mut diff = None;
    let mut list_runs = false;
    let mut rebuild_tables = false;
    let mut tags = Vec::new();
    let mut notes = None;
    let mut machine_id = None;
    let mut json_out = None;
    let mut markdown_out = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--config" => {
                config = Some(PathBuf::from(
                    args.next().ok_or("--config requires a path")?,
                ));
            }
            "--work-dir" => {
                work_dir = Some(PathBuf::from(
                    args.next().ok_or("--work-dir requires a path")?,
                ));
            }
            "--hyperd" => {
                let v = args.next().ok_or("--hyperd requires a value")?;
                hyperds.push(EngineSpec::Path(parse_hyperd_spec(&v)));
            }
            "--hyperd-version" => {
                let v = args
                    .next()
                    .ok_or("--hyperd-version requires [LABEL=]<VERSION>")?;
                hyperds.push(parse_hyperd_version_spec(&v)?);
            }
            "--label" => {
                single_label = Some(args.next().ok_or("--label requires a value")?);
            }
            "--db" => {
                db_override = Some(PathBuf::from(args.next().ok_or("--db requires a path")?));
            }
            "--data" => {
                data_override = Some(PathBuf::from(args.next().ok_or("--data requires a path")?));
            }
            "--data-dir" => {
                data_dir_override = Some(PathBuf::from(
                    args.next().ok_or("--data-dir requires a path")?,
                ));
            }
            "--rows" => {
                let v = args.next().ok_or("--rows requires a number")?;
                rows_override = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --rows value: {v}"))?,
                );
            }
            "--queries" => {
                queries_override = Some(args.next().ok_or("--queries requires a spec")?);
            }
            "--runs" => {
                let v = args.next().ok_or("--runs requires a number")?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --runs value: {v}"))?;
                if n == 0 {
                    return Err("--runs must be >= 1".to_string());
                }
                runs_override = Some(n);
            }
            "--warmup" => {
                let v = args.next().ok_or("--warmup requires a number")?;
                warmup_override = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --warmup value: {v}"))?,
                );
            }
            "--transport" => {
                let v = args.next().ok_or("--transport requires tcp or ipc")?;
                transport_override = Some(parse_transport(&v)?);
            }
            "--cold-mode" => {
                let v = args.next().ok_or("--cold-mode requires none or restart")?;
                cold_mode_override = Some(ColdMode::parse(&v)?);
            }
            "--compression" => {
                let v = args
                    .next()
                    .ok_or("--compression requires zstd or default")?;
                compression_override = Some(Compression::parse(&v)?);
            }
            "--timeout" => {
                let v = args.next().ok_or("--timeout requires seconds")?;
                timeout_override = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --timeout value: {v}"))?,
                );
            }
            "--concurrency" => {
                let v = args.next().ok_or("--concurrency requires a number")?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("invalid --concurrency value: {v}"))?;
                if n == 0 {
                    return Err("--concurrency must be >= 1".to_string());
                }
                concurrency_override = Some(n);
            }
            "--stream-order" => {
                let v = args
                    .next()
                    .ok_or("--stream-order requires sequential|rotated|shuffled")?;
                stream_order_override = Some(StreamOrder::parse(&v)?);
            }
            "--stream-seed" => {
                let v = args.next().ok_or("--stream-seed requires a u64")?;
                stream_seed_override = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --stream-seed value: {v}"))?,
                );
            }
            "--verify" => verify = true,
            "--verify-mode" => {
                let v = args
                    .next()
                    .ok_or("--verify-mode requires ordered or unordered")?;
                verify_mode_override = Some(HashMode::parse(&v)?);
            }
            "--strict-verify" => strict_verify = true,
            "--param" => {
                let v = args.next().ok_or("--param requires KEY=VALUE")?;
                let (k, val) = parse_param_kv(&v)?;
                extra_params.insert(k, val);
            }
            "--download" => download = true,
            "--setup-only" | "--load-only" => setup_only = true,
            "--bench-load" => bench_load = true,
            "--force-load" => force_load = true,
            "--skip-load" => skip_load = true,
            "--history-dir" => {
                history_dir_override = Some(PathBuf::from(
                    args.next().ok_or("--history-dir requires a path")?,
                ));
            }
            "--save" => {
                save_path = Some(PathBuf::from(args.next().ok_or("--save requires a path")?));
            }
            "--no-save" => no_save = true,
            "--compare" => {
                compare = Some(args.next().ok_or("--compare requires a target")?);
            }
            "--diff" => {
                let base = args
                    .next()
                    .ok_or("--diff requires <BASELINE> <CANDIDATE>")?;
                let cand = args
                    .next()
                    .ok_or("--diff requires <BASELINE> <CANDIDATE>")?;
                diff = Some((base, cand));
            }
            "--list-runs" => list_runs = true,
            "--rebuild-tables" => rebuild_tables = true,
            "--tag" => {
                let v = args.next().ok_or("--tag requires a value")?;
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err("--tag value must not be empty".to_string());
                }
                tags.push(trimmed.to_string());
            }
            "--notes" => {
                notes = Some(args.next().ok_or("--notes requires text")?);
            }
            "--machine-id" => {
                let v = args.next().ok_or("--machine-id requires a name")?;
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err("--machine-id must not be empty".to_string());
                }
                machine_id = Some(trimmed.to_string());
            }
            "--json" => {
                json_out = Some(PathBuf::from(args.next().ok_or("--json requires a path")?));
            }
            "--markdown" => {
                markdown_out = Some(PathBuf::from(
                    args.next().ok_or("--markdown requires a path")?,
                ));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let config = config.ok_or("--config <PATH> is required (run with --help for usage)")?;
    if skip_load && force_load {
        return Err("cannot combine --skip-load with --force-load".to_string());
    }
    if skip_load && setup_only {
        return Err("cannot combine --skip-load with --setup-only/--load-only".to_string());
    }
    if skip_load && bench_load {
        return Err("cannot combine --skip-load with --bench-load".to_string());
    }
    if data_override.is_some() && data_dir_override.is_some() {
        return Err("cannot combine --data with --data-dir".to_string());
    }
    if hyperds.len() > 1 && single_label.is_some() {
        return Err("use --hyperd label=/path when passing multiple --hyperd binaries".to_string());
    }
    if hyperds.len() > 1 && save_path.is_some() {
        return Err(
            "--save only supports a single --hyperd; use --json or --history-dir for multiple engines"
                .to_string(),
        );
    }

    Ok(CliArgs {
        config,
        work_dir,
        hyperds,
        single_label,
        db_override,
        data_override,
        data_dir_override,
        rows_override,
        queries_override,
        runs_override,
        warmup_override,
        concurrency_override,
        stream_order_override,
        stream_seed_override,
        verify,
        verify_mode_override,
        strict_verify,
        transport_override,
        cold_mode_override,
        compression_override,
        timeout_override,
        extra_params,
        download,
        setup_only,
        bench_load,
        force_load,
        skip_load,
        history_dir_override,
        save_path,
        no_save,
        compare,
        diff,
        list_runs,
        rebuild_tables,
        tags,
        notes,
        machine_id,
        json_out,
        markdown_out,
    })
}

fn load_suite_config(raw_path: &Path) -> Result<(PathBuf, SuiteConfig), String> {
    let config_path = if raw_path.is_dir() {
        raw_path.join("suite.toml")
    } else {
        raw_path.to_path_buf()
    };
    if !config_path.is_file() {
        return Err(format!(
            "suite config file not found: {}",
            config_path.display()
        ));
    }
    let text = fs::read_to_string(&config_path)
        .map_err(|e| format!("failed to read '{}': {e}", config_path.display()))?;
    let suite: SuiteConfig = toml::from_str(&text)
        .map_err(|e| format!("invalid suite config '{}': {e}", config_path.display()))?;
    validate_suite_config(&suite)?;
    let abs_path = path_for_hyperd(fs::canonicalize(&config_path).unwrap_or(config_path));
    Ok((abs_path, suite))
}

fn validate_single_filename(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    let mut comps = Path::new(value).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {
            if value.contains('/') || value.contains('\\') {
                return Err(format!("{field} must be a single filename (got '{value}')"));
            }
            Ok(())
        }
        _ => Err(format!(
            "{field} must be a single relative filename without directory separators (got '{value}')"
        )),
    }
}

fn validate_suite_config(suite: &SuiteConfig) -> Result<(), String> {
    if suite.meta.schema_version != EXPECTED_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {} (expected {EXPECTED_SCHEMA_VERSION})",
            suite.meta.schema_version
        ));
    }
    if suite.meta.suite.trim().is_empty() {
        return Err("[meta].suite must be non-empty".to_string());
    }
    if suite.queries.index_base > 1 {
        return Err(format!(
            "[queries].index_base must be 0 or 1 (got {})",
            suite.queries.index_base
        ));
    }
    if suite.queries.runs == 0 {
        return Err("[queries].runs must be >= 1".to_string());
    }
    if !suite.setup.create_sql.is_empty() && !suite.setup.inline_sql.is_empty() {
        return Err(
            "specify either [setup].create_sql or [setup].inline_sql, not both".to_string(),
        );
    }
    let query_sources = usize::from(!suite.queries.source.is_empty())
        + usize::from(!suite.queries.inline.is_empty())
        + usize::from(!suite.queries.files.is_empty());
    if query_sources != 1 {
        return Err(
            "specify exactly one of [queries].source, [queries].inline, or [queries].files"
                .to_string(),
        );
    }
    if let Some(fmt) = &suite.queries.format {
        match fmt.to_ascii_lowercase().as_str() {
            "lines" | "semicolon" => {}
            other => {
                return Err(format!(
                    "invalid [queries].format: '{other}' (expected lines|semicolon)"
                ));
            }
        }
    }
    if !suite.queries.files_sha256.is_empty()
        && suite.queries.files_sha256.len() != suite.queries.files.len()
    {
        return Err(format!(
            "[queries].files_sha256 length ({}) must match [queries].files length ({})",
            suite.queries.files_sha256.len(),
            suite.queries.files.len()
        ));
    }
    for f in &suite.queries.files {
        if f.contains("://") && !is_url(f) {
            return Err(format!(
                "[queries].files entry must use http:// or https:// (got '{f}')"
            ));
        }
    }
    for (k, v) in &suite.queries.categories {
        let num: usize = k.parse().map_err(|_| {
            format!("[queries.categories] key '{k}' must be a non-negative integer query number")
        })?;
        if num < suite.queries.index_base {
            return Err(format!(
                "[queries.categories] key {num} is below [queries].index_base ({})",
                suite.queries.index_base
            ));
        }
        if v.trim().is_empty() {
            return Err(format!(
                "[queries.categories] value for query {num} must not be empty"
            ));
        }
    }
    if suite.queries.concurrency == 0 {
        return Err("[queries].concurrency must be >= 1".to_string());
    }
    if let Some(order) = &suite.queries.stream_order {
        StreamOrder::parse(order)?;
    }
    if let Some(mode) = &suite.queries.hash_mode {
        HashMode::parse(mode)?;
    }
    for (k, exp) in &suite.queries.expected {
        let num: usize = k.parse().map_err(|_| {
            format!("[queries.expected] key '{k}' must be a non-negative integer query number")
        })?;
        if num < suite.queries.index_base {
            return Err(format!(
                "[queries.expected] key {num} is below [queries].index_base ({})",
                suite.queries.index_base
            ));
        }
        let sha = exp.sha256.trim();
        if !sha.is_empty() && (sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(format!(
                "[queries.expected.{num}].sha256 must be a 64-character hex string (got len {})",
                sha.len()
            ));
        }
        if let Some(hm) = &exp.hash_mode {
            HashMode::parse(hm)?;
        }
    }
    if let Some(t) = &suite.hyper.transport {
        parse_transport(t)?;
    }
    if let Some(c) = &suite.hyper.cold_mode {
        ColdMode::parse(c)?;
    }
    if let Some(comp) = &suite.hyper.compression {
        Compression::parse(comp)?;
    }
    if let Some(kind) = &suite.dataset.kind {
        match kind.to_ascii_lowercase().as_str() {
            "none" | "parquet" | "file" => {}
            other => {
                return Err(format!(
                    "invalid [dataset].kind: '{other}' (expected none|parquet|file)"
                ));
            }
        }
    }
    if !suite.dataset.url.is_empty() && !is_url(&suite.dataset.url) {
        return Err(format!(
            "[dataset].url must start with http:// or https:// (got '{}')",
            suite.dataset.url
        ));
    }
    validate_single_filename("[dataset].filename", &suite.dataset.filename)?;
    validate_single_filename("[dataset].db_filename", &suite.dataset.db_filename)?;
    if !suite.dataset.files.is_empty()
        && (!suite.dataset.url.is_empty() || !suite.dataset.path.is_empty())
    {
        return Err(
            "cannot combine [[dataset.files]] with single-file [dataset].url or [dataset].path"
                .to_string(),
        );
    }
    let mut seen_dataset_names = BTreeSet::new();
    for (i, df) in suite.dataset.files.iter().enumerate() {
        if !df.url.is_empty() && !is_url(&df.url) {
            return Err(format!(
                "dataset.files[{i}].url must start with http:// or https:// (got '{}')",
                df.url
            ));
        }
        validate_single_filename(&format!("dataset.files[{i}].filename"), &df.filename)?;
        if df.url.is_empty() && df.path.is_empty() && df.filename.is_empty() {
            return Err(format!(
                "dataset.files[{i}] must specify url, path, or filename"
            ));
        }
        if let Some(fname) = resolve_dataset_entry_filename(df)
            && !seen_dataset_names.insert(fname.clone())
        {
            return Err(format!(
                "duplicate dataset filename '{fname}' in [[dataset.files]] (entry {i})"
            ));
        }
    }
    Ok(())
}

fn resolve_dataset_entry_filename(df: &DatasetFile) -> Option<String> {
    if !df.filename.is_empty() {
        Some(df.filename.clone())
    } else if !df.url.is_empty() {
        Some(url_basename(&df.url))
    } else if !df.path.is_empty() {
        Path::new(&df.path)
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
    } else {
        None
    }
}

// ============================================================================
// Download, Hashing, SQL & Path Helpers
// ============================================================================

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn url_basename(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let base = without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin");
    let sanitized = sanitize_filename(base);
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "download.bin".to_string()
    } else {
        sanitized
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("failed to open '{}' for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; HASH_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read '{}' for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

// ============================================================================
// Result Hashing, Verification & Multi-Stream Coordination
// ============================================================================

enum ResultHasher {
    Ordered(Sha256),
    Unordered { acc: [u64; 4], row_count: u64 },
}

impl ResultHasher {
    fn new(mode: HashMode) -> Self {
        match mode {
            HashMode::Ordered => ResultHasher::Ordered(Sha256::new()),
            HashMode::Unordered => ResultHasher::Unordered {
                acc: [0; 4],
                row_count: 0,
            },
        }
    }

    fn update_row(&mut self, row: &hyperdb_api::Row) {
        let col_count = row.column_count();
        let mut row_hasher = match self {
            ResultHasher::Ordered(h) => {
                h.update(u32::try_from(col_count).unwrap_or(u32::MAX).to_le_bytes());
                None
            }
            ResultHasher::Unordered { .. } => {
                let mut h = Sha256::new();
                h.update(u32::try_from(col_count).unwrap_or(u32::MAX).to_le_bytes());
                Some(h)
            }
        };
        let target: &mut Sha256 = match self {
            ResultHasher::Ordered(h) => h,
            ResultHasher::Unordered { .. } => {
                // Always initialized above for Unordered.
                let Some(h) = row_hasher.as_mut() else {
                    return;
                };
                h
            }
        };
        for col in 0..col_count {
            if row.is_null(col) {
                target.update([0_u8]);
            } else if let Some(bytes) = row.get_bytes(col) {
                target.update([1_u8]);
                target.update(u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
                target.update(&bytes);
            } else {
                let s = row.get_string(col).unwrap_or_default();
                let sb = s.as_bytes();
                target.update([2_u8]);
                target.update(u32::try_from(sb.len()).unwrap_or(u32::MAX).to_le_bytes());
                target.update(sb);
            }
        }
        if let ResultHasher::Unordered { acc, row_count } = self
            && let Some(h) = row_hasher
        {
            let digest = h.finalize();
            let b: &[u8] = &digest;
            for (lane, slot) in acc.iter_mut().enumerate() {
                let off = lane * 8;
                if let Ok(chunk) = <[u8; 8]>::try_from(&b[off..off + 8]) {
                    *slot = slot.wrapping_add(u64::from_le_bytes(chunk));
                }
            }
            *row_count = row_count.saturating_add(1);
        }
    }

    #[cfg(test)]
    fn update_cells(&mut self, cells: &[Option<&[u8]>]) {
        let mut row_hasher = match self {
            ResultHasher::Ordered(h) => {
                h.update(u32::try_from(cells.len()).unwrap_or(u32::MAX).to_le_bytes());
                None
            }
            ResultHasher::Unordered { .. } => {
                let mut h = Sha256::new();
                h.update(u32::try_from(cells.len()).unwrap_or(u32::MAX).to_le_bytes());
                Some(h)
            }
        };
        let target: &mut Sha256 = match self {
            ResultHasher::Ordered(h) => h,
            ResultHasher::Unordered { .. } => {
                let Some(h) = row_hasher.as_mut() else {
                    return;
                };
                h
            }
        };
        for cell in cells {
            match cell {
                None => target.update([0_u8]),
                Some(bytes) => {
                    target.update([1_u8]);
                    target.update(u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
                    target.update(bytes);
                }
            }
        }
        if let ResultHasher::Unordered { acc, row_count } = self
            && let Some(h) = row_hasher
        {
            let digest = h.finalize();
            let b: &[u8] = &digest;
            for (lane, slot) in acc.iter_mut().enumerate() {
                let off = lane * 8;
                if let Ok(chunk) = <[u8; 8]>::try_from(&b[off..off + 8]) {
                    *slot = slot.wrapping_add(u64::from_le_bytes(chunk));
                }
            }
            *row_count = row_count.saturating_add(1);
        }
    }

    fn finish(self) -> String {
        match self {
            ResultHasher::Ordered(h) => hex_encode(&h.finalize()),
            ResultHasher::Unordered { acc, row_count } => {
                let mut h = Sha256::new();
                h.update(row_count.to_le_bytes());
                for lane in acc {
                    h.update(lane.to_le_bytes());
                }
                hex_encode(&h.finalize())
            }
        }
    }
}

fn verify_query_result(
    rows_returned: u64,
    result_sha256: Option<&str>,
    exp: Option<&QueryExpectation>,
) -> (Option<bool>, Option<String>) {
    let Some(exp) = exp else {
        return (None, None);
    };
    let expected_sha = exp.sha256.trim().to_ascii_lowercase();
    if exp.rows.is_none() && expected_sha.is_empty() {
        return (None, None);
    }
    let mut errs = Vec::new();
    if let Some(exp_rows) = exp.rows
        && rows_returned != exp_rows
    {
        errs.push(format!("rows: expected {exp_rows}, got {rows_returned}"));
    }
    if !expected_sha.is_empty() {
        match result_sha256 {
            Some(actual) if actual.eq_ignore_ascii_case(&expected_sha) => {}
            Some(actual) => {
                errs.push(format!("sha256: expected {expected_sha}, got {actual}"));
            }
            None => {
                errs.push("sha256: expected hash but none was computed".to_string());
            }
        }
    }
    if errs.is_empty() {
        (Some(true), None)
    } else {
        (Some(false), Some(errs.join("; ")))
    }
}

fn resolved_query_hash_mode(
    eff: &EffectiveRunConfig,
    exp: Option<&QueryExpectation>,
) -> Option<HashMode> {
    let exp_has_sha = exp.is_some_and(|e| !e.sha256.trim().is_empty());
    if !eff.verify && !exp_has_sha {
        return None;
    }
    let mode = exp
        .and_then(|e| e.hash_mode.as_deref())
        .and_then(|s| HashMode::parse(s).ok())
        .unwrap_or(eff.hash_mode);
    Some(mode)
}

struct SyncGate {
    target: usize,
    state: Mutex<(usize, bool)>,
    cvar: Condvar,
}

impl SyncGate {
    fn new(target: usize) -> Self {
        Self {
            target,
            state: Mutex::new((0, false)),
            cvar: Condvar::new(),
        }
    }

    fn abort(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.1 = true;
            self.cvar.notify_all();
        }
    }

    fn arrive_and_wait(&self, on_last: impl FnOnce()) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if guard.1 {
            return false;
        }
        guard.0 += 1;
        if guard.0 >= self.target {
            on_last();
            self.cvar.notify_all();
            return true;
        }
        while guard.0 < self.target && !guard.1 {
            guard = match self.cvar.wait(guard) {
                Ok(g) => g,
                Err(_) => return false,
            };
        }
        !guard.1
    }
}

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn permute_indices(
    len: usize,
    stream_id: usize,
    concurrency: usize,
    order: StreamOrder,
    seed: u64,
) -> Vec<usize> {
    let mut idxs: Vec<usize> = (0..len).collect();
    if len <= 1 {
        return idxs;
    }
    match order {
        StreamOrder::Sequential => idxs,
        StreamOrder::Rotated => {
            let offset = (stream_id * len).checked_div(concurrency).unwrap_or(0) % len;
            idxs.rotate_left(offset);
            idxs
        }
        StreamOrder::Shuffled => {
            let stream_u64 = u64::try_from(stream_id).unwrap_or(0);
            let mut state = seed ^ stream_u64.wrapping_mul(0x517c_c1b7_2722_0a95);
            for i in (1..len).rev() {
                let bound = u64::try_from(i + 1).unwrap_or(1);
                let pick = splitmix64_next(&mut state) % bound;
                if let Ok(j) = usize::try_from(pick) {
                    idxs.swap(i, j);
                }
            }
            idxs
        }
    }
}

fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.is_empty() {
        return Ok(());
    }
    let actual = compute_sha256(path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for '{}': expected {expected}, got {actual}",
            path.display()
        ));
    }
    Ok(())
}

fn download_file(
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    license_notice: &str,
) -> Result<(), String> {
    if !license_notice.is_empty() {
        eprintln!("NOTICE: {license_notice}");
    }
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    }
    let part_path = dest.with_file_name(format!(
        "{}.part",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("file")
    ));
    // Recover cleanly if a previous run finished downloading .part before renaming.
    if part_path.is_file()
        && !expected_sha256.trim().is_empty()
        && verify_sha256(&part_path, expected_sha256).is_ok()
    {
        println!(
            "Reusing verified partial download '{}' -> {}",
            part_path.display(),
            dest.display()
        );
    } else {
        println!("Downloading {url} -> {}", dest.display());
        let status = Command::new("curl")
            .args([
                "-fSL",
                "-C",
                "-",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
                "-o",
            ])
            .arg(&part_path)
            .arg("--")
            .arg(url)
            .status()
            .map_err(|e| format!("failed to run curl for {url}: {e}"))?;
        if !status.success() {
            let hint = match status.code() {
                Some(22 | 33 | 36) => {
                    format!(
                        "; if resuming is stuck, delete '{}' and retry",
                        part_path.display()
                    )
                }
                _ => format!(
                    "; partial file left at '{}' for resume",
                    part_path.display()
                ),
            };
            return Err(format!(
                "curl failed downloading {url} (exit {status}){hint}"
            ));
        }
        if !expected_sha256.trim().is_empty() {
            println!("Verifying SHA-256 of {} ...", dest.display());
            if let Err(e) = verify_sha256(&part_path, expected_sha256) {
                let _ = fs::remove_file(&part_path);
                return Err(e);
            }
        }
    }
    #[cfg(windows)]
    if dest.exists() {
        fs::remove_file(dest)
            .map_err(|e| format!("failed to replace '{}': {e}", dest.display()))?;
    }
    fs::rename(&part_path, dest).map_err(|e| {
        format!(
            "failed to move '{}' to '{}': {e}",
            part_path.display(),
            dest.display()
        )
    })?;
    Ok(())
}

fn resolve_sql_file(
    spec: &str,
    expected_sha256: &str,
    default_filename: &str,
    suite_dir: &Path,
    sql_dir: &Path,
    allow_download: bool,
    license_notice: &str,
) -> Result<PathBuf, String> {
    if is_url(spec) {
        let dest = sql_dir.join(default_filename);
        if !dest.is_file() {
            if !allow_download {
                return Err(format!(
                    "remote SQL not yet downloaded: {}\n  Pass --download to fetch it into '{}'.",
                    spec,
                    dest.display()
                ));
            }
            download_file(spec, &dest, expected_sha256, license_notice)?;
        } else if !expected_sha256.trim().is_empty() {
            verify_sha256(&dest, expected_sha256)?;
        }
        return Ok(dest);
    }

    let raw = Path::new(spec);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        suite_dir.join(raw)
    };
    if !path.is_file() {
        return Err(format!("SQL file not found: {}", path.display()));
    }
    if !expected_sha256.trim().is_empty() {
        verify_sha256(&path, expected_sha256)?;
    }
    Ok(path)
}

fn resolve_dataset_file(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<(Option<PathBuf>, bool), String> {
    // Returns (optional_path, was_downloaded_this_run).
    if let Some(override_path) = &cli.data_override {
        if !override_path.is_file() {
            return Err(format!(
                "--data file not found: {}",
                override_path.display()
            ));
        }
        return Ok((Some(override_path.clone()), false));
    }

    if !suite.dataset.path.is_empty() {
        let raw = Path::new(&suite.dataset.path);
        let p = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            eff.suite_dir.join(raw)
        };
        if !p.is_file() {
            return Err(format!("dataset file not found: {}", p.display()));
        }
        if !suite.dataset.sha256.trim().is_empty() {
            verify_sha256(&p, &suite.dataset.sha256)?;
        }
        return Ok((Some(p), false));
    }

    if !suite.dataset.url.is_empty() {
        let fname = if suite.dataset.filename.is_empty() {
            url_basename(&suite.dataset.url)
        } else {
            suite.dataset.filename.clone()
        };
        let dest = eff.data_dir.join(fname);
        if dest.is_file() {
            if !suite.dataset.sha256.trim().is_empty() {
                verify_sha256(&dest, &suite.dataset.sha256)?;
            }
            return Ok((Some(dest), false));
        }
        if !cli.download {
            return Err(format!(
                "dataset not yet downloaded: {}\n  Pass --download to fetch it into '{}', or provide --data <PATH>.",
                suite.dataset.url,
                dest.display()
            ));
        }
        download_file(
            &suite.dataset.url,
            &dest,
            &suite.dataset.sha256,
            &suite.meta.license_notice,
        )?;
        return Ok((Some(dest), true));
    }

    Ok((None, false))
}

fn path_to_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path is not supported: {}", path.display()))
}

fn path_for_hyperd(canonical: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = canonical.to_str() {
            let normalized = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                format!("//{}", rest.replace('\\', "/"))
            } else {
                let stripped = s.strip_prefix(r"\\?\").unwrap_or(s);
                stripped.replace('\\', "/")
            };
            return PathBuf::from(normalized);
        }
    }
    canonical
}

fn endpoint_of(hyper: &HyperProcess) -> Result<String, String> {
    hyper
        .connection_endpoint_string()
        .ok_or_else(|| "HyperProcess has no endpoint".to_string())
}

fn build_hyper_parameters(eff: &EffectiveRunConfig, default_log_dir: &Path) -> Parameters {
    let mut params = Parameters::new();
    params.set_transport_mode(eff.transport);
    for (k, v) in &eff.hyperd_params {
        params.set(k.as_str(), v.as_str());
    }
    if !eff.hyperd_params.contains_key("log_dir") && !eff.hyperd_params.contains_key("log_config") {
        params.set("log_dir", default_log_dir.to_string_lossy().into_owned());
    }
    params
}

fn parse_queries_text(queries_sql: &str) -> Vec<String> {
    queries_sql
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("--"))
        .map(ToString::to_string)
        .collect()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_comment_only_sql(stmt: &str) -> bool {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b >= 0x80
            && let Some(c) = stmt[i..].chars().next()
            && c.is_whitespace()
        {
            i += c.len_utf8();
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            // Match Hyper's lexer: block comments do not nest; unterminated /* is not comment-only.
            match find_bytes(&bytes[i + 2..], b"*/") {
                Some(rel) => {
                    i = i + 2 + rel + 2;
                    continue;
                }
                None => return false,
            }
        }
        return false;
    }
    true
}

fn skip_sql_string(sql: &str, mut i: usize, escapes: bool) -> usize {
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if escapes && b == b'\\' {
            i += 1;
            if let Some(c) = sql[i..].chars().next() {
                i += c.len_utf8();
            }
            continue;
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn split_sql_statements(sql: &str) -> Vec<String> {
    // Splits on ';' outside '...', E'...', "...", $tag$...$tag$, -- comments, and /* ... */.
    // Follows Hyper's lexer (non-nested block comments, -- ending at \r or \n).
    let bytes = sql.as_bytes();
    let mut stmts = Vec::new();
    let mut stmt_start = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = match find_bytes(&bytes[i + 2..], b"*/") {
                    Some(rel) => i + 2 + rel + 2,
                    None => bytes.len(),
                };
            }
            b'e' | b'E'
                if bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !is_ident_byte(bytes[i - 1])) =>
            {
                i = skip_sql_string(sql, i + 2, true);
            }
            b'\'' => {
                i = skip_sql_string(sql, i + 1, false);
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'$' if (i == 0 || !is_ident_byte(bytes[i - 1]))
                && !bytes.get(i + 1).is_some_and(u8::is_ascii_digit) =>
            {
                if let Some(rel_close) = bytes[i + 1..].iter().position(|&c| c == b'$') {
                    let close = i + 1 + rel_close;
                    let tag = &bytes[i..=close];
                    i = match find_bytes(&bytes[close + 1..], tag) {
                        Some(rel_end) => close + 1 + rel_end + tag.len(),
                        None => bytes.len(),
                    };
                } else {
                    i += 1;
                }
            }
            b';' => {
                let trimmed = sql[stmt_start..i].trim();
                if !trimmed.is_empty() && !is_comment_only_sql(trimmed) {
                    stmts.push(trimmed.to_string());
                }
                i += 1;
                stmt_start = i;
            }
            _ => i += 1,
        }
    }

    let trimmed = sql[stmt_start..].trim();
    if !trimmed.is_empty() && !is_comment_only_sql(trimmed) {
        stmts.push(trimmed.to_string());
    }
    stmts
}

fn first_sql_keyword(stmt: &str) -> String {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b'(' {
            i += 1;
            continue;
        }
        if b >= 0x80
            && let Some(c) = stmt[i..].chars().next()
            && c.is_whitespace()
        {
            i += c.len_utf8();
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = match find_bytes(&bytes[i + 2..], b"*/") {
                Some(rel) => i + 2 + rel + 2,
                None => bytes.len(),
            };
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            return stmt[start..i].to_ascii_uppercase();
        }
        return String::new();
    }
    String::new()
}

fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn detect_hyperd_version(path: &Path) -> String {
    match Command::new(path).arg("--version").output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = match first_line(&stdout) {
                "" => first_line(&stderr),
                l => l,
            };
            if line.is_empty() {
                "unknown".to_string()
            } else {
                line.strip_prefix("Hyper version ")
                    .unwrap_or(line)
                    .to_string()
            }
        }
        Err(err) => format!("unknown ({err})"),
    }
}

fn resolve_hyperd_path(spec: &HyperdSpec) -> Result<PathBuf, String> {
    let p = &spec.path;
    if p.is_dir() {
        let exe = if cfg!(windows) {
            "hyperd.exe"
        } else {
            "hyperd"
        };
        let candidate = p.join(exe);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(format!(
            "directory '{}' does not contain {exe}",
            p.display()
        ));
    }
    if p.is_file() {
        return Ok(p.clone());
    }
    Err(format!("hyperd binary not found: {}", p.display()))
}

fn default_hyperd_spec() -> Result<HyperdSpec, String> {
    if let Ok(env_path) = env::var("HYPERD_PATH")
        && !env_path.is_empty()
    {
        return Ok(HyperdSpec {
            label: None,
            path: resolve_hyperd_path(&HyperdSpec {
                label: None,
                path: PathBuf::from(env_path),
            })?,
        });
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let exe = if cfg!(windows) {
        "hyperd.exe"
    } else {
        "hyperd"
    };
    let mut dir = cwd.as_path();
    loop {
        let candidate = dir.join(".hyperd").join("current").join(exe);
        if candidate.is_file() {
            return Ok(HyperdSpec {
                label: None,
                path: candidate,
            });
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    Err("could not locate hyperd; pass --hyperd <PATH> or set HYPERD_PATH".to_string())
}

fn validate_hyperd_version(version: &str) -> Result<(), String> {
    let valid = !version.is_empty()
        && version != "."
        && version != ".."
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid hyperd version '{version}': expected alphanumeric, '.', '-', '_', or '+'"
        ))
    }
}

fn parse_hyperd_version_spec(raw: &str) -> Result<EngineSpec, String> {
    if let Some((label, version)) = raw.split_once('=') {
        if label.is_empty() || version.is_empty() {
            return Err(format!(
                "invalid --hyperd-version '{raw}' (expected [LABEL=]<VERSION>)"
            ));
        }
        if label.contains('/') || label.contains('\\') {
            return Err(format!(
                "invalid label '{label}' in --hyperd-version '{raw}': must not contain path separators"
            ));
        }
        validate_hyperd_version(version)?;
        return Ok(EngineSpec::Version {
            label: Some(label.to_string()),
            version: version.to_string(),
        });
    }
    validate_hyperd_version(raw)?;
    Ok(EngineSpec::Version {
        label: None,
        version: raw.to_string(),
    })
}

fn hyperd_executable_name() -> &'static str {
    if cfg!(windows) {
        "hyperd.exe"
    } else {
        "hyperd"
    }
}

fn find_cached_hyperd_version(version: &str, work_dir: &Path) -> Option<PathBuf> {
    let exe = hyperd_executable_name();
    if let Ok(cwd) = env::current_dir() {
        let mut dir = cwd.as_path();
        loop {
            let candidate = dir.join(".hyperd").join(version).join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => break,
            }
        }
    }
    let work_candidate = work_dir.join("hyperd").join(version).join(exe);
    if work_candidate.is_file() {
        return Some(work_candidate);
    }
    None
}

fn wheel_matches_platform(filename: &str, os: &str, arch: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    if !Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
    {
        return false;
    }
    match (os, arch) {
        ("macos", "aarch64") => lower.contains("macosx_") && lower.contains("arm64"),
        ("macos", "x86_64") => lower.contains("macosx_") && lower.contains("x86_64"),
        ("linux", "x86_64") => lower.contains("linux") && lower.contains("x86_64"),
        ("linux", "aarch64") => lower.contains("linux") && lower.contains("aarch64"),
        ("windows", "x86_64") => lower.contains("win_amd64"),
        _ => false,
    }
}

fn select_pypi_wheel_for_platform(
    pypi_json: &str,
    os: &str,
    arch: &str,
) -> Result<(String, String, String), String> {
    let parsed: serde_json::Value = serde_json::from_str(pypi_json)
        .map_err(|e| format!("failed to parse PyPI JSON response: {e}"))?;
    let urls = parsed
        .get("urls")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "PyPI JSON response missing 'urls' array".to_string())?;
    for entry in urls {
        let Some(filename) = entry.get("filename").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !wheel_matches_platform(filename, os, arch) {
            continue;
        }
        let url = entry
            .get("url")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("PyPI entry for '{filename}' missing 'url'"))?;
        let sha256 = entry
            .get("digests")
            .and_then(|d| d.get("sha256"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("PyPI entry for '{filename}' missing 'digests.sha256'"))?;
        return Ok((filename.to_string(), url.to_string(), sha256.to_string()));
    }
    Err(format!(
        "no matching wheel found on PyPI for platform {os}-{arch}"
    ))
}

fn strip_hyper_wheel_prefix(path: &Path) -> Option<PathBuf> {
    let mut comps = path.components();
    let first = comps.next()?;
    let (a, b) = if first.as_os_str() == "lib" || first.as_os_str() == "bin" {
        (first, comps.next()?)
    } else {
        (comps.next()?, comps.next()?)
    };
    if (a.as_os_str() == "lib" || a.as_os_str() == "bin") && b.as_os_str() == "hyper" {
        Some(comps.as_path().to_path_buf())
    } else {
        None
    }
}

fn extract_hyperd_wheel(whl_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let file = File::open(whl_path)
        .map_err(|e| format!("failed to open wheel '{}': {e}", whl_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("failed to read wheel zip '{}': {e}", whl_path.display()))?;
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create '{}': {e}", dest_dir.display()))?;

    let mut found_hyperd = false;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("failed to read zip entry {i}: {e}"))?;
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(rel) = strip_hyper_wheel_prefix(&enclosed) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out_path = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create '{}': {e}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
        }
        let mut out = File::create(&out_path)
            .map_err(|e| format!("failed to create '{}': {e}", out_path.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| format!("failed to extract '{}': {e}", out_path.display()))?;

        let is_exe = rel
            .file_name()
            .is_some_and(|n| n == "hyperd" || n == "hyperd.exe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
            } else if is_exe {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
            }
        }
        if is_exe {
            found_hyperd = true;
        }
    }

    if !found_hyperd {
        return Err(format!(
            "wheel '{}' did not contain a hyperd executable under lib/hyper or bin/hyper",
            whl_path.display()
        ));
    }
    Ok(())
}

fn resolve_hyperd_version(
    version: &str,
    work_dir: &Path,
    allow_download: bool,
) -> Result<PathBuf, String> {
    if let Some(cached) = find_cached_hyperd_version(version, work_dir) {
        return Ok(cached);
    }
    let hyperd_root = work_dir.join("hyperd");
    let dest_dir = hyperd_root.join(version);
    if !allow_download {
        return Err(format!(
            "hyperd version '{version}' is not cached (checked .hyperd/{version}/ and {}).\n  Pass --download to fetch it from PyPI.",
            dest_dir.display()
        ));
    }

    let api_url = format!("https://pypi.org/pypi/tableauhyperapi/{version}/json");
    println!("Fetching metadata: {api_url}");
    let output = Command::new("curl")
        .args(["-fsSL", &api_url])
        .output()
        .map_err(|e| format!("failed to run curl for '{api_url}': {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "failed to query PyPI for tableauhyperapi {version} (exit {}): {}",
            output.status,
            stderr.trim()
        ));
    }
    let json = String::from_utf8(output.stdout)
        .map_err(|e| format!("non-UTF-8 PyPI JSON response for {version}: {e}"))?;
    let (filename, wheel_url, sha256) =
        select_pypi_wheel_for_platform(&json, env::consts::OS, env::consts::ARCH)?;

    let dl_tmp = TempDir::new().map_err(|e| format!("failed to create download temp dir: {e}"))?;
    let whl_path = dl_tmp.path().join(&filename);
    download_file(&wheel_url, &whl_path, &sha256, "")?;

    fs::create_dir_all(&hyperd_root)
        .map_err(|e| format!("failed to create '{}': {e}", hyperd_root.display()))?;
    let stage = TempDir::new_in(&hyperd_root).map_err(|e| {
        format!(
            "failed to create staging dir in '{}': {e}",
            hyperd_root.display()
        )
    })?;
    println!("Extracting hyperd {version} -> {}", dest_dir.display());
    extract_hyperd_wheel(&whl_path, stage.path())?;

    if dest_dir.exists() {
        fs::remove_dir_all(&dest_dir)
            .map_err(|e| format!("failed to replace '{}': {e}", dest_dir.display()))?;
    }
    let stage_path = stage.keep();
    if let Err(e) = fs::rename(&stage_path, &dest_dir) {
        let _ = fs::remove_dir_all(&stage_path);
        return Err(format!(
            "failed to move extracted hyperd into '{}': {e}",
            dest_dir.display()
        ));
    }

    let exe_path = dest_dir.join(hyperd_executable_name());
    if !exe_path.is_file() {
        return Err(format!(
            "extracted hyperd binary missing at '{}'",
            exe_path.display()
        ));
    }
    Ok(exe_path)
}

fn machine_info(machine_id: Option<&str>) -> MachineInfo {
    let mut sys = System::new_all();
    sys.refresh_all();
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let physical_cpus = System::physical_core_count();
    let cpu_brand = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .unwrap_or_default();
    let os_version = System::os_version().unwrap_or_default();
    // Binary GiB rounded to 0.1 GB, avoiding narrowing `as` casts.
    let total_mib = sys.total_memory() / (1024 * 1024);
    let ram_gb = u32::try_from(total_mib).ok().map(|mib| {
        let gb = f64::from(mib) / 1024.0;
        (gb * 10.0).round() / 10.0
    });
    let hostname = env::var("HOSTNAME")
        .or_else(|_| env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| {
            Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string())
        });
    MachineInfo {
        os: env::consts::OS.to_string(),
        os_version,
        arch: env::consts::ARCH.to_string(),
        cpus,
        physical_cpus,
        cpu_brand,
        ram_gb,
        hostname,
        machine_id: machine_id.map(ToString::to_string),
    }
}

fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    } else {
        sorted[mid]
    }
}

fn geomean(values: &[f64]) -> f64 {
    let pos: Vec<f64> = values.iter().copied().filter(|&v| v > 0.0).collect();
    if pos.is_empty() {
        return 0.0;
    }
    let log_sum: f64 = pos.iter().map(|v| v.ln()).sum();
    let count = f64::from(u32::try_from(pos.len()).unwrap_or(u32::MAX));
    (log_sum / count).exp()
}

#[allow(
    clippy::cast_precision_loss,
    reason = "display-only MiB formatting for database file sizes"
)]
fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_file_with_dirs(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

// ============================================================================
// Loading & Executing
// ============================================================================

fn open_db_connection(
    endpoint: &str,
    db_path_str: &str,
    timeout_secs: u64,
) -> Result<Connection, String> {
    let mut builder = Connection::builder(endpoint)
        .database(db_path_str)
        .create_mode(CreateMode::DoNotCreate);
    if timeout_secs > 0 {
        builder = builder.query_timeout(Duration::from_secs(timeout_secs));
    }
    builder.build().map_err(|e| e.to_string())
}

fn prepare_setup_statements(
    suite: &SuiteConfig,
    eff: &EffectiveRunConfig,
    allow_download: bool,
) -> Result<Vec<String>, String> {
    if !suite.setup.inline_sql.is_empty() {
        return Ok(suite.setup.inline_sql.clone());
    }
    if !suite.setup.create_sql.is_empty() {
        let sql_path = resolve_sql_file(
            &suite.setup.create_sql,
            &suite.setup.create_sql_sha256,
            "create.sql",
            &eff.suite_dir,
            &eff.sql_dir,
            allow_download,
            &suite.meta.license_notice,
        )?;
        let content = fs::read_to_string(&sql_path)
            .map_err(|e| format!("failed to read '{}': {e}", sql_path.display()))?;
        return Ok(split_sql_statements(&content));
    }
    Ok(Vec::new())
}

struct LoadPlan {
    stmts: Vec<String>,
    downloaded_datasets: Vec<PathBuf>,
    data_source: String,
}

fn resolve_dataset_files(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let mut downloaded = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut resolved_dir: Option<PathBuf> = cli.data_dir_override.clone();

    let mut check_single_dir = |file_path: &Path, entry_idx: usize| -> Result<(), String> {
        let abs = fs::canonicalize(file_path)
            .map_err(|e| format!("cannot resolve dataset file '{}': {e}", file_path.display()))?;
        let parent = abs
            .parent()
            .ok_or_else(|| format!("dataset file '{}' has no parent directory", abs.display()))?
            .to_path_buf();
        if let Some(prev) = &resolved_dir {
            if prev != &parent {
                return Err(format!(
                    "[[dataset.files]] entry {entry_idx} ('{}') is in '{}', but previous entries are in '{}'; all files must share one directory because {{data_dir}} expands to a single directory",
                    file_path.display(),
                    parent.display(),
                    prev.display()
                ));
            }
        } else {
            resolved_dir = Some(parent);
        }
        Ok(())
    };

    for (i, df) in suite.dataset.files.iter().enumerate() {
        let fname = resolve_dataset_entry_filename(df)
            .ok_or_else(|| format!("dataset.files[{i}] has no resolvable filename"))?;
        if !seen_names.insert(fname.clone()) {
            return Err(format!(
                "duplicate dataset filename '{fname}' in [[dataset.files]] (entry {i})"
            ));
        }

        if let Some(dir_override) = &cli.data_dir_override {
            let p = dir_override.join(&fname);
            if !p.is_file() {
                return Err(format!(
                    "expected dataset file not found under --data-dir: {}",
                    p.display()
                ));
            }
            if !df.sha256.trim().is_empty() {
                verify_sha256(&p, &df.sha256)?;
            }
            continue;
        }

        if !df.path.is_empty() {
            let raw = Path::new(&df.path);
            let p = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                eff.suite_dir.join(raw)
            };
            if !p.is_file() {
                return Err(format!("dataset file not found: {}", p.display()));
            }
            if !df.sha256.trim().is_empty() {
                verify_sha256(&p, &df.sha256)?;
            }
            check_single_dir(&p, i)?;
            continue;
        }

        let dest = eff.data_dir.join(&fname);
        if dest.is_file() {
            if !df.sha256.trim().is_empty() {
                verify_sha256(&dest, &df.sha256)?;
            }
            check_single_dir(&dest, i)?;
            continue;
        }
        if df.url.is_empty() {
            return Err(format!(
                "dataset file not found: {} (and no url configured)",
                dest.display()
            ));
        }
        if !cli.download {
            return Err(format!(
                "dataset file not yet downloaded: {}\n  Pass --download to fetch it into '{}', or provide --data-dir <DIR>.",
                df.url,
                dest.display()
            ));
        }
        download_file(&df.url, &dest, &df.sha256, &suite.meta.license_notice)?;
        downloaded.push(dest.clone());
        check_single_dir(&dest, i)?;
    }

    Ok((
        resolved_dir.unwrap_or_else(|| eff.data_dir.clone()),
        downloaded,
    ))
}

fn prepare_load_plan(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &EffectiveRunConfig,
) -> Result<LoadPlan, String> {
    if cli.data_override.is_some() && !suite.dataset.files.is_empty() {
        return Err(
            "cannot use --data <FILE> with a multi-file [[dataset.files]] suite; pass --data-dir <DIR> instead"
                .to_string(),
        );
    }
    let raw_stmts = prepare_setup_statements(suite, eff, cli.download)?;
    if raw_stmts.is_empty() {
        if eff.db_path.exists() {
            return Err(format!(
                "reload requested (--force-load / --bench-load) for '{}', but suite config has no setup SQL to rebuild it",
                eff.db_path.display()
            ));
        }
        return Err(format!(
            "database does not exist ('{}') and suite config has no [setup].create_sql or [setup].inline_sql",
            eff.db_path.display()
        ));
    }

    let mut downloaded_datasets = Vec::new();
    let mut dataset_literal: Option<String> = None;
    let data_dir_str: String;

    if !suite.dataset.files.is_empty() {
        let (dir, dl) = resolve_dataset_files(suite, cli, eff)?;
        downloaded_datasets.extend(dl);
        let abs = fs::canonicalize(&dir)
            .map_err(|e| format!("cannot resolve data dir '{}': {e}", dir.display()))?;
        let norm = path_for_hyperd(abs);
        data_dir_str = path_to_str(&norm)?.replace('\'', "''");
    } else if let Some(dir_override) = &cli.data_dir_override {
        let abs = fs::canonicalize(dir_override).map_err(|e| {
            format!(
                "cannot resolve --data-dir '{}': {e}",
                dir_override.display()
            )
        })?;
        let norm = path_for_hyperd(abs);
        data_dir_str = path_to_str(&norm)?.replace('\'', "''");
    } else {
        let needs_dataset = !suite.setup.dataset_placeholder.is_empty()
            || !suite.dataset.url.is_empty()
            || !suite.dataset.path.is_empty()
            || cli.data_override.is_some();
        if needs_dataset {
            let (opt, was_dl) = resolve_dataset_file(suite, cli, eff)?;
            if !suite.setup.dataset_placeholder.is_empty() && opt.is_none() {
                return Err(format!(
                    "setup SQL defines dataset_placeholder '{}', but no dataset path or URL was provided",
                    suite.setup.dataset_placeholder
                ));
            }
            if let Some(p) = opt {
                let abs = fs::canonicalize(&p)
                    .map_err(|e| format!("cannot resolve dataset path '{}': {e}", p.display()))?;
                let normalized = path_for_hyperd(abs);
                dataset_literal = Some(escape_string_literal(path_to_str(&normalized)?));
                if was_dl {
                    downloaded_datasets.push(p);
                }
            }
        }
        // Still allow {data_dir} to resolve to eff.data_dir when referenced in setup SQL.
        let norm = if eff.data_dir.is_dir() {
            path_for_hyperd(
                fs::canonicalize(&eff.data_dir).unwrap_or_else(|_| eff.data_dir.clone()),
            )
        } else {
            path_for_hyperd(eff.data_dir.clone())
        };
        data_dir_str = path_to_str(&norm)?.replace('\'', "''");
    }

    let mut stmts = Vec::with_capacity(raw_stmts.len());
    for stmt in raw_stmts {
        let mut s = stmt;
        if let Some(rows) = eff.rows {
            s = s.replace("{rows}", &rows.to_string());
        }
        s = s.replace("{data_dir}", &data_dir_str);
        if !suite.setup.dataset_placeholder.is_empty()
            && let Some(lit) = &dataset_literal
        {
            s = s.replace(&suite.setup.dataset_placeholder, lit);
        }
        stmts.push(s);
    }

    let data_source = if cli.data_override.is_some() || cli.data_dir_override.is_some() {
        "file".to_string()
    } else if let Some(kind) = suite
        .dataset
        .kind
        .as_deref()
        .filter(|k| !k.eq_ignore_ascii_case("none"))
    {
        kind.to_ascii_lowercase()
    } else if !suite.setup.inline_sql.is_empty() {
        "inline_sql".to_string()
    } else {
        "setup".to_string()
    };

    Ok(LoadPlan {
        stmts,
        downloaded_datasets,
        data_source,
    })
}

fn execute_load_plan(
    hyperd_path: &Path,
    target_db_path: &Path,
    plan: &LoadPlan,
    eff: &EffectiveRunConfig,
    log_dir: &Path,
) -> Result<f64, String> {
    if let Some(parent) = target_db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create db dir: {e}"))?;
    }

    let file_name = target_db_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("suite.hyper");
    let tmp_db_path = path_for_hyperd(
        target_db_path.with_file_name(format!("{file_name}.tmp.{}.hyper", std::process::id())),
    );
    let _ = fs::remove_file(&tmp_db_path);
    let tmp_db_str = path_to_str(&tmp_db_path)?;

    let load_result = (|| -> Result<f64, String> {
        let params = build_hyper_parameters(eff, log_dir);
        let hyper =
            HyperProcess::new(Some(hyperd_path), Some(&params)).map_err(|e| e.to_string())?;
        let endpoint = endpoint_of(&hyper)?;

        let admin = Connection::builder(&endpoint)
            .build()
            .map_err(|e| format!("admin connect failed: {e}"))?;
        let create_db_sql = match eff.compression {
            Compression::Zstd => format!(
                "CREATE DATABASE {} WITH compression=zstd",
                escape_sql_path(tmp_db_str)
            ),
            Compression::Default => format!("CREATE DATABASE {}", escape_sql_path(tmp_db_str)),
        };
        admin
            .execute_command(&create_db_sql)
            .map_err(|e| format!("CREATE DATABASE failed: {e}"))?;
        admin.close().map_err(|e| e.to_string())?;

        let conn = open_db_connection(&endpoint, tmp_db_str, 0)?;

        println!(
            "Loading database {} (compression={}, {} statement(s)) ...",
            target_db_path.display(),
            eff.compression.as_str(),
            plan.stmts.len()
        );
        let t0 = Instant::now();
        for (i, stmt) in plan.stmts.iter().enumerate() {
            conn.execute_command(stmt)
                .map_err(|e| format!("setup statement #{} failed: {e}", i + 1))?;
        }
        let elapsed = t0.elapsed().as_secs_f64();
        conn.close().map_err(|e| e.to_string())?;
        drop(hyper);
        Ok(elapsed)
    })();

    let elapsed = match load_result {
        Ok(e) => e,
        Err(err) => {
            let _ = fs::remove_file(&tmp_db_path);
            return Err(err);
        }
    };

    #[cfg(windows)]
    if target_db_path.exists() {
        fs::remove_file(target_db_path).map_err(|e| format!("failed to replace old db: {e}"))?;
    }
    fs::rename(&tmp_db_path, target_db_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_db_path);
        format!(
            "failed to move temp db into '{}': {e}",
            target_db_path.display()
        )
    })?;

    println!("Loaded in {elapsed:.2}s");
    Ok(elapsed)
}

fn cleanup_downloaded_datasets(suite: &SuiteConfig, paths: &[PathBuf]) {
    if suite.dataset.keep_downloaded {
        return;
    }
    for p in paths {
        println!("Removing downloaded dataset file: {}", p.display());
        let _ = fs::remove_file(p);
    }
}

fn execute_one_pass(
    conn: &Connection,
    sql: &str,
    hash_mode: Option<HashMode>,
) -> Result<(f64, u64, Option<String>), String> {
    let stmts = split_sql_statements(sql);
    if stmts.is_empty() {
        return Err("empty query".to_string());
    }
    if stmts.len() == 1 {
        let t0 = Instant::now();
        let mut rs = conn.execute_query(&stmts[0]).map_err(|e| e.to_string())?;
        let mut n = 0_u64;
        let mut hasher = hash_mode.map(ResultHasher::new);
        loop {
            match rs.next_chunk() {
                Ok(Some(chunk)) => {
                    n = n.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                    if let Some(h) = hasher.as_mut() {
                        for row in &chunk {
                            h.update_row(row);
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        let digest = hasher.map(ResultHasher::finish);
        return Ok((t0.elapsed().as_secs_f64(), n, digest));
    }

    // Multi-statement query (e.g. CREATE TEMP VIEW; SELECT ...; DROP VIEW;).
    let query_idx = stmts.iter().rposition(|s| {
        matches!(
            first_sql_keyword(s).as_str(),
            "SELECT" | "WITH" | "VALUES" | "TABLE" | "EXPLAIN"
        )
    });

    let t0 = Instant::now();
    let Some(q_idx) = query_idx else {
        for s in &stmts {
            conn.execute_command(s).map_err(|e| e.to_string())?;
        }
        return Ok((t0.elapsed().as_secs_f64(), 0, None));
    };

    for s in &stmts[..q_idx] {
        if let Err(e) = conn.execute_command(s) {
            for cleanup in &stmts[q_idx + 1..] {
                if first_sql_keyword(cleanup) == "DROP" {
                    let _ = conn.execute_command(cleanup);
                }
            }
            return Err(e.to_string());
        }
    }

    let query_res = (|| -> Result<(u64, Option<String>), String> {
        let mut rs = conn
            .execute_query(&stmts[q_idx])
            .map_err(|e| e.to_string())?;
        let mut n = 0_u64;
        let mut hasher = hash_mode.map(ResultHasher::new);
        loop {
            match rs.next_chunk() {
                Ok(Some(chunk)) => {
                    n = n.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                    if let Some(h) = hasher.as_mut() {
                        for row in &chunk {
                            h.update_row(row);
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok((n, hasher.map(ResultHasher::finish)))
    })();

    match query_res {
        Ok((n, digest)) => {
            let mut first_err: Option<String> = None;
            for s in &stmts[q_idx + 1..] {
                if first_err.is_none() {
                    if let Err(e) = conn.execute_command(s) {
                        first_err = Some(e.to_string());
                    }
                } else if first_sql_keyword(s) == "DROP" {
                    let _ = conn.execute_command(s);
                }
            }
            if let Some(err) = first_err {
                Err(err)
            } else {
                Ok((t0.elapsed().as_secs_f64(), n, digest))
            }
        }
        Err(err) => {
            for cleanup in &stmts[q_idx + 1..] {
                if first_sql_keyword(cleanup) == "DROP" {
                    let _ = conn.execute_command(cleanup);
                }
            }
            Err(err)
        }
    }
}

fn execute_single_query(
    conn: &Connection,
    display_idx: usize,
    category: Option<String>,
    sql: &str,
    warmup_runs: usize,
    runs: usize,
    hash_mode: Option<HashMode>,
    expectation: Option<&QueryExpectation>,
) -> QueryRecord {
    // Discard warmup runs before starting measured timings.
    for _ in 0..warmup_runs {
        if let Err(err) = execute_one_pass(conn, sql, None) {
            println!("  Q{display_idx:<2} ERROR (warmup): {err}");
            return QueryRecord {
                index: display_idx,
                category,
                cold_secs: 0.0,
                hot_min_secs: 0.0,
                hot_median_secs: 0.0,
                hot_max_secs: None,
                runs_secs: Vec::new(),
                stream_timings: Vec::new(),
                rows_returned: 0,
                result_sha256: None,
                verified: None,
                verification_error: None,
                error: Some(err),
            };
        }
    }

    let mut runs_secs = Vec::with_capacity(runs);
    let mut rows_returned = 0_u64;
    let mut result_sha256: Option<String> = None;
    let mut pass_row_mismatch: Option<String> = None;
    for r in 0..runs {
        let pass_hash = if r == 0 { hash_mode } else { None };
        match execute_one_pass(conn, sql, pass_hash) {
            Ok((elapsed, n, digest)) => {
                runs_secs.push(elapsed);
                if r == 0 {
                    rows_returned = n;
                    result_sha256 = digest;
                } else if n != rows_returned && pass_row_mismatch.is_none() {
                    pass_row_mismatch = Some(format!(
                        "non-deterministic row count across passes: pass 1={rows_returned}, pass {}={n}",
                        r + 1
                    ));
                }
            }
            Err(err) => {
                println!("  Q{display_idx:<2} ERROR: {err}");
                return QueryRecord {
                    index: display_idx,
                    category,
                    cold_secs: 0.0,
                    hot_min_secs: 0.0,
                    hot_median_secs: 0.0,
                    hot_max_secs: None,
                    runs_secs,
                    stream_timings: Vec::new(),
                    rows_returned,
                    result_sha256,
                    verified: None,
                    verification_error: None,
                    error: Some(err),
                };
            }
        }
    }

    let cold = runs_secs[0];
    let hot_slice = if runs_secs.len() > 1 {
        &runs_secs[1..]
    } else {
        &runs_secs[..]
    };
    let hot_min = hot_slice.iter().copied().reduce(f64::min).unwrap_or(cold);
    let hot_max = hot_slice.iter().copied().reduce(f64::max).unwrap_or(cold);
    let hot_median = median(hot_slice);
    let (mut verified, mut verification_error) =
        verify_query_result(rows_returned, result_sha256.as_deref(), expectation);
    if let Some(msg) = pass_row_mismatch {
        verified = Some(false);
        verification_error = Some(match verification_error {
            Some(existing) => format!("{existing}; {msg}"),
            None => msg,
        });
    }
    let verify_suffix = match verified {
        Some(true) => "  [ok]".to_string(),
        Some(false) => format!(
            "  [VERIFY FAIL: {}]",
            verification_error.as_deref().unwrap_or("mismatch")
        ),
        None => String::new(),
    };
    println!(
        "  Q{display_idx:<2}  cold={cold:7.4}s  hot_min={hot_min:7.4}s  hot_med={hot_median:7.4}s  rows={rows_returned}{verify_suffix}"
    );
    QueryRecord {
        index: display_idx,
        category,
        cold_secs: cold,
        hot_min_secs: hot_min,
        hot_median_secs: hot_median,
        hot_max_secs: Some(hot_max),
        runs_secs,
        stream_timings: Vec::new(),
        rows_returned,
        result_sha256,
        verified,
        verification_error,
        error: None,
    }
}

struct StreamSample {
    stream_id: usize,
    iteration: usize,
    display_idx: usize,
    elapsed_secs: f64,
    rows_returned: u64,
    result_sha256: Option<String>,
    error: Option<String>,
}

struct MultiStreamOutcome {
    records: Vec<QueryRecord>,
    row_count: Option<u64>,
    wall_secs: f64,
    queries_per_sec: f64,
    streams_per_hour: Option<f64>,
}

fn run_engine_multistream(
    endpoint: &str,
    db_path_str: &str,
    suite: &SuiteConfig,
    eff: &EffectiveRunConfig,
    selected_queries: &[(usize, String)],
) -> Result<MultiStreamOutcome, String> {
    let connect_gate = SyncGate::new(eff.concurrency);
    let warmup_gate = SyncGate::new(eff.concurrency);
    let wall_start: OnceLock<Instant> = OnceLock::new();

    let worker_results: Vec<Result<Vec<StreamSample>, String>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(eff.concurrency);
        for stream_id in 0..eff.concurrency {
            let connect_gate_ref = &connect_gate;
            let warmup_gate_ref = &warmup_gate;
            let wall_start_ref = &wall_start;
            let order = permute_indices(
                selected_queries.len(),
                stream_id,
                eff.concurrency,
                eff.stream_order,
                eff.stream_seed,
            );
            handles.push(scope.spawn(move || -> Result<Vec<StreamSample>, String> {
                let conn = match open_db_connection(endpoint, db_path_str, eff.timeout_secs) {
                    Ok(c) => c,
                    Err(e) => {
                        connect_gate_ref.abort();
                        return Err(format!("stream {stream_id} failed to connect: {e}"));
                    }
                };
                if !connect_gate_ref.arrive_and_wait(|| {}) {
                    let _ = conn.close();
                    return Err(format!("stream {stream_id} aborted during connect barrier"));
                }

                for _ in 0..eff.warmup_runs {
                    for &qi in &order {
                        let (_, sql) = &selected_queries[qi];
                        if let Err(e) = execute_one_pass(&conn, sql, None) {
                            warmup_gate_ref.abort();
                            let _ = conn.close();
                            return Err(format!("stream {stream_id} warmup error: {e}"));
                        }
                    }
                }
                if !warmup_gate_ref.arrive_and_wait(|| {
                    let _ = wall_start_ref.set(Instant::now());
                }) {
                    let _ = conn.close();
                    return Err(format!("stream {stream_id} aborted during warmup barrier"));
                }

                let mut samples = Vec::with_capacity(eff.runs * order.len());
                for pass in 0..eff.runs {
                    for &qi in &order {
                        let (display_idx, sql) = &selected_queries[qi];
                        let exp = suite.queries.expected.get(&display_idx.to_string());
                        let pass_hash = if stream_id == 0 && pass == 0 {
                            resolved_query_hash_mode(eff, exp)
                        } else {
                            None
                        };
                        match execute_one_pass(&conn, sql, pass_hash) {
                            Ok((elapsed, rows, digest)) => samples.push(StreamSample {
                                stream_id,
                                iteration: pass + 1,
                                display_idx: *display_idx,
                                elapsed_secs: elapsed,
                                rows_returned: rows,
                                result_sha256: digest,
                                error: None,
                            }),
                            Err(err) => samples.push(StreamSample {
                                stream_id,
                                iteration: pass + 1,
                                display_idx: *display_idx,
                                elapsed_secs: 0.0,
                                rows_returned: 0,
                                result_sha256: None,
                                error: Some(err),
                            }),
                        }
                    }
                }
                let _ = conn.close();
                Ok(samples)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("worker thread panicked".to_string()))
            })
            .collect()
    });

    let wall_secs = wall_start.get().map_or(0.0, |t| t.elapsed().as_secs_f64());

    let mut all_samples = Vec::new();
    let mut first_worker_err: Option<String> = None;
    for res in worker_results {
        match res {
            Ok(s) => all_samples.extend(s),
            Err(e) => {
                if first_worker_err.is_none() {
                    first_worker_err = Some(e);
                }
            }
        }
    }
    if let Some(err) = first_worker_err {
        return Err(err);
    }

    let mut by_query: BTreeMap<usize, Vec<StreamSample>> = BTreeMap::new();
    let mut total_ok_execs = 0_usize;
    let mut total_err_execs = 0_usize;
    for s in all_samples {
        if s.error.is_none() {
            total_ok_execs += 1;
        } else {
            total_err_execs += 1;
        }
        by_query.entry(s.display_idx).or_default().push(s);
    }

    let mut records = Vec::with_capacity(selected_queries.len());
    for (display_idx, _) in selected_queries {
        let category = suite
            .queries
            .categories
            .get(&display_idx.to_string())
            .map(|s| s.trim().to_string());
        let exp = suite.queries.expected.get(&display_idx.to_string());
        let mut samples = by_query.remove(display_idx).unwrap_or_default();
        samples.sort_by_key(|s| (s.stream_id, s.iteration));

        let mut runs_secs = Vec::new();
        let mut stream_timings = Vec::with_capacity(samples.len());
        let mut first_err: Option<String> = None;
        let mut first_rows: Option<u64> = None;
        let mut row_mismatch: Option<String> = None;
        let mut result_sha256: Option<String> = None;
        let mut first_pass_secs: Option<f64> = None;

        for s in samples {
            if let Some(err) = s.error {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            }
            if first_pass_secs.is_none() && s.stream_id == 0 && s.iteration == 1 {
                first_pass_secs = Some(s.elapsed_secs);
            }
            if let Some(prev) = first_rows {
                if s.rows_returned != prev && row_mismatch.is_none() {
                    row_mismatch = Some(format!(
                        "cross-stream row count mismatch: stream 0/first={prev}, stream {}={}",
                        s.stream_id, s.rows_returned
                    ));
                }
            } else {
                first_rows = Some(s.rows_returned);
            }
            if result_sha256.is_none() && s.result_sha256.is_some() {
                result_sha256 = s.result_sha256;
            }
            runs_secs.push(s.elapsed_secs);
            stream_timings.push(StreamTiming {
                stream_id: s.stream_id,
                iteration: s.iteration,
                elapsed_secs: s.elapsed_secs,
            });
        }

        if let Some(err) = first_err {
            println!("  Q{display_idx:<2} ERROR (multistream): {err}");
            records.push(QueryRecord {
                index: *display_idx,
                category,
                cold_secs: 0.0,
                hot_min_secs: 0.0,
                hot_median_secs: 0.0,
                hot_max_secs: None,
                runs_secs,
                stream_timings,
                rows_returned: first_rows.unwrap_or(0),
                result_sha256,
                verified: None,
                verification_error: None,
                error: Some(err),
            });
            continue;
        }

        let cold = first_pass_secs
            .or_else(|| runs_secs.first().copied())
            .unwrap_or(0.0);
        let hot_min = runs_secs.iter().copied().reduce(f64::min).unwrap_or(cold);
        let hot_max = runs_secs.iter().copied().reduce(f64::max).unwrap_or(cold);
        let hot_median = median(&runs_secs);
        let rows_returned = first_rows.unwrap_or(0);
        let (mut verified, mut verification_error) =
            verify_query_result(rows_returned, result_sha256.as_deref(), exp);
        if let Some(msg) = row_mismatch {
            verified = Some(false);
            verification_error = Some(match verification_error {
                Some(existing) => format!("{existing}; {msg}"),
                None => msg,
            });
        }
        let verify_suffix = match verified {
            Some(true) => "  [ok]".to_string(),
            Some(false) => format!(
                "  [VERIFY FAIL: {}]",
                verification_error.as_deref().unwrap_or("mismatch")
            ),
            None => String::new(),
        };
        println!(
            "  Q{display_idx:<2}  min={hot_min:7.4}s  med={hot_median:7.4}s  max={hot_max:7.4}s  rows={rows_returned}  (n={}){verify_suffix}",
            runs_secs.len()
        );
        records.push(QueryRecord {
            index: *display_idx,
            category,
            cold_secs: cold,
            hot_min_secs: hot_min,
            hot_median_secs: hot_median,
            hot_max_secs: Some(hot_max),
            runs_secs,
            stream_timings,
            rows_returned,
            result_sha256,
            verified,
            verification_error,
            error: None,
        });
    }

    let qps = if wall_secs > 0.0 {
        let ok_u32 = u32::try_from(total_ok_execs).unwrap_or(u32::MAX);
        f64::from(ok_u32) / wall_secs
    } else {
        0.0
    };
    let streams_per_hour = if total_err_execs == 0 && wall_secs > 0.0 {
        let total_streams = u32::try_from(eff.concurrency.saturating_mul(eff.runs)).unwrap_or(0);
        Some(f64::from(total_streams) * 3600.0 / wall_secs)
    } else {
        None
    };

    // Fetch row_count after measured throughput loop finishes.
    let row_count = if suite.setup.row_count_sql.is_empty() {
        None
    } else {
        let conn = open_db_connection(endpoint, db_path_str, 0)?;
        let rc = query_row_count(&conn, &suite.setup.row_count_sql)?;
        conn.close().map_err(|e| e.to_string())?;
        Some(rc)
    };

    Ok(MultiStreamOutcome {
        records,
        row_count,
        wall_secs,
        queries_per_sec: qps,
        streams_per_hour,
    })
}

fn query_row_count(conn: &Connection, sql: &str) -> Result<u64, String> {
    let mut rs = conn
        .execute_query(sql)
        .map_err(|e| format!("row_count_sql failed: {e}"))?;
    let mut count = 0_u64;
    if let Some(chunk) = rs.next_chunk().map_err(|e| e.to_string())?
        && let Some(row) = chunk.first()
    {
        let v: i64 = row.get(0).unwrap_or(0);
        count = u64::try_from(v).unwrap_or(0);
    }
    Ok(count)
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal helper passing precomputed batch metadata and host info"
)]
fn run_engine(
    label: &str,
    hyperd_path: &Path,
    target_db_path: &Path,
    suite: &SuiteConfig,
    eff: &EffectiveRunConfig,
    batch_id: &str,
    machine: &MachineInfo,
    tags: &[String],
    notes: &str,
    selected_queries: &[(usize, String)],
    load_info: Option<(f64, &str)>,
    log_dir: &Path,
) -> Result<RunRecord, String> {
    let hyperd_version = detect_hyperd_version(hyperd_path);
    let db_path_norm = path_for_hyperd(target_db_path.to_path_buf());
    let db_path_str = path_to_str(&db_path_norm)?;
    let params = build_hyper_parameters(eff, log_dir);
    let (load_secs, compression_str, data_source) = match load_info {
        Some((secs, src)) => (Some(secs), eff.compression.as_str(), src.to_string()),
        None => (None, "existing", "existing_db".to_string()),
    };

    println!("\n=== Engine: {label} ({hyperd_version}) ===");
    println!("    binary: {}", hyperd_path.display());
    println!(
        "    transport: {}, cold_mode: {}, compression: {}, concurrency: {}, order: {}, warmup: {}, runs: {}, timeout: {}",
        transport_as_str(eff.transport),
        eff.cold_mode.as_str(),
        compression_str,
        eff.concurrency,
        eff.stream_order.as_str(),
        eff.warmup_runs,
        eff.runs,
        if eff.timeout_secs == 0 {
            "none".to_string()
        } else {
            format!("{}s", eff.timeout_secs)
        }
    );
    println!(
        "    params: {}",
        if eff.hyperd_params.is_empty() {
            "(none)".to_string()
        } else {
            eff.hyperd_params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );

    let db_size_bytes = fs::metadata(&db_path_norm).map_or(0, |m| m.len());
    let mut records = Vec::with_capacity(selected_queries.len());
    let row_count: Option<u64>;
    let mut throughput_wall_secs: Option<f64> = None;
    let mut queries_per_sec: Option<f64> = None;
    let mut streams_per_hour: Option<f64> = None;

    if eff.concurrency > 1 && !selected_queries.is_empty() {
        println!(
            "    db size: {:.1} MB (multi-stream throughput: {} streams, order={})",
            bytes_to_mib(db_size_bytes),
            eff.concurrency,
            eff.stream_order.as_str()
        );
        let hyper =
            HyperProcess::new(Some(hyperd_path), Some(&params)).map_err(|e| e.to_string())?;
        let endpoint = endpoint_of(&hyper)?;
        let ms = run_engine_multistream(&endpoint, db_path_str, suite, eff, selected_queries)?;
        records = ms.records;
        row_count = ms.row_count;
        throughput_wall_secs = Some(ms.wall_secs);
        queries_per_sec = Some(ms.queries_per_sec);
        streams_per_hour = ms.streams_per_hour;
    } else {
        match eff.cold_mode {
            ColdMode::None => {
                println!("    db size: {:.1} MB", bytes_to_mib(db_size_bytes));
                let hyper = HyperProcess::new(Some(hyperd_path), Some(&params))
                    .map_err(|e| e.to_string())?;
                let endpoint = endpoint_of(&hyper)?;
                let conn = open_db_connection(&endpoint, db_path_str, eff.timeout_secs)?;
                for (display_idx, sql) in selected_queries {
                    let category = suite
                        .queries
                        .categories
                        .get(&display_idx.to_string())
                        .map(|s| s.trim().to_string());
                    let exp = suite.queries.expected.get(&display_idx.to_string());
                    let hm = resolved_query_hash_mode(eff, exp);
                    records.push(execute_single_query(
                        &conn,
                        *display_idx,
                        category,
                        sql,
                        eff.warmup_runs,
                        eff.runs,
                        hm,
                        exp,
                    ));
                }
                // Fetch row_count AFTER the query loop so it never warms the first query.
                row_count = if suite.setup.row_count_sql.is_empty() {
                    None
                } else {
                    Some(query_row_count(&conn, &suite.setup.row_count_sql)?)
                };
                conn.close().map_err(|e| e.to_string())?;
            }
            ColdMode::Restart => {
                println!(
                    "    db size: {:.1} MB (fresh hyperd per query)",
                    bytes_to_mib(db_size_bytes)
                );
                for (display_idx, sql) in selected_queries {
                    let hyper = HyperProcess::new(Some(hyperd_path), Some(&params))
                        .map_err(|e| e.to_string())?;
                    let endpoint = endpoint_of(&hyper)?;
                    let conn = open_db_connection(&endpoint, db_path_str, eff.timeout_secs)?;
                    let category = suite
                        .queries
                        .categories
                        .get(&display_idx.to_string())
                        .map(|s| s.trim().to_string());
                    let exp = suite.queries.expected.get(&display_idx.to_string());
                    let hm = resolved_query_hash_mode(eff, exp);
                    records.push(execute_single_query(
                        &conn,
                        *display_idx,
                        category,
                        sql,
                        eff.warmup_runs,
                        eff.runs,
                        hm,
                        exp,
                    ));
                    conn.close().map_err(|e| e.to_string())?;
                    drop(hyper);
                }
                row_count = if suite.setup.row_count_sql.is_empty() {
                    None
                } else {
                    let hyper = HyperProcess::new(Some(hyperd_path), Some(&params))
                        .map_err(|e| e.to_string())?;
                    let endpoint = endpoint_of(&hyper)?;
                    let conn = open_db_connection(&endpoint, db_path_str, 0)?;
                    let rc = query_row_count(&conn, &suite.setup.row_count_sql)?;
                    conn.close().map_err(|e| e.to_string())?;
                    Some(rc)
                };
            }
        }
    }

    let ok_recs: Vec<&QueryRecord> = records.iter().filter(|q| q.error.is_none()).collect();
    let verify_failed = records.iter().filter(|q| q.verified == Some(false)).count();
    let total_cold: f64 = ok_recs.iter().map(|q| q.cold_secs).sum();
    let total_hot_min: f64 = ok_recs.iter().map(|q| q.hot_min_secs).sum();
    let total_hot_med: f64 = ok_recs.iter().map(|q| q.hot_median_secs).sum();
    let hot_mins: Vec<f64> = ok_recs.iter().map(|q| q.hot_min_secs).collect();
    let summary = SummaryStats {
        total_cold_secs: total_cold,
        total_hot_min_secs: total_hot_min,
        total_hot_median_secs: total_hot_med,
        geomean_hot_min_secs: geomean(&hot_mins),
        passed: ok_recs.len(),
        failed: records.len() - ok_recs.len(),
        verify_failed,
        throughput_wall_secs,
        queries_per_sec,
        streams_per_hour,
    };
    if !records.is_empty() {
        let rows_label =
            row_count.map_or_else(|| "unknown rows".to_string(), |n| format!("{n} rows"));
        let verify_label = if verify_failed > 0 {
            format!(", verify_fail={verify_failed}")
        } else {
            String::new()
        };
        if let (Some(wall), Some(qps)) = (throughput_wall_secs, queries_per_sec) {
            let sph_str = streams_per_hour.map_or_else(|| "—".to_string(), |v| format!("{v:.1}"));
            println!(
                "  THROUGHPUT (concurrency={}, order={}, wall={wall:.3}s): QPS={qps:.2}  streams/hr={sph_str}  ({rows_label}, ok={}, err={}{verify_label})",
                eff.concurrency,
                eff.stream_order.as_str(),
                summary.passed,
                summary.failed
            );
        } else {
            println!(
                "  TOTAL ({rows_label}): cold={:.3}s  hot_min={:.3}s  hot_med={:.3}s  geomean={:.4}s  (ok={}, err={}{verify_label})",
                summary.total_cold_secs,
                summary.total_hot_min_secs,
                summary.total_hot_median_secs,
                summary.geomean_hot_min_secs,
                summary.passed,
                summary.failed
            );
        }
    }

    Ok(RunRecord {
        run_id: String::new(),
        batch_id: batch_id.to_string(),
        suite: suite.meta.suite.clone(),
        category: suite.meta.category.clone(),
        tags: tags.to_vec(),
        notes: notes.to_string(),
        upstream_repo: suite.meta.upstream_repo.clone(),
        upstream_commit: suite.meta.upstream_commit.clone(),
        official_effective: eff.official_effective,
        unofficial_reasons: eff.unofficial_reasons.clone(),
        index_base: eff.index_base,
        label: label.to_string(),
        hyperd_path: hyperd_path.display().to_string(),
        hyperd_version,
        timestamp: Utc::now().to_rfc3339(),
        machine: machine.clone(),
        data_source,
        row_count,
        db_size_bytes,
        api_version: env!("CARGO_PKG_VERSION").to_string(),
        transport: transport_as_str(eff.transport).to_string(),
        cold_mode: eff.cold_mode.as_str().to_string(),
        compression: compression_str.to_string(),
        hyperd_params: eff.hyperd_params.clone(),
        warmup_runs: eff.warmup_runs,
        runs_per_query: eff.runs,
        concurrency: eff.concurrency,
        stream_order: eff.stream_order.as_str().to_string(),
        timeout_secs: eff.timeout_secs,
        load_secs,
        queries: records,
        summary,
    })
}

// ============================================================================
// History Storage & Comparison
// ============================================================================

fn save_run(path: &Path, record: &RunRecord) -> Result<(), String> {
    let json = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    write_file_with_dirs(path, &json)
}

fn build_run_row(rec: &RunRecord) -> Result<RunRow, String> {
    let hyperd_params_json =
        serde_json::to_string(&rec.hyperd_params).map_err(|e| e.to_string())?;
    Ok(RunRow {
        run_id: rec.run_id.clone(),
        batch_id: rec.batch_id.clone(),
        timestamp: rec.timestamp.clone(),
        suite: rec.suite.clone(),
        category: rec.category.clone(),
        tags: rec.tags.join(","),
        notes: rec.notes.clone(),
        official_effective: rec.official_effective,
        unofficial_reasons: rec.unofficial_reasons.join("; "),
        label: rec.label.clone(),
        hyperd_version: rec.hyperd_version.clone(),
        api_version: rec.api_version.clone(),
        os: rec.machine.os.clone(),
        os_version: rec.machine.os_version.clone(),
        arch: rec.machine.arch.clone(),
        cpus: rec.machine.cpus,
        physical_cpus: rec.machine.physical_cpus,
        cpu_brand: rec.machine.cpu_brand.clone(),
        ram_gb: rec.machine.ram_gb,
        hostname: rec.machine.hostname.clone(),
        machine_id: rec.machine.machine_id.clone(),
        data_source: rec.data_source.clone(),
        row_count: rec.row_count,
        db_size_bytes: rec.db_size_bytes,
        transport: rec.transport.clone(),
        cold_mode: rec.cold_mode.clone(),
        compression: rec.compression.clone(),
        warmup_runs: rec.warmup_runs,
        runs_per_query: rec.runs_per_query,
        concurrency: rec.concurrency,
        stream_order: rec.stream_order.clone(),
        timeout_secs: rec.timeout_secs,
        load_secs: rec.load_secs,
        throughput_wall_secs: rec.summary.throughput_wall_secs,
        queries_per_sec: rec.summary.queries_per_sec,
        streams_per_hour: rec.summary.streams_per_hour,
        total_cold_secs: rec.summary.total_cold_secs,
        total_hot_min_secs: rec.summary.total_hot_min_secs,
        total_hot_median_secs: rec.summary.total_hot_median_secs,
        geomean_hot_min_secs: rec.summary.geomean_hot_min_secs,
        passed: rec.summary.passed,
        failed: rec.summary.failed,
        verify_failed: rec.summary.verify_failed,
        hyperd_params_json,
    })
}

fn derived_hot_max(q: &QueryRecord) -> Option<f64> {
    if q.hot_max_secs.is_some() {
        return q.hot_max_secs;
    }
    if q.error.is_some() || q.runs_secs.is_empty() {
        return None;
    }
    let slice = if q.runs_secs.len() > 1 {
        &q.runs_secs[1..]
    } else {
        &q.runs_secs[..]
    };
    slice.iter().copied().reduce(f64::max)
}

fn build_query_result_rows(rec: &RunRecord) -> Vec<QueryResultRow> {
    rec.queries
        .iter()
        .map(|q| QueryResultRow {
            run_id: rec.run_id.clone(),
            batch_id: rec.batch_id.clone(),
            timestamp: rec.timestamp.clone(),
            suite: rec.suite.clone(),
            label: rec.label.clone(),
            hyperd_version: rec.hyperd_version.clone(),
            hostname: rec.machine.hostname.clone(),
            machine_id: rec.machine.machine_id.clone(),
            query_index: q.index,
            query_label: format!("Q{}", q.index),
            query_category: q.category.clone(),
            cold_secs: q.cold_secs,
            hot_min_secs: q.hot_min_secs,
            hot_median_secs: q.hot_median_secs,
            hot_max_secs: derived_hot_max(q),
            rows_returned: q.rows_returned,
            result_sha256: q.result_sha256.clone(),
            verified: q.verified,
            verification_error: q.verification_error.clone(),
            error: q.error.clone(),
        })
        .collect()
}

fn build_query_iteration_rows(rec: &RunRecord) -> Vec<QueryIterationRow> {
    let mut rows = Vec::new();
    for q in &rec.queries {
        let query_label = format!("Q{}", q.index);
        if q.stream_timings.is_empty() {
            for (idx, &elapsed) in q.runs_secs.iter().enumerate() {
                rows.push(QueryIterationRow {
                    run_id: rec.run_id.clone(),
                    batch_id: rec.batch_id.clone(),
                    suite: rec.suite.clone(),
                    label: rec.label.clone(),
                    hyperd_version: rec.hyperd_version.clone(),
                    query_index: q.index,
                    query_label: query_label.clone(),
                    query_category: q.category.clone(),
                    stream_id: 0,
                    iteration: idx + 1,
                    is_cold: idx == 0,
                    elapsed_secs: elapsed,
                });
            }
        } else {
            for st in &q.stream_timings {
                rows.push(QueryIterationRow {
                    run_id: rec.run_id.clone(),
                    batch_id: rec.batch_id.clone(),
                    suite: rec.suite.clone(),
                    label: rec.label.clone(),
                    hyperd_version: rec.hyperd_version.clone(),
                    query_index: q.index,
                    query_label: query_label.clone(),
                    query_category: q.category.clone(),
                    stream_id: st.stream_id,
                    iteration: st.iteration,
                    is_cold: st.iteration == 1,
                    elapsed_secs: st.elapsed_secs,
                });
            }
        }
    }
    rows
}

fn append_jsonl_lines<T: Serialize>(path: &Path, rows: &[T]) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut buf = String::new();
    for row in rows {
        let line = serde_json::to_string(row).map_err(|e| e.to_string())?;
        buf.push_str(&line);
        buf.push('\n');
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("failed to open '{}' for append: {e}", path.display()))?;
    file.write_all(buf.as_bytes())
        .map_err(|e| format!("failed to append '{}': {e}", path.display()))
}

fn write_jsonl_atomic<T: Serialize>(path: &Path, rows: &[T]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
    let mut buf = String::new();
    for row in rows {
        let line = serde_json::to_string(row).map_err(|e| e.to_string())?;
        buf.push_str(&line);
        buf.push('\n');
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("table.jsonl");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("failed to create temp file '{}': {e}", tmp_path.display()))?;
        f.write_all(buf.as_bytes())
            .map_err(|e| format!("failed to write temp file '{}': {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to sync temp file '{}': {e}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path)
            .map_err(|e| format!("failed to replace '{}': {e}", path.display()))?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to move temp file into '{}': {e}", path.display())
    })
}

fn rebuild_history_tables(history_dir: &Path) -> Result<(usize, usize, usize), String> {
    fs::create_dir_all(history_dir).map_err(|e| format!("failed to create history dir: {e}"))?;
    let runs = load_all_history(history_dir);
    let mut run_rows = Vec::with_capacity(runs.len());
    let mut query_rows = Vec::new();
    let mut iter_rows = Vec::new();
    for (_, rec) in &runs {
        run_rows.push(build_run_row(rec)?);
        query_rows.extend(build_query_result_rows(rec));
        iter_rows.extend(build_query_iteration_rows(rec));
    }
    write_jsonl_atomic(&history_dir.join(RUNS_JSONL), &run_rows)?;
    write_jsonl_atomic(&history_dir.join(QUERY_RESULTS_JSONL), &query_rows)?;
    write_jsonl_atomic(&history_dir.join(QUERY_ITERATIONS_JSONL), &iter_rows)?;
    Ok((run_rows.len(), query_rows.len(), iter_rows.len()))
}

fn save_to_history(history_dir: &Path, record: &mut RunRecord) -> Result<PathBuf, String> {
    fs::create_dir_all(history_dir).map_err(|e| format!("failed to create history dir: {e}"))?;
    let ts = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let stem = format!("{ts}-{}", sanitize_filename(&record.label));

    let mut suffix = 0_u32;
    let saved_path = loop {
        let name = if suffix == 0 {
            format!("{stem}.json")
        } else {
            format!("{stem}-{suffix}.json")
        };
        let path = history_dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                record.run_id = run_id_from_path(&path);
                let json = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
                file.write_all(json.as_bytes())
                    .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
                break path;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix += 1;
            }
            Err(e) => {
                return Err(format!("failed to create '{}': {e}", path.display()));
            }
        }
    };

    let runs_path = history_dir.join(RUNS_JSONL);
    let queries_path = history_dir.join(QUERY_RESULTS_JSONL);
    let iters_path = history_dir.join(QUERY_ITERATIONS_JSONL);
    if !runs_path.is_file() || !queries_path.is_file() || !iters_path.is_file() {
        rebuild_history_tables(history_dir)?;
    } else {
        append_jsonl_lines(&runs_path, &[build_run_row(record)?])?;
        append_jsonl_lines(&queries_path, &build_query_result_rows(record))?;
        append_jsonl_lines(&iters_path, &build_query_iteration_rows(record))?;
    }

    Ok(saved_path)
}

fn load_all_history(history_dir: &Path) -> Vec<(PathBuf, RunRecord)> {
    let Ok(entries) = fs::read_dir(history_dir) else {
        return Vec::new();
    };
    let mut runs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(mut rec) = serde_json::from_str::<RunRecord>(&text)
        {
            if rec.run_id.is_empty() {
                rec.run_id = run_id_from_path(&path);
            }
            runs.push((path, rec));
        }
    }
    runs.sort_by(|a, b| a.1.timestamp.cmp(&b.1.timestamp));
    runs
}

fn run_id_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_string()
}

fn resolve_baseline(history_dir: &Path, target: &str) -> Result<(String, RunRecord), String> {
    if target.is_empty() {
        return Err("empty baseline target".to_string());
    }
    let p = Path::new(target);
    if p.is_file() {
        let text = fs::read_to_string(p).map_err(|e| format!("failed to read {target}: {e}"))?;
        let rec: RunRecord =
            serde_json::from_str(&text).map_err(|e| format!("invalid JSON in {target}: {e}"))?;
        return Ok((run_id_from_path(p), rec));
    }
    let runs = load_all_history(history_dir);
    if target == "latest" {
        return runs
            .into_iter()
            .next_back()
            .map(|(path, r)| (run_id_from_path(&path), r))
            .ok_or_else(|| format!("no saved runs found in {}", history_dir.display()));
    }
    // Strict priority: exact id -> exact label -> version substring.
    if let Some((path, r)) = runs
        .iter()
        .rev()
        .find(|(path, _)| path.file_stem().and_then(|s| s.to_str()) == Some(target))
    {
        return Ok((run_id_from_path(path), r.clone()));
    }
    if let Some((path, r)) = runs.iter().rev().find(|(_, r)| r.label == target) {
        return Ok((run_id_from_path(path), r.clone()));
    }
    if let Some((path, r)) = runs
        .iter()
        .rev()
        .find(|(_, r)| r.hyperd_version.contains(target))
    {
        return Ok((run_id_from_path(path), r.clone()));
    }
    Err(format!(
        "no saved run matching '{target}' in {}",
        history_dir.display()
    ))
}

fn list_runs(history_dir: &Path) {
    let runs = load_all_history(history_dir);
    if runs.is_empty() {
        println!("No saved runs in {}", history_dir.display());
        return;
    }
    println!("Saved runs in {}:\n", history_dir.display());
    println!(
        "{:<20} {:<30} {:<16} {:<26} {:<11} {:<9} {:>10} {:>8} {:>10} {:>10}",
        "TIMESTAMP",
        "ID",
        "LABEL",
        "HYPERD",
        "DATA",
        "COLD_MODE",
        "ROWS",
        "LOAD",
        "HOT_MIN",
        "GEOMEAN"
    );
    for (path, r) in runs {
        let ts: String = r.timestamp.chars().take(19).collect();
        let id = run_id_from_path(&path);
        let label = first_line(&r.label);
        let version = first_line(&r.hyperd_version);
        let cold_mode = if r.cold_mode.is_empty() {
            "none"
        } else {
            &r.cold_mode
        };
        let rows_str = r
            .row_count
            .map_or_else(|| "—".to_string(), |n| n.to_string());
        let load_str = r
            .load_secs
            .map_or_else(|| "—".to_string(), |s| format!("{s:.2}s"));
        let (hot_min_str, geomean_str) = if r.queries.is_empty() {
            ("—".to_string(), "—".to_string())
        } else {
            (
                format!("{:.3}s", r.summary.total_hot_min_secs),
                format!("{:.4}s", r.summary.geomean_hot_min_secs),
            )
        };
        println!(
            "{ts:<20} {id:<30} {label:<16} {version:<26} {:<11} {cold_mode:<9} {rows_str:>10} {load_str:>8} {hot_min_str:>10} {geomean_str:>10}",
            r.data_source,
        );
    }
}

fn format_single_summary_markdown(rec: &RunRecord) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "| Query | {} cold (s) | {} hot_min (s) | {} hot_med (s) | rows |",
        first_line(&rec.label),
        first_line(&rec.label),
        first_line(&rec.label)
    );
    out.push_str("|---|---:|---:|---:|---:|\n");
    for q in &rec.queries {
        if q.error.is_some() {
            let _ = writeln!(out, "| Q{} | ERR | ERR | ERR | — |", q.index);
        } else {
            let _ = writeln!(
                out,
                "| Q{} | {:.4} | {:.4} | {:.4} | {} |",
                q.index, q.cold_secs, q.hot_min_secs, q.hot_median_secs, q.rows_returned
            );
        }
    }
    if let Some(load_secs) = rec.load_secs {
        let _ = writeln!(out, "| **LOAD** | **{load_secs:.3}** | — | — | — |");
    }
    if let (Some(wall), Some(qps)) = (
        rec.summary.throughput_wall_secs,
        rec.summary.queries_per_sec,
    ) {
        let _ = writeln!(
            out,
            "| **THROUGHPUT WALL (s)** | **{wall:.3}** | — | — | — |"
        );
        let _ = writeln!(out, "| **QPS (queries/s)** | **{qps:.2}** | — | — | — |");
    }
    if !rec.queries.is_empty() {
        let _ = writeln!(
            out,
            "| **TOTAL** | **{:.3}** | **{:.3}** | **{:.3}** | {} ok / {} err |",
            rec.summary.total_cold_secs,
            rec.summary.total_hot_min_secs,
            rec.summary.total_hot_median_secs,
            rec.summary.passed,
            rec.summary.failed
        );
    }
    out
}

fn format_comparison_markdown(baseline: &RunRecord, others: &[&RunRecord]) -> String {
    let mut all_qids = BTreeSet::new();
    for q in &baseline.queries {
        all_qids.insert(q.index);
    }
    for o in others {
        for q in &o.queries {
            all_qids.insert(q.index);
        }
    }

    let mut out = String::new();
    let _ = write!(out, "| Query | {} (s) |", first_line(&baseline.label));
    for o in others {
        let _ = write!(
            out,
            " {} (s) | Δ vs {} |",
            first_line(&o.label),
            first_line(&baseline.label)
        );
    }
    out.push('\n');
    out.push_str("|---|---:|");
    for _ in others {
        out.push_str("---:|---:|");
    }
    out.push('\n');

    let mut common_qids = Vec::new();
    for qid in &all_qids {
        let bq = baseline.queries.iter().find(|q| q.index == *qid);
        let bq_ok = bq.is_some_and(|q| q.error.is_none());
        let all_ok = bq_ok
            && others.iter().all(|o| {
                o.queries
                    .iter()
                    .find(|q| q.index == *qid)
                    .is_some_and(|q| q.error.is_none())
            });
        if all_ok {
            common_qids.push(*qid);
        }

        let base_cell = match bq {
            None => "—".to_string(),
            Some(q) if q.error.is_some() => "ERR".to_string(),
            Some(q) => format!("{:.4}", q.hot_min_secs),
        };
        let _ = write!(out, "| Q{qid} | {base_cell} |");

        for o in others {
            let oq = o.queries.iter().find(|q| q.index == *qid);
            match oq {
                None => out.push_str(" — | — |"),
                Some(q) if q.error.is_some() => out.push_str(" ERR | — |"),
                Some(q) => {
                    let delta_cell = if let Some(b) = bq
                        && b.error.is_none()
                        && b.hot_min_secs > 0.0
                    {
                        let pct = (q.hot_min_secs - b.hot_min_secs) / b.hot_min_secs * 100.0;
                        let marker = if pct >= 5.0 {
                            " (slower)"
                        } else if pct <= -5.0 {
                            " (faster)"
                        } else {
                            ""
                        };
                        let row_note = if q.rows_returned == b.rows_returned {
                            String::new()
                        } else {
                            format!(" [rows: {}!={}]", b.rows_returned, q.rows_returned)
                        };
                        format!("{pct:+.1}%{marker}{row_note}")
                    } else {
                        "—".to_string()
                    };
                    let _ = write!(out, " {:.4} | {delta_cell} |", q.hot_min_secs);
                }
            }
        }
        out.push('\n');
    }

    if baseline.load_secs.is_some() || others.iter().any(|o| o.load_secs.is_some()) {
        let b_cell = baseline
            .load_secs
            .map_or_else(|| "—".to_string(), |v| format!("**{v:.3}**"));
        let _ = write!(out, "| **LOAD (s)** | {b_cell} |");
        for o in others {
            match (baseline.load_secs, o.load_secs) {
                (Some(b), Some(v)) if b > 0.0 => {
                    let pct = (v - b) / b * 100.0;
                    let marker = if pct >= 5.0 {
                        " (slower)"
                    } else if pct <= -5.0 {
                        " (faster)"
                    } else {
                        ""
                    };
                    let _ = write!(out, " **{v:.3}** | **{pct:+.1}%{marker}** |");
                }
                (_, Some(v)) => {
                    let _ = write!(out, " **{v:.3}** | — |");
                }
                _ => out.push_str(" — | — |"),
            }
        }
        out.push('\n');
    }

    if baseline.summary.throughput_wall_secs.is_some()
        || others
            .iter()
            .any(|o| o.summary.throughput_wall_secs.is_some())
    {
        let b_cell = baseline
            .summary
            .throughput_wall_secs
            .map_or_else(|| "—".to_string(), |v| format!("**{v:.3}**"));
        let _ = write!(out, "| **THROUGHPUT WALL (s)** | {b_cell} |");
        for o in others {
            match (
                baseline.summary.throughput_wall_secs,
                o.summary.throughput_wall_secs,
            ) {
                (Some(b), Some(v)) if b > 0.0 => {
                    let pct = (v - b) / b * 100.0;
                    let marker = if pct >= 5.0 {
                        " (slower)"
                    } else if pct <= -5.0 {
                        " (faster)"
                    } else {
                        ""
                    };
                    let _ = write!(out, " **{v:.3}** | **{pct:+.1}%{marker}** |");
                }
                (_, Some(v)) => {
                    let _ = write!(out, " **{v:.3}** | — |");
                }
                _ => out.push_str(" — | — |"),
            }
        }
        out.push('\n');
    }

    if baseline.summary.queries_per_sec.is_some()
        || others.iter().any(|o| o.summary.queries_per_sec.is_some())
    {
        let b_cell = baseline
            .summary
            .queries_per_sec
            .map_or_else(|| "—".to_string(), |v| format!("**{v:.2}**"));
        let _ = write!(out, "| **QPS (queries/s)** | {b_cell} |");
        for o in others {
            match (baseline.summary.queries_per_sec, o.summary.queries_per_sec) {
                (Some(b), Some(v)) if b > 0.0 => {
                    let pct = (v - b) / b * 100.0;
                    let marker = if pct >= 5.0 {
                        " (faster)"
                    } else if pct <= -5.0 {
                        " (slower)"
                    } else {
                        ""
                    };
                    let _ = write!(out, " **{v:.2}** | **{pct:+.1}%{marker}** |");
                }
                (_, Some(v)) => {
                    let _ = write!(out, " **{v:.2}** | — |");
                }
                _ => out.push_str(" — | — |"),
            }
        }
        out.push('\n');
    }

    if !all_qids.is_empty() {
        let total_label = if common_qids.len() == all_qids.len() {
            "TOTAL (hot_min)".to_string()
        } else {
            format!(
                "TOTAL (common {}/{} passing)",
                common_qids.len(),
                all_qids.len()
            )
        };
        let base_total: f64 = baseline
            .queries
            .iter()
            .filter(|q| common_qids.contains(&q.index))
            .map(|q| q.hot_min_secs)
            .sum();
        let _ = write!(out, "| **{total_label}** | **{base_total:.3}** |");
        for o in others {
            let other_total: f64 = o
                .queries
                .iter()
                .filter(|q| common_qids.contains(&q.index))
                .map(|q| q.hot_min_secs)
                .sum();
            if base_total > 0.0 && !common_qids.is_empty() {
                let pct = (other_total - base_total) / base_total * 100.0;
                let _ = write!(out, " **{other_total:.3}** | **{pct:+.1}%** |");
            } else {
                let _ = write!(out, " **{other_total:.3}** | — |");
            }
        }
        out.push('\n');
    }
    out
}

fn sources_compatible(a: &RunRecord, b: &RunRecord) -> bool {
    if a.data_source == b.data_source {
        return true;
    }
    (a.data_source == "existing_db" || b.data_source == "existing_db")
        && a.row_count == b.row_count
        && a.db_size_bytes == b.db_size_bytes
}

fn print_comparison(
    baseline_id: Option<&str>,
    baseline: &RunRecord,
    other_ids: &[Option<&str>],
    others: &[&RunRecord],
) {
    println!("\n=== Comparison (hot_min_secs; negative Δ = faster) ===");
    println!(
        "    baseline: {} (id={}, ts={})",
        first_line(&baseline.label),
        baseline_id.unwrap_or("current"),
        baseline.timestamp.chars().take(19).collect::<String>()
    );
    for (i, o) in others.iter().enumerate() {
        let oid = other_ids.get(i).copied().flatten().unwrap_or("current");
        println!(
            "    compare:  {} (id={}, ts={})",
            first_line(&o.label),
            oid,
            o.timestamp.chars().take(19).collect::<String>()
        );
    }

    if baseline.summary.failed > 0 {
        eprintln!(
            "WARNING: baseline '{}' has {} failed quer{}",
            first_line(&baseline.label),
            baseline.summary.failed,
            if baseline.summary.failed == 1 {
                "y"
            } else {
                "ies"
            }
        );
    }
    let base_indices: BTreeSet<usize> = baseline.queries.iter().map(|q| q.index).collect();
    for o in others {
        if o.summary.failed > 0 {
            eprintln!(
                "WARNING: candidate '{}' has {} failed quer{}",
                first_line(&o.label),
                o.summary.failed,
                if o.summary.failed == 1 { "y" } else { "ies" }
            );
        }
        if !baseline.suite.is_empty() && !o.suite.is_empty() && baseline.suite != o.suite {
            eprintln!(
                "WARNING: suite mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.suite,
                first_line(&o.label),
                o.suite
            );
        }
        if o.index_base != baseline.index_base {
            eprintln!(
                "WARNING: index_base mismatch: {}={} vs {}={} (Q<n> numbers may refer to different queries)",
                first_line(&baseline.label),
                baseline.index_base,
                first_line(&o.label),
                o.index_base
            );
        }
        if o.row_count != baseline.row_count {
            eprintln!(
                "WARNING: row count mismatch: {}={:?} vs {}={:?}",
                first_line(&baseline.label),
                baseline.row_count,
                first_line(&o.label),
                o.row_count
            );
        }
        if !sources_compatible(baseline, o) {
            eprintln!(
                "WARNING: data source mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.data_source,
                first_line(&o.label),
                o.data_source
            );
        }
        if o.warmup_runs != baseline.warmup_runs {
            eprintln!(
                "WARNING: warmup_runs mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.warmup_runs,
                first_line(&o.label),
                o.warmup_runs
            );
        }
        if o.runs_per_query != baseline.runs_per_query {
            eprintln!(
                "WARNING: runs/query mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.runs_per_query,
                first_line(&o.label),
                o.runs_per_query
            );
        }
        if o.transport != baseline.transport {
            eprintln!(
                "WARNING: transport mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.transport,
                first_line(&o.label),
                o.transport
            );
        }
        if o.cold_mode != baseline.cold_mode {
            eprintln!(
                "WARNING: cold_mode mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.cold_mode,
                first_line(&o.label),
                o.cold_mode
            );
        }
        if o.concurrency != baseline.concurrency {
            eprintln!(
                "WARNING: concurrency mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.concurrency,
                first_line(&o.label),
                o.concurrency
            );
        }
        if o.compression != "existing"
            && baseline.compression != "existing"
            && o.compression != baseline.compression
        {
            eprintln!(
                "WARNING: compression mismatch: {}={} vs {}={}",
                first_line(&baseline.label),
                baseline.compression,
                first_line(&o.label),
                o.compression
            );
        }
        if o.hyperd_params != baseline.hyperd_params {
            eprintln!(
                "WARNING: hyperd_params mismatch: {}={:?} vs {}={:?}",
                first_line(&baseline.label),
                baseline.hyperd_params,
                first_line(&o.label),
                o.hyperd_params
            );
        }
        if o.machine != baseline.machine {
            eprintln!(
                "WARNING: machine mismatch: {}={:?} vs {}={:?}",
                first_line(&baseline.label),
                baseline.machine,
                first_line(&o.label),
                o.machine
            );
        }
        let cand_query_indices: BTreeSet<usize> = o.queries.iter().map(|q| q.index).collect();
        if cand_query_indices != base_indices {
            eprintln!(
                "WARNING: query set mismatch: {}={:?} vs {}={:?}",
                first_line(&baseline.label),
                base_indices,
                first_line(&o.label),
                cand_query_indices
            );
        }
        for bq in &baseline.queries {
            if let Some(oq) = o.queries.iter().find(|q| q.index == bq.index)
                && bq.error.is_none()
                && oq.error.is_none()
            {
                if oq.rows_returned != bq.rows_returned {
                    eprintln!(
                        "WARNING: Q{} row count mismatch: {}={} vs {}={}",
                        bq.index,
                        first_line(&baseline.label),
                        bq.rows_returned,
                        first_line(&o.label),
                        oq.rows_returned
                    );
                }
                if let (Some(bh), Some(oh)) = (&bq.result_sha256, &oq.result_sha256)
                    && !bh.eq_ignore_ascii_case(oh)
                {
                    eprintln!(
                        "WARNING: Q{} result SHA-256 mismatch: {}={bh} vs {}={oh}",
                        bq.index,
                        first_line(&baseline.label),
                        first_line(&o.label)
                    );
                }
            }
        }
    }
    print!("{}", format_comparison_markdown(baseline, others));
}

// ============================================================================
// Effective Config & Main
// ============================================================================

fn resolve_effective_config(
    config_path: &Path,
    suite: &SuiteConfig,
    cli: &CliArgs,
) -> Result<EffectiveRunConfig, String> {
    let suite_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let work_dir = cli.work_dir.clone().unwrap_or_else(|| suite_dir.clone());
    let sql_dir = work_dir.join("sql");
    let data_dir = work_dir.join("data");
    let history_dir = cli
        .history_dir_override
        .clone()
        .unwrap_or_else(|| work_dir.join("runs"));

    let db_path = if let Some(db) = &cli.db_override {
        db.clone()
    } else if !suite.dataset.db_filename.is_empty() {
        data_dir.join(&suite.dataset.db_filename)
    } else {
        data_dir.join(format!("{}.hyper", sanitize_filename(&suite.meta.suite)))
    };

    let transport = match cli.transport_override {
        Some(t) => t,
        None => match &suite.hyper.transport {
            Some(s) => parse_transport(s)?,
            None => TransportMode::Tcp,
        },
    };
    let cold_mode = match cli.cold_mode_override {
        Some(c) => c,
        None => match &suite.hyper.cold_mode {
            Some(s) => ColdMode::parse(s)?,
            None => ColdMode::None,
        },
    };
    let compression = match cli.compression_override {
        Some(c) => c,
        None => match &suite.hyper.compression {
            Some(s) => Compression::parse(s)?,
            None => Compression::Zstd,
        },
    };

    let mut hyperd_params = BTreeMap::new();
    for (k, v) in &suite.hyper.params {
        hyperd_params.insert(k.trim().replace('-', "_"), v.clone());
    }
    for (k, v) in &cli.extra_params {
        hyperd_params.insert(k.clone(), v.clone());
    }

    let mut unofficial_reasons = Vec::new();
    if !suite.meta.official {
        unofficial_reasons.push("suite marked official=false".to_string());
    }
    if !cli.extra_params.is_empty() {
        unofficial_reasons.push("CLI --param override".to_string());
    }
    if cli.rows_override.is_some() {
        unofficial_reasons.push("CLI --rows override".to_string());
    }
    if cli.data_override.is_some() {
        unofficial_reasons.push("CLI --data override".to_string());
    }
    if cli.data_dir_override.is_some() {
        unofficial_reasons.push("CLI --data-dir override".to_string());
    }
    if cli.db_override.is_some() {
        unofficial_reasons.push("CLI --db override".to_string());
    }
    let concurrency = cli
        .concurrency_override
        .unwrap_or(suite.queries.concurrency);
    if concurrency == 0 {
        return Err("concurrency must be >= 1".to_string());
    }
    if concurrency > 1 && cold_mode == ColdMode::Restart {
        return Err("--concurrency > 1 cannot be combined with --cold-mode restart".to_string());
    }
    if cli
        .concurrency_override
        .is_some_and(|c| c != suite.queries.concurrency)
    {
        unofficial_reasons.push("CLI --concurrency override".to_string());
    }
    let stream_order = if let Some(order) = cli.stream_order_override {
        order
    } else if let Some(s) = &suite.queries.stream_order {
        StreamOrder::parse(s)?
    } else if concurrency > 1 {
        StreamOrder::Rotated
    } else {
        StreamOrder::Sequential
    };
    let stream_seed = cli
        .stream_seed_override
        .or(suite.queries.stream_seed)
        .unwrap_or(42);
    let hash_mode = if let Some(hm) = cli.verify_mode_override {
        hm
    } else if let Some(s) = &suite.queries.hash_mode {
        HashMode::parse(s)?
    } else {
        HashMode::Unordered
    };

    Ok(EffectiveRunConfig {
        suite_dir,
        work_dir,
        history_dir,
        sql_dir,
        data_dir,
        db_path,
        transport,
        cold_mode,
        compression,
        hyperd_params,
        rows: cli.rows_override.or(suite.setup.rows),
        index_base: suite.queries.index_base,
        warmup_runs: cli.warmup_override.unwrap_or(suite.queries.warmup_runs),
        runs: cli.runs_override.unwrap_or(suite.queries.runs),
        concurrency,
        stream_order,
        stream_seed,
        verify: cli.verify,
        hash_mode,
        strict_verify: cli.strict_verify,
        timeout_secs: cli.timeout_override.unwrap_or(suite.queries.timeout_secs),
        benchmark_load: !cli.skip_load && (cli.bench_load || suite.setup.benchmark_load),
        official_effective: unofficial_reasons.is_empty(),
        unofficial_reasons,
    })
}

fn unique_query_cache_name(
    spec: &str,
    display_idx: usize,
    used_names: &mut BTreeSet<String>,
) -> String {
    if is_url(spec) {
        let base = url_basename(spec);
        if used_names.insert(base.clone()) {
            return base;
        }
    }
    let primary = format!("q{display_idx}.sql");
    if used_names.insert(primary.clone()) {
        return primary;
    }
    let mut n = 2_usize;
    loop {
        let candidate = format!("q{display_idx}_{n}.sql");
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn load_selected_queries(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &mut EffectiveRunConfig,
) -> Result<Vec<(usize, String)>, String> {
    let all_queries = if !suite.queries.inline.is_empty() {
        suite.queries.inline.clone()
    } else if !suite.queries.files.is_empty() {
        let mut qs = Vec::with_capacity(suite.queries.files.len());
        let mut used_names = BTreeSet::new();
        for (i, spec) in suite.queries.files.iter().enumerate() {
            let expected_sha = suite.queries.files_sha256.get(i).map_or("", String::as_str);
            let default_name = unique_query_cache_name(spec, eff.index_base + i, &mut used_names);
            let qpath = resolve_sql_file(
                spec,
                expected_sha,
                &default_name,
                &eff.suite_dir,
                &eff.sql_dir,
                cli.download,
                &suite.meta.license_notice,
            )?;
            let content = fs::read_to_string(&qpath)
                .map_err(|e| format!("failed to read '{}': {e}", qpath.display()))?;
            let trimmed = content.trim();
            if trimmed.is_empty() {
                return Err(format!("query file is empty: {}", qpath.display()));
            }
            qs.push(trimmed.to_string());
        }
        qs
    } else {
        let qpath = resolve_sql_file(
            &suite.queries.source,
            &suite.queries.source_sha256,
            "queries.sql",
            &eff.suite_dir,
            &eff.sql_dir,
            cli.download,
            &suite.meta.license_notice,
        )?;
        let content = fs::read_to_string(&qpath)
            .map_err(|e| format!("failed to read '{}': {e}", qpath.display()))?;
        let use_semicolon = suite
            .queries
            .format
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case("semicolon"));
        if use_semicolon {
            split_sql_statements(&content)
        } else {
            parse_queries_text(&content)
        }
    };
    if all_queries.is_empty() {
        return Err("loaded query list is empty".to_string());
    }

    let max_query_num = eff.index_base + all_queries.len() - 1;
    for k in suite.queries.categories.keys() {
        if let Ok(num) = k.parse::<usize>()
            && num > max_query_num
        {
            return Err(format!(
                "[queries.categories] key {num} out of bounds ({}..={max_query_num})",
                eff.index_base
            ));
        }
    }
    for k in suite.queries.expected.keys() {
        if let Ok(num) = k.parse::<usize>()
            && num > max_query_num
        {
            return Err(format!(
                "[queries.expected] key {num} out of bounds ({}..={max_query_num})",
                eff.index_base
            ));
        }
    }

    let selected_nums: Vec<usize> = if let Some(spec) = &cli.queries_override {
        parse_query_list(spec, all_queries.len(), eff.index_base)?
    } else {
        match &suite.queries.include {
            QueryInclude::All => (eff.index_base..eff.index_base + all_queries.len()).collect(),
            QueryInclude::List(list) => {
                if list.is_empty() {
                    return Err("[queries].include array must not be empty".to_string());
                }
                let max_num = eff.index_base + all_queries.len() - 1;
                let mut seen = BTreeSet::new();
                for &num in list {
                    if num < eff.index_base || num > max_num {
                        return Err(format!(
                            "[queries].include value {num} out of bounds ({}..={max_num})",
                            eff.index_base
                        ));
                    }
                    if !seen.insert(num) {
                        return Err(format!(
                            "[queries].include contains duplicate query number {num}"
                        ));
                    }
                }
                list.clone()
            }
        }
    };

    if selected_nums.len() < all_queries.len() {
        eff.official_effective = false;
        eff.unofficial_reasons.push(format!(
            "subset {}/{} queries",
            selected_nums.len(),
            all_queries.len()
        ));
    }

    let out = selected_nums
        .into_iter()
        .map(|num| (num, all_queries[num - eff.index_base].clone()))
        .collect();
    Ok(out)
}

fn run_main() -> Result<(), String> {
    let cli = parse_args()?;
    let (config_path, suite) = load_suite_config(&cli.config)?;
    let mut eff = resolve_effective_config(&config_path, &suite, &cli)?;

    if cli.list_runs {
        list_runs(&eff.history_dir);
        return Ok(());
    }

    if cli.rebuild_tables {
        let (n_runs, n_queries, n_iters) = rebuild_history_tables(&eff.history_dir)?;
        println!(
            "Rebuilt JSONL ledgers in {}: {n_runs} runs, {n_queries} query results, {n_iters} iterations",
            eff.history_dir.display()
        );
        return Ok(());
    }

    if let Some((base_target, cand_target)) = &cli.diff {
        let (base_id, baseline) = resolve_baseline(&eff.history_dir, base_target)?;
        let (cand_id, candidate) = resolve_baseline(&eff.history_dir, cand_target)?;
        let others = [&candidate];
        let other_ids = [Some(cand_id.as_str())];
        print_comparison(Some(&base_id), &baseline, &other_ids, &others);
        if let Some(md_path) = &cli.markdown_out {
            let md = format_comparison_markdown(&baseline, &others);
            write_file_with_dirs(md_path, &md)?;
        }
        return Ok(());
    }

    // Load queries early when running benchmarks so --download fetches SQLs cleanly.
    let selected_queries = if cli.setup_only {
        if cli.download {
            if !suite.queries.source.is_empty() {
                let _ = resolve_sql_file(
                    &suite.queries.source,
                    &suite.queries.source_sha256,
                    "queries.sql",
                    &eff.suite_dir,
                    &eff.sql_dir,
                    true,
                    &suite.meta.license_notice,
                )?;
            } else if !suite.queries.files.is_empty() {
                let mut used_names = BTreeSet::new();
                for (i, spec) in suite.queries.files.iter().enumerate() {
                    let name = unique_query_cache_name(spec, eff.index_base + i, &mut used_names);
                    if is_url(spec) {
                        let expected_sha =
                            suite.queries.files_sha256.get(i).map_or("", String::as_str);
                        let _ = resolve_sql_file(
                            spec,
                            expected_sha,
                            &name,
                            &eff.suite_dir,
                            &eff.sql_dir,
                            true,
                            &suite.meta.license_notice,
                        )?;
                    }
                }
            }
        }
        Vec::new()
    } else {
        load_selected_queries(&suite, &cli, &mut eff)?
    };

    if !eff.official_effective {
        println!(
            "=== [INTERNAL / UNOFFICIAL RUN: {} ({})] ===",
            suite.meta.suite,
            eff.unofficial_reasons.join("; ")
        );
    }

    let specs: Vec<(String, PathBuf)> = if cli.hyperds.is_empty() {
        let s = default_hyperd_spec()?;
        let ver = detect_hyperd_version(&s.path);
        let label = cli.single_label.clone().unwrap_or(ver);
        vec![(label, s.path)]
    } else {
        let mut out = Vec::new();
        for (i, spec) in cli.hyperds.iter().enumerate() {
            let (explicit_label, p, default_label) = match spec {
                EngineSpec::Path(hs) => {
                    let path = resolve_hyperd_path(hs)?;
                    let fallback = format!("engine{i}_{}", detect_hyperd_version(&path));
                    (hs.label.as_deref(), path, fallback)
                }
                EngineSpec::Version { label, version } => {
                    let path = resolve_hyperd_version(version, &eff.work_dir, cli.download)?;
                    (label.as_deref(), path, version.clone())
                }
            };
            let label = explicit_label
                .map(ToString::to_string)
                .or_else(|| {
                    if cli.hyperds.len() == 1 {
                        cli.single_label.clone()
                    } else {
                        None
                    }
                })
                .unwrap_or(default_label);
            out.push((label, p));
        }
        out
    };

    let log_dir = TempDir::new().map_err(|e| format!("failed to create log temp dir: {e}"))?;
    let batch_id = Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string();
    let machine = machine_info(cli.machine_id.as_deref());
    let mut tag_set = BTreeSet::new();
    for t in suite.meta.tags.iter().chain(cli.tags.iter()) {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            tag_set.insert(trimmed.to_string());
        }
    }
    let merged_tags: Vec<String> = tag_set.into_iter().collect();
    let notes_str = cli.notes.as_deref().unwrap_or("");
    let saved_baseline = if let Some(target) = &cli.compare {
        Some(resolve_baseline(&eff.history_dir, target)?)
    } else {
        None
    };

    let mut results = Vec::new();
    let mut saved_ids: Vec<Option<String>> = Vec::new();

    if eff.benchmark_load {
        // Prepare setup SQL and datasets ONCE before timing any engine so downloads
        // are never included in load_secs and every engine reads identical inputs.
        let plan = prepare_load_plan(&suite, &cli, &eff)?;
        let db_parent = eff
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(db_parent).map_err(|e| {
            format!(
                "failed to create database directory '{}': {e}",
                db_parent.display()
            )
        })?;
        let last_idx = specs.len() - 1;
        for (i, (label, path)) in specs.iter().enumerate() {
            // Allocate non-last temp DBs in the same directory as eff.db_path so all engines
            // write to the same filesystem/storage tier (no tmpfs vs disk A/B skew).
            let per_engine_tmp = if i < last_idx {
                let td = TempDir::new_in(db_parent)
                    .map_err(|e| format!("failed to create per-engine temp dir: {e}"))?;
                Some(td)
            } else {
                None
            };
            let target_db = per_engine_tmp
                .as_ref()
                .map_or_else(|| eff.db_path.clone(), |td| td.path().join("bench.hyper"));

            let load_secs = execute_load_plan(path, &target_db, &plan, &eff, log_dir.path())?;
            let mut rec = run_engine(
                label,
                path,
                &target_db,
                &suite,
                &eff,
                &batch_id,
                &machine,
                &merged_tags,
                notes_str,
                &selected_queries,
                Some((load_secs, plan.data_source.as_str())),
                log_dir.path(),
            )?;
            let mut sid = None;
            if !cli.no_save {
                match save_to_history(&eff.history_dir, &mut rec) {
                    Ok(p) => {
                        println!("    saved run to {}", p.display());
                        sid = Some(run_id_from_path(&p));
                    }
                    Err(e) => eprintln!("warning: could not save run history: {e}"),
                }
            }
            if let Some(save_path) = &cli.save_path
                && let Err(e) = save_run(save_path, &rec)
            {
                eprintln!("warning: could not write --save file: {e}");
            }
            saved_ids.push(sid);
            results.push(rec);
        }
        cleanup_downloaded_datasets(&suite, &plan.downloaded_datasets);
    } else {
        let db_exists = eff.db_path.exists();
        let load_info = if db_exists && !cli.force_load {
            println!("Reusing existing database: {}", eff.db_path.display());
            if cli.rows_override.is_some()
                || cli.data_override.is_some()
                || cli.data_dir_override.is_some()
                || cli.compression_override.is_some()
            {
                eprintln!(
                    "WARNING: reusing existing DB; --rows/--data/--data-dir/--compression are ignored without --force-load"
                );
            }
            None
        } else if cli.skip_load {
            return Err(format!(
                "--skip-load set, but database does not exist: {}",
                eff.db_path.display()
            ));
        } else {
            let plan = prepare_load_plan(&suite, &cli, &eff)?;
            let elapsed =
                execute_load_plan(&specs[0].1, &eff.db_path, &plan, &eff, log_dir.path())?;
            cleanup_downloaded_datasets(&suite, &plan.downloaded_datasets);
            Some((elapsed, plan.data_source))
        };

        if cli.setup_only {
            if load_info.is_none() {
                println!("Database already exists; pass --force-load to rebuild it.");
            }
            return Ok(());
        }

        for (i, (label, path)) in specs.iter().enumerate() {
            let li = if i == 0 {
                load_info.as_ref().map(|(secs, src)| (*secs, src.as_str()))
            } else {
                None
            };
            let mut rec = run_engine(
                label,
                path,
                &eff.db_path,
                &suite,
                &eff,
                &batch_id,
                &machine,
                &merged_tags,
                notes_str,
                &selected_queries,
                li,
                log_dir.path(),
            )?;
            let mut sid = None;
            if !cli.no_save {
                match save_to_history(&eff.history_dir, &mut rec) {
                    Ok(p) => {
                        println!("    saved run to {}", p.display());
                        sid = Some(run_id_from_path(&p));
                    }
                    Err(e) => eprintln!("warning: could not save run history: {e}"),
                }
            }
            if let Some(save_path) = &cli.save_path
                && let Err(e) = save_run(save_path, &rec)
            {
                eprintln!("warning: could not write --save file: {e}");
            }
            saved_ids.push(sid);
            results.push(rec);
        }
    }

    let md_table = if let Some((base_id, baseline)) = &saved_baseline {
        let others: Vec<&RunRecord> = results.iter().collect();
        let oids: Vec<Option<&str>> = saved_ids.iter().map(Option::as_deref).collect();
        print_comparison(Some(base_id), baseline, &oids, &others);
        format_comparison_markdown(baseline, &others)
    } else if results.len() > 1 {
        let baseline = &results[0];
        let others: Vec<&RunRecord> = results[1..].iter().collect();
        let oids: Vec<Option<&str>> = saved_ids[1..].iter().map(Option::as_deref).collect();
        print_comparison(saved_ids[0].as_deref(), baseline, &oids, &others);
        format_comparison_markdown(baseline, &others)
    } else {
        format_single_summary_markdown(&results[0])
    };

    if let Some(json_path) = &cli.json_out {
        let json = serde_json::to_string_pretty(&results).map_err(|e| e.to_string())?;
        write_file_with_dirs(json_path, &json)?;
    }
    if let Some(md_path) = &cli.markdown_out {
        write_file_with_dirs(md_path, &md_table)?;
    }

    let total_failed: usize = results.iter().map(|r| r.summary.failed).sum();
    if total_failed > 0 {
        return Err(format!(
            "{total_failed} query execution(s) failed across {} engine(s)",
            results.len()
        ));
    }
    let total_verify_failed: usize = results.iter().map(|r| r.summary.verify_failed).sum();
    if total_verify_failed > 0 && eff.strict_verify {
        return Err(format!(
            "{total_verify_failed} query verification check(s) failed across {} engine(s)",
            results.len()
        ));
    }
    Ok(())
}

fn main() {
    if let Err(e) = run_main() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_sql_handles_quotes_comments_and_dollar_quotes() {
        assert_eq!(
            split_sql_statements("SELECT 'a;b'; SELECT E'it\\'s;here';"),
            vec!["SELECT 'a;b'", "SELECT E'it\\'s;here'"]
        );
        assert_eq!(
            split_sql_statements("SELECT $$a;b$$; SELECT $tag$it's;here$tag$; SELECT $1;"),
            vec!["SELECT $$a;b$$", "SELECT $tag$it's;here$tag$", "SELECT $1"]
        );
        // Hyper block comments do not nest; text after first */ is live SQL.
        assert_eq!(
            split_sql_statements("/* a /* b */ SELECT 1;"),
            vec!["/* a /* b */ SELECT 1"]
        );
        // Unterminated block comment is preserved rather than silently dropped.
        assert_eq!(
            split_sql_statements("/* header * SELECT 1;"),
            vec!["/* header * SELECT 1;"]
        );
        // CR-terminated line comments end at \r.
        assert_eq!(
            split_sql_statements("-- note\rSELECT 1;\n  ;  -- trailing only"),
            vec!["-- note\rSELECT 1"]
        );
    }

    #[test]
    fn is_comment_only_handles_unterminated_block_comment() {
        assert!(is_comment_only_sql("  -- hi\n /* ok */  "));
        assert!(is_comment_only_sql("-- hi\r"));
        assert!(!is_comment_only_sql("/* unterminated"));
        assert!(!is_comment_only_sql("/* ok */ SELECT 1"));
    }

    #[test]
    fn first_sql_keyword_skips_comments_and_parens() {
        assert_eq!(
            first_sql_keyword("-- lead\r/* c */ (SELECT 1) UNION (SELECT 2)"),
            "SELECT"
        );
        assert_eq!(first_sql_keyword("/* a /* b */ DROP TABLE x"), "DROP");
        assert_eq!(first_sql_keyword("   -- only comment"), "");
    }

    #[test]
    fn url_basename_rejects_dot_segments() {
        assert_eq!(url_basename("https://example.com/path/.."), "download.bin");
        assert_eq!(url_basename("https://example.com/path/."), "download.bin");
        assert_eq!(
            url_basename("https://example.com/path/q01.sql?v=1#frag"),
            "q01.sql"
        );
    }

    #[test]
    fn unique_query_cache_name_avoids_collisions() {
        let mut used = BTreeSet::new();
        let n1 = unique_query_cache_name("https://example.com/v1/q2.sql", 1, &mut used);
        let n2 = unique_query_cache_name("https://example.com/v2/q2.sql", 2, &mut used);
        let n3 = unique_query_cache_name("https://example.com/v3/q2.sql", 2, &mut used);
        assert_eq!(n1, "q2.sql");
        assert_eq!(n2, "q2_2.sql");
        assert_eq!(n3, "q2_3.sql");
    }

    #[test]
    fn legacy_run_record_deserializes_with_defaults() {
        let legacy = r#"{
            "label": "old",
            "hyperd_path": "/usr/bin/hyperd",
            "hyperd_version": "0.0.1",
            "timestamp": "2026-01-01T00:00:00Z",
            "machine": { "os": "linux", "arch": "x86_64", "cpus": 8, "hostname": "box" },
            "data_source": "existing_db",
            "row_count": 100,
            "db_size_bytes": 4096,
            "api_version": "1.0.0",
            "transport": "tcp",
            "runs_per_query": 2,
            "load_secs": null,
            "queries": [{
                "index": 1,
                "cold_secs": 0.5,
                "hot_min_secs": 0.2,
                "hot_median_secs": 0.25,
                "runs_secs": [0.5, 0.2, 0.3],
                "rows_returned": 10
            }],
            "summary": {
                "total_cold_secs": 0.5,
                "total_hot_min_secs": 0.2,
                "total_hot_median_secs": 0.25,
                "geomean_hot_min_secs": 0.2,
                "passed": 1,
                "failed": 0
            }
        }"#;
        let rec: RunRecord = serde_json::from_str(legacy).expect("legacy json should parse");
        assert!(rec.run_id.is_empty());
        assert!(rec.batch_id.is_empty());
        assert!(rec.tags.is_empty());
        assert_eq!(rec.machine.ram_gb, None);
        assert_eq!(rec.machine.machine_id, None);
        assert_eq!(rec.queries[0].category, None);
        assert_eq!(derived_hot_max(&rec.queries[0]), Some(0.3));
    }

    #[test]
    fn validate_suite_config_checks_query_categories() {
        let base_toml = |cats: &str| {
            format!(
                r#"
[meta]
suite = "cat-test"
schema_version = 1
category = "synthetic"
tags = ["olap"]
[queries]
index_base = 1
inline = ["SELECT 1"]
{cats}
"#
            )
        };
        let ok: SuiteConfig =
            toml::from_str(&base_toml("[queries.categories]\n\"1\" = \"aggregation\""))
                .expect("valid toml");
        assert!(validate_suite_config(&ok).is_ok());

        let bad_key: SuiteConfig =
            toml::from_str(&base_toml("[queries.categories]\n\"abc\" = \"agg\""))
                .expect("parses as toml");
        assert!(validate_suite_config(&bad_key).is_err());

        let below_base: SuiteConfig =
            toml::from_str(&base_toml("[queries.categories]\n\"0\" = \"agg\""))
                .expect("parses as toml");
        assert!(validate_suite_config(&below_base).is_err());

        let empty_val: SuiteConfig =
            toml::from_str(&base_toml("[queries.categories]\n\"1\" = \"   \""))
                .expect("parses as toml");
        assert!(validate_suite_config(&empty_val).is_err());
    }

    #[test]
    fn save_and_rebuild_history_tables_round_trip() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();

        // Seed a legacy JSON file without run_id before the first save.
        let legacy_path = dir.join("20260101T000000.000Z-legacy.json");
        let legacy_json = r#"{
            "suite": "s",
            "label": "legacy",
            "hyperd_path": "/bin/hyperd",
            "hyperd_version": "0.0.1",
            "timestamp": "2026-01-01T00:00:00Z",
            "machine": { "os": "linux", "arch": "x86_64", "cpus": 4, "hostname": "h1" },
            "data_source": "inline_sql",
            "row_count": 10,
            "db_size_bytes": 1024,
            "api_version": "1.0.0",
            "transport": "tcp",
            "runs_per_query": 2,
            "load_secs": 0.1,
            "queries": [{
                "index": 1,
                "cold_secs": 0.4,
                "hot_min_secs": 0.2,
                "hot_median_secs": 0.2,
                "runs_secs": [0.4, 0.2],
                "rows_returned": 1
            }],
            "summary": {
                "total_cold_secs": 0.4,
                "total_hot_min_secs": 0.2,
                "total_hot_median_secs": 0.2,
                "geomean_hot_min_secs": 0.2,
                "passed": 1,
                "failed": 0
            }
        }"#;
        fs::write(&legacy_path, legacy_json).expect("write legacy");

        let mut rec = RunRecord {
            run_id: String::new(),
            batch_id: "batch-1".to_string(),
            suite: "sample".to_string(),
            category: "synthetic".to_string(),
            tags: vec!["local".to_string(), "olap".to_string()],
            notes: "round trip".to_string(),
            upstream_repo: String::new(),
            upstream_commit: String::new(),
            official_effective: false,
            unofficial_reasons: vec!["suite marked official=false".to_string()],
            index_base: 1,
            label: "new".to_string(),
            hyperd_path: "/bin/hyperd".to_string(),
            hyperd_version: "0.0.2".to_string(),
            timestamp: "2026-12-30T00:00:00Z".to_string(),
            machine: MachineInfo {
                os: "macos".to_string(),
                os_version: "15.0".to_string(),
                arch: "x86_64".to_string(),
                cpus: 8,
                physical_cpus: Some(4),
                cpu_brand: "Test CPU".to_string(),
                ram_gb: Some(16.0),
                hostname: "h2".to_string(),
                machine_id: Some("dev-mac".to_string()),
            },
            data_source: "inline_sql".to_string(),
            row_count: Some(100),
            db_size_bytes: 2048,
            api_version: "1.0.0".to_string(),
            transport: "tcp".to_string(),
            cold_mode: "none".to_string(),
            compression: "zstd".to_string(),
            hyperd_params: BTreeMap::from([("k".to_string(), "v".to_string())]),
            warmup_runs: 0,
            runs_per_query: 2,
            concurrency: 1,
            stream_order: "sequential".to_string(),
            timeout_secs: 0,
            load_secs: Some(0.25),
            queries: vec![QueryRecord {
                index: 1,
                category: Some("aggregation".to_string()),
                cold_secs: 0.3,
                hot_min_secs: 0.1,
                hot_median_secs: 0.15,
                hot_max_secs: Some(0.2),
                runs_secs: vec![0.3, 0.1, 0.2],
                stream_timings: Vec::new(),
                rows_returned: 1,
                result_sha256: Some("0".repeat(64)),
                verified: Some(true),
                verification_error: None,
                error: None,
            }],
            summary: SummaryStats {
                total_cold_secs: 0.3,
                total_hot_min_secs: 0.1,
                total_hot_median_secs: 0.15,
                geomean_hot_min_secs: 0.1,
                passed: 1,
                failed: 0,
                verify_failed: 0,
                throughput_wall_secs: None,
                queries_per_sec: None,
                streams_per_hour: None,
            },
        };

        let saved = save_to_history(dir, &mut rec).expect("save_to_history");
        assert!(!rec.run_id.is_empty());
        let saved_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(saved).expect("read saved"))
                .expect("parse saved");
        assert_eq!(saved_json["run_id"], rec.run_id);

        // First save rebuilt ledgers to include the legacy run (2 runs, 2 queries, 5 iters).
        let read_lines = |name: &str| -> Vec<serde_json::Value> {
            fs::read_to_string(dir.join(name))
                .expect("read jsonl")
                .lines()
                .map(|l| serde_json::from_str(l).expect("valid jsonl row"))
                .collect()
        };
        let runs_rows = read_lines(RUNS_JSONL);
        let q_rows = read_lines(QUERY_RESULTS_JSONL);
        let i_rows = read_lines(QUERY_ITERATIONS_JSONL);
        assert_eq!(runs_rows.len(), 2);
        assert_eq!(q_rows.len(), 2);
        assert_eq!(i_rows.len(), 5);
        assert_eq!(runs_rows[0]["run_id"], "20260101T000000.000Z-legacy");
        assert_eq!(runs_rows[1]["batch_id"], "batch-1");
        assert_eq!(runs_rows[1]["tags"], "local,olap");
        assert_eq!(q_rows[0]["hot_max_secs"], 0.2);
        assert_eq!(q_rows[1]["query_category"], "aggregation");
        assert_eq!(i_rows[2]["is_cold"], true);
        assert_eq!(i_rows[3]["is_cold"], false);

        // Rebuild is idempotent.
        let counts = rebuild_history_tables(dir).expect("rebuild");
        assert_eq!(counts, (2, 2, 5));
    }

    #[test]
    fn permute_indices_covers_all_modes() {
        assert_eq!(
            permute_indices(5, 2, 4, StreamOrder::Sequential, 42),
            vec![0, 1, 2, 3, 4]
        );
        let r0 = permute_indices(6, 0, 3, StreamOrder::Rotated, 42);
        let r1 = permute_indices(6, 1, 3, StreamOrder::Rotated, 42);
        let r2 = permute_indices(6, 2, 3, StreamOrder::Rotated, 42);
        assert_eq!(r0, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(r1, vec![2, 3, 4, 5, 0, 1]);
        assert_eq!(r2, vec![4, 5, 0, 1, 2, 3]);

        let s0a = permute_indices(10, 0, 4, StreamOrder::Shuffled, 99);
        let s0b = permute_indices(10, 0, 4, StreamOrder::Shuffled, 99);
        let s1 = permute_indices(10, 1, 4, StreamOrder::Shuffled, 99);
        assert_eq!(s0a, s0b);
        assert_ne!(s0a, s1);
        let mut sorted = s1;
        sorted.sort_unstable();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn result_hasher_ordered_vs_unordered() {
        let mut u1 = ResultHasher::new(HashMode::Unordered);
        u1.update_cells(&[Some(b"a"), None]);
        u1.update_cells(&[Some(b"b"), Some(b"2")]);

        let mut u2 = ResultHasher::new(HashMode::Unordered);
        u2.update_cells(&[Some(b"b"), Some(b"2")]);
        u2.update_cells(&[Some(b"a"), None]);
        assert_eq!(u1.finish(), u2.finish());

        // Duplicates are preserved (not XOR-canceled).
        let mut dup = ResultHasher::new(HashMode::Unordered);
        dup.update_cells(&[Some(b"x")]);
        dup.update_cells(&[Some(b"x")]);
        let empty = ResultHasher::new(HashMode::Unordered);
        assert_ne!(dup.finish(), empty.finish());

        let mut o1 = ResultHasher::new(HashMode::Ordered);
        o1.update_cells(&[Some(b"a")]);
        o1.update_cells(&[Some(b"b")]);
        let mut o2 = ResultHasher::new(HashMode::Ordered);
        o2.update_cells(&[Some(b"b")]);
        o2.update_cells(&[Some(b"a")]);
        assert_ne!(o1.finish(), o2.finish());
    }

    #[test]
    fn verify_query_result_checks_rows_and_sha256() {
        assert_eq!(verify_query_result(5, None, None), (None, None));
        let hex = "a".repeat(64);
        let upper = "A".repeat(64);
        let exp = QueryExpectation {
            rows: Some(5),
            sha256: upper,
            hash_mode: None,
        };
        assert_eq!(
            verify_query_result(5, Some(&hex), Some(&exp)),
            (Some(true), None)
        );
        let (ok, err) = verify_query_result(4, Some(&hex), Some(&exp));
        assert_eq!(ok, Some(false));
        assert!(err.unwrap_or_default().contains("rows: expected 5, got 4"));
        let bad_hex = "b".repeat(64);
        let (ok, err) = verify_query_result(5, Some(&bad_hex), Some(&exp));
        assert_eq!(ok, Some(false));
        assert!(err.unwrap_or_default().contains("sha256:"));
    }

    #[test]
    fn validate_suite_config_checks_multistream_and_expected() {
        let make = |extra: &str| {
            format!(
                r#"
[meta]
suite = "ms-test"
schema_version = 1
[queries]
index_base = 1
inline = ["SELECT 1"]
{extra}
"#
            )
        };
        let valid_sha = "a".repeat(64);
        let ok: SuiteConfig = toml::from_str(&make(&format!(
            "concurrency = 4\nstream_order = \"shuffled\"\nhash_mode = \"unordered\"\n[queries.expected.\"1\"]\nrows = 1\nsha256 = \"{valid_sha}\"\nhash_mode = \"ordered\""
        )))
        .expect("valid toml");
        assert!(validate_suite_config(&ok).is_ok());

        let zero_conc: SuiteConfig = toml::from_str(&make("concurrency = 0")).expect("toml");
        assert!(validate_suite_config(&zero_conc).is_err());

        let bad_sha: SuiteConfig =
            toml::from_str(&make("[queries.expected.\"1\"]\nsha256 = \"abcd\"")).expect("toml");
        assert!(validate_suite_config(&bad_sha).is_err());

        let bad_hm: SuiteConfig =
            toml::from_str(&make("[queries.expected.\"1\"]\nhash_mode = \"bogus\"")).expect("toml");
        assert!(validate_suite_config(&bad_hm).is_err());
    }

    #[test]
    fn parse_hyperd_version_spec_handles_labels_and_rejects_traversal() {
        match parse_hyperd_version_spec("0.0.26479").expect("bare version") {
            EngineSpec::Version { label, version } => {
                assert_eq!(label, None);
                assert_eq!(version, "0.0.26479");
            }
            EngineSpec::Path(_) => panic!("expected Version variant"),
        }
        match parse_hyperd_version_spec("old=0.0.26479").expect("labeled version") {
            EngineSpec::Version { label, version } => {
                assert_eq!(label.as_deref(), Some("old"));
                assert_eq!(version, "0.0.26479");
            }
            EngineSpec::Path(_) => panic!("expected Version variant"),
        }
        for bad in [
            "",
            ".",
            "..",
            "../0.0.1",
            "a/b",
            "bad/lbl=0.0.1",
            "lbl=",
            "=0.0.1",
        ] {
            assert!(
                parse_hyperd_version_spec(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn select_pypi_wheel_matches_all_five_platforms() {
        let sample_json = r#"{
            "urls": [
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-macosx_13_0_arm64.whl",
                    "url": "https://files.example/arm64.whl",
                    "digests": { "sha256": "1111" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-macosx_10_11_x86_64.whl",
                    "url": "https://files.example/macos_x64.whl",
                    "digests": { "sha256": "2222" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-manylinux2014_x86_64.whl",
                    "url": "https://files.example/linux_x64.whl",
                    "digests": { "sha256": "3333" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-manylinux2014_aarch64.whl",
                    "url": "https://files.example/linux_arm64.whl",
                    "digests": { "sha256": "4444" }
                },
                {
                    "filename": "tableauhyperapi-0.0.26479-py3-none-win_amd64.whl",
                    "url": "https://files.example/win_x64.whl",
                    "digests": { "sha256": "5555" }
                }
            ]
        }"#;
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "macos", "aarch64")
                .expect("macos-arm64")
                .2,
            "1111"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "macos", "x86_64")
                .expect("macos-x64")
                .2,
            "2222"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "linux", "x86_64")
                .expect("linux-x64")
                .2,
            "3333"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "linux", "aarch64")
                .expect("linux-arm64")
                .2,
            "4444"
        );
        assert_eq!(
            select_pypi_wheel_for_platform(sample_json, "windows", "x86_64")
                .expect("win-x64")
                .2,
            "5555"
        );
        assert!(select_pypi_wheel_for_platform(sample_json, "freebsd", "x86_64").is_err());
    }

    #[test]
    fn strip_hyper_wheel_prefix_matches_bin_and_lib_hyper() {
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/bin/hyper/hyperd")),
            Some(PathBuf::from("hyperd"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/bin/hyper/sub/lib.so")),
            Some(PathBuf::from("sub/lib.so"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/lib/hyper/hyperd")),
            Some(PathBuf::from("hyperd"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("bin/hyper/hyperd.exe")),
            Some(PathBuf::from("hyperd.exe"))
        );
        assert_eq!(
            strip_hyper_wheel_prefix(Path::new("tableauhyperapi/include/foo.hpp")),
            None
        );
    }
}
