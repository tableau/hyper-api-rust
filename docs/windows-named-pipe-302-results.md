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
- Results are for the sync client only; the async `NamedPipeClient` path that
  the guide blames for the -76% was not exercised.
- These figures are latency micro-measurements and are not comparable to the
  100M-row suite tables.
