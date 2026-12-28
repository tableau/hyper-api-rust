# Windows Named Pipe: DACL verification and MCP-workload perf (issue #302)

- **Date:** 2026-12-27
- **Host:** Windows 11 Enterprise 10.0.26200
- **hyperd:** `main.0.0.27579.r177441d5` from `.hyperd/current`, matching the
  `0.0.27579` pin in `hyperdb-bootstrap/hyperd-version.toml`
  (the issue text still says `0.0.26479`)
- **Scope:** verification only. The sole code change is the new example
  `hyperdb-api/examples/ipc_mcp_workload.rs`. Nothing was tuned.

## Part 1: DACL

### Pipe name

The issue says `\\.\pipe\hyper-<pid>`. The code names it
`hyper-<client pid>-<seq>` (`hyperdb-api/src/process.rs`), using the *client*
process id, not hyperd's. Observed: `\\.\pipe\hyper-56012-0`, then
`\\.\pipe\hyper-54184-0`.

### Live ACL

`Get-Acl` cannot read pipe paths (`Cannot find path '\\.\pipe\hyper-56012-0'
because it does not exist`), so the descriptor was read with Sysinternals
`accesschk -l` and with `GetNamedSecurityInfo` +
`ConvertSecurityDescriptorToStringSecurityDescriptor`. A plain `accesschk`
call failed once with `All pipe instances are busy`; this is transient and a
retry succeeded.

```text
> accesschk.exe -accepteula -nobanner -l \\.\pipe\hyper-56012-0
\\.\pipe\hyper-56012-0
  DESCRIPTOR FLAGS:
      [SE_DACL_PRESENT]
      [SE_DACL_PROTECTED]
      [SE_SELF_RELATIVE]
  OWNER: SFDC\ssteiner
  [0] ACCESS_ALLOWED_ACE_TYPE: SFDC\ssteiner
          [OBJECT_INHERIT_ACE]
          [CONTAINER_INHERIT_ACE]
        FILE_APPEND_DATA
        FILE_READ_ATTRIBUTES
        FILE_READ_DATA
        FILE_READ_EA
        FILE_WRITE_ATTRIBUTES
        FILE_WRITE_DATA
        FILE_WRITE_EA
        SYNCHRONIZE
        READ_CONTROL

SDDL (owner/group/dacl): O:S-1-5-21-208499875-769537838-1236795852-661286G:DUD:P(A;OICI;0x12019f;;;S-1-5-21-208499875-769537838-1236795852-661286)
Current user SID: S-1-5-21-208499875-769537838-1236795852-661286
```

The DACL is protected (`P`) and holds exactly one allow ACE, for the creating
user's SID, with mask `0x12019f` (`FILE_GENERIC_READ | FILE_GENERIC_WRITE`,
i.e. `FRFW`). This matches the issue's predicted
`D:P(A;OICI;FRFW;;;<current-user-SID>)`.

### Second-user connection

Probe script `pipe_probe_client.ps1` opens a
`System.IO.Pipes.NamedPipeClientStream('.', <name>, InOut)` with a 3 s timeout
and prints the outcome. Pipe under test: `hyper-54184-0`, held open by a
`HyperProcess` in `TransportMode::Ipc`.

Owner control, run by me (raw output pasted by the operator):

```text
PS> powershell -NoProfile -ExecutionPolicy Bypass -File D:\tmp\pipe_probe_client.ps1 -PipeName hyper-54184-0
whoami : SFDC\ssteiner
SID    : S-1-5-21-208499875-769537838-1236795852-661286
pipe   : \\.\pipe\hyper-54184-0
RESULT : CONNECTED (not denied)
```

Second local user `hyperprobe`, launched with
`PsExec.exe -u hyperprobe -p <pw> powershell ... pipe_probe_client.ps1 -PipeName hyper-54184-0`
from an elevated shell: the operator reported the connection was **denied**.
**Caveat:** only that summary was relayed, not the raw output, so the exact
exception text is not captured here. The temporary account was deleted
afterwards.

