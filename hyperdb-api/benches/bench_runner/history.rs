// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Run history schema, host metadata capture, JSON archives, and flat relational JSONL ledgers.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sysinfo::System;

use crate::config::default_one;
use crate::download::{sanitize_filename, write_file_with_dirs};

const RUNS_JSONL: &str = "runs.jsonl";
const QUERY_RESULTS_JSONL: &str = "query_results.jsonl";
const QUERY_ITERATIONS_JSONL: &str = "query_iterations.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunRecord {
    #[serde(default)]
    pub(crate) run_id: String,
    #[serde(default)]
    pub(crate) batch_id: String,
    #[serde(default)]
    pub(crate) suite: String,
    #[serde(default)]
    pub(crate) category: String,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default)]
    pub(crate) notes: String,
    #[serde(default)]
    pub(crate) upstream_repo: String,
    #[serde(default)]
    pub(crate) upstream_commit: String,
    #[serde(default)]
    pub(crate) official_effective: bool,
    #[serde(default)]
    pub(crate) unofficial_reasons: Vec<String>,
    #[serde(default)]
    pub(crate) index_base: usize,
    pub(crate) label: String,
    pub(crate) hyperd_path: String,
    pub(crate) hyperd_version: String,
    pub(crate) timestamp: String,
    pub(crate) machine: MachineInfo,
    pub(crate) data_source: String,
    pub(crate) row_count: Option<u64>,
    pub(crate) db_size_bytes: u64,
    pub(crate) api_version: String,
    pub(crate) transport: String,
    #[serde(default)]
    pub(crate) cold_mode: String,
    #[serde(default)]
    pub(crate) compression: String,
    #[serde(default)]
    pub(crate) hyperd_params: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) warmup_runs: usize,
    pub(crate) runs_per_query: usize,
    #[serde(default = "default_one")]
    pub(crate) concurrency: usize,
    #[serde(default)]
    pub(crate) stream_order: String,
    #[serde(default)]
    pub(crate) timeout_secs: u64,
    pub(crate) load_secs: Option<f64>,
    pub(crate) queries: Vec<QueryRecord>,
    pub(crate) summary: SummaryStats,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MachineInfo {
    pub(crate) os: String,
    #[serde(default)]
    pub(crate) os_version: String,
    pub(crate) arch: String,
    pub(crate) cpus: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) physical_cpus: Option<usize>,
    #[serde(default)]
    pub(crate) cpu_brand: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ram_gb: Option<f64>,
    pub(crate) hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) machine_id: Option<String>,
}

/// Per-query statistics captured from the hyperd log (one entry per pass).
///
/// All fields are optional so this struct extends non-breakingly. Present only
/// when a [`LogFileStatsProvider`] is attached to the connection.
///
/// [`LogFileStatsProvider`]: hyperdb_api::LogFileStatsProvider
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QueryStatsRecord {
    /// Query compilation time in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compilation_time_ns: Option<u64>,
    /// CPU time consumed by query execution in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_time_ns: Option<u64>,
    /// Bytes read from storage during query execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) storage_access_bytes: Option<u64>,
    /// Number of storage access operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) storage_access_count: Option<u64>,
    /// Peak transaction memory in megabytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) peak_memory_mb: Option<f64>,
    /// Plan cache status string (e.g. "cache hit", "cache miss").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plan_cache_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StreamTiming {
    pub(crate) stream_id: usize,
    pub(crate) iteration: usize,
    pub(crate) elapsed_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueryRecord {
    pub(crate) index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    pub(crate) cold_ns: u64,
    pub(crate) hot_min_ns: u64,
    pub(crate) hot_median_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hot_max_ns: Option<u64>,
    pub(crate) runs_ns: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stream_timings: Vec<StreamTiming>,
    /// Stats for all measured passes (cold + hot), in pass order; empty when stats
    /// collection is disabled (`--no-query-stats`) or unavailable (multistream, remote).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) per_pass_stats: Vec<QueryStatsRecord>,
    /// Stats for the hot-minimum pass; `None` when stats are unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) query_stats: Option<QueryStatsRecord>,
    pub(crate) rows_returned: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verification_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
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
    total_cold_ns: u64,
    total_hot_min_ns: u64,
    total_hot_median_ns: u64,
    geomean_hot_min_ns: f64,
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
    cold_ns: u64,
    hot_min_ns: u64,
    hot_median_ns: u64,
    hot_max_ns: Option<u64>,
    rows_returned: u64,
    result_sha256: Option<String>,
    verified: Option<bool>,
    verification_error: Option<String>,
    error: Option<String>,
    // hot-min pass stats (None when stats collection is disabled)
    compilation_time_ns: Option<u64>,
    cpu_time_ns: Option<u64>,
    storage_access_bytes: Option<u64>,
    storage_access_count: Option<u64>,
    peak_memory_mb: Option<f64>,
    plan_cache_status: Option<String>,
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
    elapsed_ns: u64,
    // per-pass stats (None when stats collection is disabled or unavailable)
    compilation_time_ns: Option<u64>,
    cpu_time_ns: Option<u64>,
    storage_access_bytes: Option<u64>,
    storage_access_count: Option<u64>,
    peak_memory_mb: Option<f64>,
    plan_cache_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SummaryStats {
    pub(crate) total_cold_ns: u64,
    pub(crate) total_hot_min_ns: u64,
    pub(crate) total_hot_median_ns: u64,
    /// Geometric mean of per-query hot-minimum timings in nanoseconds (stored as f64).
    pub(crate) geomean_hot_min_ns: f64,
    pub(crate) passed: usize,
    pub(crate) failed: usize,
    #[serde(default)]
    pub(crate) verify_failed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) throughput_wall_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queries_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) streams_per_hour: Option<f64>,
}

