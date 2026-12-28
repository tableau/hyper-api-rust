# Migrating from `0.7.x` to `1.0.0`

This guide covers the breaking changes between `0.7.x` and `1.0.0` across the
`tableau/hyper-api-rust` workspace (`hyperdb-api`, `hyperdb-api-derive`,
`hyperdb-api-salesforce`, `hyperdb-bootstrap`, `hyperdb-mcp`, and
`hyperdb-api-node`).

For the full per-release history, see each crate's `CHANGELOG.md`.

## Toolchain, Edition & Re-exported Dependencies

- **MSRV `1.88` & Edition `2024`:** Every crate in the workspace requires Rust
  `1.88` or newer (matching RHEL 9.7's documented `rust-toolset`) and uses
  Rust edition `2024`.
- **`protoc` is no longer required:** `hyperdb-api-core` vendors its generated
  protobuf bindings under `hyperdb-api-core/src/client/grpc/generated/`, so
  `hyperdb-api` builds with `cargo` and `rustc` alone.
- **Apache Arrow `60`:** `arrow` (and `parquet` in `hyperdb-mcp`) moved from
  `59` to `60`.
- **Re-exported crates:** `hyperdb-api` re-exports `arrow`, `bytes`, `chrono`,
  `futures_core`, and `geo_types` from the crate root (plus
  `ChronoConversionError`, `GeographyBinaryFormat`, and `GeographyFormat`).
  Prefer `hyperdb_api::arrow` (and friends) to avoid mismatched major versions.
  Note: `chrono` `0.4` carries an informational unmaintained advisory
  (`RUSTSEC-2026-0543`); it remains re-exported in `1.x` because `arrow` `60`
  depends on it unconditionally.

## `hyperdb-api` Breaking Changes

### Error Taxonomy & `#[non_exhaustive]` Surface

- `Error` is a flat, `#[non_exhaustive]` taxonomy and no longer implements
  `From<hyperdb_api_core::client::Error>` publicly.
- `SqlType`, `PoolConfig`, and `SyncPoolConfig` are `#[non_exhaustive]`.
  Construct pool configs via `PoolConfig::new(..)` / `SyncPoolConfig::new(..)`
  and builder methods rather than struct literals.
- `#[non_exhaustive]` was also added to `QueryStats`, `PreExecutionStats`,
  `ExecutionStats`, `RecycleStrategy`, `SyncRecycleStrategy`, `PoolStatus`,
  `ListenMode` (and its `Grpc` / `Both` variants — use `ListenMode::grpc` /
  `ListenMode::both`), `TransportMode`, `TransferMode`, `ColumnMapping`,
  `SetOutcome`, `BatchSetOutcome`, `BatchGuardOutcome`, and `Persistence`.
- `ServerVersion`'s `PartialEq` and `Eq` compare `(major, minor, patch)` only,
  matching `Ord` (ignoring `suffix` and `raw`).

### Connection Pools, Transport & gRPC

- **`Pool` / `PooledConnection`:** no longer type aliases for `deadpool`.
- **Renames:**
  - `RecycleStrategy::SelectOne` → `RecycleStrategy::Rollback`
  - `GrpcConnectionAsync` → `AsyncGrpcConnection`
- **Removals:** `PoolConfig::health_check` and the inert async
  `PoolConfig::min_idle` have been removed (`SyncPoolConfig::min_idle` remains
  supported on the sync pool).
- **`SyncPooledConnection`** now implements `DerefMut`.
- **`TransportMode::default()`** changed to `TransportMode::Tcp` (matching
  `HyperProcess::new`).
- **TLS:** `PoolConfig` and `SyncPoolConfig` include a `tls` field and
  `.tls(...)` builder applied to every connection. The async pool opens
  connections through `AsyncConnectionBuilder` (malformed ports return
  `Error::Config`; non-`DoNotCreate` `create_mode` on gRPC returns
  `Error::FeatureNotSupported`).

### Inserters & Prepared Statements

- **Single-use inserters by value:** `Inserter::execute`, `Inserter::cancel`,
  `AsyncInserter::execute`, `AsyncInserter::cancel`, and the mapped-inserter
  equivalents now take `self` by value. Reusing an inserter after `execute` or
  `cancel` is a compile-time error.
- **Borrowed rowsets:** `PreparedStatement::query` and
  `AsyncPreparedStatement::query` now return `Rowset<'stmt>` /
  `AsyncRowset<'stmt>` borrowing the statement so a rowset cannot outlive its
  statement.

## Companion Crates

### `hyperdb-api-derive`

- Add `hyperdb-api-derive` as a **direct dependency** in `Cargo.toml`; it is
  not re-exported by `hyperdb-api`.
- Opt-in compile-time SQL validation lives behind the `compile-time` feature on
  `hyperdb-api-derive` (pulling in `hyperdb-compile-check`).

### `hyperdb-api-salesforce`

- TLS crypto provider switched from `aws-lc-rs` to `ring` via
  `rustls-no-provider` (no `cmake` required). If your application installs its
  own `CryptoProvider`, install it before constructing a token provider.
- `jsonwebtoken` upgraded to `12` and `rsa` upgraded to `0.10`.
- `#[non_exhaustive]` added to `SalesforceAuthError` and `OAuthToken`;
  `AuthMode` is now an opaque struct with constructors (`password`,
  `private_key`, `refresh_token`).

### `hyperdb-bootstrap`

- Now downloads `hyperd` from the PyPI `tableauhyperapi` wheels (SHA-256
  digests read from the PyPI JSON API) instead of Tableau's legacy tarball URLs.

### `hyperdb-mcp`

- Shared daemon runs `hyperd` over loopback TCP behind a generated password
  authenticated with strict SCRAM-SHA-256.
- `--workspace` was removed in favor of `--persistent-db <PATH>` (and
  `HYPERDB_PERSISTENT_DB`).
- Owner-only permissions apply to the daemon's state directory
  (`~/.hyperdb/`), daemon logs, and ephemeral session directories — not to the
  parent directory of a user's persistent `.hyper` file.
- `hyperdb-mcp` ships on both `crates.io` and `npm` (4 prebuilt platforms:
  `darwin-arm64`, `linux-x64-gnu`, `linux-arm64-gnu`, `win32-x64-msvc`).

### `hyperdb-api-node`

- **`new HyperProcess()`** defaults `hyperPath` to `getHyperdPath()` when
  omitted or `null`, resolving the bundled `hyperd` on npm installs (while
  still honoring an explicit `HYPERD_PATH`, including directory paths).
- **`getInt32()` and `getInt32Column()`** throw on out-of-range `BIGINT` values
  instead of silently truncating; use `getBigInt()` for lossless access.
- **Insert-side narrowing:** inserting out-of-range integers into `SMALLINT`
  or `INT` columns throws instead of silently corrupting data.
- **`Connection.prepareTyped`** encodes each parameter at the width required by
  its declared OID.
- **`CreateMode`** is now a regular TypeScript `enum` (instead of `const enum`)
  so consumers using `isolatedModules: true` compile cleanly.
- **`pool.d.mts` and `arrow.d.mts`** are now shipped in the npm package, and
  `insertFromTable()` drops the unused `options.batchSize` parameter.
- `PreparedStatement` parameter types no longer advertise `Buffer` (matching
  runtime rejection in `index.js`).
