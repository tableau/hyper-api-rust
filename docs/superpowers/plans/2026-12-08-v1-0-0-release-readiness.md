# v1.0.0 Release Readiness Implementation Plan

**Status:** Ready for execution (baseline `HEAD` `bdedff8`, workspace version `1.0.0-rc.7`, 2026-12-08).
**Target:** Graduate `tableau/hyper-api-rust` from `1.0.0-rc.7` to `1.0.0` across 4 focused PRs plus housekeeping and the final release cut.

---

## 1. Hydrogen Execution Rules & Locked Decisions

### Workstation Prerequisite

Local `.hyperd/current/hyperd` is currently `0.0.26479`, while `hyperdb-bootstrap/hyperd-version.toml` pins `0.0.27579`. Before running any `hyperd`-backed tests, run:

```bash
make download-hyperd
.hyperd/current/hyperd --version
```

Confirm `.hyperd/current/hyperd --version` reports `main.0.0.27579.*`.

### Execution Discipline

- **One PR per branch and per fresh Hydrogen session**, branched from updated `main`.
- **Do not commit, push, or open PRs without explicit user approval** for each outward-facing step; stage with explicit `git add <paths>` (never `git add -A`).
- **Targeted tests while iterating** (`cargo test -p <crate> <test_name>`), then run the **full verification gate once** before finishing each PR:

```bash
cargo fmt --all --check
cargo fmt --manifest-path hyperdb-compile-check/Cargo.toml --check
HYPERD_PATH="$PWD/.hyperd/current" cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy --manifest-path hyperdb-compile-check/Cargo.toml --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" make doc
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --manifest-path hyperdb-compile-check/Cargo.toml
HYPERD_PATH="$PWD/.hyperd/current" make test
```

- Whenever Markdown is touched, also run `npx markdownlint-cli2 <touched-md-files>`.
- Add a bullet under `## [Unreleased]` in each modified publishable crate's `CHANGELOG.md` for user-visible / public-API changes.

### Strategic Decisions Locked In for 1.0.0