**Conclusion:** the owner-only DACL holds at runtime, and a second local
account is refused. Treating this as confirmed rests on the ACL dump above
plus the operator's report; re-run step 3 and paste the output if a raw
transcript is needed.

## Part 2: TCP vs Named Pipe on MCP-shaped workloads

Example: `cargo run --release -p hyperdb-api --example ipc_mcp_workload -- 25 --raw`.
One `HyperProcess` per transport, both alive at once; TCP and IPC alternate on
every iteration so drift hits both arms equally. 3 discarded warm-ups, 25
measured iterations, nearest-rank percentiles, milliseconds. `connect` is a
fresh `Connection::new` + close per iteration; the other workloads drain a
query on a persistent connection. Delta is IPC vs TCP; negative means the pipe
is faster.

### Run 1, raw output

```text
host=windows iterations=25 warmups=3 (percentiles: nearest-rank; ms; delta = IPC vs TCP, negative = IPC faster)
[tcp] transport_mode=Tcp endpoint=Some("127.0.0.1:58504")
[ipc] transport_mode=Ipc endpoint=Some("\\\\.\\pipe\\hyper-31216-0")
RAW connect tcp: 4.953 5.360 5.164 5.800 6.825 5.850 6.110 10.340 10.989 8.778 6.690 6.136 10.012 6.391 12.581 6.069 7.581 7.746 12.234 7.847 10.123 5.228 7.561 6.720 6.338
RAW connect ipc: 4.038 4.822 5.611 5.442 7.167 6.317 8.531 6.317 9.343 8.636 5.138 5.357 8.451 6.474 5.218 5.090 9.591 10.183 5.856 9.614 5.222 6.586 5.855 6.937 6.402
connect        n=25  TCP median     6.720 p95    12.234 | IPC median     6.317 p95     9.614 | delta median    -6.0% p95   -21.4%
RAW select_1 tcp: 2.280 1.773 1.635 1.480 1.719 2.456 2.823 2.263 1.923 1.855 1.916 1.278 1.298 1.300 1.441 1.808 1.534 1.359 1.552 1.971 1.897 2.311 1.967 1.375 1.668
RAW select_1 ipc: 1.320 1.718 1.690 1.027 1.116 1.499 1.837 1.594 1.488 1.444 1.868 0.863 1.076 1.365 1.576 1.652 1.184 1.454 1.141 1.650 1.420 1.257 1.024 1.048 0.998
select_1       n=25  TCP median     1.773 p95     2.456 | IPC median     1.420 p95     1.837 | delta median   -19.9% p95   -25.2%
RAW fetch_1000 tcp: 1.976 2.428 2.183 1.864 2.285 1.935 2.367 2.522 2.388 2.055 2.289 2.114 2.483 1.996 2.008 2.220 1.893 1.782 1.736 1.824 1.850 1.742 1.807 1.913 1.877
RAW fetch_1000 ipc: 1.621 1.539 1.557 2.230 1.844 1.759 1.937 2.145 1.845 1.750 1.686 1.583 1.820 1.589 1.742 1.722 1.467 1.439 1.448 1.592 1.512 1.468 1.460 1.608 1.693
fetch_1000     n=25  TCP median     1.996 p95     2.483 | IPC median     1.621 p95     2.145 | delta median   -18.8% p95   -13.6%
RAW fetch_100000 tcp: 25.391 30.780 28.271 24.396 22.769 22.532 24.087 24.197 23.308 24.180 23.205 27.463 36.380 34.518 26.125 32.982 24.262 21.698 25.237 28.927 31.171 33.503 38.419 41.807 47.665
RAW fetch_100000 ipc: 26.470 21.353 30.101 20.865 26.077 22.055 20.966 23.212 20.702 23.033 37.822 21.979 25.509 24.591 22.283 27.071 22.042 25.187 23.250 26.117 33.356 33.196 32.070 35.831 43.417
fetch_100000   n=25  TCP median    26.125 p95    41.807 | IPC median    25.187 p95    37.822 | delta median    -3.6% p95    -9.5%
RAW fetch_1000000 tcp: 417.627 188.031 188.248 178.186 158.519 147.024 152.095 153.510 159.557 150.038 146.276 153.881 144.622 142.964 148.321 155.182 167.536 166.921 149.520 142.854 155.975 136.788 193.938 208.422 151.291
RAW fetch_1000000 ipc: 194.251 172.764 205.996 177.165 165.661 157.526 159.515 146.507 140.602 148.928 155.910 150.448 145.743 159.948 130.668 138.671 181.101 138.380 147.566 167.105 158.730 167.964 165.622 136.234 159.467
fetch_1000000  n=25  TCP median   153.881 p95   208.422 | IPC median   158.730 p95   194.251 | delta median    +3.2% p95    -6.8%
```

