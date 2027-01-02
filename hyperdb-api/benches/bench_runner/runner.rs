// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Database load planning, query execution, result hashing/verification, and multi-stream runs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use hyperdb_api::{
    Connection, CreateMode, HyperProcess, LogFileStatsProvider, Parameters, QueryStats,
    escape_sql_path, escape_string_literal,
};
use sha2::{Digest, Sha256};

use crate::config::{
    CliArgs, ColdMode, Compression, EffectiveRunConfig, HashMode, QueryExpectation, StreamOrder,
    SuiteConfig, transport_as_str,
};
use crate::download::{
    detect_hyperd_version, hex_encode, path_for_hyperd, path_to_str, resolve_dataset_file,
    resolve_dataset_files, resolve_generated_dataset,
};
use crate::history::{
    MachineInfo, QueryRecord, QueryStatsRecord, RunRecord, StreamTiming, SummaryStats,
};
use crate::sql::{first_sql_keyword, prepare_setup_statements, split_sql_statements};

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

fn geomean(values: &[f64]) -> f64 {
    let pos: Vec<f64> = values.iter().copied().filter(|&v| v > 0.0).collect();
    if pos.is_empty() {
        return 0.0;
    }
    let log_sum: f64 = pos.iter().map(|v| v.ln()).sum();
    let count = f64::from(u32::try_from(pos.len()).unwrap_or(u32::MAX));
    (log_sum / count).exp()
}

fn secs_to_ns(s: f64) -> u64 {
    if s.is_finite() && s >= 0.0 {
        let ns = s * 1_000_000_000.0;
        #[allow(
            clippy::cast_precision_loss,
            reason = "converting u64::MAX sentinel to f64 for comparison; precision loss is acceptable here"
        )]
        if ns < u64::MAX as f64 {
            #[allow(
                clippy::cast_sign_loss,
                clippy::cast_possible_truncation,
                reason = "guarded above: finite, non-negative, and < u64::MAX"
            )]
            {
                ns as u64
            }
        } else {
            u64::MAX
        }
    } else {
        0
    }
}

fn median_ns(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        u64::midpoint(sorted[mid - 1], sorted[mid])
    } else {
        sorted[mid]
    }
}

fn stats_to_record(stats: &QueryStats) -> QueryStatsRecord {
    QueryStatsRecord {
        compilation_time_ns: stats
            .pre_execution
            .as_ref()
            .and_then(|p| p.compilation_time_s)
            .map(secs_to_ns),
        cpu_time_ns: stats
            .execution
            .as_ref()
            .and_then(|e| e.cpu_time_s)
            .map(secs_to_ns),
        storage_access_bytes: stats
            .execution
            .as_ref()
            .and_then(|e| e.storage_access_bytes),
        storage_access_count: stats
            .execution
            .as_ref()
            .and_then(|e| e.storage_access_count),
        peak_memory_mb: stats.execution.as_ref().and_then(|e| e.peak_memory_mb),
        plan_cache_status: stats.plan_cache_status.clone(),
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "display-only MiB formatting for database file sizes"
)]
pub(crate) fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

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

pub(crate) struct LoadPlan {
    pub(crate) stmts: Vec<String>,
    pub(crate) downloaded_datasets: Vec<PathBuf>,
    pub(crate) data_source: String,
}

