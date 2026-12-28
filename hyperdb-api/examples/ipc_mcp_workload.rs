// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! TCP vs IPC (Unix domain socket / Windows named pipe) on MCP-shaped workloads.
//!
//! One `HyperProcess` per transport. For each workload the two transports are
//! measured **interleaved** (TCP, IPC, TCP, IPC, ...) so machine drift lands on
//! both arms equally. Workloads:
//!
//! - `connect`: a fresh `Connection::new` (+ close) per iteration.
//! - `select_1`: `SELECT 1` drained to completion on a persistent connection.
//! - `fetch_<N>`: `generate_series(1, N)` four-column result drained chunk by
//!   chunk (1k / 100k / 1M rows), on a persistent connection.
//!
//! Each workload runs 3 discarded warm-ups, then `ITERS` measured iterations
//! (default 25). Percentiles are nearest-rank. Run in release mode:
//!
//! ```text
//! cargo run --release -p hyperdb-api --example ipc_mcp_workload [-- <iters>] [--raw]
//! ```
//!
//! `--raw` additionally prints every measured sample (ms) per workload/transport.

use hyperdb_api::{Connection, CreateMode, HyperProcess, Parameters, Result, TransportMode};
use std::time::Instant;

const WARMUPS: usize = 3;
const FETCH_SIZES: [u64; 3] = [1_000, 100_000, 1_000_000];

/// Nearest-rank percentile over an already-sorted slice (`pct` in 1..=100).
fn nearest_rank(sorted: &[f64], pct: usize) -> f64 {
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

struct Arm {
    label: &'static str,
    hyper: HyperProcess,
    conn: Connection,
    db_path: String,
    samples: Vec<f64>,
}

impl Arm {
    fn start(label: &'static str, mode: TransportMode) -> Result<Self> {
        let dir = "test_results/ipc_mcp_workload";
        std::fs::create_dir_all(dir).ok();
        let mut params = Parameters::new();
        params.set("log_dir", dir);
        params.set_transport_mode(mode);
        let hyper = HyperProcess::new(None, Some(&params))?;
        let db_path = format!("{dir}/{label}.hyper");
        let conn = Connection::new(&hyper, &db_path, CreateMode::CreateAndReplace)?;
        println!(
            "[{label}] transport_mode={:?} endpoint={:?}",
            hyper.transport_mode(),
            hyper.endpoint()
        );
        Ok(Self {
            label,
            hyper,
            conn,
            db_path,
            samples: Vec::new(),
        })
    }
}

/// Drain a query to completion, returning the number of rows seen.
fn drain(conn: &Connection, sql: &str) -> Result<usize> {
    let mut rows = conn.execute_query(sql)?;
    let mut n = 0usize;
    while let Some(chunk) = rows.next_chunk()? {
        n += chunk.len();
    }
    Ok(n)
}

fn fetch_sql(n: u64) -> String {
    format!(
        "SELECT i::INT AS id, (i % 10)::INT AS sensor_id, \
         (i::DOUBLE PRECISION * 0.1) AS value, \
         (1700000000000::BIGINT + i::BIGINT * 1000) AS ts \
         FROM generate_series(1, {n}) AS s(i)"
    )
}

/// Runs `op` against each arm, alternating arms per iteration.
fn measure(
    name: &str,
    iters: usize,
    raw: bool,
    arms: &mut [Arm],
    mut op: impl FnMut(&mut Arm) -> Result<()>,
) -> Result<()> {
    for arm in arms.iter_mut() {
        arm.samples.clear();
    }
    for i in 0..WARMUPS + iters {
        for arm in arms.iter_mut() {
            let t0 = Instant::now();
            op(arm)?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if i >= WARMUPS {
                arm.samples.push(ms);
            }
        }
    }
    let mut medians = Vec::new();
    for arm in arms.iter_mut() {
        if raw {
            let joined: Vec<String> = arm.samples.iter().map(|s| format!("{s:.3}")).collect();
            println!("RAW {name} {}: {}", arm.label, joined.join(" "));
        }
        arm.samples.sort_by(f64::total_cmp);
        medians.push((
            nearest_rank(&arm.samples, 50),
            nearest_rank(&arm.samples, 95),
        ));
    }
    let (tcp, ipc) = (medians[0], medians[1]);
    println!(
        "{name:<14} n={iters:<3} TCP median {:>9.3} p95 {:>9.3} | IPC median {:>9.3} p95 {:>9.3} | delta median {:>+7.1}% p95 {:>+7.1}%",
        tcp.0,
        tcp.1,
        ipc.0,
        ipc.1,
        (ipc.0 / tcp.0 - 1.0) * 100.0,
        (ipc.1 / tcp.1 - 1.0) * 100.0,
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let raw = args.iter().any(|a| a == "--raw");
    let iters: usize = args
        .iter()
        .find_map(|a| a.parse().ok())
        .unwrap_or(25)
        .max(20);

    println!(
        "host={} iterations={iters} warmups={WARMUPS} (percentiles: nearest-rank; ms; delta = IPC vs TCP, negative = IPC faster)",
        std::env::consts::OS
    );
    let mut arms = [
        Arm::start("tcp", TransportMode::Tcp)?,
        Arm::start("ipc", TransportMode::Ipc)?,
    ];

    // connect: fresh connection per iteration, opened via the arm's HyperProcess.
    measure("connect", iters, raw, &mut arms, |arm| {
        let c = Connection::new(&arm.hyper, &arm.db_path, CreateMode::DoNotCreate)?;
        c.close()
    })?;

    measure("select_1", iters, raw, &mut arms, |arm| {
        let n = drain(&arm.conn, "SELECT 1")?;
        assert_eq!(n, 1, "SELECT 1 returned {n} rows");
        Ok(())
    })?;

    for n in FETCH_SIZES {
        let sql = fetch_sql(n);
        let expected = usize::try_from(n).expect("row count fits usize");
        measure(&format!("fetch_{n}"), iters, raw, &mut arms, |arm| {
            let got = drain(&arm.conn, &sql)?;
            assert_eq!(
                got, expected,
                "fetch_{n} on {} returned {got} rows",
                arm.label
            );
            Ok(())
        })?;
    }

    for arm in arms {
        let Arm { conn, db_path, .. } = arm;
        conn.close()?;
        std::fs::remove_file(&db_path).ok();
    }
    Ok(())
}
