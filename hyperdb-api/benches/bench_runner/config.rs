// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Suite TOML configuration schema, CLI types, validation, and effective config resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use hyperdb_api::TransportMode;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::download::{is_url, path_for_hyperd, sanitize_filename, url_basename};

const EXPECTED_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuiteConfig {
    pub(crate) meta: MetaSection,
    #[serde(default)]
    pub(crate) hyper: HyperSection,
    #[serde(default)]
    pub(crate) setup: SetupSection,
    pub(crate) queries: QueriesSection,
    #[serde(default)]
    pub(crate) dataset: DatasetSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetaSection {
    pub(crate) suite: String,
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) upstream_repo: String,
    #[serde(default)]
    pub(crate) upstream_commit: String,
    #[serde(default)]
    pub(crate) license_notice: String,
    #[serde(default)]
    pub(crate) official: bool,
    #[serde(default)]
    pub(crate) category: String,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "accepted in suite.toml for human-readable documentation"
    )]
    pub(crate) notes: String,
    /// Human-readable description of how the suite runs and what resources it
    /// needs (disk, RAM, network, tools). Printed by `--readme`.
    #[serde(default)]
    pub(crate) readme: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HyperSection {
    #[serde(default)]
    pub(crate) compression: Option<String>,
    #[serde(default)]
    pub(crate) transport: Option<String>,
    #[serde(default)]
    pub(crate) cold_mode: Option<String>,
    #[serde(default)]
    pub(crate) params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetupSection {
    #[serde(default)]
    pub(crate) create_sql: String,
    #[serde(default)]
    pub(crate) create_sql_sha256: String,
    #[serde(default)]
    pub(crate) inline_sql: Vec<String>,
    #[serde(default)]
    pub(crate) dataset_placeholder: String,
    #[serde(default)]
    pub(crate) row_count_sql: String,
    #[serde(default)]
    pub(crate) rows: Option<u64>,
    #[serde(default)]
    pub(crate) benchmark_load: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryExpectation {
    #[serde(default)]
    pub(crate) rows: Option<u64>,
    #[serde(default)]
    pub(crate) sha256: String,
    #[serde(default)]
    pub(crate) hash_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueriesSection {
    #[serde(default)]
    pub(crate) source: String,
    #[serde(default)]
    pub(crate) source_sha256: String,
    #[serde(default)]
    pub(crate) format: Option<String>,
    #[serde(default)]
    pub(crate) files: Vec<String>,
    #[serde(default)]
    pub(crate) files_sha256: Vec<String>,
    #[serde(default)]
    pub(crate) inline: Vec<String>,
    #[serde(default)]
    pub(crate) index_base: usize,
    #[serde(default)]
    pub(crate) include: QueryInclude,
    #[serde(default)]
    pub(crate) categories: BTreeMap<String, String>,
    #[serde(default = "default_one")]
    pub(crate) concurrency: usize,
    #[serde(default)]
    pub(crate) stream_order: Option<String>,
    #[serde(default)]
    pub(crate) stream_seed: Option<u64>,
    #[serde(default)]
    pub(crate) hash_mode: Option<String>,
    #[serde(default)]
    pub(crate) expected: BTreeMap<String, QueryExpectation>,
    #[serde(default)]
    pub(crate) warmup_runs: usize,
    #[serde(default = "default_runs")]
    pub(crate) runs: usize,
    #[serde(default)]
    pub(crate) timeout_secs: u64,
}

pub(crate) fn default_one() -> usize {
    1
}

fn default_scale_factor() -> String {
    "1".to_string()
}

fn default_true() -> bool {
    true
}

fn default_runs() -> usize {
    3
}

#[derive(Debug, Clone, Default)]
pub(crate) enum QueryInclude {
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
pub(crate) struct DatasetFile {
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) sha256: String,
    #[serde(default)]
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) path: String,
}

/// `[dataset.generator]`: an external tool that produces the dataset files
/// (for example `tpchgen-cli` for TPC-H). Output is cached per scale factor
/// under `<work-dir>/data/sf<scale_factor>/`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeneratorSection {
    /// Executable name (looked up on `PATH`, then `~/.cargo/bin`).
    pub(crate) command: String,
    /// Arguments. `{scale_factor}` and `{output_dir}` are substituted.
    #[serde(default)]
    pub(crate) args: Vec<String>,
    /// Default scale factor (digits and `.` only); `--scale-factor` overrides it.
    #[serde(default = "default_scale_factor")]
    pub(crate) scale_factor: String,
    /// Files the generator must produce inside `{output_dir}`. The cache is
    /// considered complete only when all of them exist.
    pub(crate) outputs: Vec<String>,
    /// crates.io crate to `cargo install --locked` when `command` is missing
    /// (only attempted with `--download`). Empty = never auto-install.
    #[serde(default)]
    pub(crate) install_crate: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DatasetSection {
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) sha256: String,
    #[serde(default)]
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) files: Vec<DatasetFile>,
    #[serde(default)]
    pub(crate) generator: Option<GeneratorSection>,
    #[serde(default)]
    pub(crate) db_filename: String,
    #[serde(default = "default_true")]
    pub(crate) keep_downloaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamOrder {
    Sequential,
    Rotated,
    Shuffled,
}

impl StreamOrder {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "sequential" => Ok(StreamOrder::Sequential),
            "rotated" => Ok(StreamOrder::Rotated),
            "shuffled" => Ok(StreamOrder::Shuffled),
            other => Err(format!(
                "invalid stream_order: '{other}' (expected sequential|rotated|shuffled)"
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            StreamOrder::Sequential => "sequential",
            StreamOrder::Rotated => "rotated",
            StreamOrder::Shuffled => "shuffled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HashMode {
    Ordered,
    Unordered,
}

impl HashMode {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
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
pub(crate) enum ColdMode {
    None,
    Restart,
}

impl ColdMode {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Ok(ColdMode::None),
            "restart" => Ok(ColdMode::Restart),
            other => Err(format!(
                "invalid cold_mode: '{other}' (expected none|restart)"
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ColdMode::None => "none",
            ColdMode::Restart => "restart",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compression {
    Zstd,
    Default,
}

impl Compression {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "zstd" => Ok(Compression::Zstd),
            "default" => Ok(Compression::Default),
            other => Err(format!(
                "invalid compression: '{other}' (expected zstd|default)"
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Compression::Zstd => "zstd",
            Compression::Default => "default",
        }
    }
}

pub(crate) fn parse_transport(s: &str) -> Result<TransportMode, String> {
    match s.to_ascii_lowercase().as_str() {
        "tcp" => Ok(TransportMode::Tcp),
        "ipc" => Ok(TransportMode::Ipc),
        other => Err(format!("invalid transport: '{other}' (expected tcp|ipc)")),
    }
}

pub(crate) fn transport_as_str(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::Tcp => "tcp",
        TransportMode::Ipc => "ipc",
        _ => "other",
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HyperdSpec {
    pub(crate) label: Option<String>,
    pub(crate) path: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) enum EngineSpec {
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
pub(crate) struct CliArgs {
    pub(crate) config: PathBuf,
    pub(crate) work_dir: Option<PathBuf>,
    pub(crate) hyperds: Vec<EngineSpec>,
    pub(crate) single_label: Option<String>,
    pub(crate) db_override: Option<PathBuf>,
    pub(crate) data_override: Option<PathBuf>,
    pub(crate) data_dir_override: Option<PathBuf>,
    pub(crate) rows_override: Option<u64>,
    pub(crate) scale_factor_override: Option<String>,
    pub(crate) queries_override: Option<String>,
    pub(crate) runs_override: Option<usize>,
    pub(crate) warmup_override: Option<usize>,
    pub(crate) concurrency_override: Option<usize>,
    pub(crate) stream_order_override: Option<StreamOrder>,
    pub(crate) stream_seed_override: Option<u64>,
    pub(crate) verify: bool,
    pub(crate) verify_mode_override: Option<HashMode>,
    pub(crate) strict_verify: bool,
    pub(crate) transport_override: Option<TransportMode>,
    pub(crate) cold_mode_override: Option<ColdMode>,
    pub(crate) compression_override: Option<Compression>,
    pub(crate) timeout_override: Option<u64>,
    pub(crate) extra_params: BTreeMap<String, String>,
    pub(crate) download: bool,
    pub(crate) setup_only: bool,
    pub(crate) bench_load: bool,
    pub(crate) force_load: bool,
    pub(crate) skip_load: bool,
    pub(crate) history_dir_override: Option<PathBuf>,
    pub(crate) save_path: Option<PathBuf>,
    pub(crate) no_save: bool,
    pub(crate) no_query_stats: bool,
    pub(crate) compare: Option<String>,
    pub(crate) diff: Option<(String, String)>,
    pub(crate) list_runs: bool,
    pub(crate) show_readme: bool,
    pub(crate) rebuild_tables: bool,
    pub(crate) tags: Vec<String>,
    pub(crate) notes: Option<String>,
    pub(crate) machine_id: Option<String>,
    pub(crate) json_out: Option<PathBuf>,
    pub(crate) markdown_out: Option<PathBuf>,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "resolved configuration mirrors independent boolean options"
)]
pub(crate) struct EffectiveRunConfig {
    pub(crate) suite_dir: PathBuf,
    pub(crate) work_dir: PathBuf,
    pub(crate) history_dir: PathBuf,
    pub(crate) sql_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    /// Effective scale factor when `[dataset.generator]` is configured.
    pub(crate) scale_factor: Option<String>,
    pub(crate) db_path: PathBuf,
    pub(crate) transport: TransportMode,
    pub(crate) cold_mode: ColdMode,
    pub(crate) compression: Compression,
    pub(crate) hyperd_params: BTreeMap<String, String>,
    pub(crate) rows: Option<u64>,
    pub(crate) index_base: usize,
    pub(crate) warmup_runs: usize,
    pub(crate) runs: usize,
    pub(crate) concurrency: usize,
    pub(crate) stream_order: StreamOrder,
    pub(crate) stream_seed: u64,
    pub(crate) verify: bool,
    pub(crate) hash_mode: HashMode,
    pub(crate) strict_verify: bool,
    pub(crate) timeout_secs: u64,
    pub(crate) benchmark_load: bool,
    pub(crate) official_effective: bool,
    pub(crate) unofficial_reasons: Vec<String>,
}

pub(crate) fn parse_param_kv(raw: &str) -> Result<(String, String), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid --param '{raw}' (expected KEY=VALUE)"))?;
    let normalized = k.trim().replace('-', "_");
    if normalized.is_empty() {
        return Err(format!("invalid --param '{raw}': empty key"));
    }
    Ok((normalized, v.to_string()))
}

pub(crate) fn parse_hyperd_spec(raw: &str) -> HyperdSpec {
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

pub(crate) fn parse_query_list(
    spec: &str,
    total: usize,
    index_base: usize,
) -> Result<Vec<usize>, String> {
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

pub(crate) fn load_suite_config(raw_path: &Path) -> Result<(PathBuf, SuiteConfig), String> {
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

/// Scale factors become directory names (`sf<N>`), so accept only digits and
/// a single `.` (e.g. `1`, `10`, `0.1`).
pub(crate) fn validate_scale_factor(sf: &str) -> Result<(), String> {
    let ok = !sf.is_empty()
        && sf.chars().all(|c| c.is_ascii_digit() || c == '.')
        && sf.matches('.').count() <= 1
        && sf.chars().any(|c| c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid scale factor '{sf}' (expected digits with an optional '.', e.g. 1, 10, 0.1)"
        ))
    }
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

pub(crate) fn validate_suite_config(suite: &SuiteConfig) -> Result<(), String> {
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
            "generator" => {
                if suite.dataset.generator.is_none() {
                    return Err(
                        "[dataset].kind = \"generator\" requires a [dataset.generator] section"
                            .to_string(),
                    );
                }
            }
            other => {
                return Err(format!(
                    "invalid [dataset].kind: '{other}' (expected none|parquet|file|generator)"
                ));
            }
        }
    }
    if let Some(g) = &suite.dataset.generator {
        if g.command.trim().is_empty() {
            return Err("[dataset.generator].command must not be empty".to_string());
        }
        if g.outputs.is_empty() {
            return Err("[dataset.generator].outputs must list the expected files".to_string());
        }
        for o in &g.outputs {
            validate_single_filename("[dataset.generator].outputs", o)?;
        }
        validate_scale_factor(&g.scale_factor)?;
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

pub(crate) fn resolve_dataset_entry_filename(df: &DatasetFile) -> Option<String> {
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

pub(crate) fn validate_hyperd_version(version: &str) -> Result<(), String> {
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

pub(crate) fn parse_hyperd_version_spec(raw: &str) -> Result<EngineSpec, String> {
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

pub(crate) fn resolve_effective_config(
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

    let scale_factor = if let Some(g) = &suite.dataset.generator {
        let sf = cli
            .scale_factor_override
            .clone()
            .unwrap_or_else(|| g.scale_factor.clone());
        validate_scale_factor(&sf)?;
        Some(sf)
    } else if cli.scale_factor_override.is_some() {
        return Err("--scale-factor requires a [dataset.generator] section".to_string());
    } else {
        None
    };

    let db_path = if let Some(db) = &cli.db_override {
        db.clone()
    } else if !suite.dataset.db_filename.is_empty() {
        let name = match &scale_factor {
            Some(sf) => suite.dataset.db_filename.replace("{scale_factor}", sf),
            None => suite.dataset.db_filename.clone(),
        };
        data_dir.join(name)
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
        scale_factor,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_factor_validation() {
        for ok in ["1", "10", "0.1", "100"] {
            assert!(validate_scale_factor(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "1.2.3", "../1", "1e3", "-1", "1/2"] {
            assert!(validate_scale_factor(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn generator_section_parses_with_defaults() {
        let d: DatasetSection = toml::from_str(
            "kind = \"generator\"\n[generator]\ncommand = \"tpchgen-cli\"\noutputs = [\"a.parquet\"]",
        )
        .unwrap();
        let g = d.generator.unwrap();
        assert_eq!(g.scale_factor, "1");
        assert!(g.args.is_empty());
        assert!(g.install_crate.is_empty());
    }

    #[test]
    fn keep_downloaded_defaults_to_true_when_unspecified() {
        let kept: DatasetSection = toml::from_str("kind = \"parquet\"").unwrap();
        assert!(kept.keep_downloaded);
        let removed: DatasetSection =
            toml::from_str("kind = \"parquet\"\nkeep_downloaded = false").unwrap();
        assert!(!removed.keep_downloaded);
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
}
