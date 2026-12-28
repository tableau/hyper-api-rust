# Changelog

All notable changes to the `hyperdb-api-node` package will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.0.0] - 2026-12-28

### Added

* **A `hyperdb-api-node-linux-arm64-gnu` npm platform package** (Linux arm64,
  glibc) with the native addon and the pinned `hyperd`. `index.js` now selects
  it on ARM Linux instead of throwing; musl remains unsupported.
* **The npm platform packages now ship `THIRD-PARTY-LICENSES.txt`,** listing
  the licenses of the Rust crates linked into the native addon. It is
  generated at publish time with `cargo-about` (`about.toml`, `about.hbs`), and
  a CI job fails if a dependency uses a license outside the accepted list.
* **TLS for TCP connections:** `ConnectionBuilder.tls({ mode, rootCert,
  clientCert, clientKey, serverName })`, with libpq `sslmode` semantics
  (`"disable"`, `"prefer"`, `"require"`, `"verify-ca"`, `"verify-full"`), and
  a `Connection.isTls` getter. An invalid mode, or `clientCert` without
  `clientKey`, fails `build()`. `Connection.connect` and the other static
  factories stay plaintext.
* **`ConnectionPool` takes a `tls` option** and opens every connection through
  `ConnectionBuilder` with it. TLS failures surface from `acquire()`.
* **`new HyperProcess(hyperPath, options)`** takes an optional
  `{ transport: 'tcp' | 'ipc', parameters }` (TCP stays the default);
  `parameters` are passed to `hyperd` unchanged, for example `ssl_key` and
  `ssl_certificate` to serve TLS. An unknown transport throws. With `'ipc'`,
  `hyper.endpoint` is the Unix socket path or named pipe, which every
  `Connection` factory and `ConnectionBuilder` accept.
* **TypeScript declarations for `pool.mjs` and `arrow.mjs`** (`pool.d.mts`,
  `arrow.d.mts`), packaged in the npm tarball.

### Fixed

* **`new HyperProcess()` defaults `hyperPath` to `getHyperdPath()`** when
  omitted or `null`, so npm installs resolve the bundled `hyperd` binary
  automatically while still honoring an explicit `HYPERD_PATH` override.
* **TypeScript declarations (`index.d.ts`)** now work under
  `isolatedModules: true` (`CreateMode` is a regular `enum` instead of
  `const enum`), declare `QueryStream[Symbol.asyncIterator]`, `QueryStream.cancel()`,
  `ColumnarStream.cancel()`, and `HyperProcess[Symbol.dispose]`, remove
  unsupported `Buffer` from `PreparedStatement` parameter types, and clean up
  stale JSDoc examples.
* **`ConnectionPool.acquire()`** closes a newly opened connection and rejects if
  `pool.close()` ran while `#connect()` was in flight.
* **`insertFromTable()` in `arrow.mjs`** drops the unused `options.batchSize`
  parameter and redundant dynamic `apache-arrow` import.
* **Platform guards and macOS packaging:** `index.js` checks `arch === 'x64'`
  on Windows, `ci-copy-artifact.js` rewrites the macOS `.node` `install_name`
  to `@loader_path/<name>`, and `npm/*/package.json` manifests include
  `repository` metadata.
* **`RowInserter` encoding errors** include 0-based row and column coordinates,
  and `ColumnarChunk.getInt32Column()` avoids panicking `expect()` calls across
  FFI boundaries.

## [1.0.0-rc.3] - 2026-09-07

### Changed

* **BREAKING:** the minimum supported Rust version is now **1.88**, up from an
  inherited 1.81, and the crate is compiled with **edition 2024**. This crate
  previously declared no `rust-version` at all, despite its locked `napi` and
  `napi-derive` both requiring 1.88. Consumers installing a prebuilt `.node`
  binary from npm are unaffected; only building from source needs 1.88.

* **`getInt32()` and `getInt32Column()` now throw instead of silently
  truncating an out-of-range `BIGINT`.** Previously an `Int64` value that did
  not fit an `Int32` was wrapped with a narrowing cast, returning a
  plausible-looking but wrong number. Returning `null` was considered and
  rejected because it is indistinguishable from a SQL NULL. Use `getBigInt()`
  for lossless row access, or `getInt64Column()` to widen instead of narrow
  (noting that it returns `number`, which itself loses precision above 2^53).