1. **`chrono` (`RUSTSEC-2026-0543`):** Keep `chrono` `0.4` re-exported for `1.x` (`arrow` `60` already depends on `chrono` `0.4` unconditionally, so removing it from `hyperdb-api` does not remove it from `Cargo.lock`). Re-export `ChronoConversionError` and note the informational unmaintained advisory in `hyperdb-api/README.md`. Additive `jiff` support can land in `1.1.0`.
2. **Drop `protoc` build requirement (`M-OOBE`):** Vendor pre-generated protobuf `.rs` files in `hyperdb-api-core` in PR 3 so `hyperdb-api` builds with `cargo` + `rustc` alone.
3. **Additive sync-vs-async parity (`#64`, `AsyncConnection::new`, `Transaction::query_params`/`command_params`, `AsyncArrowInserter::insert_batch`, `PoolConfig::build`):** Deferred to `1.1.0`.
4. **`hyperdb-daemon` extraction Phases A & B (`#293`):** Deferred post-`1.0.0` (non-breaking because `hyperdb-mcp`'s library target is `#[doc(hidden)]` and excluded from SemVer).

---

## 2. Housekeeping (Run Anytime Before Tagging)

### Close 7 Resolved / Superseded / Obsolete / Duplicate Issues

With user confirmation, close these open issues in `tableau/hyper-api-rust` with a short comment citing the resolving PR/commit:

- **`#269`** — Fixed by `#395` (`bfd87f2`, idempotent `publish_once` loop in `.github/workflows/npm-build-publish.yml`).
- **`#66`** — Shipped (`TlsConfig` wired into `ConnectionBuilder`, `AsyncConnectionBuilder`, `PoolConfig`, `SyncPoolConfig`, and `hyperdb-api-node`).
- **`#67`** — Shipped (sync pool, timeouts, idle/lifetime caps landed; remaining follow-ups live in `#177`).
- **`#302`** — Superseded by Phase S (`#396`), which moved the MCP daemon off Windows Named Pipe to loopback TCP + SCRAM-SHA-256.
- **`#166`** — Exact duplicate of `#164`.
- **`#264`** — Already fixed in PR `#354` (`4fa5267`, `TempTableGuard` was removed/refactored away).
- **`#68`** — Obsolete: blanket tuple `FromRow` impls were intentionally removed in favor of `Row::get` and `#[derive(FromRow)]` (`hyperdb-api/src/result.rs:752-755`).

### Combine Open Dependabot PRs (`#400`–`#404`)

Combine `#400` (`sha2` `0.11.3`), `#401` (`toml` `1.2.3+spec-1.1.0`), `#402` (`geo-types` `0.7.21`), `#403` (`zeroize` `1.9.2`), and `#404` (`rand` `0.10.4`) into one `chore(deps):` PR (matching `#392`), run CI, and close the individual Dependabot PRs after merge.

---

## 3. PR 1: Rust 1.0 Public API & SemVer Freeze (`feat!:` / `fix:`)

**Branch:** `fix/v1-api-semver-freeze` (from `main`).
**Note:** Update `## [Unreleased]` in each affected crate's `CHANGELOG.md` for all public-API changes.

### Task 1.1: Fix `ServerVersion` `Eq`/`Ord` contract

- **File:** `hyperdb-api/src/server_version.rs:32-41, 150-160`
- **Change:** Remove `PartialEq, Eq` from `#[derive(Debug, Clone, PartialEq, Eq)]` and implement `PartialEq` + `Eq` manually to compare `(self.major, self.minor, self.patch)` — matching `Ord::cmp` and the doc comment at lines `30-31`.
- **Tests:** Add unit tests asserting `ServerVersion::parse("1.2.3") == ServerVersion::parse("v1.2.3")` and `BTreeSet` lookup consistency; inspect existing tests in `server_version.rs` and update any that used `!=` to test `.suffix()` / `.raw()` differences (have them assert `.suffix()` / `.raw()` directly).

### Task 1.2: Re-export leaked `hyperdb_api_core` types & seal `core::client::Error`

- **Files:** `hyperdb-api/src/lib.rs:207-267`, `hyperdb-api/src/error.rs:490-567`, `hyperdb-api/src/table_definition.rs`, `hyperdb-api/src/params.rs:144`
- **Changes:**
  1. Re-export `ChronoConversionError`, `GeographyBinaryFormat`, and `GeographyFormat` from `hyperdb_api_core::types` in `hyperdb-api/src/lib.rs`.
  2. Re-export `bytes` (`pub use bytes;`) and `futures_core` (`pub use futures_core;`) from `hyperdb-api/src/lib.rs` (alongside `arrow`, `chrono`, `geo_types`) so callers always resolve the exact version used in public signatures.
  3. Inspect internal call sites using `From<hyperdb_api_core::client::Error> for Error` (`hyperdb-api/src/error.rs:511`). Replace `impl From<hyperdb_api_core::client::Error> for Error` with `pub(crate) fn from_core(err: hyperdb_api_core::client::Error) -> Self` and update internal `?`/`.into()` sites in `hyperdb-api/src/` to `.map_err(Error::from_core)` (only keep `From` if call-site count is impractically huge, >100 sites). Also fix the stale comment at `error.rs:491-493` that contradicts lines `561-564`.
  4. Replace `use hyperdb_api_core::types::{...};` in the 11 doctests in `hyperdb-api/src/table_definition.rs` (`:167, 195, 305, 374, 422, 445, 492, 513, 557, 583, 837`) with `use hyperdb_api::{...};`, and update `hyperdb-api/src/params.rs:144` to reference `crate::oids`.

### Task 1.3: Fix defaults, renames, shims & pool issues (`#177`, `#294`)

- **`TransportMode::default()` (`hyperdb-api/src/process.rs:1239-1248`):** Move `#[default]` from `Ipc` to `Tcp` so `TransportMode::default()` matches `HyperProcess::new`'s documented and actual default. Update any tests asserting `TransportMode::default() == TransportMode::Ipc`.
- **`#294` Callback timeout doc (`hyperdb-api/src/process.rs:270` vs `:772`):** Update doc comment from `30 seconds` to `60 seconds` to match `wait_for_callback`'s `Duration::from_secs(60)`.
- **`RecycleStrategy::SelectOne` → `RecycleStrategy::Rollback` (`hyperdb-api/src/pool.rs:185-234`):** Rename variant `SelectOne` to `Rollback` across `pool.rs`, tests, docs, and examples; update rustdoc accordingly (`SyncRecycleStrategy::SelectOne` actually runs `SELECT 1`, so it stays `SelectOne`).
- **Remove legacy `PoolConfig::health_check` (`hyperdb-api/src/pool.rs:257-261, 394-418`):** Delete the `pub health_check: bool` field and `.health_check(bool)` builder method (plus its tests/docs).
- **`#177` Remove inert `PoolConfig::min_idle` + add missing async pool tests (`hyperdb-api/src/pool.rs:282, 307, 343, 457`):** Remove `min_idle` field and `.min_idle(...)` builder from async `PoolConfig` (keep `min_idle` on `SyncPoolConfig`, where `should_evict` enforces it). Add integration tests in `hyperdb-api/tests/` covering `after_connect` / `before_acquire` hooks, `create_timeout` / `recycle_timeout`, and async pool concurrency.
- **`SyncPooledConnection: DerefMut` (`hyperdb-api/src/pool.rs:1334-1340`):** Implement `std::ops::DerefMut for SyncPooledConnection` so callers can call `conn.transaction()` and `conn.set_notice_receiver(...)` on a pooled sync connection; add a test calling `conn.transaction()` via `ConnectionPool`.
- **`GrpcConnectionAsync` → `AsyncGrpcConnection` (`hyperdb-api/src/grpc_connection.rs:320`, `hyperdb-api/src/lib.rs:288`):** Rename struct and update all references in tests, examples, and docs.

### Task 1.4: Reserved-word table quoting (`#265`)

- **Files:** `hyperdb-api/src/table_definition.rs:792, 987`, `hyperdb-api/src/inserter.rs:481, 713`, `hyperdb-api/src/async_inserter.rs:252`, `hyperdb-api/src/arrow_inserter.rs:189`, `hyperdb-api/src/async_arrow_inserter.rs:115, 460`
- **Changes:**
  1. Make `TableDefinition::quoted_qualified_name(&self) -> String` `pub` (currently private at `table_definition.rs:792`) with rustdoc explaining display `qualified_name()` vs SQL-safe `quoted_qualified_name()`.
  2. Switch `TableDefinition::to_drop_sql` (`table_definition.rs:987`) from `qualified_name()` to `quoted_qualified_name()`.
  3. Route the `TableDefinition`-backed Rust inserter call sites (`inserter.rs:481, 713`, `async_inserter.rs:252`, `arrow_inserter.rs:189`, `async_arrow_inserter.rs:115, 460`) through `quoted_qualified_name()` (audit `from_table` string-taking entry points to ensure already-quoted names aren't double-quoted).
  4. Add integration tests creating, inserting into (`Inserter`, `AsyncInserter`, `ArrowInserter`, `AsyncArrowInserter`), and dropping a table named `"order"` or `"select"` with a `"group"` column.

### Task 1.5: Add `#[non_exhaustive]` & `#[must_use]` across extensible public types

- **`hyperdb-api` (`#[non_exhaustive]`):**
  - `QueryStats`, `PreExecutionStats`, `ExecutionStats` (`query_stats.rs:65, 97, 110`)
  - `RecycleStrategy`, `SyncRecycleStrategy`, `PoolStatus` (`pool.rs:185, 780, 1292`)
  - `ListenMode` and its struct variants `Grpc` and `Both` (`process.rs:122-153` — add `ListenMode::grpc(port)` and `ListenMode::both(grpc_port)` constructors and update internal/test/example/doc construction sites)
  - `TransportMode` (`process.rs:1240`)
  - `TransferMode` (`hyperdb-api-core/src/client/grpc/config.rs:19`)
  - `ColumnMapping` (`inserter.rs:811` — already has `new`/`with_expression` constructors)
  - `SetOutcome`, `BatchSetOutcome`, `BatchGuardOutcome` (`kv_store.rs:98-120` — add `#[non_exhaustive]` so adding fields in `1.x` is safe)
  - `Persistence` (`table_definition.rs:16`)
- **`hyperdb-api` (`#[must_use]`):** Add type-level `#[must_use]` on `ConnectionBuilder`, `AsyncConnectionBuilder`, `CopyOptions`, `PoolConfig`, `SyncPoolConfig`, `Transaction`, `AsyncTransaction`, `QueryAs`, `QueryScalar`, `Inserter`, `AsyncInserter`, `ArrowInserter`, `AsyncArrowInserter`.
- **`hyperdb-bootstrap`:**
  - Add `#[non_exhaustive]` to `Platform`, `Error`, `VersionSource`, `DigestStatus`, `InstallOptions`, `InstalledHyperd`, `PinnedRelease`, `VerifyOutcome`.
  - Encapsulate `zip` (`9`) and `toml` (`1.1`) error sources inside `Error::TomlParse(String)` / `Error::Zip(String)` (or opaque wrapper) so `zip`/`toml` major bumps don't break SemVer.
  - Restrict internal helper modules (`download`, `extract`, `url`) in `hyperdb-bootstrap/src/lib.rs:29-44` to `pub(crate)` (re-exporting only the intended public API types/functions).
  - Remove unused `env-filter` feature on `tracing-subscriber` in `hyperdb-bootstrap/Cargo.toml:38`.
- **`hyperdb-api-salesforce`:**
  - Add `#[non_exhaustive]` to `SalesforceAuthError` and `OAuthToken`.
  - Change `OAuthToken::from_response` (`token.rs:137`) and `DataCloudToken::from_response` (`token.rs:274`) from `pub fn` to `pub(crate) fn` (they currently take private-module parameter types `OAuthTokenResponse`/`DataCloudTokenResponse`).
  - Encapsulate `AuthMode` (`config.rs:15-53`) as an opaque `pub struct AuthMode(AuthModeInner)` keeping its 3 constructors (`AuthMode::password`, `AuthMode::private_key`, `AuthMode::refresh_token`), `Debug`, and `Clone`, so `rsa::RsaPrivateKey` and `zeroize::Zeroizing` no longer leak publicly.
  - Replace the 5 third-party `impl From<...>` impls on `SalesforceAuthError` (`error.rs:122-150`) with `pub(crate)` conversion helpers.

### Task 1.6: Clean up `unsafe impl`s, dead code, `TODO`s, and `hyperdb-mcp` deprecations (`#297`)

- **`hyperdb-api`:** Delete the 3 redundant `unsafe impl`s (`inserter.rs:1544, 1548` for `InsertChunk` and `process.rs:1221` for `HyperProcess`), replacing them with compile-time `const _: fn()` `Send`/`Sync` assertions. Delete dead private module `hyperdb-api/src/query_result.rs` if confirmed unused.
- **`hyperdb-compile-check`:** Delete unsound/redundant `unsafe impl Send` and `unsafe impl Sync for CompileTimeDb` (`hyperdb-compile-check/src/db.rs:49-51`); add `#[doc(hidden)]` on internal `pub mod`s in `hyperdb-compile-check/src/lib.rs:26-31`; remove duplicate `tempfile` entry from `[dev-dependencies]` in `hyperdb-compile-check/Cargo.toml:33`.
- **`hyperdb-api-core`:** Resolve `// TODO: Implement proper JSON parsing for multiple databases` in `hyperdb-api-core/src/client/grpc/client.rs:733` (parse `serde_json::from_str::<Vec<String>>(db_path)` when `starts_with('[')` or narrow `GrpcConfig::database` docs to single database path), and fix stale comment in `hyperdb-api-core/src/client/mod.rs:6`.
- **`hyperdb-mcp`:**
  - Delete `#[deprecated(since = "0.2.0")] pub fn ensure_exists_in_database` (`hyperdb-mcp/src/table_catalog.rs:276` and any remaining callers/tests).
  - Delete the deprecated `--workspace` CLI flag alias (`hyperdb-mcp/src/main.rs:59-62, 89-111`, `diagnostics.rs` references, `README.md` mentions, and `--workspace`-specific tests).
  - **`#297`:** Replace plain `std::fs::create_dir_all(&log_dir)` in `hyperdb-mcp/src/main.rs:249` and `hyperdb-mcp/src/engine.rs:520` (and `ephemeral_dir` at `:508` if applicable) with `crate::daemon::state_perms::ensure_owner_only_dir` (owner-only `0700` on Unix / protected DACL on Windows). Add a unit test verifying owner-only permissions on Unix.

---

## 4. PR 2: `hyperdb-api-node` 1.0 Readiness

**Branch:** `fix/v1-node-readiness` (fresh Hydrogen session from `main`).

### Task 2.1: Wire `getHyperdPath()` into `new HyperProcess()`

- **Files:** `hyperdb-api-node/index.js:187-205`, `hyperdb-api-node/src/process.rs:92-103`
- **Change:** Wrap `nativeBinding.HyperProcess` in `index.js` (preserving prototype methods, static methods, and `[Symbol.dispose]`) so that when `hyperPath` is `undefined` or `null`, it defaults to `getHyperdPath()` before invoking the native constructor. Ensure an explicit `HYPERD_PATH` env var still takes precedence over the bundled npm binary (`getHyperdPath()` already checks `process.env.HYPERD_PATH` first at line `192`).
- **Tests:** Add a test in `hyperdb-api-node` verifying `new HyperProcess()` resolves `getHyperdPath()` when `HYPERD_PATH` is unset.

### Task 2.2: Add macOS `install_name_tool` rewrite to `ci-copy-artifact.js`

- **File:** `hyperdb-api-node/scripts/ci-copy-artifact.js:52-54` (mirroring `hyperdb-api-node/scripts/copy-node.js:41-49`)
- **Change:** After `copyFileSync(src, dest)`, when `target.includes('apple-darwin')` (or `process.platform === 'darwin'`), run `execFileSync('install_name_tool', ['-id', `@loader_path/${basename(dest)}`, dest])` so published `darwin-arm64` `.node` binaries don't carry an absolute `target/` `LC_ID_DYLIB` that causes macOS `dlopen()` to SIGKILL Node.js.

### Task 2.3: Fix TypeScript declarations (`index.d.ts`), `pool.mjs`, `arrow.mjs`, and `Buffer` params

- **`hyperdb-api-node/index.d.ts`:**
  - Add `[Symbol.asyncIterator](): AsyncIterableIterator<Row>` to `declare class QueryStream` (`:638-643`).
  - Add `[Symbol.dispose](): void` to `declare class HyperProcess` (`:568-611`).
  - Add `cancel(): void` to `declare class ColumnarStream` (`:303-308`) and `declare class QueryStream` (`:638-643`).
  - Change `export const enum CreateMode` (`:82`) to `export enum CreateMode` so consumers using `isolatedModules: true` (`tsx`, `esbuild`, `swc`, `Vite`) compile cleanly.
  - Clean up stale JSDoc in `index.d.ts`: remove `/* auto-generated by NAPI-RS */` (`:7`), fix `hyperapi::AsyncConnection` (`:313`), remove leaked Rustdoc links (`:376, 471, 500, 508, 517`), remove `await` on sync methods (`:153, 521, 620, 632` and matching Rust doc comments in `src/arrow_inserter.rs:35`, `src/prepared.rs:38`, `src/query_stream.rs:26,38`), fix `getJSON` → `getJson` (`:693`), and fix `Inserter` → `RowInserter` (`:763`).
- **`PreparedStatement` `Buffer` params (`hyperdb-api-node/src/prepared.rs:116,129,141,153, 435-454` & `index.d.ts:533-542`):**
  - Inspect `prepared.rs`: `ParamValue::Bytes` is currently `#[expect(dead_code)]` and `params` uses `Vec<serde_json::Value>`, so `Buffer` is JSON-stringified instead of bound as `BYTEA`. Either wire `ParamValue::Bytes` cleanly with a BYTEA round-trip test, or remove `Buffer` from the `ts_args_type` / `index.d.ts` signatures (matching `index.js:105-109`, which explicitly rejects `Buffer`).
- **`pool.mjs` and `arrow.mjs`:**
  - Add `hyperdb-api-node/pool.d.mts` and `hyperdb-api-node/arrow.d.mts` TypeScript declaration files and list both in `hyperdb-api-node/package.json` `files` array (`:50-58`).
  - Fix `pool.mjs:149-158` race: if `this.#closed` became `true` while `await this.#connect()` was in flight, close the newly opened connection and reject instead of adding it to `#active`. Also fix `pool.mjs:20` JSDoc (`pool.queryParams`).
  - Fix `arrow.mjs`: remove redundant dynamic `import('apache-arrow')` at line `162`; either honor `options.batchSize` or remove the dead documented option (`:140-141, 158`); ensure behavior aligns with `hyperdb-api-node/AGENTS.md:178`.
- **Platform guards & npm metadata:**
  - Add Windows `arch === 'x64'` check in `hyperdb-api-node/index.js:43-44` and `hyperdb-mcp/npm/bin.js:17-22`, plus `isMusl()` check in `hyperdb-mcp/npm/bin.js` (mirroring `hyperdb-api-node/index.js:40`).
  - Add `repository` field to `hyperdb-api-node/npm/*/package.json` (matching `hyperdb-mcp/npm/*/package.json`).
  - Refresh `hyperdb-api-node/package-lock.json` only if needed so stale `"version": "0.1.3"` is clean (if left untouched, verify npm publish ignores it).

### Task 2.4: Land deferred Tasks 10–13 (`2026-09-05-post-rc-cleanup.md`) + Node side of `#265`

- **`hyperdb-api-node/src/columnar.rs:107`:** Remove bare `expect()` inside `#[napi]` function (use `.map(|&x| i32::try_from(x).map_err(...)).collect::<Result<Vec<_>>>()` or checked error mapping so a future edit cannot unwind across V8's C++ frames).
- **`hyperdb-api-node/src/columnar.rs:4-7`:** Narrow `#![allow(clippy::cast_precision_loss)]` to the diagnostic sites or update its `reason` to explicitly cover data-path `Int64 -> f64` conversions (`:131`).
- **`hyperdb-api-node/src/inserter.rs:257-263`:** Thread 0-based row and column coordinates into row encoding error messages; route `inserter.rs:245` through `quoted_qualified_name()` (completing `#265` on Node).
- **`hyperdb-api-node/index.d.ts`:** Add `@throws` JSDoc on `RowInserter.execute()` and `addColumnar()`.

### PR 2 Verification

```bash
cd hyperdb-api-node
npm run build:debug
HYPERD_PATH="$PWD/../.hyperd/current" npm test
npx tsc --noEmit --isolatedModules index.d.ts
cd ..
node hyperdb-mcp/npm/bin.test.js
```

Also run the workspace `fmt`, `clippy`, and `doc` gates.

---

## 5. PR 3: Packaging, CI/Release Plumbing, `#406` & `protoc` Vendoring

**Branch:** `ci/v1-packaging-and-gates` (fresh Hydrogen session from `main`).

### Task 3.1: Vendor pre-generated protobuf `.rs` to drop `protoc` (`M-OOBE`)

- Generate protobuf bindings with `cargo build -p hyperdb-api-core`, copy `target/debug/build/hyperdb-api-core-*/out/salesforce.hyperdb.grpc.v1.rs` to `hyperdb-api-core/src/client/grpc/generated/salesforce.hyperdb.grpc.v1.rs` (adding license header / `// @generated` comment and lint attributes as needed for `clippy` and `doc -D warnings`).
- Update `hyperdb-api-core/src/client/grpc/proto.rs:17` from `tonic::include_proto!("salesforce.hyperdb.grpc.v1");` to `include!("generated/salesforce.hyperdb.grpc.v1.rs");`.
- Delete `hyperdb-api-core/build.rs`, remove `tonic-build` and `tonic-prost-build` from `hyperdb-api-core/Cargo.toml` (and root `Cargo.toml` `[workspace.dependencies]` if unused elsewhere).
- Document regeneration instructions in `hyperdb-api-core/protos/README.md` (preserving the exact `tonic_prost_build` flags from `build.rs`: `.build_server(false).build_client(true).bytes(".")` + `#[allow(dead_code)]` on `TextPosition` and `ErrorInfo`).
- Remove `protobuf-compiler` / `brew install protobuf` / `choco install protoc` / manual `protoc` download steps from `.github/workflows/ci.yml`, `release.yml`, `npm-build-publish.yml`, `rhel-compatibility.yml`, and `Makefile` (`check-rhel`). Update `docs/RUST_GUIDELINES.md` (M-OOBE row) and root `README.md` to reflect that `protoc` is no longer required.

### Task 3.2: Clean up crates.io tarballs & remove `BUILD.bazel`

- Add `exclude = ["npm/**", "scripts/**", "ROADMAP.md", "SMOKE_TESTS.md", "DEVELOPMENT.md"]` to `hyperdb-mcp/Cargo.toml`. Verify with `cargo package --list -p hyperdb-mcp --allow-dirty`.
- Move `hyperdb-api/examples/grpc_truncation_probe.rs` out of `examples/` (to `hyperdb-api/benches/` or remove if one-off) so Cargo doesn't package/expose it as a public example; verify with `cargo package --list -p hyperdb-api --allow-dirty`.
- Delete the placeholder `BUILD.bazel` at the workspace root.
- Update `hyperdb-api-derive/Cargo.toml:6` description to mention `FromRow`, `Table`, `query_as!`, and `query_scalar!`.
- Clean up stale `salesforce-auth` comment in `hyperdb-api-core/Cargo.toml:15-18`, and align workspace dep inheritance (`chrono`, `geo-types` in `hyperdb-api-core`; `tokio`, `clap`, `base64` in `hyperdb-mcp`).

### Task 3.3: Harden CI & release gates

- Update `REQUIRED_JSON` in BOTH `.github/workflows/release.yml:90-96` AND `.github/workflows/npm-build-publish.yml:66-72` to include:
  - `"test (ubuntu-24.04-arm)"`
  - `"hyperdb-api-node (build + smoke, linux-arm64)"`
  - `"third-party licenses"`
- Extend `.github/workflows/ci.yml`:
  - `fmt` (`:66`): also run `cargo fmt --manifest-path hyperdb-compile-check/Cargo.toml --check`.
  - `clippy` (`:123`): also run `cargo clippy --manifest-path hyperdb-compile-check/Cargo.toml --all-targets -- -D warnings`.
  - `doc` (`:196-204`): also run `cargo doc --no-deps --manifest-path hyperdb-compile-check/Cargo.toml`.
  - `node-bindings` (`:318`), `node-bindings-arm` (`:364`), and `npm-build-publish.yml` `publish-npm` (`:331`): bump `node-version: 20` to `22` (matching `"engines": { "node": ">= 21" }`). Also run `node hyperdb-mcp/npm/bin.test.js` in `node-bindings`.
- Extend `.github/workflows/release-please.yml:189-242` lockfile diff sentinel to validate BOTH `Cargo.lock` and `hyperdb-compile-check/Cargo.lock`.

### Task 3.4: Sync `Makefile` & `build.ps1` + fix `#406` (hyperd pin check)

- Implement `#406` in `Makefile` and `build.ps1`: before running `hyperd`-dependent targets, compare `"$HYPERD_PATH" --version` against `version` in `hyperdb-bootstrap/hyperd-version.toml` and fail with an actionable error (`run make download-hyperd` / unset `HYPERD_PATH`), gated by an opt-out env var (e.g., `HYPERD_ALLOW_VERSION_MISMATCH=1`) for A/B benchmarks.
- Sync `build.ps1` `test` (`:227-235`) and `doc` (`:303-328`) targets with `Makefile` (full workspace + `hyperdb-bootstrap` + `hyperdb-compile-check`, plus `RUSTDOCFLAGS="-D warnings"` and all 8 workspace crates).
- Sync `Makefile` `test-release` (`:130`), `doc` (`:228-236`), and `check-rhel` (`:209`) to include `hyperdb-compile-check` (and all crates in `test-release`).
- Set executable bit on `run_examples_wsl.sh` (`chmod +x run_examples_wsl.sh`).

---

## 6. PR 4: 1.0.0 Docs, READMEs, Migration Guide & Changelogs

**Branch:** `docs/v1-release-docs` (fresh Hydrogen session from `main`).

### Task 4.1: Convert 17 `../` relative links in published READMEs to GitHub URLs

Replace parent-relative (`../`) links with `https://github.com/tableau/hyper-api-rust/blob/main/...` in:

- `hyperdb-api/README.md:9, 262, 314, 324, 434, 612`
- `hyperdb-api-derive/README.md:3` (also fix broken link `[hyperdb_api::QueryAs<T>]` at `:130`)
- `hyperdb-bootstrap/README.md:114` (also update `:66, 148, 153` to 5 platforms and `0.0.27579`)
- `hyperdb-compile-check/README.md:3`
- `hyperdb-mcp/README.md:14, 119, 130, 1048, 1154, 1155`
- `hyperdb-api-node/README.md:574`

### Task 4.2: Fix factually wrong & contradictory documentation

- `hyperdb-api-derive/src/lib.rs:10-17`: remove false "Re-exported by `hyperdb-api` ... `use hyperdb_api::FromRow;`" claim; show direct `hyperdb-api-derive` dependency.
- `hyperdb-api-salesforce/README.md:120-133`: reconcile with `hyperdb-api-core`'s internal positioning (clarify `hyperdb-api-salesforce` as a standalone token provider and clearly note `hyperdb-api-core`'s internal status if `AuthenticatedGrpcClient` is still referenced).
- Root `README.md`: add Linux ARM64 to npm platforms (`:131-133`) and Platform Support (`:365`); add `hyperdb-api-derive` and `hyperdb-compile-check` to Crate Overview (`:229-237`); list `hyperdb-mcp` as published to both `crates.io` and `npm`; update `hyperdb-bootstrap` wording to PyPI wheels; replace `docs/WHATS_NEW_0.4.md` highlight (`:422`) with `docs/MIGRATING_1.0.md`; update example count (`:241`) and build prereqs (drop `protoc`).
- `hyperdb-api/README.md`: list `bytes` and `futures_core` alongside `arrow` `60`, `chrono` `0.4` (noting `RUSTSEC-2026-0543` informational unmaintained status), and `geo-types` `0.7` (`:24-34`); sync Examples table (`:547-560`).
- `hyperdb-mcp/README.md` & `hyperdb-mcp/DEVELOPMENT.md`: add a "Supported npm platforms" table in `README.md` (referenced by root `README.md:133`); fix `README.md:307-309` (daemon refuses to start on untrusted state dir, does not merely warn); remove obsolete `%USERPROFILE%` & IPC socket pre-flight notes (`README.md:1098-1100`, `DEVELOPMENT.md:239, 305-315`); add `value_path`/`overwrite`/`values` to KV table (`README.md:683, 687`).
- `hyperdb-mcp/ROADMAP.md`: remove already-shipped tools (`attach_database`, `detach_database`, `list_attached_databases`, `copy_query`, `describe` `database` param) and invalid examples (`:72-75`).
- `hyperdb-api-node/README.md:17` & `hyperdb-api-node/AGENTS.md:130`: update platform summary to include `linux-arm64-gnu`; update Quick Start if `new HyperProcess()` now auto-detects bundled `hyperd`.
- `docs/NODEJS_API_SUMMARY.md`: align supported platforms (`:59`) and benchmark numbers (`:4, 80-83, 148-155`) with `hyperdb-api-node/README.md`.
- `docs/GITHUB_OPERATIONS.md`: update `ci` job list (`:41-42`) and `build-npm` diagram (`:117` → 4 platforms).
- `DEVELOPMENT.md`: remove stale pre-1.0 note (`:94`), deduplicate `cargo test` (`:554-556`) and `cargo kani` (`:634-635`), fix `--example grpc_benchmark_tests` (`:712-718`), align `hyperd-version.toml` bump instructions with `AGENTS.md` (`:386-389, 433-436`), and sync Crate Overview (`:49-74`).
- `docs/README.md`: add `ROW_MAPPING.md`, `hyperd-release-benchmarks.md`, `CODE_SCANNING_FIXES.md`, `MIGRATING_1.0.md`, `WHATS_NEW_0.4.md`, and `superpowers/`.

### Task 4.3: Write `docs/MIGRATING_1.0.md`

Create a concise `0.7.x → 1.0.0` migration guide covering:

- Edition 2024 & MSRV `1.88`, `arrow` `60`, and re-exported dependencies (`arrow`, `chrono`, `geo_types`, `bytes`, `futures_core`).
- Flat `#[non_exhaustive]` `Error` taxonomy, `SqlType`, `PoolConfig`, `SyncPoolConfig`, and new `#[non_exhaustive]` structs/enums.
- `Pool`/`PooledConnection` un-aliased from `deadpool`; `RecycleStrategy::Rollback` and `AsyncGrpcConnection` renames; removal of `PoolConfig::health_check` and inert async `PoolConfig::min_idle`; `SyncPooledConnection: DerefMut`; `TransportMode::default()` changed to `Tcp`.
- `Inserter::execute(self)` by-value, `PreparedStatement::query` lifetime, `hyperdb-api-derive` as a direct dependency, `hyperdb-bootstrap` PyPI wheel switch, `hyperdb-mcp` TCP+SCRAM daemon & removed `--workspace`, and `hyperdb-api-node` 1.0 breaking changes (`getInt32` throwing on overflow, `prepareTyped`, `CreateMode` enum, auto-detected bundled `hyperd`).

### Task 4.4: Clean up changelogs

- Fix `hyperdb-api-node/CHANGELOG.md`: move `## [0.1.3]` below `## [1.0.0-rc.3]`; move `#376` and `#354` entries out of `1.0.0-rc.3` into `## [Unreleased]`.
- Add missing `#391` (`jsonwebtoken` `12`) entry to `hyperdb-api-salesforce/CHANGELOG.md`.
- Consolidate overlapping `PoolConfig`/`SyncPoolConfig` entries in `hyperdb-api/CHANGELOG.md` `## [Unreleased]`.
- Delete the 4 orphan `0.1.3` npm `CHANGELOG.md` files (`hyperdb-mcp/npm/CHANGELOG.md`, `darwin-arm64/CHANGELOG.md`, `linux-x64-gnu/CHANGELOG.md`, `win32-x64-msvc/CHANGELOG.md`).
- Run `npx markdownlint-cli2` across all touched Markdown files.

---

## 7. Step 5: Graduating & Cutting `v1.0.0`

1. **Graduate `release-please-config.json`:** Open a small `chore:` PR deleting `"prerelease": true`, `"prerelease-type": "rc"`, and `"versioning": "prerelease"` from `release-please-config.json:12-14` so release-please proposes `1.0.0` (and post-`1.0.0` commits follow standard SemVer instead of `1.0.1-rc`).
2. **Pre-release checks:**
   - Confirm `CARGO_REGISTRY_TOKEN` and `NPM_TOKEN` secrets are valid/unexpired.
   - Check `gh pr list --repo tableau/hyper-api-rust --label "autorelease: pending" --state merged` and flip any stale merged PRs to `autorelease: tagged`.
   - Confirm release-please PR `#394` targets **`1.0.0`** (PR title, `.release-please-manifest.json`, `Cargo.toml`, `version.txt`, `Cargo.lock`, `hyperdb-compile-check/Cargo.lock`) and CI is 100% green.
3. **Merge & Tag:**
   - Merge the `chore(main): release 1.0.0` PR and wait for `main` CI to finish green on `<merge-sha>`.
   - Promote the release PR label from `autorelease: pending` to `autorelease: tagged` **before** creating the Release.
   - Extract release notes from `CHANGELOG.md` and run:

```bash
gh release create v1.0.0 \
  -R tableau/hyper-api-rust \
  --target <merge-sha> \
  --title "v1.0.0" \
  --notes-file /tmp/v1.0.0-notes.md \
  --latest
```

   - Monitor both `.github/workflows/release.yml` and `.github/workflows/npm-build-publish.yml` to completion.
4. **Post-release clean-room verification:**
   - Verify all 8 crates on crates.io at `1.0.0` (`curl -A "release-check (github.com/tableau/hyper-api-rust)" https://crates.io/api/v1/crates/<crate> | jq -r .crate.max_version`).
   - Verify `npm view hyperdb-mcp@1.0.0 version` and `npm view hyperdb-api-node@1.0.0 version` (`dist-tags.latest == 1.0.0`).
   - Download `hyperdb-mcp-darwin-arm64@1.0.0` and `hyperdb-api-node-darwin-arm64@1.0.0` tarballs to `/tmp/npm-verify`: verify `hyperd --version` equals `0.0.27579`, and verify the `darwin-arm64` `.node` addon loads and `new HyperProcess()` starts without `HYPERD_PATH` set.
   - Run a clean-room `npx -y hyperdb-mcp@1.0.0 --ephemeral-only --no-daemon` JSON-RPC handshake.
5. **Post-release bookkeeping PR (`docs:`):**
   - Roll over all 9 per-crate `CHANGELOG.md` `## [Unreleased]` sections to `## [1.0.0] - YYYY-MM-DD` with a fresh empty `## [Unreleased]` above each, and verify `npx markdownlint-cli2`.
   - Follow-up: migrate `main` branch protection to a GitHub Ruleset (per `docs/GITHUB_OPERATIONS.md:884-895`).