### Three runs, medians (ms) and delta

Runs 2 and 3 are summary lines only (full output was not kept in this note).

| Workload | Run 1 | Run 2 | Run 3 |
|---|---:|---:|---:|
| connect | 6.720 → 6.317 (-6.0%) | 6.008 → 4.820 (-19.8%) | 6.688 → 5.750 (-14.0%) |
| `SELECT 1` | 1.773 → 1.420 (-19.9%) | 1.466 → 1.296 (-11.6%) | 1.926 → 1.497 (-22.3%) |
| fetch 1k rows | 1.996 → 1.621 (-18.8%) | 2.677 → 2.338 (-12.7%) | 2.336 → 2.228 (-4.6%) |
| fetch 100k rows | 26.125 → 25.187 (-3.6%) | 28.274 → 28.877 (+2.1%) | 27.304 → 29.341 (+7.5%) |
| fetch 1M rows | 153.881 → 158.730 (+3.2%) | 157.260 → 175.402 (+11.5%) | 156.966 → 174.147 (+10.9%) |

p95 deltas for run 2 / run 3: connect -8.1% / +1.2%, `SELECT 1` -10.2% /
-19.9%, 1k -37.4% / -12.8%, 100k +6.1% / -4.9%, 1M +7.6% / +3.8%.

### Reading

- Connect, `SELECT 1` and 1k-row fetches are faster over the pipe in all three
  runs (about 5-22% at the median).
- 100k rows is a wash (-3.6% to +7.5%, direction varies by run).
- 1M rows is slower over the pipe by about 3-12% at the median; p95 direction
  is inconsistent.
- None of this approaches the 100M-row full-scan regression recorded in
  `docs/BENCHMARK_GUIDE.md` (async -76%, sync -29%). For MCP-shaped workloads
  the pipe is **not materially slower**, so the data does not call for
  read-side tuning yet.

### Limits

- Three runs of 25 iterations on one machine; run-to-run spread at 1M rows is
  about 8 points (+3.2% to +11.5%).
- Sizes above 1M rows were not measured, so where the penalty saturates is
  unknown.
- The micro-benchmark above uses the sync client only; the async
  `NamedPipeClient` path is covered by Part 3.
- These figures are latency micro-measurements and are not comparable to the
  100M-row suite tables.

## Part 3: full `benchmark_suite`, 100M rows, TCP vs Named Pipe

Same suite and configuration as the Windows section of
`docs/BENCHMARK_GUIDE.md`: `benchmark_suite 100000000 4`, release build, once
with the default transport and once with `BENCH_TRANSPORT=ipc`. Five runs per
transport, **interleaved** (round 1 TCP then IPC, round 2 IPC then TCP,
alternating), so drift lands on both arms. The transport banner in each run's
stdout was checked (`Transport: Tcp` / `Ipc`, `Rows per workload: 100.00M`) for
all ten runs; all ten exited 0.

- **Date:** 2026-12-27, 16:55-17:30 local
- **Host:** Intel Core i9-10980XE (18 physical / 36 logical cores), 127.8 GB
  RAM, Windows 11 (26200), x86_64
