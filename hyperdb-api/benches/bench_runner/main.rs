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
//!   --config hyperdb-api/benches/bench_runner/suites/sample/suite.toml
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

mod config;
mod download;
mod history;
mod report;
mod runner;
mod sql;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use tempfile::TempDir;

use config::{
    CliArgs, ColdMode, Compression, EngineSpec, HashMode, StreamOrder, load_suite_config,
    parse_hyperd_spec, parse_hyperd_version_spec, parse_param_kv, parse_transport,
    resolve_effective_config,
};
use download::{
    cleanup_downloaded_datasets, default_hyperd_spec, detect_hyperd_version, is_url,
    resolve_hyperd_path, resolve_hyperd_version, resolve_sql_file, write_file_with_dirs,
};
use history::{
    RunRecord, machine_info, rebuild_history_tables, resolve_baseline, run_id_from_path, save_run,
    save_to_history,
};
use report::{
    format_comparison_markdown, format_single_summary_markdown, list_runs, print_comparison,
};
use runner::{execute_load_plan, prepare_load_plan, run_engine};
use sql::{load_selected_queries, unique_query_cache_name};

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
  --scale-factor <SF>       Override [dataset.generator].scale_factor (e.g. 1, 10, 0.1)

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
  --no-query-stats          Disable hyperd query stats collection (omits compile/cpu/storage fields)
  --compare <TARGET>        Compare against 'latest', id, label, version, or JSON path
  --diff <BASE> <CAND>      Compare two saved runs without starting hyperd and exit
  --list-runs               List saved runs in history directory and exit
  --readme                  Print the suite's [meta].readme (how it runs, resources needed) and exit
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
    let mut scale_factor_override = None;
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
    let mut no_query_stats = false;
    let mut compare = None;
    let mut diff = None;
    let mut list_runs = false;
    let mut show_readme = false;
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
            "--scale-factor" => {
                scale_factor_override = Some(args.next().ok_or("--scale-factor requires a value")?);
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
            "--no-query-stats" => no_query_stats = true,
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
            "--readme" => show_readme = true,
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
        scale_factor_override,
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
        no_query_stats,
        compare,
        diff,
        list_runs,
        show_readme,
        rebuild_tables,
        tags,
        notes,
        machine_id,
        json_out,
        markdown_out,
    })
}

fn run_main() -> Result<(), String> {
    let cli = parse_args()?;
    let (config_path, suite) = load_suite_config(&cli.config)?;
    if cli.show_readme {
        if suite.meta.readme.trim().is_empty() {
            println!("Suite '{}' has no [meta].readme.", suite.meta.suite);
        } else {
            println!("{}", suite.meta.readme.trim_end());
        }
        return Ok(());
    }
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
                !cli.no_query_stats,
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
                !cli.no_query_stats,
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