pub(crate) fn machine_info(machine_id: Option<&str>) -> MachineInfo {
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

pub(crate) fn save_run(path: &Path, record: &RunRecord) -> Result<(), String> {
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
        total_cold_ns: rec.summary.total_cold_ns,
        total_hot_min_ns: rec.summary.total_hot_min_ns,
        total_hot_median_ns: rec.summary.total_hot_median_ns,
        geomean_hot_min_ns: rec.summary.geomean_hot_min_ns,
        passed: rec.summary.passed,
        failed: rec.summary.failed,
        verify_failed: rec.summary.verify_failed,
        hyperd_params_json,
    })
}

fn derived_hot_max_ns(q: &QueryRecord) -> Option<u64> {
    if q.hot_max_ns.is_some() {
        return q.hot_max_ns;
    }
    if q.error.is_some() || q.runs_ns.is_empty() {
        return None;
    }
    let slice = if q.runs_ns.len() > 1 {
        &q.runs_ns[1..]
    } else {
        &q.runs_ns[..]
    };
    slice.iter().copied().max()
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
            cold_ns: q.cold_ns,
            hot_min_ns: q.hot_min_ns,
            hot_median_ns: q.hot_median_ns,
            hot_max_ns: derived_hot_max_ns(q),
            rows_returned: q.rows_returned,
            result_sha256: q.result_sha256.clone(),
            verified: q.verified,
            verification_error: q.verification_error.clone(),
            error: q.error.clone(),
            compilation_time_ns: q.query_stats.as_ref().and_then(|s| s.compilation_time_ns),
            cpu_time_ns: q.query_stats.as_ref().and_then(|s| s.cpu_time_ns),
            storage_access_bytes: q.query_stats.as_ref().and_then(|s| s.storage_access_bytes),
            storage_access_count: q.query_stats.as_ref().and_then(|s| s.storage_access_count),
            peak_memory_mb: q.query_stats.as_ref().and_then(|s| s.peak_memory_mb),
            plan_cache_status: q
                .query_stats
                .as_ref()
                .and_then(|s| s.plan_cache_status.clone()),
        })
        .collect()
}