- **Toolchain:** rustc 1.95.0, `hyperdb-api` 1.0.0-rc.7
- **hyperd:** `main.0.0.27579.r177441d5` from `.hyperd/current` (the pin)
- **Machine state:** all killable `hyperd.exe` processes were killed before
  every run. Two idle `hyperd` processes survived each time and are *not*
  excluded from the measurement: one owned by `TabBridgeClientWorker.exe`
  (cannot be terminated from this session; "Access denied") and one respawned
  within seconds by a `hyperdb-mcp` watchdog. Both sat at ~40-50 MB and ~0 CPU.
  Other applications on the host were not closed.

### Results (medians of 5 runs)

Throughput in M rows/s (higher is better), except `query.aggregation`, which is
queries/s. Δ is IPC vs TCP on the median; negative means the pipe is slower.
"Ranges overlap" says whether the TCP and IPC min-max ranges intersect; a
`NO` means every IPC run was on one side of every TCP run.

| Workload | Variant | Flavor | TCP median | TCP min–max | IPC median | IPC min–max | Δ median | Ranges overlap |
|---|---|---|---:|---|---:|---|---:|---|
| insert.bulk | Inserter (HyperBinary) | sync | 4.10 | 3.86–4.16 | 4.31 | 4.24–4.73 | +5.2% | NO |
| insert.bulk | ChunkSender × 4 | sync | 3.96 | 3.81–4.07 | 4.50 | 4.11–4.87 | +13.6% | NO |
| insert.bulk | AsyncInserter (HyperBinary) | async | 4.06 | 3.72–4.24 | 4.54 | 4.34–4.74 | +11.6% | NO |
| insert.bulk | AsyncArrowInserter | async | 9.38 | 9.07–9.94 | 9.32 | 8.89–10.37 | -0.6% | yes |
| insert.bulk | AsyncArrowInserter × 4 | async | 9.97 | 8.78–10.80 | 10.05 | 7.33–11.10 | +0.8% | yes |
| insert.bulk | spawn_blocking+ChunkSender × 4 | async | 10.02 | 8.71–10.42 | 10.79 | 10.17–11.47 | +7.7% | yes |
| query.full_scan | single connection | sync | 5.08 | 4.82–5.17 | 4.60 | 4.40–4.88 | -9.5% | yes |
| query.full_scan | single connection | async | 4.30 | 4.13–4.55 | 1.24 | 1.19–1.42 | -71.2% | NO |
| query.full_scan | 4 parallel connections | async | 11.98 | 10.94–12.59 | 5.09 | 4.73–5.53 | -57.5% | NO |
| query.filtered | single connection | sync | 6.10 | 5.67–6.26 | 6.28 | 6.12–6.70 | +2.8% | yes |
| query.filtered | single connection | async | 5.34 | 5.06–5.50 | 3.19 | 2.90–3.59 | -40.3% | NO |
| query.filtered | 4 parallel connections | async | 11.60 | 11.18–13.11 | 8.04 | 7.81–9.44 | -30.7% | NO |
| query.aggregation | single connection | sync | 40/s | 34/s–65/s | 37/s | 33/s–58/s | -6.3% | yes |
| query.aggregation | single connection | async | 39/s | 34/s–41/s | 50/s | 38/s–64/s | +29.4% | yes |
| query.aggregation | 4 parallel connections | async | 68/s | 64/s–80/s | 72/s | 64/s–76/s | +7.0% | yes |

### Per-run values

M rows/s per run, round 1 to 5, TCP then IPC for each workload
(`query.aggregation` omitted; see table above for its queries/s).