pub(crate) fn prepare_load_plan(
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
    } else if suite.dataset.generator.is_some() && cli.data_dir_override.is_none() {
        let dir = resolve_generated_dataset(suite, cli, eff)?;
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

pub(crate) fn execute_load_plan(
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

fn execute_one_pass(
    conn: &Connection,
    sql: &str,
    hash_mode: Option<HashMode>,
) -> Result<(u64, u64, Option<String>, Option<QueryStats>), String> {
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
        let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let qs = conn.last_query_stats();
        return Ok((elapsed_ns, n, digest, qs));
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
        let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let qs = conn.last_query_stats();
        return Ok((elapsed_ns, 0, None, qs));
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
                let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let qs = conn.last_query_stats();
                Ok((elapsed_ns, n, digest, qs))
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
        if let Err(err) = execute_one_pass(conn, sql, None).map(|_| ()) {
            println!("  Q{display_idx:<2} ERROR (warmup): {err}");
            return QueryRecord {
                index: display_idx,
                category,
                cold_ns: 0,
                hot_min_ns: 0,
                hot_median_ns: 0,
                hot_max_ns: None,
                runs_ns: Vec::new(),
                stream_timings: Vec::new(),
                per_pass_stats: Vec::new(),
                query_stats: None,
                rows_returned: 0,
                result_sha256: None,
                verified: None,
                verification_error: None,
                error: Some(err),
            };
        }
    }

    let mut runs_ns = Vec::with_capacity(runs);
    let mut per_pass_stats_raw: Vec<Option<QueryStats>> = Vec::with_capacity(runs);
    let mut rows_returned = 0_u64;
    let mut result_sha256: Option<String> = None;
    let mut pass_row_mismatch: Option<String> = None;
    for r in 0..runs {
        let pass_hash = if r == 0 { hash_mode } else { None };
        match execute_one_pass(conn, sql, pass_hash) {
            Ok((elapsed_ns, n, digest, stats)) => {
                runs_ns.push(elapsed_ns);
                per_pass_stats_raw.push(stats);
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
                    cold_ns: 0,
                    hot_min_ns: 0,
                    hot_median_ns: 0,
                    hot_max_ns: None,
                    runs_ns,
                    stream_timings: Vec::new(),
                    per_pass_stats: Vec::new(),
                    query_stats: None,
                    rows_returned,
                    result_sha256,
                    verified: None,
                    verification_error: None,
                    error: Some(err),
                };
            }
        }
    }

    let cold = runs_ns[0];
    let hot_slice = if runs_ns.len() > 1 {
        &runs_ns[1..]
    } else {
        &runs_ns[..]
    };
    let hot_min = hot_slice.iter().copied().min().unwrap_or(cold);
    let hot_max = hot_slice.iter().copied().max().unwrap_or(cold);
    let hot_median = median_ns(hot_slice);
    let hot_min_pass_idx = if runs_ns.len() > 1 {
        runs_ns[1..]
            .iter()
            .position(|&t| t == hot_min)
            .map_or(1, |i| i + 1)
    } else {
        0
    };
    let query_stats = per_pass_stats_raw
        .get(hot_min_pass_idx)
        .and_then(|s| s.as_ref())
        .map(stats_to_record);
    let per_pass_stats: Vec<QueryStatsRecord> = per_pass_stats_raw
        .iter()
        .filter_map(|s| s.as_ref().map(stats_to_record))
        .collect();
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
    #[allow(
        clippy::cast_precision_loss,
        reason = "display-only timing output; nanosecond values fit in f64 for typical query durations"
    )]
    let (cold_s, hot_min_s, hot_med_s) = (
        cold as f64 / 1e9,
        hot_min as f64 / 1e9,
        hot_median as f64 / 1e9,
    );
    println!(
        "  Q{display_idx:<2}  cold={cold_s:7.4}s  hot_min={hot_min_s:7.4}s  hot_med={hot_med_s:7.4}s  rows={rows_returned}{verify_suffix}"
    );
    QueryRecord {
        index: display_idx,
        category,
        cold_ns: cold,
        hot_min_ns: hot_min,
        hot_median_ns: hot_median,
        hot_max_ns: Some(hot_max),
        runs_ns,
        stream_timings: Vec::new(),
        per_pass_stats,
        query_stats,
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
    elapsed_ns: u64,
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
                        if let Err(e) = execute_one_pass(&conn, sql, None).map(|_| ()) {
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
                            Ok((elapsed_ns, rows, digest, _stats)) => {
                                samples.push(StreamSample {
                                    stream_id,
                                    iteration: pass + 1,
                                    display_idx: *display_idx,
                                    elapsed_ns,
                                    rows_returned: rows,
                                    result_sha256: digest,
                                    error: None,
                                });
                            }
                            Err(err) => samples.push(StreamSample {
                                stream_id,
                                iteration: pass + 1,
                                display_idx: *display_idx,
                                elapsed_ns: 0,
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

        let mut runs_ns: Vec<u64> = Vec::new();
        let mut stream_timings = Vec::with_capacity(samples.len());
        let mut first_err: Option<String> = None;
        let mut first_rows: Option<u64> = None;
        let mut row_mismatch: Option<String> = None;
        let mut result_sha256: Option<String> = None;
        let mut first_pass_ns: Option<u64> = None;

        for s in samples {
            if let Some(err) = s.error {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            }
            if first_pass_ns.is_none() && s.stream_id == 0 && s.iteration == 1 {
                first_pass_ns = Some(s.elapsed_ns);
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
            runs_ns.push(s.elapsed_ns);
            stream_timings.push(StreamTiming {
                stream_id: s.stream_id,
                iteration: s.iteration,
                elapsed_ns: s.elapsed_ns,
            });
        }

        if let Some(err) = first_err {
            println!("  Q{display_idx:<2} ERROR (multistream): {err}");
            records.push(QueryRecord {
                index: *display_idx,
                category,
                cold_ns: 0,
                hot_min_ns: 0,
                hot_median_ns: 0,
                hot_max_ns: None,
                runs_ns,
                stream_timings,
                per_pass_stats: Vec::new(),
                query_stats: None,
                rows_returned: first_rows.unwrap_or(0),
                result_sha256,
                verified: None,
                verification_error: None,
                error: Some(err),
            });
            continue;
        }

        let cold = first_pass_ns
            .or_else(|| runs_ns.first().copied())
            .unwrap_or(0);
        let hot_min = runs_ns.iter().copied().min().unwrap_or(cold);
        let hot_max = runs_ns.iter().copied().max().unwrap_or(cold);
        let hot_median = median_ns(&runs_ns);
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
        #[allow(
            clippy::cast_precision_loss,
            reason = "display-only timing output; nanosecond values fit in f64 for typical query durations"
        )]
        let (hot_min_s, hot_med_s, hot_max_s) = (
            hot_min as f64 / 1e9,
            hot_median as f64 / 1e9,
            hot_max as f64 / 1e9,
        );
        println!(
            "  Q{display_idx:<2}  min={hot_min_s:7.4}s  med={hot_med_s:7.4}s  max={hot_max_s:7.4}s  rows={rows_returned}  (n={}){verify_suffix}",
            runs_ns.len()
        );
        records.push(QueryRecord {
            index: *display_idx,
            category,
            cold_ns: cold,
            hot_min_ns: hot_min,
            hot_median_ns: hot_median,
            hot_max_ns: Some(hot_max),
            runs_ns,
            stream_timings,
            per_pass_stats: Vec::new(),
            query_stats: None,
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
pub(crate) fn run_engine(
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
    collect_stats: bool,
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
                let mut conn = open_db_connection(&endpoint, db_path_str, eff.timeout_secs)?;
                if collect_stats {
                    conn.enable_query_stats(LogFileStatsProvider::from_process(&hyper));
                }
                let conn = conn;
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
                    let mut conn = open_db_connection(&endpoint, db_path_str, eff.timeout_secs)?;
                    if collect_stats {
                        conn.enable_query_stats(LogFileStatsProvider::from_process(&hyper));
                    }
                    let conn = conn;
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
    let total_cold_ns: u64 = ok_recs
        .iter()
        .map(|q| q.cold_ns)
        .fold(0_u64, u64::saturating_add);
    let total_hot_min_ns: u64 = ok_recs
        .iter()
        .map(|q| q.hot_min_ns)
        .fold(0_u64, u64::saturating_add);
    let total_hot_med_ns: u64 = ok_recs
        .iter()
        .map(|q| q.hot_median_ns)
        .fold(0_u64, u64::saturating_add);
    #[allow(
        clippy::cast_precision_loss,
        reason = "geomean of ns values; precision loss is acceptable for summary statistics"
    )]
    let hot_mins_f: Vec<f64> = ok_recs.iter().map(|q| q.hot_min_ns as f64).collect();
    let summary = SummaryStats {
        total_cold_ns,
        total_hot_min_ns,
        total_hot_median_ns: total_hot_med_ns,
        geomean_hot_min_ns: geomean(&hot_mins_f),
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
            {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "display-only conversion of ns u64 to f64 seconds"
                )]
                let (disp_cold, disp_min, disp_med) = (
                    summary.total_cold_ns as f64 / 1e9,
                    summary.total_hot_min_ns as f64 / 1e9,
                    summary.total_hot_median_ns as f64 / 1e9,
                );
                println!(
                    "  TOTAL ({rows_label}): cold={disp_cold:.3}s  hot_min={disp_min:.3}s  hot_med={disp_med:.3}s  geomean={:.4}s  (ok={}, err={}{verify_label})",
                    summary.geomean_hot_min_ns / 1e9,
                    summary.passed,
                    summary.failed
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
