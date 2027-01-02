// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Terminal run listing, Markdown summary/comparison formatting, and mismatch warnings.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use crate::history::{RunRecord, load_all_history, run_id_from_path};

pub(crate) fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

pub(crate) fn list_runs(history_dir: &Path) {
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
            #[allow(
                clippy::cast_precision_loss,
                reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
            )]
            let hot_min_s = r.summary.total_hot_min_ns as f64 / 1e9;
            (
                format!("{hot_min_s:.3}s"),
                format!("{:.4}s", r.summary.geomean_hot_min_ns / 1e9),
            )
        };
        println!(
            "{ts:<20} {id:<30} {label:<16} {version:<26} {:<11} {cold_mode:<9} {rows_str:>10} {load_str:>8} {hot_min_str:>10} {geomean_str:>10}",
            r.data_source,
        );
    }
}

pub(crate) fn format_single_summary_markdown(rec: &RunRecord) -> String {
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
            #[allow(
                clippy::cast_precision_loss,
                reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
            )]
            let _ = writeln!(
                out,
                "| Q{} | {:.4} | {:.4} | {:.4} | {} |",
                q.index,
                q.cold_ns as f64 / 1e9,
                q.hot_min_ns as f64 / 1e9,
                q.hot_median_ns as f64 / 1e9,
                q.rows_returned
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
        #[allow(
            clippy::cast_precision_loss,
            reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
        )]
        let _ = writeln!(
            out,
            "| **TOTAL** | **{:.3}** | **{:.3}** | **{:.3}** | {} ok / {} err |",
            rec.summary.total_cold_ns as f64 / 1e9,
            rec.summary.total_hot_min_ns as f64 / 1e9,
            rec.summary.total_hot_median_ns as f64 / 1e9,
            rec.summary.passed,
            rec.summary.failed
        );
    }
    out
}

pub(crate) fn format_comparison_markdown(baseline: &RunRecord, others: &[&RunRecord]) -> String {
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
            " {} (s) | Δ ({} vs {}) |",
            first_line(&o.label),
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
            #[allow(
                clippy::cast_precision_loss,
                reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
            )]
            Some(q) => format!("{:.4}", q.hot_min_ns as f64 / 1e9),
        };
        let _ = write!(out, "| Q{qid} | {base_cell} |");

        for o in others {
            let oq = o.queries.iter().find(|q| q.index == *qid);
            match oq {
                None => out.push_str(" — | — |"),
                Some(q) if q.error.is_some() => out.push_str(" ERR | — |"),
                Some(q) => {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
                    )]
                    let delta_cell = if let Some(b) = bq
                        && b.error.is_none()
                        && b.hot_min_ns > 0
                    {
                        let q_s = q.hot_min_ns as f64 / 1e9;
                        let b_s = b.hot_min_ns as f64 / 1e9;
                        let pct = (q_s - b_s) / b_s * 100.0;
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
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
                    )]
                    let _ = write!(out, " {:.4} | {delta_cell} |", q.hot_min_ns as f64 / 1e9);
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
        #[allow(
            clippy::cast_precision_loss,
            reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
        )]
        let base_total: f64 = baseline
            .queries
            .iter()
            .filter(|q| common_qids.contains(&q.index))
            .map(|q| q.hot_min_ns as f64 / 1e9)
            .sum();
        let _ = write!(out, "| **{total_label}** | **{base_total:.3}** |");
        for o in others {
            #[allow(
                clippy::cast_precision_loss,
                reason = "display-only conversion of ns u64 to f64 seconds; typical query durations fit within f64 mantissa"
            )]
            let other_total: f64 = o
                .queries
                .iter()
                .filter(|q| common_qids.contains(&q.index))
                .map(|q| q.hot_min_ns as f64 / 1e9)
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

pub(crate) fn print_comparison(
    baseline_id: Option<&str>,
    baseline: &RunRecord,
    other_ids: &[Option<&str>],
    others: &[&RunRecord],
) {
    println!("\n=== Comparison (hot_min; negative Δ = faster) ===");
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