```text
insert.bulk Inserter (HyperBinary) sync
  tcp [4.1, 3.86, 4.0, 4.11, 4.16]
  ipc [4.31, 4.24, 4.29, 4.73, 4.56]
insert.bulk ChunkSender × 4 sync
  tcp [3.81, 3.93, 3.96, 4.04, 4.07]
  ipc [4.11, 4.5, 4.31, 4.87, 4.59]
insert.bulk AsyncInserter (HyperBinary) async
  tcp [4.06, 3.72, 3.82, 4.19, 4.24]
  ipc [4.34, 4.54, 4.51, 4.66, 4.74]
insert.bulk AsyncArrowInserter async
  tcp [9.35, 9.44, 9.38, 9.94, 9.07]
  ipc [9.32, 10.37, 8.89, 9.81, 9.04]
insert.bulk AsyncArrowInserter × 4 async
  tcp [9.97, 10.8, 10.37, 9.7, 8.78]
  ipc [7.33, 11.1, 9.33, 10.99, 10.05]
insert.bulk spawn_blocking+ChunkSender × 4 async
  tcp [9.47, 10.37, 8.71, 10.42, 10.02]
  ipc [10.47, 11.18, 10.17, 11.47, 10.79]
query.full_scan single connection sync
  tcp [4.82, 5.11, 5.07, 5.08, 5.17]
  ipc [4.88, 4.53, 4.4, 4.75, 4.6]
query.full_scan single connection async
  tcp [4.13, 4.3, 4.28, 4.52, 4.55]
  ipc [1.19, 1.24, 1.24, 1.42, 1.2]
query.full_scan 4 parallel connections async
  tcp [11.38, 11.98, 12.59, 10.94, 12.21]
  ipc [4.73, 5.09, 5.25, 5.53, 4.81]
query.filtered single connection sync
  tcp [6.1, 5.67, 6.15, 6.26, 5.87]
  ipc [6.68, 6.24, 6.7, 6.12, 6.28]
query.filtered single connection async
  tcp [5.34, 5.06, 5.06, 5.5, 5.43]
  ipc [2.9, 3.1, 3.39, 3.59, 3.19]
query.filtered 4 parallel connections async
  tcp [11.33, 13.11, 11.18, 11.6, 12.09]
  ipc [8.04, 8.12, 9.44, 7.81, 8.0]
```

Raw per-run stdout, `.md` and `.json` for all ten runs, plus the driver
script and `progress.log`, are in `D:\tmp\bench302\` on the test host (not
committed).

### Reading

- **The guide's Windows regression reproduces on the pinned engine, for async
  reads.** `query.full_scan` async single connection is -71% here (guide:
  -76%), async x4 is -57% (guide: -70%), and `query.filtered` async is -40%
  (guide: -43%). In all three cases every IPC run is slower than every TCP run.
- **Sync reads are much milder than the guide recorded.** Sync full scan is
  -9.5% (guide: -29%) and the ranges overlap; sync filtered is +2.8% (guide:
  -10%), also overlapping. The "sync -29%" figure in the issue was not
  reproduced on this host.
- **Pipe inserts win on the HyperBinary paths, by less than the guide's
  34-41%:** sync `Inserter` +5%, sync `ChunkSender x4` +14%, `AsyncInserter`
  +12%, and none of the IPC and TCP ranges overlap. Arrow inserters are flat
  (-0.6% and +0.8%, overlapping).
- **`query.aggregation` is noise-dominated** (tiny result sets, 10-40 queries per
  run, wide min-max); no conclusion should be drawn from the +29% async figure.
- **MCP relevance:** consistent with Part 2. The regression is a bulk async
  streaming effect, not a latency effect; the small-query and moderate-fetch
  paths an MCP server uses are not affected. It also cannot reach MCP query
  traffic at all: the daemon starts its engine with `TransportMode::Tcp`
  (loopback TCP only, `hyperdb-mcp/src/daemon/run.rs`), and the named pipe
  carries only the daemon's health endpoint.

### Limits

- One host and one build; the guide's Windows table came from a different
  machine, so absolute rates differ (e.g. sync full scan here is 4.6-5.1 M/s
  vs 5.0-7.1 M/s there) and only the TCP-vs-IPC deltas are comparable.
- Five runs; the guide notes ±25-35% run-to-run spread on some paths, and
  `AsyncArrowInserter x4` over IPC ranged 7.33-11.10 M/s, so small deltas on
  the Arrow paths should not be read as real.
- Idle `hyperd` processes were present (see Machine state).
- The mechanism (the guide attributes the async read gap to tokio
  `NamedPipeClient::poll_read`) was **not** investigated; this run only
  quantifies the effect. No tuning was attempted.