* **Inserting an out-of-range integer into a `SMALLINT` or `INT` column is now
  rejected** rather than silently truncated. The previous code claimed Hyper
  would reject an oversized value at `execute()` time, which was not true for
  the narrowing paths: a wrapped value is a valid encoding of the wrong number,
  so it was accepted and the `.hyper` file held corrupt data.

  Float-to-integer coercions are unchanged. Those *saturate* in Rust rather
  than wrapping — an out-of-range float clamps to the type's bounds and `NaN`
  becomes 0 — so they are lossy but bounded, and remain the documented
  coercion for these paths.

### Fixed

* **`Connection.prepareTyped` now encodes each parameter at the width its declared OID requires.** Values used to be sent at the width inferred from the JS value, so a `FLOAT8` given the integer `5` silently read back as `2.47e-323`, and `FLOAT4`/`INT2`/`NUMERIC` failed with `22P03`. `INT2`/`INT4`/`INT8`/`FLOAT4`/`FLOAT8`/`BOOL`/`TEXT`/whole-number `NUMERIC`
  and string `DATE`/`TIME`/`TIMESTAMP`/`TIMESTAMPTZ` values are coerced; an out-of-range, fractional (for integers), non-finite, wrong-JS-type, or wrong-arity value now throws instead of corrupting data. Other OIDs keep value-inferred encoding.
* Inserting a JS number into an integer column (`addRow` with a float, or `addColumnar`) now throws when the value is `NaN`, infinite, or outside the column's range. It used to saturate or become `0` silently.
* `ConnectionPool.acquire()` no longer exceeds `max` under concurrent calls:
  in-flight connection attempts now reserve a slot (released on failure), where
  before only established connections were counted.
* Corrected the `ArrowInserter.hasData()` doc comment, which said "true until
  any data has been sent"; it returns true once data has been sent. The README
  write-type table now matches `RowInserter` behavior (only `Buffer` is sent as
  bytes; `Date` and plain objects are string-coerced, not ISO/JSON-converted).
* `NUMERIC` columns are now decoded correctly. Previously the bindings read
  numerics with `getF64`, which reinterpreted the raw unscaled-integer bytes as
  an IEEE-754 double and returned garbage values or `NaN`. Numerics are now
  decoded schema-aware (honoring the column scale): `getString` returns the
  exact decimal text (preserving scale and sign, including sub-unit negatives
  such as `-0.5000`), `getFloat64` returns the correct (possibly lossy) value,
  and `getInt32`/`getInt64` return the truncated integer. `getBigInt` on a
  `NUMERIC(p, 0)` column now preserves the full unscaled value (use it instead
  of `getInt64` for integer NUMERIC values above `Number.MAX_SAFE_INTEGER`); on
  a `NUMERIC(p, scale>0)` column it returns `null` (use `getString` for exact
  text or `getFloat64` for a lossy value). The columnar fast path
  (`executeQueryColumnar`) surfaces numerics as correct `f64` values instead of
  garbage. Relates to [#84](https://github.com/tableau/hyper-api-rust/issues/84).

## [0.1.3](https://github.com/tableau/hyper-api-rust/compare/v0.1.2...v0.1.3) (2026-05-18)

### Bug Fixes

* v0.1.2 release — bump versions and add safety net ([#17](https://github.com/tableau/hyper-api-rust/issues/17)) ([bae4536](https://github.com/tableau/hyper-api-rust/commit/bae453600ce94ddc318ccb1cfe89be8fa32eef85))

## [0.1.1] - 2026-05-13

### Added

* `HyperProcess` for managing local `hyperd` server instances
* `Connection` with async `executeQuery`, `executeCommand`, `querySchema`
* `Catalog` for schema and table introspection
* `Inserter` for bulk data insertion via HyperBinary COPY
* `ConnectionPool` (in `pool.mjs`) for async connection pooling
* Arrow IPC support via `executeQueryToArrow` and Apache Arrow integration
* Query statistics collection via `enableQueryStats` and `lastQueryStats`
* Row-level data access with typed getters and JSON serialization
* Cross-platform native binaries (macOS ARM64/x64, Linux x64/ARM64/musl, Windows x64)