fn build_query_iteration_rows(rec: &RunRecord) -> Vec<QueryIterationRow> {
    let mut rows = Vec::new();
    for q in &rec.queries {
        let query_label = format!("Q{}", q.index);
        if q.stream_timings.is_empty() {
            for (idx, &elapsed_ns) in q.runs_ns.iter().enumerate() {
                let pass_stats = q.per_pass_stats.get(idx);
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
                    elapsed_ns,
                    compilation_time_ns: pass_stats.and_then(|s| s.compilation_time_ns),
                    cpu_time_ns: pass_stats.and_then(|s| s.cpu_time_ns),
                    storage_access_bytes: pass_stats.and_then(|s| s.storage_access_bytes),
                    storage_access_count: pass_stats.and_then(|s| s.storage_access_count),
                    peak_memory_mb: pass_stats.and_then(|s| s.peak_memory_mb),
                    plan_cache_status: pass_stats.and_then(|s| s.plan_cache_status.clone()),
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
                    elapsed_ns: st.elapsed_ns,
                    compilation_time_ns: None,
                    cpu_time_ns: None,
                    storage_access_bytes: None,
                    storage_access_count: None,
                    peak_memory_mb: None,
                    plan_cache_status: None,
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

pub(crate) fn rebuild_history_tables(history_dir: &Path) -> Result<(usize, usize, usize), String> {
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

pub(crate) fn save_to_history(
    history_dir: &Path,
    record: &mut RunRecord,
) -> Result<PathBuf, String> {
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

pub(crate) fn load_all_history(history_dir: &Path) -> Vec<(PathBuf, RunRecord)> {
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

pub(crate) fn run_id_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_string()
}

pub(crate) fn resolve_baseline(
    history_dir: &Path,
    target: &str,
) -> Result<(String, RunRecord), String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn run_record_deserializes_with_defaults() {
        let json = r#"{
            "label": "test",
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
                "cold_ns": 500000000,
                "hot_min_ns": 200000000,
                "hot_median_ns": 250000000,
                "runs_ns": [500000000, 200000000, 300000000],
                "rows_returned": 10
            }],
            "summary": {
                "total_cold_ns": 500000000,
                "total_hot_min_ns": 200000000,
                "total_hot_median_ns": 250000000,
                "geomean_hot_min_ns": 200000000.0,
                "passed": 1,
                "failed": 0
            }
        }"#;
        let rec: RunRecord = serde_json::from_str(json).expect("json should parse");
        assert!(rec.run_id.is_empty());
        assert!(rec.batch_id.is_empty());
        assert!(rec.tags.is_empty());
        assert_eq!(rec.machine.ram_gb, None);
        assert_eq!(rec.machine.machine_id, None);
        assert_eq!(rec.queries[0].category, None);
        assert_eq!(rec.queries[0].per_pass_stats, vec![]);
        assert_eq!(rec.queries[0].query_stats, None);
        assert_eq!(derived_hot_max_ns(&rec.queries[0]), Some(300_000_000));
    }

    #[test]
    fn save_and_rebuild_history_tables_round_trip() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path();

        // Seed a JSON file without run_id before the first save.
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
                "cold_ns": 400000000,
                "hot_min_ns": 200000000,
                "hot_median_ns": 200000000,
                "runs_ns": [400000000, 200000000],
                "rows_returned": 1
            }],
            "summary": {
                "total_cold_ns": 400000000,
                "total_hot_min_ns": 200000000,
                "total_hot_median_ns": 200000000,
                "geomean_hot_min_ns": 200000000.0,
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
                cold_ns: 300_000_000,
                hot_min_ns: 100_000_000,
                hot_median_ns: 150_000_000,
                hot_max_ns: Some(200_000_000),
                runs_ns: vec![300_000_000, 100_000_000, 200_000_000],
                stream_timings: Vec::new(),
                per_pass_stats: Vec::new(),
                query_stats: None,
                rows_returned: 1,
                result_sha256: Some("0".repeat(64)),
                verified: Some(true),
                verification_error: None,
                error: None,
            }],
            summary: SummaryStats {
                total_cold_ns: 300_000_000,
                total_hot_min_ns: 100_000_000,
                total_hot_median_ns: 150_000_000,
                geomean_hot_min_ns: 100_000_000.0,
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
        assert_eq!(q_rows[0]["hot_max_ns"], 200_000_000_u64);
        assert_eq!(q_rows[1]["query_category"], "aggregation");
        assert_eq!(i_rows[2]["is_cold"], true);
        assert_eq!(i_rows[3]["is_cold"], false);

        // Rebuild is idempotent.
        let counts = rebuild_history_tables(dir).expect("rebuild");
        assert_eq!(counts, (2, 2, 5));
    }
}
