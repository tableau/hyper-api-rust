// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Core database engine that owns the `HyperProcess` and its connection.
//!
//! The [`Engine`] is the single point of contact with the Hyper database. It
//! manages process startup, connection lifecycle, table DDL, query execution,
//! and workspace metadata. All higher-level modules (ingest, export, server)
//! operate through an `&Engine` reference.
//!
//! # Lazy Initialization and Connection Recovery
//!
//! The engine is lazily initialized by [`crate::server::HyperMcpServer`] on the
//! first tool call (not during MCP handshake). This keeps the `initialize`
//! response fast and avoids starting `hyperd` if the client never calls a tool.
//!
//! If the connection to `hyperd` is lost (crash, broken pipe, wire-protocol
//! desync), the server's `crate::server::HyperMcpServer::with_engine` wrapper
//! detects the [`crate::error::ErrorCode::ConnectionLost`] error, drops the
//! engine, and transparently re-creates it on the next call. This auto-reconnect
//! path covers both transport-level failures and the `"desynchronized"` state
//! surfaced by the bounded drain in `hyperdb_api_core::client`.
//!
//! # Workspace Model
//!
//! Every session has an **ephemeral primary database** at
//! `$TMPDIR/hyperdb-mcp-<pid>/scratch.hyper`. This is where unqualified
//! tool calls land — exploratory loads, ad-hoc queries, scratch tables.
//! It is created fresh on engine start and deleted (DETACH + remove) when
//! the engine drops.
//!
//! When a persistent path is supplied (CLI `--persistent-db`, env var
//! `HYPERDB_PERSISTENT_DB`, or the platform default), the engine records
//! it; the [`crate::server::HyperMcpServer`] then ATTACHes that file under
//! alias `"persistent"` after construction so the LLM can target it via
//! the `database` parameter on data tools, or via `persist: true` on
//! load tools. The persistent file lives across sessions.
//!
//! Passing `None` (or `--ephemeral-only` at the CLI) skips the persistent
//! attachment; the only available database is the ephemeral primary plus
//! any user-attached DBs.
//!
//! # Sync Calls in an Async Server
//!
//! All `Engine` methods are synchronous (blocking). The MCP server runs on a
//! tokio runtime, but `hyperd` communication goes through the `hyperdb-api` crate's
//! blocking `Connection` API. The `rmcp` framework spawns tool handlers on its
//! own task pool, so blocking calls do not starve the async event loop. A future
//! optimization could use `spawn_blocking` or an async connection API, but the
//! current approach is correct and simple.

use crate::daemon;
use crate::error::{ErrorCode, McpError};
use crate::schema::ColumnSchema;
pub(crate) use crate::sql_classify::strip_leading_sql_comments;
pub use crate::sql_classify::{StatementKind, classify_statement, is_read_only_sql};
use hyperdb_api::{
    Catalog, Connection, CopyTableReport, CreateMode, HyperProcess, Parameters, SqlType,
    Transaction, escape_sql_path,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

/// Per-process counter so multiple `Engine` instances in the same PID get
/// distinct ephemeral directories (parallel test runners, embedded uses).
static EPHEMERAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Reserved alias under which the default persistent database is attached.
/// Mirrored as [`Engine::PERSISTENT_ALIAS`] for the public API.
const PERSISTENT_ALIAS: &str = "persistent";

/// Outcome of `attach_default_persistent` — flags whether the file was
/// freshly created so the catalog-seed step can fire (or skip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistentAttachOutcome {
    /// `true` when MCP just created the `.hyper` file as part of the
    /// attach; `false` when the file already existed and we attached it
    /// as-is.
    pub file_was_created: bool,
}

/// Typed view of the selected chart measure before JSON materialization can
/// erase SQL nullability, non-finite floating-point state, or exact decimal
/// display text.
#[derive(Debug, Clone)]
pub(crate) enum ChartMeasureValue {
    Finite { coordinate: f64, display: String },
    NonFinite,
    Null,
    NonNumeric,
}

/// JSON rows plus row-aligned typed sidecars for the chart's measure
/// column and (for line/scatter) its x column. This remains crate-private
/// so ordinary query results keep their established JSON shapes.
///
/// `x_measures` is `None` for chart types whose x axis is never a typed
/// numeric coordinate (bar's x is always categorical; histogram has no
/// separate x column) — only line/scatter request it. When present, it
/// is row-aligned with `rows` exactly like `measures` is.
#[derive(Debug)]
pub(crate) struct ChartQueryRows {
    pub(crate) rows: Vec<Value>,
    pub(crate) measures: Vec<ChartMeasureValue>,
    pub(crate) x_measures: Option<Vec<ChartMeasureValue>>,
}

/// Attach the persistent database under the reserved `"persistent"`
/// alias on `connection`, creating the underlying `.hyper` file if it
/// doesn't yet exist. Also pins `schema_search_path` to `primary_db_name`
/// so unqualified SQL keeps routing to the ephemeral primary.
fn attach_default_persistent(
    connection: &Connection,
    persistent_path: &Path,
    primary_db_name: &str,
) -> Result<PersistentAttachOutcome, McpError> {
    let path_str = persistent_path.to_string_lossy();
    let file_was_created = !persistent_path.exists();
    if file_was_created {
        let create_sql = format!(
            "CREATE DATABASE IF NOT EXISTS {}",
            escape_sql_path(&path_str)
        );
        connection
            .execute_command(&create_sql)
            .map_err(|e| persistent_attach_error(e, persistent_path))?;
    }
    let attach_sql = format!(
        "ATTACH DATABASE {path} AS \"{alias}\"",
        path = escape_sql_path(&path_str),
        alias = PERSISTENT_ALIAS,
    );
    connection
        .execute_command(&attach_sql)
        .map_err(|e| persistent_attach_error(e, persistent_path))?;
    // Pin search_path to the primary so unqualified SQL keeps routing
    // there even with the persistent attachment present. Mirrors the
    // logic AttachRegistry uses for user-attached databases.
    let pin_sql = format!(
        "SET schema_search_path = '{}'",
        primary_db_name.replace('\'', "''")
    );
    connection.execute_command(&pin_sql).map_err(|e| {
        McpError::new(
            ErrorCode::InternalError,
            format!("Failed to pin schema_search_path: {e}"),
        )
    })?;
    Ok(PersistentAttachOutcome { file_was_created })
}

/// True when a Hyper error from an `ATTACH DATABASE`-class statement means
/// the target `.hyper` file is locked or already owned by another process.
///
/// SQLSTATE `55006` carries this meaning only in the attach context — the
/// generic `From<hyperdb_api::Error>` conversion in [`crate::error`]
/// deliberately leaves it as `SqlError` elsewhere. Older hyperd versions
/// omit the structured code and emit only a human-readable lock phrase, so
/// both spellings are checked.
fn is_attach_lock_conflict(err: &hyperdb_api::Error) -> bool {
    err.sqlstate() == Some("55006") || crate::error::is_resource_busy(&err.to_string())
}

/// Converts a Hyper error from the reserved persistent-attachment path.
///
/// SQLSTATE `55006` has enough meaning to be a lock conflict only here: the
/// reserved persistent database is being created or attached. Older hyperd
/// versions omit the structured SQLSTATE, so retain the established wording
/// fallback for that boundary too.
fn persistent_attach_error(err: hyperdb_api::Error, persistent_path: &Path) -> McpError {
    if is_attach_lock_conflict(&err) {
        let raw_error = err.to_string();
        return McpError::new(
            ErrorCode::ResourceBusy,
            format!(
                "Failed to attach persistent database {}: {raw_error}",
                persistent_path.display()
            ),
        )
        .with_suggestion(
            "The persistent database may be held by another process. Run `hyperdb-mcp doctor` to inspect the configuration and possible owner, then close the possible owner or copy the file before retrying.",
        );
    }

    McpError::from(err)
}

/// Converts a Hyper error from a user-facing `attach_database` on a
/// caller-supplied `.hyper` file. Mirrors [`persistent_attach_error`] for
/// the user attach path so a lock conflict surfaces as
/// [`ErrorCode::ResourceBusy`] — with the default doctor-oriented recovery
/// suggestion from [`crate::error`] — instead of a generic `SqlError`.
fn attach_lock_error(err: hyperdb_api::Error, path: &Path) -> McpError {
    if is_attach_lock_conflict(&err) {
        return McpError::new(
            ErrorCode::ResourceBusy,
            format!("Failed to attach database {}: {err}", path.display()),
        );
    }

    McpError::from(err)
}

/// File-stem of a `.hyper` path as the unqualified database name Hyper
/// uses internally. Falls back to `"scratch"` if the stem can't be read.
fn path_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("scratch")
        .to_string()
}

/// Owns a connection to `hyperd`, the ephemeral primary database, and an
/// optional persistent attachment path. All SQL execution flows through
/// this struct.
///
/// Two process modes:
/// - **Local** — this engine owns the `HyperProcess` subprocess directly.
/// - **Daemon** — a shared daemon manages `hyperd`; the engine only holds a connection.
///
/// Database layout:
/// RAII guard that restores the `schema_search_path` to the primary
/// database when dropped. Created by [`Engine::scoped_search_path`].
/// If the restore fails, logs a warning — the engine mutex serializes
/// calls so the stale path only persists until the next tool call's
/// own `scoped_search_path` or until `with_engine` replaces the engine
/// on a `ConnectionLost` error.
#[derive(Debug)]
pub struct ScopedSearchPath<'a> {
    engine: &'a Engine,
    restore_to: String,
}

impl Drop for ScopedSearchPath<'_> {
    fn drop(&mut self) {
        let sql = format!(
            "SET schema_search_path = '{}'",
            self.restore_to.replace('\'', "''")
        );
        if let Err(e) = self.engine.execute_command(&sql) {
            tracing::warn!(
                error = %e.message,
                "failed to restore schema_search_path — next tool call may route incorrectly"
            );
        }
    }
}

/// Builds the DDL for [`Engine::create_table_in`] and
/// [`EngineTransaction::create_table_in`] — the statements to run, in order.
///
/// Kept separate from execution so both the plain `&Engine` path and the
/// transaction-scoped path share one definition of the schema validation and
/// identifier quoting. Yields a `DROP TABLE IF EXISTS` first when `replace`,
/// then the `CREATE TABLE IF NOT EXISTS`.
///
/// # Errors
///
/// - [`ErrorCode::EmptyData`] if `columns` is empty.
/// - [`ErrorCode::SchemaMismatch`] if a column's `hyper_type` is not
///   resolvable by [`crate::schema::map_hyper_type`].
fn create_table_statements(
    table_name: &str,
    columns: &[ColumnSchema],
    replace: bool,
    target_db: Option<&str>,
) -> Result<Vec<String>, McpError> {
    if columns.is_empty() {
        return Err(McpError::new(
            ErrorCode::EmptyData,
            "No columns to create table from",
        ));
    }
    let type_sqls: Vec<String> = columns
        .iter()
        .map(|col| crate::schema::column_type_sql(&col.hyper_type, &col.name))
        .collect::<Result<_, _>>()?;

    let quoted_table = match target_db {
        Some(db) => {
            let esc_db = db.replace('"', "\"\"");
            let esc_tbl = table_name.replace('"', "\"\"");
            format!("\"{esc_db}\".\"public\".\"{esc_tbl}\"")
        }
        None => format!("\"{}\"", table_name.replace('"', "\"\"")),
    };

    let col_defs: Vec<String> = columns
        .iter()
        .zip(&type_sqls)
        .map(|(c, ty)| {
            let nullable = if c.nullable { "" } else { " NOT NULL" };
            format!("\"{}\" {ty}{nullable}", c.name.replace('"', "\"\""))
        })
        .collect();

    let mut statements = Vec::with_capacity(2);
    if replace {
        statements.push(format!("DROP TABLE IF EXISTS {quoted_table}"));
    }
    statements.push(format!(
        "CREATE TABLE IF NOT EXISTS {} ({})",
        quoted_table,
        col_defs.join(", ")
    ));
    Ok(statements)
}

/// The transaction-scoped view of an [`Engine`], handed to
/// [`Engine::execute_in_transaction`] closures.
///
/// Wraps [`hyperdb_api::Transaction`] — the RAII guard that issues
/// `ROLLBACK` on drop unless committed — and re-exposes the engine
/// operations that transactional callers need, translating
/// [`hyperdb_api::Error`] into [`McpError`] as the equivalent `&Engine`
/// methods do.
///
/// Closures receive this rather than `&Engine` for a reason: the guard
/// holds `&mut Connection`, so the borrow checker will not let the same
/// connection be driven around the transaction. That statically rules out
/// the "statement escaped the transaction" bug class.
#[derive(Debug)]
pub struct EngineTransaction<'conn> {
    txn: Transaction<'conn>,
}

impl EngineTransaction<'_> {
    /// Commits the transaction.
    ///
    /// # Errors
    ///
    /// Propagates the server's `COMMIT` failure as an [`McpError`].
    pub fn commit(self) -> Result<(), McpError> {
        self.txn.commit().map_err(McpError::from)
    }

    /// Rolls the transaction back explicitly.
    ///
    /// Dropping the guard rolls back too; this exists so callers can
    /// observe (and log) a rollback failure.
    ///
    /// # Errors
    ///
    /// Propagates the server's `ROLLBACK` failure as an [`McpError`].
    pub fn rollback(self) -> Result<(), McpError> {
        self.txn.rollback().map_err(McpError::from)
    }

    /// Executes a DDL/DML command inside the transaction. Returns the
    /// affected row count.
    ///
    /// The transaction-scoped counterpart of [`Engine::execute_command`],
    /// with the same error conversion.
    ///
    /// # Errors
    ///
    /// Converts any [`hyperdb_api::Error`] into an [`McpError`] — SQL
    /// syntax errors, constraint violations, and connection loss all
    /// surface here.
    pub fn execute_command(&self, sql: &str) -> Result<u64, McpError> {
        self.txn.execute_command(sql).map_err(McpError::from)
    }

    /// Creates a table inside the transaction, optionally in a
    /// non-primary database.
    ///
    /// The transaction-scoped counterpart of [`Engine::create_table_in`];
    /// see that method for the `replace` semantics and the note on Hyper
    /// auto-committing DDL.
    ///
    /// # Errors
    ///
    /// Same as [`Engine::create_table_in`].
    pub fn create_table_in(
        &self,
        table_name: &str,
        columns: &[ColumnSchema],
        replace: bool,
        target_db: Option<&str>,
    ) -> Result<(), McpError> {
        for sql in create_table_statements(table_name, columns, replace, target_db)? {
            self.execute_command(&sql)?;
        }
        Ok(())
    }

    /// The connection this transaction is running on, for the APIs that
    /// take a `&Connection` directly (e.g. [`hyperdb_api::ArrowInserter`]).
    ///
    /// Work issued through this reference lands inside the transaction —
    /// it is the same session the guard holds open.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        self.txn.connection()
    }
}

/// Guard that removes the per-engine temp directory *after* `connection`
/// and `hyper` have both dropped (important on Windows where `hyperd`
/// holds an open handle to `scratch.hyper` until it exits).
#[derive(Debug)]
struct EphemeralDirCleanup(Option<PathBuf>);

impl Drop for EphemeralDirCleanup {
    fn drop(&mut self) {
        if let Some(dir) = &self.0 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// - The connection is *bound* to the ephemeral primary at
///   [`Self::ephemeral_path`]. Unqualified SQL routes here.
/// - When [`Self::persistent_path`] is `Some`, the server attaches that
///   file as `"persistent"` after engine construction. When `None`, no
///   persistent storage is available this session (`--ephemeral-only`).
#[derive(Debug)]
pub struct Engine {
    // Drop order matters: `connection` must drop before `hyper` so the
    // PostgreSQL session closes cleanly while `hyperd` is still running,
    // and `_ephemeral_cleanup` must drop after `hyper` so `hyperd` has
    // released `scratch.hyper` before the temp directory is removed.
    connection: Connection,
    /// `None` in daemon mode (the daemon owns the process).
    hyper: Option<HyperProcess>,
    /// Stored endpoint for daemon mode (the daemon advertises this).
    daemon_endpoint: Option<String>,
    /// The login for the daemon's shared engine. `Some` exactly when the
    /// engine is the TCP one a current daemon runs behind a password; `None` in
    /// local mode and for an older daemon's IPC engine (which has no password).
    /// Never logged or printed (`EngineCredentials`' `Debug` redacts it).
    daemon_credentials: Option<daemon::engine_auth::EngineCredentials>,
    /// The daemon's health endpoint (Unix socket path or named pipe), if
    /// connected via daemon mode. `None` in local mode. Used by the server's
    /// heartbeat logic to reach the daemon this engine actually connected to.
    daemon_health_endpoint: Option<daemon::control::HealthEndpoint>,
    /// The primary database for this session. Lives in a temp dir and is
    /// deleted by `_ephemeral_cleanup` on `Drop`.
    ephemeral_path: PathBuf,
    /// User-data persistent database. Attached under alias `"persistent"`
    /// during [`Engine::new`]. `None` in `--ephemeral-only` mode.
    persistent_path: Option<PathBuf>,
    /// `true` when engine construction created the persistent `.hyper`
    /// file. Read via [`Self::persistent_was_just_created`]; never reset.
    persistent_was_created: bool,
    /// Cached "_table_catalog exists in `<alias>`" probes, keyed by
    /// canonical alias (lowercase). Populated on first call to
    /// [`Self::catalog_present_in`] for each `(engine, alias)` pair.
    ///
    /// Lives on the Engine because the catalog is per-engine-lifetime
    /// (a `ConnectionLost` reconnect creates a fresh Engine, so the
    /// cache resets at the right boundary). Detaching an alias clears
    /// its entry via [`Self::clear_catalog_cache_for`] so a re-attach
    /// to a different file/writability doesn't reuse a stale value.
    /// `Some(false)` is cacheable too — once the catalog is confirmed
    /// absent it stays absent for the rest of the engine's lifetime
    /// unless explicitly cleared.
    catalog_present_cache: std::sync::Mutex<std::collections::HashMap<String, bool>>,
    log_dir: PathBuf,
    _ephemeral_cleanup: EphemeralDirCleanup,
}

impl Engine {
    /// Create a new Engine. The connection is bound to a fresh ephemeral
    /// primary in a temp directory. If `persistent_db_path` is `Some`,
    /// the path is recorded so the server can ATTACH it post-construction;
    /// passing `None` means `--ephemeral-only`.
    ///
    /// Connects to the shared daemon if available, falling back to a local `hyperd`.
    ///
    /// # Errors
    ///
    /// - Returns [`ErrorCode::PermissionDenied`] if the persistent parent
    ///   directory or the log directory cannot be created.
    /// - Returns [`ErrorCode::InternalError`] if the ephemeral temp
    ///   directory cannot be created, if the `public` schema bootstrap
    ///   fails, or if the initial connection to `hyperd` fails.
    /// - Returns [`ErrorCode::HyperdNotFound`] when [`HyperProcess::new`]
    ///   reports the `hyperd` executable is missing or unreachable via
    ///   `HYPERD_PATH`.
    pub fn new(persistent_db_path: Option<String>) -> Result<Self, McpError> {
        Self::new_with_mode(persistent_db_path, false)
    }

    /// Create an engine that bypasses the shared daemon and spawns a private `hyperd`.
    ///
    /// # Errors
    /// Same as [`Self::new`].
    pub fn new_no_daemon(persistent_db_path: Option<String>) -> Result<Self, McpError> {
        Self::new_with_mode(persistent_db_path, true)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "Option<String> is consumed by the path-expansion logic below"
    )]
    fn new_with_mode(
        persistent_db_path: Option<String>,
        no_daemon: bool,
    ) -> Result<Self, McpError> {
        // Resolve persistent path (if requested) and pre-create its parent dir.
        let persistent_path = match persistent_db_path.as_deref() {
            Some(p) => {
                let path = crate::paths::effective_persistent_db_path(std::ffi::OsStr::new(p));
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        McpError::new(
                            ErrorCode::PermissionDenied,
                            format!("Cannot create persistent-db directory: {e}"),
                        )
                    })?;
                }
                Some(path)
            }
            None => None,
        };

        // Always allocate a fresh ephemeral primary in a per-engine temp dir.
        // The directory name combines the PID and a process-wide counter so
        // multiple Engine instances in the same process (parallel tests,
        // embedded uses, restart-after-ConnectionLost) never collide.
        let seq = EPHEMERAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let ephemeral_dir =
            std::env::temp_dir().join(format!("hyperdb-mcp-{}-{seq}", std::process::id()));
        crate::daemon::state_perms::ensure_owner_only_dir(&ephemeral_dir).map_err(|e| {
            McpError::new(
                ErrorCode::InternalError,
                format!("Cannot create ephemeral directory: {e}"),
            )
        })?;
        let ephemeral_path = ephemeral_dir.join("scratch.hyper");

        // Logs live next to the persistent file when one was supplied so
        // operators find them in a stable location; otherwise next to the
        // ephemeral primary.
        let log_dir = resolve_log_dir(persistent_db_path.as_deref());
        create_log_dir(&log_dir, persistent_db_path.is_some()).map_err(|e| {
            McpError::new(
                ErrorCode::PermissionDenied,
                format!("Cannot create log directory {}: {e}", log_dir.display()),
            )
        })?;

        // Try daemon mode first unless disabled
        if !no_daemon
            && let Some(engine) =
                Self::try_daemon_mode(&ephemeral_path, persistent_path.clone(), &log_dir)?
        {
            return Ok(engine);
        }

        // Fall back to spawning a local HyperProcess
        let mut params = Parameters::new();
        params.set("log_file_max_count", "2");
        params.set("log_file_size_limit", "100M");
        params.set("log_dir", log_dir.to_string_lossy().as_ref());

        let hyper = HyperProcess::new(None, Some(&params)).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("hyperd") || msg.contains("HYPERD_PATH") || msg.contains("No such file")
            {
                McpError::new(ErrorCode::HyperdNotFound, msg)
            } else {
                McpError::new(ErrorCode::InternalError, msg)
            }
        })?;

        // Bind to the ephemeral primary. CreateAndReplace because a stale
        // file in the per-pid temp dir from a crashed prior session would
        // otherwise leak into this one.
        let connection = Connection::new(&hyper, &ephemeral_path, CreateMode::CreateAndReplace)
            .map_err(|e| {
                McpError::new(ErrorCode::InternalError, format!("Failed to connect: {e}"))
            })?;

        bootstrap_public_schema(&connection)?;

        let primary_db_name = path_stem(&ephemeral_path);
        let persistent_was_created = Self::attach_persistent_if_present(
            &connection,
            persistent_path.as_deref(),
            &primary_db_name,
        )?;

        let ephemeral_cleanup = EphemeralDirCleanup(ephemeral_path.parent().map(Path::to_path_buf));

        Ok(Self {
            connection,
            hyper: Some(hyper),
            daemon_endpoint: None,
            daemon_credentials: None,
            daemon_health_endpoint: None,
            ephemeral_path,
            persistent_path,
            persistent_was_created,
            catalog_present_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            log_dir,
            _ephemeral_cleanup: ephemeral_cleanup,
        })
    }

    /// If `persistent_path` is `Some`, attach the file under the reserved
    /// `"persistent"` alias and pin the search path. Returns `true` if
    /// the file was just created, `false` if it already existed or if
    /// `persistent_path` is `None`.
    fn attach_persistent_if_present(
        connection: &Connection,
        persistent_path: Option<&Path>,
        primary_db_name: &str,
    ) -> Result<bool, McpError> {
        let Some(path) = persistent_path else {
            return Ok(false);
        };
        let outcome = attach_default_persistent(connection, path, primary_db_name)?;
        Ok(outcome.file_was_created)
    }

    /// Attempt to connect via the shared daemon. Returns `None` if the daemon
    /// cannot be reached (falls back to local mode).
    fn try_daemon_mode(
        ephemeral_path: &Path,
        persistent_path: Option<PathBuf>,
        log_dir: &Path,
    ) -> Result<Option<Self>, McpError> {
        let info = match daemon::spawn::ensure_daemon() {
            Ok(info) => info,
            Err(e) => {
                tracing::warn!(error = %e, "daemon unavailable, falling back to local mode");
                return Ok(None);
            }
        };
        // Discovery only returns a record whose endpoint it validated against
        // this state directory, so a failure here means the directory moved
        // underneath us; local mode is the safe answer.
        let Some(health_endpoint) = daemon::discovery::state_dir().ok().and_then(|dir| {
            daemon::control::HealthEndpoint::from_record(&info.health_endpoint, &dir)
        }) else {
            tracing::debug!("daemon health endpoint is not valid here, falling back to local mode");
            return Ok(None);
        };

        // `daemon.json` is a locator, not a credential: connect only to an
        // endpoint the authenticated daemon itself confirms and that has the
        // shape of its own engine (see `trusted_hyperd_endpoint`). A TCP engine
        // also needs the password the daemon recorded; one without it is
        // unusable and discovery refuses it.
        let Some(trusted) = daemon::discovery::state_dir().ok().and_then(|dir| {
            daemon::discovery::trusted_hyperd_endpoint(&info, &health_endpoint, &dir)
        }) else {
            tracing::warn!("daemon hyperd endpoint was not confirmed, falling back to local mode");
            return Ok(None);
        };
        let daemon::discovery::TrustedEngine {
            endpoint: trusted_endpoint,
            credentials,
        } = trusted;
        let endpoint = &trusted_endpoint;
        // CreateAndReplace: same rationale as the local path — a per-pid
        // temp file from a crashed prior session shouldn't leak in.
        let mut builder = hyperdb_api::ConnectionBuilder::new(endpoint.as_str())
            .database(ephemeral_path)
            .create_mode(CreateMode::CreateAndReplace);
        if let Some(login) = &credentials {
            // Strict SCRAM: a TCP engine that offers anything weaker (or no
            // challenge at all) is not the daemon's engine, and the password
            // must not be handed to it.
            builder = builder
                .user(login.user.as_str())
                .password(login.password.as_str())
                .require_scram_sha256(true);
        }
        let connection = builder.build().map_err(|e| {
            // The daemon's discovery file points at this endpoint but we can't
            // reach it — hyperd is likely dead. Tell the daemon so it can
            // restart it on its next monitor tick.
            daemon::health::report_hyperd_error_to_daemon(&health_endpoint);
            McpError::new(
                ErrorCode::InternalError,
                format!("Failed to connect to daemon hyperd at {endpoint}: {e}"),
            )
        })?;

        bootstrap_public_schema(&connection)?;

        // Send heartbeat so daemon knows we're active
        let _ = daemon::health::send_command(&health_endpoint, "HEARTBEAT");

        let primary_db_name = path_stem(ephemeral_path);
        let persistent_was_created = Self::attach_persistent_if_present(
            &connection,
            persistent_path.as_deref(),
            &primary_db_name,
        )?;

        let ephemeral_cleanup = EphemeralDirCleanup(ephemeral_path.parent().map(Path::to_path_buf));

        Ok(Some(Self {
            connection,
            hyper: None,
            daemon_endpoint: Some(trusted_endpoint),
            daemon_credentials: credentials,
            daemon_health_endpoint: Some(health_endpoint),
            ephemeral_path: ephemeral_path.to_path_buf(),
            persistent_path,
            persistent_was_created,
            catalog_present_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            log_dir: log_dir.to_path_buf(),
            _ephemeral_cleanup: ephemeral_cleanup,
        }))
    }

    /// Whether the backing `hyperd` is currently reachable.
    ///
    /// In local mode, delegates to the owned `HyperProcess`. In daemon mode,
    /// probes the cached libpq `daemon_endpoint` directly by connecting over
    /// whichever transport it names (a Unix domain socket, a named pipe, or
    /// TCP) — the same endpoint queries run against. This reflects *current*
    /// liveness of the resource the engine actually depends on, and is robust
    /// to two failure modes the health-endpoint PING is not:
    ///   - the health endpoint being unreachable (stale `daemon.json`) while
    ///     the libpq endpoint serves;
    ///   - the daemon restarting `hyperd` at a new endpoint, leaving the cached
    ///     one stale (the probe then correctly reports `false`); the Unix socket
    ///     path is stable across restarts, so there the same probe instead
    ///     observes the live replacement.
    ///
    /// Falls back to discovery (`daemon.json` + health-endpoint PING) only when no
    /// endpoint has been cached yet (before the first connection attempt).
    pub fn is_running(&self) -> bool {
        if let Some(ref hyper) = self.hyper {
            hyper.is_running()
        } else if let Some(ref endpoint) = self.daemon_endpoint {
            probe_endpoint_alive(endpoint)
        } else {
            // No cached endpoint yet — fall back to discovery.
            daemon::discovery::discover().is_some()
        }
    }

    /// `host:port` endpoint of the `hyperd` process. Used by the
    /// watcher to build additional async connections via `hyperdb_api::pool`
    /// without touching the primary sync connection this engine holds.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::InternalError`] if the endpoint is unavailable.
    pub fn hyperd_endpoint(&self) -> Result<String, McpError> {
        if let Some(ref endpoint) = self.daemon_endpoint {
            return Ok(endpoint.clone());
        }
        self.hyper
            .as_ref()
            .ok_or_else(|| McpError::new(ErrorCode::InternalError, "no hyperd endpoint available"))?
            .require_endpoint()
            .map(std::string::ToString::to_string)
            .map_err(|e| McpError::new(ErrorCode::InternalError, e.to_string()))
    }

    /// Apply the shared engine's login to a pool config.
    ///
    /// A daemon-mode engine on the TCP engine needs its password (and strict
    /// SCRAM) on every connection, including the extra ones the watcher and
    /// `load_files` pools open; local mode and an older daemon's IPC engine
    /// have none, so the config is returned unchanged.
    pub fn authenticate_pool(
        &self,
        config: hyperdb_api::pool::PoolConfig,
    ) -> hyperdb_api::pool::PoolConfig {
        match &self.daemon_credentials {
            Some(login) => config
                .auth(login.user.as_str(), login.password.as_str())
                .require_scram_sha256(true),
            None => config,
        }
    }

    /// The daemon's health endpoint (a Unix socket path or a named-pipe name),
    /// if this engine is connected via daemon mode. Returns `None` in local mode
    /// (when this engine owns a private `HyperProcess`).
    pub fn daemon_health_endpoint(&self) -> Option<&str> {
        self.daemon_health_endpoint
            .as_ref()
            .map(daemon::control::HealthEndpoint::as_str)
    }

    /// The typed form of [`Self::daemon_health_endpoint`], for sending commands.
    pub(crate) fn daemon_health_endpoint_handle(&self) -> Option<&daemon::control::HealthEndpoint> {
        self.daemon_health_endpoint.as_ref()
    }

    /// Absolute path to the ephemeral primary `.hyper` file on disk.
    pub fn ephemeral_path(&self) -> &Path {
        &self.ephemeral_path
    }

    /// Absolute path to the persistent `.hyper` file, or `None` when the
    /// session is `--ephemeral-only`.
    pub fn persistent_path(&self) -> Option<&Path> {
        self.persistent_path.as_deref()
    }

    /// Reserved alias under which the persistent database is attached
    /// when [`Self::persistent_path`] is set. Visible to the LLM via the
    /// `database` parameter and via `list_attached_databases`.
    pub const PERSISTENT_ALIAS: &'static str = "persistent";

    /// Unqualified database name Hyper uses for the ephemeral primary —
    /// the stem of [`Self::ephemeral_path`]. Matches what
    /// [`hyperdb_api::Connection::new`] registers when it issues its
    /// implicit `ATTACH DATABASE`, so fully-qualified SQL built with this
    /// value resolves to the primary.
    ///
    /// Also the correct value for `SET schema_search_path = '…'` while
    /// additional databases are attached: Hyper's default search path
    /// (`"$single"`) only covers the implicit primary when no other
    /// databases are attached, and starts resolving unqualified names to
    /// nothing the moment an `ATTACH DATABASE` runs.
    pub fn primary_db_name(&self) -> String {
        self.ephemeral_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("scratch")
            .to_string()
    }

    /// Resolve a tool's optional `database` parameter to a concrete
    /// alias suitable for fully-qualifying SQL. `None` and `Some("")`
    /// mean "the primary (ephemeral)"; `Some("persistent")` requires the
    /// persistent attachment exists; any other value is returned
    /// verbatim and assumed to be a user-attached alias.
    ///
    /// Returns the database alias to qualify against, or `None` to mean
    /// "use the primary's name". This lets callers build qualified SQL
    /// uniformly: `format!("\"{}\".\"public\".\"{}\"", alias_or_primary, table)`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::InvalidArgument`] when `Some("persistent")`
    /// is passed but [`Self::persistent_path`] is `None`
    /// (`--ephemeral-only` mode).
    pub fn resolve_target_db(&self, requested: Option<&str>) -> Result<String, McpError> {
        match requested.map(str::trim) {
            None | Some("") => Ok(self.primary_db_name()),
            Some(other) if other.eq_ignore_ascii_case(Self::PERSISTENT_ALIAS) => {
                if self.persistent_path.is_none() {
                    return Err(McpError::new(
                        ErrorCode::InvalidArgument,
                        "no persistent database in this session — \
                         hyperdb-mcp was started with --ephemeral-only"
                            .to_string(),
                    ));
                }
                // Canonicalize to the lowercase form so SQL identifiers
                // and attachment registry lookups always agree.
                Ok(Self::PERSISTENT_ALIAS.to_string())
            }
            // Non-persistent aliases are also canonicalized to lowercase
            // so qualified SQL like `"alias"."public"."t"` matches the
            // ATTACH form, which `AttachRegistry::attach` lowercases.
            // Without this, `database="MyDB"` would build qualified SQL
            // referring to `"MyDB"` while the engine attached as
            // `"mydb"`, and Hyper (case-sensitive on quoted identifiers)
            // would reject the lookup.
            Some(other) => Ok(other.to_ascii_lowercase()),
        }
    }

    /// Temporarily redirect the schema search path to `alias` for the
    /// duration of a tool call. Returns an RAII guard that restores the
    /// search path to the primary when dropped.
    ///
    /// The engine `Mutex` is held by the caller (`with_engine` closure),
    /// so concurrent tool calls cannot observe the redirected path.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] if the SET statement fails (e.g. invalid alias
    /// or connection lost).
    pub fn scoped_search_path(&self, alias: &str) -> Result<ScopedSearchPath<'_>, McpError> {
        let primary = self.primary_db_name();
        let set_sql = format!("SET schema_search_path = '{}'", alias.replace('\'', "''"));
        self.execute_command(&set_sql)?;
        Ok(ScopedSearchPath {
            engine: self,
            restore_to: primary,
        })
    }

    /// Runs `f` with the schema search path pointed at `alias`, restoring
    /// the primary database afterwards. A `None` alias runs `f` unchanged.
    ///
    /// The closure form of [`Self::scoped_search_path`], for callers that
    /// need `&mut Engine` inside the scope — [`Self::execute_in_transaction`]
    /// being the motivating case. The `ScopedSearchPath` guard borrows the
    /// engine immutably for its whole lifetime, so it cannot coexist with
    /// the transaction guard's exclusive borrow of the same connection;
    /// this helper sequences the set/restore around `f` instead of holding
    /// a borrow across it. Prefer the guard when `&Engine` suffices.
    ///
    /// Restoration is unconditional: it runs on the `Ok` path, the `Err`
    /// path, and while unwinding from a panic, matching
    /// [`ScopedSearchPath`]'s `Drop`. A failed restore is logged, not
    /// surfaced — the engine mutex serializes tool calls, so a stale path
    /// only survives until the next call sets its own.
    ///
    /// # Errors
    ///
    /// Returns the `SET schema_search_path` failure if the path cannot be
    /// pointed at `alias`, in which case `f` never runs. Otherwise returns
    /// whatever `f` returns.
    ///
    /// Does **not** nest: the restore target is always
    /// [`Self::primary_db_name`], not the search path in effect on entry, so a
    /// nested call restores to the primary database rather than to the outer
    /// alias. [`Self::scoped_search_path`] has the same limitation. No call
    /// site nests today; reading the session's current `schema_search_path`
    /// would be the fix if one ever needs to.
    ///
    /// # Panics
    ///
    /// Does not introduce new panic sites. A panic inside `f` is caught
    /// only long enough to restore the search path, then re-raised via
    /// [`std::panic::resume_unwind`] with its payload intact.
    pub fn with_search_path<F, T>(&mut self, alias: Option<&str>, f: F) -> Result<T, McpError>
    where
        F: FnOnce(&mut Engine) -> Result<T, McpError>,
    {
        let Some(alias) = alias else {
            return f(self);
        };
        let restore_to = self.primary_db_name();
        let set_sql = format!("SET schema_search_path = '{}'", alias.replace('\'', "''"));
        self.execute_command(&set_sql)?;

        // `AssertUnwindSafe` is sound here: after a panic in `f`, the only
        // work done on `self` is the `SET` that restores the search path,
        // and the panic is then re-raised unchanged.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));

        let restore_sql = format!(
            "SET schema_search_path = '{}'",
            restore_to.replace('\'', "''")
        );
        if let Err(e) = self.execute_command(&restore_sql) {
            tracing::warn!(
                error = %e.message,
                "failed to restore schema_search_path — next tool call may route incorrectly"
            );
        }

        match result {
            Ok(inner) => inner,
            Err(panic_payload) => std::panic::resume_unwind(panic_payload),
        }
    }

    /// Directory where `hyperd` writes its log files. The MCP binary should
    /// also drop its own client-side log here so debugging starts in one
    /// place.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Best-guess path to the most recent `hyperd` log file, useful when
    /// something in the engine misbehaves and we want to surface the server
    /// log to the caller. Picks the newest `hyperd*.log` file in [`log_dir`].
    /// Returns `None` if no matching file exists yet.
    ///
    /// [`log_dir`]: Self::log_dir
    pub fn hyperd_log_path(&self) -> Option<PathBuf> {
        let entries = std::fs::read_dir(&self.log_dir).ok()?;
        let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(std::result::Result::ok)
            .filter_map(|e| {
                let path = e.path();
                let name = path.file_name()?.to_str()?;
                if name.starts_with("hyperd")
                    && std::path::Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
                {
                    let mtime = e.metadata().ok().and_then(|m| m.modified().ok())?;
                    Some((mtime, path))
                } else {
                    None
                }
            })
            .collect();
        candidates.sort_by_key(|b| std::cmp::Reverse(b.0));
        candidates.into_iter().next().map(|(_, p)| p)
    }

    /// `true` if a persistent database is attached to this session.
    /// Equivalent to [`Self::persistent_path`] being `Some`.
    pub fn has_persistent(&self) -> bool {
        self.persistent_path.is_some()
    }

    /// `true` when this engine just created the persistent `.hyper` file
    /// during construction.
    ///
    /// The flag is a fact about the engine's startup and is never reset.
    pub fn persistent_was_just_created(&self) -> bool {
        self.persistent_was_created
    }

    /// Returns whether `_table_catalog` exists in `alias`, caching
    /// the per-DB result on first call so subsequent catalog read/
    /// write paths skip the `pg_catalog.pg_tables` probe.
    ///
    /// `prober` is the SQL-side existence check; the cache layer here
    /// is intentionally generic so the catalog module can keep its
    /// probe SQL in one place.
    ///
    /// # Errors
    /// Propagates whatever error `prober` returns on the first call.
    /// On subsequent calls, the cached value is returned without
    /// re-running the probe.
    pub fn catalog_present_in<F>(&self, alias: &str, prober: F) -> Result<bool, McpError>
    where
        F: Fn(&Engine) -> Result<bool, McpError>,
    {
        let key = alias.to_ascii_lowercase();
        // Fast path: cache already populated.
        if let Ok(guard) = self.catalog_present_cache.lock()
            && let Some(&present) = guard.get(&key)
        {
            return Ok(present);
        }
        // Slow path: run the probe and cache its result.
        let present = prober(self)?;
        if let Ok(mut guard) = self.catalog_present_cache.lock() {
            guard.insert(key, present);
        }
        Ok(present)
    }

    /// Synchronously set the catalog-presence cache to `true` for
    /// `alias` — used by `table_catalog::ensure_exists_in` after a
    /// successful `CREATE TABLE IF NOT EXISTS` so subsequent reads/
    /// writes against that DB skip the existence probe.
    pub fn mark_catalog_present_for(&self, alias: &str) {
        let key = alias.to_ascii_lowercase();
        if let Ok(mut guard) = self.catalog_present_cache.lock() {
            guard.insert(key, true);
        }
    }

    /// Drop the cached probe result for `alias`. Called by
    /// `detach_database` so that re-attaching the same alias to a
    /// different file (or with different writability) doesn't reuse a
    /// stale entry.
    pub fn clear_catalog_cache_for(&self, alias: &str) {
        let key = alias.to_ascii_lowercase();
        if let Ok(mut guard) = self.catalog_present_cache.lock() {
            guard.remove(&key);
        }
    }

    /// Direct access to the underlying connection for operations not
    /// wrapped by `Engine` (e.g. `export_csv`, `execute_query_to_arrow`).
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Execute a DDL/DML command. Returns affected row count.
    ///
    /// # Errors
    ///
    /// Converts any [`hyperdb_api::Error`] from the underlying connection
    /// into an [`McpError`] — typical causes are SQL syntax errors,
    /// constraint violations, permission failures, or
    /// [`ErrorCode::ConnectionLost`] when the link to `hyperd` has
    /// dropped.
    pub fn execute_command(&self, sql: &str) -> Result<u64, McpError> {
        self.connection.execute_command(sql).map_err(McpError::from)
    }

    /// Have Hyper parse `sql` on its own (Parse/Describe through
    /// [`Connection::prepare`]), without running it, before a caller splices
    /// it into a larger statement such as `COPY (...) TO`.
    ///
    /// Hyper refuses unbalanced parentheses, an unterminated literal or
    /// comment, and more than one statement here, so SQL that passes cannot
    /// close the surrounding parentheses itself.
    ///
    /// # Errors
    ///
    /// Returns the converted [`hyperdb_api::Error`] when Hyper rejects the
    /// statement (typically [`ErrorCode::SqlError`]).
    pub fn check_embeddable_query(&self, sql: &str) -> Result<(), McpError> {
        self.connection
            .prepare(sql)
            .map(drop)
            .map_err(McpError::from)
    }

    /// Execute an `ATTACH DATABASE` statement for a user-supplied `.hyper`
    /// file, mapping a lock conflict (SQLSTATE `55006`, or a legacy
    /// "already attached"/"file is locked" phrase from older hyperd) to
    /// [`ErrorCode::ResourceBusy`] with actionable recovery guidance.
    ///
    /// The generic [`Engine::execute_command`] conversion deliberately
    /// leaves `55006` as [`ErrorCode::SqlError`] because the code only means
    /// "held by another owner" inside the attach context; this method is the
    /// attach-context counterpart to `persistent_attach_error` for the
    /// user-facing `attach_database` tool.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ResourceBusy`] on a lock conflict, otherwise the
    /// same error [`Engine::execute_command`] would produce.
    pub fn execute_attach_command(&self, sql: &str, path: &Path) -> Result<u64, McpError> {
        self.connection
            .execute_command(sql)
            .map_err(|err| attach_lock_error(err, path))
    }

    /// Run the given closure inside a database transaction.
    ///
    /// Issues `BEGIN TRANSACTION` before calling `f`. If `f` returns `Ok`,
    /// commits the transaction; if it returns `Err`, rolls back and returns
    /// the original error. A failed rollback is logged via `tracing::warn!`
    /// and the original error is still surfaced (rollback failure usually
    /// means the transaction was already aborted by the server, which is
    /// functionally equivalent to a successful rollback).
    ///
    /// This is the correctness primitive for ingest operations: it lets
    /// the per-row `INSERT` loop of JSON ingest leave zero partial data
    /// on failure. The CSV `COPY FROM` path is already atomic at the
    /// statement level, but wrapping it in a transaction costs nothing and
    /// makes per-row INSERT loops atomic across the whole batch.
    ///
    /// # DDL is auto-committed
    ///
    /// Hyper treats `DROP TABLE` and `CREATE TABLE` as auto-committed even
    /// when issued inside a transaction. This means `replace`-mode ingest
    /// cannot roll back the original table once DDL has run. The guarantee
    /// is weaker than it looks: on failure, the new (empty) table stays
    /// in place rather than being replaced by partial data. Append-mode
    /// ingest is fully atomic because it doesn't issue DDL on existing
    /// tables.
    ///
    /// # Known wire protocol quirk
    ///
    /// After a mid-transaction Hyper-level error (e.g. a NOT NULL violation
    /// on INSERT), the first SELECT after rollback may return an empty
    /// result set due to residual bytes on the connection. Retrying the
    /// query once restores normal behavior. The rollback itself is always
    /// correct — this is a read-side symptom only. See the `query_resilient`
    /// helper in `tests/transaction_tests.rs` for a robust pattern.
    ///
    /// # Errors
    ///
    /// - Returns any [`McpError`] raised by `BEGIN TRANSACTION` or by
    ///   `COMMIT` (typical causes: connection loss, serialization
    ///   conflict, DDL auto-commit contention).
    /// - Returns whatever error `f` produces (rollback is performed
    ///   first; a rollback failure is only logged, never surfaced).
    ///
    /// # Panics
    ///
    /// Does not introduce new panic sites. If `f` panics, the guard's
    /// `Drop` rolls the transaction back as the unwind passes through
    /// and the original panic continues to propagate untouched.
    pub fn execute_in_transaction<F, T>(&mut self, f: F) -> Result<T, McpError>
    where
        F: FnOnce(&EngineTransaction<'_>) -> Result<T, McpError>,
    {
        let txn = EngineTransaction {
            txn: self.connection.transaction().map_err(McpError::from)?,
        };
        tracing::debug!("tx: BEGIN issued");
        // No `catch_unwind` here: the guard's `Drop` issues the rollback,
        // so a panic in `f` (unwrap on None, indexing OOB, arithmetic
        // overflow, …) unwinds through this frame and rolls back on the
        // way out. That is the whole point of holding the RAII guard —
        // it discharges the pairing obligation on *every* exit path,
        // including the ones a hand-written match cannot name. Leaving a
        // transaction open would wedge the session: the next tool call
        // fails with "transaction already in progress" on a connection
        // that is otherwise healthy, so the server's ConnectionLost
        // auto-reconnect would not recover it.
        match f(&txn) {
            Ok(val) => {
                tracing::debug!("tx: closure returned Ok, issuing COMMIT");
                txn.commit()?;
                Ok(val)
            }
            Err(e) => {
                tracing::debug!(err = %e, "tx: closure returned Err, issuing ROLLBACK");
                // Rolling back explicitly rather than leaning on `Drop`
                // so a rollback failure can be logged. The original error
                // stays the primary cause either way — a failed rollback
                // usually means the server already aborted the
                // transaction, which is what we wanted anyway.
                if let Err(rb_err) = txn.rollback() {
                    tracing::warn!(
                        "rollback after error failed (original error preserved): {}",
                        rb_err
                    );
                } else {
                    tracing::debug!("tx: ROLLBACK succeeded");
                }
                Err(e)
            }
        }
    }

    /// Execute a SELECT query and materialize all result rows as a JSON array
    /// of `{column_name: value}` objects.
    ///
    /// Results are consumed chunk-by-chunk to avoid holding the entire result
    /// set in protocol buffers, though the final `Vec<Value>` does accumulate
    /// in memory. For truly huge results, prefer `export` to a file instead.
    ///
    /// # Errors
    ///
    /// Returns any [`McpError`] produced by [`Connection::execute_query`]
    /// or subsequent `next_chunk` calls — SQL errors, connection loss,
    /// and decoding failures all surface through this path.
    pub fn execute_query_to_json(&self, sql: &str) -> Result<Vec<Value>, McpError> {
        let mut result = self.connection.execute_query(sql).map_err(McpError::from)?;

        let mut rows_json = Vec::new();
        let mut schema_opt = None;
        while let Some(chunk) = result.next_chunk().map_err(McpError::from)? {
            // Capture schema from first chunk
            if schema_opt.is_none() {
                schema_opt = result.schema();
            }
            if let Some(ref schema) = schema_opt {
                let columns = schema.columns();
                for row in &chunk {
                    let mut obj = serde_json::Map::new();
                    for col in columns {
                        let val = row_value_to_json(row, col.index(), &col.sql_type());
                        obj.insert(col.name().to_string(), val);
                    }
                    rows_json.push(Value::Object(obj));
                }
            }
        }
        Ok(rows_json)
    }

    /// Execute a chart query while retaining the selected measure's (and,
    /// for line/scatter, the x column's) typed state alongside the ordinary
    /// JSON rows. Both sidecars are row-aligned and are consumed only by the
    /// MCP chart renderer.
    ///
    /// `x_measure_column` is `None` for chart types that never treat x as a
    /// typed numeric coordinate (bar, histogram); in that case
    /// `ChartQueryRows::x_measures` is `None` too.
    pub(crate) fn execute_chart_query_to_json(
        &self,
        sql: &str,
        measure_column: Option<&str>,
        x_measure_column: Option<&str>,
    ) -> Result<ChartQueryRows, McpError> {
        let mut result = self.connection.execute_query(sql).map_err(McpError::from)?;

        let mut rows_json = Vec::new();
        let mut measures = Vec::new();
        let mut x_measures = x_measure_column.map(|_| Vec::new());
        let mut schema_opt = None;
        while let Some(chunk) = result.next_chunk().map_err(McpError::from)? {
            if schema_opt.is_none() {
                schema_opt = result.schema();
            }
            if let Some(ref schema) = schema_opt {
                let columns = schema.columns();
                // JSON object insertion keeps the last duplicate column name,
                // so select the same occurrence for the typed sidecar.
                let measure = measure_column
                    .and_then(|name| columns.iter().rev().find(|column| column.name() == name));
                let x_measure = x_measure_column
                    .and_then(|name| columns.iter().rev().find(|column| column.name() == name));
                for row in &chunk {
                    let measure_value = measure.map_or(ChartMeasureValue::NonNumeric, |column| {
                        chart_measure_value(row, column.index(), &column.sql_type())
                    });
                    let x_measure_value = x_measure
                        .map(|column| chart_measure_value(row, column.index(), &column.sql_type()));
                    let mut obj = serde_json::Map::new();
                    for col in columns {
                        let val = row_value_to_json(row, col.index(), &col.sql_type());
                        obj.insert(col.name().to_string(), val);
                    }
                    rows_json.push(Value::Object(obj));
                    measures.push(measure_value);
                    if let Some(ref mut x_measures) = x_measures {
                        x_measures.push(x_measure_value.unwrap_or(ChartMeasureValue::NonNumeric));
                    }
                }
            }
        }
        Ok(ChartQueryRows {
            rows: rows_json,
            measures,
            x_measures,
        })
    }

    /// Create a table from a schema definition.
    ///
    /// - `replace = true`: drops the existing table (if any) and recreates it.
    ///   Old rows are lost. Schema is defined by `columns`.
    /// - `replace = false` (append mode): creates the table only if it doesn't
    ///   already exist. If it does exist, the schema defined here is ignored
    ///   and subsequent inserts must match the existing schema.
    ///
    /// Uses `CREATE TABLE IF NOT EXISTS` / `DROP TABLE IF EXISTS` so the
    /// operation is idempotent without needing a separate `has_table` probe.
    /// This is important for the watcher path, where a racy `has_table` check
    /// (false negative due to protocol desync) would otherwise attempt a bare
    /// `CREATE TABLE` that fails with "42P07 table already exists" and leaves
    /// the connection in an aborted state.
    ///
    /// # Errors
    ///
    /// - Returns [`ErrorCode::EmptyData`] if `columns` is empty.
    /// - Returns [`ErrorCode::SchemaMismatch`] if any column's
    ///   `hyper_type` cannot be resolved by [`crate::schema::map_hyper_type`].
    /// - Propagates any Hyper error from `DROP TABLE` (when `replace`
    ///   is true) or `CREATE TABLE IF NOT EXISTS`.
    pub fn create_table(
        &self,
        table_name: &str,
        columns: &[ColumnSchema],
        replace: bool,
    ) -> Result<(), McpError> {
        self.create_table_in(table_name, columns, replace, None)
    }

    /// Create a table, optionally in a non-primary database. When
    /// `target_db` is `Some`, the table identifier is fully qualified as
    /// `"db"."public"."table"`; when `None`, it's just `"table"`.
    ///
    /// # Errors
    ///
    /// Same as [`Self::create_table`].
    pub fn create_table_in(
        &self,
        table_name: &str,
        columns: &[ColumnSchema],
        replace: bool,
        target_db: Option<&str>,
    ) -> Result<(), McpError> {
        for sql in create_table_statements(table_name, columns, replace, target_db)? {
            self.connection
                .execute_command(&sql)
                .map_err(McpError::from)?;
        }
        Ok(())
    }

    /// Copies `source` to `destination`, reproducing the source's schema
    /// rather than letting `CREATE TABLE AS SELECT` infer it.
    ///
    /// Returns the fidelity report so callers can tell the user which
    /// constraints survived. Both names should be fully qualified when a
    /// second database is attached: Hyper stops resolving unqualified DDL once
    /// the session holds more than one database.
    ///
    /// # Errors
    ///
    /// Propagates [`Catalog::copy_table`] errors — a missing source, an
    /// existing destination, or a row that violates a constraint being
    /// reproduced.
    pub fn copy_table_preserving_schema(
        &self,
        source: &str,
        destination: &str,
    ) -> Result<CopyTableReport, McpError> {
        Catalog::new(&self.connection)
            .copy_table(source, destination)
            .map_err(McpError::from)
    }

    /// Returns `(name, hyper_type, nullable)` for every column of `table`,
    /// in declaration order, by reading the catalog (the same path
    /// `describe_table` uses). Used by the `merge` ingest path to
    /// compare incoming-file schema against the existing table.
    ///
    /// # Errors
    ///
    /// - Propagates [`Catalog::get_table_definition`] errors. Callers
    ///   that need a "table missing" sentinel should pre-check via
    ///   `Catalog::get_table_names("public")` (see `describe_table` for
    ///   the precedent) — `get_table_definition` errors with a
    ///   variable wording across Hyper versions.
    pub fn column_metadata(&self, table: &str) -> Result<Vec<ColumnSchema>, McpError> {
        let catalog = Catalog::new(&self.connection);
        let def = catalog
            .get_table_definition(table)
            .map_err(McpError::from)?;
        Ok(def
            .columns()
            .iter()
            .map(|c| ColumnSchema {
                name: c.name.clone(),
                hyper_type: c.type_name().to_string(),
                nullable: c.nullable,
            })
            .collect())
    }

    /// Like [`Self::column_metadata`] but for a table in `target_db`.
    /// `None` falls back to `column_metadata` (primary). `Some(alias)`
    /// reads via the qualified `pg_catalog.pg_attribute` join used by
    /// `describe_columns_via_pg_catalog` — the connection-bound
    /// `Catalog` API can't see attached databases.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::TableNotFound`] when no rows come back from
    /// the qualified probe. Propagates connection errors.
    pub fn column_metadata_in(
        &self,
        target_db: Option<&str>,
        table: &str,
    ) -> Result<Vec<ColumnSchema>, McpError> {
        let Some(db) = target_db else {
            return self.column_metadata(table);
        };
        let rows = describe_columns_via_pg_catalog(self, db, table)?;
        if rows.is_empty() {
            return Err(McpError::new(
                ErrorCode::TableNotFound,
                format!("Table '{table}' does not exist in database '{db}'"),
            ));
        }
        Ok(rows
            .into_iter()
            .map(|r| ColumnSchema {
                name: r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                hyper_type: r
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                nullable: r
                    .get("nullable")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
            })
            .collect())
    }

    /// Returns true if `table` exists in the `public` schema. Avoids
    /// the per-version error-string ambiguity of
    /// [`Catalog::get_table_definition`] by listing names instead.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`Catalog::get_table_names`] (typically
    /// connection loss).
    pub fn table_exists(&self, table: &str) -> Result<bool, McpError> {
        let catalog = Catalog::new(&self.connection);
        let names = catalog.get_table_names("public").map_err(McpError::from)?;
        Ok(names.iter().any(|n| n.as_str() == table))
    }

    /// Like [`Self::table_exists`] but for a table in `target_db`.
    /// `None` falls back to `table_exists` (primary). `Some(alias)`
    /// probes the qualified `pg_catalog.pg_tables` of the attached
    /// database — the connection-bound `Catalog` API can't see
    /// attached databases.
    ///
    /// # Errors
    ///
    /// Propagates connection errors from the probe query.
    pub fn table_exists_in(&self, target_db: Option<&str>, table: &str) -> Result<bool, McpError> {
        let Some(db) = target_db else {
            return self.table_exists(table);
        };
        let esc_db = db.replace('"', "\"\"");
        let esc_tbl = table.replace('\'', "''");
        let sql = format!(
            "SELECT 1 AS one FROM \"{esc_db}\".pg_catalog.pg_tables \
             WHERE schemaname = 'public' AND tablename = '{esc_tbl}'"
        );
        let rows = self.execute_query_to_json(&sql)?;
        Ok(!rows.is_empty())
    }

    /// Issue a single `ALTER TABLE "<table>" ADD COLUMN "<n1>" <t1>,
    /// ADD COLUMN "<n2>" <t2>, …` statement that adds all columns
    /// atomically. Hyper supports the multi-column form (verified
    /// 2026-05-07 against the pinned hyperd release), so partial-add
    /// failures don't leave the schema half-widened.
    ///
    /// New columns are always added nullable — existing rows have no
    /// value to satisfy NOT NULL. `nullable` on the input is ignored
    /// for that reason.
    ///
    /// `cols` must be non-empty; an empty input is a no-op (returns
    /// `Ok(())` without issuing SQL) so callers can pass the
    /// "columns missing from target" set directly without a length
    /// pre-check.
    ///
    /// # Errors
    ///
    /// - Returns [`ErrorCode::SchemaMismatch`] if any element's
    ///   `hyper_type` is not a known Hyper type (same validation as
    ///   `create_table`).
    /// - Propagates the underlying SQL error from the single ALTER
    ///   statement. Because Hyper executes a multi-column ADD
    ///   atomically, a failure leaves the table schema unchanged —
    ///   no partial widening.
    pub fn alter_table_add_columns(
        &self,
        table: &str,
        cols: &[ColumnSchema],
    ) -> Result<(), McpError> {
        self.alter_table_add_columns_in(None, table, cols)
    }

    /// Like [`Self::alter_table_add_columns`] but for a table in
    /// `target_db`. `None` keeps the unqualified identifier; `Some(alias)`
    /// emits `"db"."public"."table"` so the ALTER lands in the attached
    /// database.
    ///
    /// # Errors
    ///
    /// Same as [`Self::alter_table_add_columns`].
    pub fn alter_table_add_columns_in(
        &self,
        target_db: Option<&str>,
        table: &str,
        cols: &[ColumnSchema],
    ) -> Result<(), McpError> {
        if cols.is_empty() {
            return Ok(());
        }
        let type_sqls: Vec<String> = cols
            .iter()
            .map(|col| crate::schema::column_type_sql(&col.hyper_type, &col.name))
            .collect::<Result<_, _>>()?;
        let quoted_table = match target_db {
            Some(db) => {
                let esc_db = db.replace('"', "\"\"");
                let esc_tbl = table.replace('"', "\"\"");
                format!("\"{esc_db}\".\"public\".\"{esc_tbl}\"")
            }
            None => format!("\"{}\"", table.replace('"', "\"\"")),
        };
        let add_clauses = cols
            .iter()
            .zip(&type_sqls)
            .map(|(c, ty)| format!("ADD COLUMN \"{}\" {ty}", c.name.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("ALTER TABLE {quoted_table} {add_clauses}");
        self.connection
            .execute_command(&sql)
            .map_err(McpError::from)?;
        Ok(())
    }

    /// List all tables in the `public` schema with their column definitions
    /// and row counts. Returned as a JSON-serializable `Vec` for direct use
    /// in MCP tool responses.
    ///
    /// # Errors
    ///
    /// - Propagates any error from [`Catalog::get_table_names`] (typically
    ///   connection loss or SQL errors from the underlying catalog
    ///   probe).
    /// - Propagates any error from `describe_table_with_catalog` for
    ///   individual tables — a single failing describe aborts the whole
    ///   listing.
    pub fn describe_tables(&self) -> Result<Vec<Value>, McpError> {
        let catalog = Catalog::new(&self.connection);
        let table_names = catalog.get_table_names("public").map_err(McpError::from)?;
        let mut tables = Vec::new();
        for name in &table_names {
            // Skip infrastructure tables (`_hyperdb_*`) so the public
            // catalog only surfaces user-visible data. See
            // [`is_internal_table`] for the convention and rationale.
            if is_internal_table(name.as_str()) {
                continue;
            }
            tables.push(describe_table_with_catalog(&catalog, name.as_str())?);
        }
        Ok(tables)
    }

    /// Describe a single table by name. Returns the same JSON shape as an
    /// element of [`Self::describe_tables`] (`name`, `columns`, `row_count`).
    ///
    /// Errors with [`ErrorCode::TableNotFound`] when the table doesn't exist
    /// or is an internal `_hyperdb_*` bookkeeping table (callers should not
    /// be able to probe infrastructure via this path; it stays consistent
    /// with the full-list variant that hides them).
    ///
    /// Uses `get_table_names("public")` as the authoritative existence check
    /// rather than pattern-matching the error string from
    /// `get_table_definition`, because the latter's wording varies across
    /// Hyper versions and can slip past `translate_table_missing`.
    ///
    /// # Errors
    ///
    /// - Returns [`ErrorCode::TableNotFound`] if `table_name` is an
    ///   internal `_hyperdb_*` table or does not appear in `public`.
    /// - Propagates any error from [`Catalog::get_table_names`] or from
    ///   `describe_table_with_catalog` (connection loss, catalog probe
    ///   failures).
    pub fn describe_table(&self, table_name: &str) -> Result<Value, McpError> {
        if is_internal_table(table_name) {
            return Err(McpError::new(
                ErrorCode::TableNotFound,
                format!("Table '{table_name}' does not exist"),
            ));
        }
        let catalog = Catalog::new(&self.connection);
        let exists = catalog
            .get_table_names("public")
            .map_err(McpError::from)?
            .iter()
            .any(|n| n.as_str() == table_name);
        if !exists {
            return Err(McpError::new(
                ErrorCode::TableNotFound,
                format!("Table '{table_name}' does not exist"),
            ));
        }
        describe_table_with_catalog(&catalog, table_name)
    }

    /// Sample rows from a table along with its schema and total row count.
    ///
    /// Returns a single JSON object with `table`, `row_count`, `sample_size`,
    /// `schema`, and `rows`. `n` is clamped to the range `1..=100`.
    /// Returns [`ErrorCode::TableNotFound`] if the table doesn't exist.
    ///
    /// Avoids the `Catalog::has_table` probe entirely — we just run the sample
    /// SELECT first and translate a Hyper "table does not exist" error into
    /// our own [`ErrorCode::TableNotFound`]. A racy `has_table` that silently
    /// returned `Err` would otherwise be rewritten to `false` and surface as a
    /// spurious `TableNotFound` for tables that actually exist.
    ///
    /// # Errors
    ///
    /// - Returns [`ErrorCode::TableNotFound`] (via `translate_table_missing`)
    ///   if the sample `SELECT` surfaces a Hyper "table does not exist" error.
    /// - Propagates any other [`McpError`] from the sample query — SQL
    ///   errors, permission failures, or connection loss.
    /// - The subsequent `COUNT(*)` and `get_table_definition` calls are
    ///   best-effort: their errors are swallowed so the sample payload
    ///   is still returned when available.
    pub fn sample_table(&self, table_name: &str, n: u64) -> Result<Value, McpError> {
        self.sample_table_in(None, table_name, n)
    }

    /// Sample rows from a table in `target_db` (or the primary when `None`).
    ///
    /// # Errors
    ///
    /// Same as [`Self::sample_table`].
    pub fn sample_table_in(
        &self,
        target_db: Option<&str>,
        table_name: &str,
        n: u64,
    ) -> Result<Value, McpError> {
        let n = n.clamp(1, 100);
        let qualified = match target_db {
            Some(db) => {
                let esc_db = db.replace('"', "\"\"");
                let esc_tbl = table_name.replace('"', "\"\"");
                format!("\"{esc_db}\".\"public\".\"{esc_tbl}\"")
            }
            None => format!("\"{}\"", table_name.replace('"', "\"\"")),
        };

        let select_sql = format!("SELECT * FROM {qualified} LIMIT {n}");
        let rows = match self.execute_query_to_json(&select_sql) {
            Ok(r) => r,
            Err(e) => return Err(translate_table_missing(e, table_name)),
        };

        let count_sql = format!("SELECT COUNT(*) AS cnt FROM {qualified}");
        let row_count = self
            .execute_query_to_json(&count_sql)
            .ok()
            .and_then(|rs| {
                rs.first()
                    .and_then(|r| r.get("cnt").and_then(serde_json::Value::as_i64))
            })
            .unwrap_or(0);

        // Column metadata: when targeting the primary, use the
        // connection-bound Catalog. For other databases, query
        // pg_catalog.pg_attribute directly via fully-qualified SQL.
        let columns: Vec<Value> = match target_db {
            None => {
                let catalog = Catalog::new(&self.connection);
                catalog
                    .get_table_definition(table_name)
                    .map(|def| {
                        def.columns()
                            .iter()
                            .map(|col| {
                                json!({
                                    "name": col.name,
                                    "type": col.type_name(),
                                    "nullable": col.nullable,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            }
            Some(db) => describe_columns_via_pg_catalog(self, db, table_name).unwrap_or_default(),
        };

        Ok(json!({
            "table": table_name,
            "row_count": row_count,
            "sample_size": rows.len(),
            "schema": columns,
            "rows": rows,
        }))
    }

    /// List public tables in `target_db` (or the primary when `None`).
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] on catalog query failure.
    pub fn describe_tables_in(&self, target_db: Option<&str>) -> Result<Vec<Value>, McpError> {
        match target_db {
            None => self.describe_tables(),
            Some(db) => {
                let esc_db = db.replace('"', "\"\"");
                let list_sql = format!(
                    "SELECT tablename FROM \"{esc_db}\".pg_catalog.pg_tables \
                     WHERE schemaname = 'public' ORDER BY tablename"
                );
                let names_rows = self.execute_query_to_json(&list_sql)?;
                let mut out = Vec::new();
                for row in &names_rows {
                    let Some(name) = row.get("tablename").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if is_internal_table(name) {
                        continue;
                    }
                    out.push(self.describe_table_in(Some(db), name)?);
                }
                Ok(out)
            }
        }
    }

    /// Describe a single table in `target_db` (or the primary when `None`).
    ///
    /// # Errors
    ///
    /// Same as [`Self::describe_table`].
    pub fn describe_table_in(
        &self,
        target_db: Option<&str>,
        table_name: &str,
    ) -> Result<Value, McpError> {
        if is_internal_table(table_name) {
            return Err(McpError::new(
                ErrorCode::TableNotFound,
                format!("Table '{table_name}' does not exist"),
            ));
        }
        match target_db {
            None => self.describe_table(table_name),
            Some(db) => {
                // Existence check via pg_catalog
                let esc_db = db.replace('"', "\"\"");
                let esc_tbl = table_name.replace('\'', "''");
                let exists_sql = format!(
                    "SELECT 1 FROM \"{esc_db}\".pg_catalog.pg_tables \
                     WHERE schemaname = 'public' AND tablename = '{esc_tbl}'"
                );
                let rows = self.execute_query_to_json(&exists_sql)?;
                if rows.is_empty() {
                    return Err(McpError::new(
                        ErrorCode::TableNotFound,
                        format!("Table '{table_name}' does not exist in database '{db}'"),
                    ));
                }
                // Columns via pg_catalog.pg_attribute
                let columns = describe_columns_via_pg_catalog(self, db, table_name)?;
                // Row count
                let qualified = format!(
                    "\"{esc_db}\".\"public\".\"{}\"",
                    table_name.replace('"', "\"\"")
                );
                let count_sql = format!("SELECT COUNT(*) AS cnt FROM {qualified}");
                let row_count = self
                    .execute_query_to_json(&count_sql)
                    .ok()
                    .and_then(|rs| {
                        rs.first()
                            .and_then(|r| r.get("cnt").and_then(serde_json::Value::as_i64))
                    })
                    .unwrap_or(0);
                Ok(json!({
                    "name": table_name,
                    "row_count": row_count,
                    "columns": columns,
                }))
            }
        }
    }

    /// User-visible table count and total row count of the persistent
    /// database, or `None` when there is no persistent database or it cannot
    /// be read.
    ///
    /// Uses the same `public`-schema listing and [`is_internal_table`] filter
    /// as [`Self::describe_tables_in`], so the numbers agree with
    /// `describe(database: "persistent")`. A failed per-table `COUNT(*)`
    /// contributes `0` (mirroring the local counts); a failed listing yields
    /// `None` so `status` reports `null` rather than a misleading `0`.
    fn persistent_counts(&self) -> Option<(usize, i64)> {
        if !self.has_persistent() {
            return None;
        }
        let alias = Self::PERSISTENT_ALIAS;
        let rows = self
            .execute_query_to_json(&format!(
                "SELECT tablename FROM \"{alias}\".pg_catalog.pg_tables \
                 WHERE schemaname = 'public'"
            ))
            .ok()?;
        let mut tables = 0usize;
        let mut total = 0i64;
        for name in rows
            .iter()
            .filter_map(|r| r.get("tablename").and_then(Value::as_str))
            .filter(|n| !is_internal_table(n))
        {
            tables += 1;
            let esc = name.replace('"', "\"\"");
            total += self
                .execute_query_to_json(&format!(
                    "SELECT COUNT(*) AS cnt FROM \"{alias}\".\"public\".\"{esc}\""
                ))
                .ok()
                .and_then(|rs| {
                    rs.first()
                        .and_then(|r| r.get("cnt").and_then(Value::as_i64))
                })
                .unwrap_or(0);
        }
        Some((tables, total))
    }

    /// Collect workspace health and size metrics for the `status` MCP tool.
    ///
    /// Includes `logs` with paths to the `hyperd` log file (if one exists yet)
    /// and the MCP client log. These are the first files to check when
    /// something misbehaves.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Catalog::get_table_names`]. Per-table
    /// row counts and disk usage fall back to `0` on read failure, so
    /// these do not bubble up.
    pub fn status(&self) -> Result<Value, McpError> {
        let catalog = Catalog::new(&self.connection);
        let all_names = catalog.get_table_names("public").map_err(McpError::from)?;
        // Same filter as `describe_tables`: the saved-queries meta-table
        // and any other `_hyperdb_*` internal tables shouldn't bump the
        // user-visible `table_count` / `total_rows`.
        let table_names: Vec<_> = all_names
            .iter()
            .filter(|n| !is_internal_table(n.as_str()))
            .collect();
        let table_count = table_names.len();

        let total_rows: i64 = table_names
            .iter()
            .map(|name| catalog.get_row_count(name.as_str()).unwrap_or(0))
            .sum();

        let persistent_counts = self.persistent_counts();

        // Disk size of the ephemeral primary. The persistent file is
        // reported separately when present.
        let ephemeral_bytes = std::fs::metadata(&self.ephemeral_path).map_or(0, |m| m.len());
        let persistent_bytes = self
            .persistent_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0u64, |m| m.len());
        let disk_bytes = ephemeral_bytes.saturating_add(persistent_bytes);

        let hyperd_log = self.hyperd_log_path().map_or(Value::Null, |p| {
            Value::String(p.to_string_lossy().into_owned())
        });
        let client_log_path = self.log_dir.join(CLIENT_LOG_FILE_NAME);
        let client_log = if client_log_path.exists() {
            Value::String(client_log_path.to_string_lossy().into_owned())
        } else {
            Value::Null
        };

        let persistent_path_value = self.persistent_path.as_ref().map_or(Value::Null, |p| {
            Value::String(p.to_string_lossy().into_owned())
        });

        // Connection details for the backing `hyperd`. In daemon mode the
        // endpoint and health endpoint come from the shared daemon's discovery
        // file; in local mode (`--no-daemon`) this engine owns a private
        // `hyperd` and there is no health endpoint. `hyperd_endpoint()` only errors
        // if no endpoint is available at all, which `is_running` already
        // reflects — surface it as null rather than failing the whole status.
        let in_daemon_mode = self.daemon_endpoint.is_some();
        let endpoint = self.hyperd_endpoint().ok();
        let connection_value = endpoint.as_deref().map_or(Value::Null, describe_endpoint);
        let endpoint_value = endpoint.map_or(Value::Null, Value::String);
        let health_endpoint_value = self
            .daemon_health_endpoint()
            .map_or(Value::Null, |endpoint| Value::String(endpoint.to_string()));

        Ok(json!({
            "hyperd_running": self.is_running(),
            "ephemeral_path": self.ephemeral_path.to_string_lossy(),
            "persistent_path": persistent_path_value,
            "has_persistent": self.has_persistent(),
            // `table_count` / `total_rows` describe the local (ephemeral)
            // database only; the persistent database is counted separately
            // so a populated persistent file never reads as empty.
            "table_count": table_count,
            "total_rows": total_rows,
            "persistent_table_count": persistent_counts.map_or(Value::Null, |(t, _)| json!(t)),
            "persistent_total_rows": persistent_counts.map_or(Value::Null, |(_, r)| json!(r)),
            "disk_usage_bytes": disk_bytes,
            // Where this engine is talking to hyperd. `hyperd_endpoint` is the
            // libpq endpoint queries run against; `daemon_health_endpoint` is the
            // shared daemon's control socket or pipe (null in local mode);
            // `connection` decomposes the endpoint into transport, host/port
            // (TCP only), socket path (IPC only), and the scheme-qualified
            // descriptor another Hyper client can connect with.
            "engine": {
                "mode": if in_daemon_mode { "daemon" } else { "local" },
                "hyperd_endpoint": endpoint_value,
                "daemon_health_endpoint": health_endpoint_value,
                "connection": connection_value,
            },
            // The MCP server and the `hyperdb-api` crate it's built on live in
            // the same Cargo workspace and ship from the same commit, so a
            // single version string identifies both. Label it by the
            // underlying library since that's the more fundamental
            // identifier — the MCP server is a thin layer over the Hyper
            // Rust API.
            "hyper_rust_api_version": crate::version::hyper_api_version_string(),
            "logs": {
                "log_dir": self.log_dir.to_string_lossy(),
                "hyperd_log": hyperd_log,
                "client_log": client_log,
            },
        }))
    }
}

/// Convert a single cell from a Hyper result row into a JSON `Value`.
///
/// Dispatches on the column's SQL OID so each type is decoded through the
/// right [`hyperdb_api::Row::get`] instantiation. When a type isn't explicitly
/// handled, falls back to string decoding — safe for textual types but
/// produces garbage for binary types, so every type we might actually see
/// should have its own branch.
///
/// # Type mapping
///
/// | Hyper OID | JSON shape |
/// |-----------|------------|
/// | `BOOL` | `true`/`false` |
/// | `SMALL_INT` / `INT` / `BIG_INT` | number |
/// | `DOUBLE` / `FLOAT` | number |
/// | `NUMERIC` | number when representable as a finite `f64`, else string |
/// | `DATE` | ISO 8601 date string (`YYYY-MM-DD`) |
/// | `TIMESTAMP` / `TIMESTAMP_TZ` | ISO 8601 timestamp string |
/// | `TIME` | `HH:MM:SS[.ffffff]` string (the type's `Display` form) |
/// | `INTERVAL` | interval text, e.g. `1 mon 2 days 03:04:05` (the type's `Display` form) |
/// | `BYTE_A` (`BYTES`) | PostgreSQL-style hex string: `\x` followed by lowercase hex digits |
/// | `TEXT` / `VARCHAR` | string |
/// | anything else | string (fallback; may be garbage for other binary types) |
fn row_value_to_json(row: &hyperdb_api::Row, idx: usize, sql_type: &SqlType) -> Value {
    use hyperdb_api::oids;
    use hyperdb_api::{Date, Interval, Numeric, OffsetTimestamp, Time, Timestamp};

    if row.is_null(idx) {
        return Value::Null;
    }
    let oid_val = sql_type.internal_oid();
    if oid_val == oids::BOOL.0 {
        return row.get::<bool>(idx).map_or(Value::Null, Value::Bool);
    }
    if oid_val == oids::SMALL_INT.0 {
        return row
            .get::<i16>(idx)
            .map_or(Value::Null, |v| Value::Number(v.into()));
    }
    if oid_val == oids::INT.0 {
        return row
            .get::<i32>(idx)
            .map_or(Value::Null, |v| Value::Number(v.into()));
    }
    if oid_val == oids::BIG_INT.0 {
        return row
            .get::<i64>(idx)
            .map_or(Value::Null, |v| Value::Number(v.into()));
    }
    if oid_val == oids::DOUBLE.0 || oid_val == oids::FLOAT.0 {
        return row
            .get::<f64>(idx)
            .and_then(|v| serde_json::Number::from_f64(v).map(Value::Number))
            .unwrap_or(Value::Null);
    }
    if oid_val == oids::NUMERIC.0 {
        // `Row` is schema-aware: it carries an `Arc<ResultSchema>` and
        // `row.get::<Numeric>()` reads the scale from the column's
        // `SqlType::Numeric { precision, scale }` descriptor before
        // dispatching on the buffer length. That covers all three
        // NUMERIC wire shapes the server can send on a query result:
        //
        //   * 8-byte  `Numeric`     (precision ≤ 18, e.g. `AVG(INT)`)
        //   * 16-byte `BigNumeric`  (precision > 18)
        //   * Arrow `Decimal128`/`Decimal256` (gRPC transport)
        //
        // Scale and width decoding are handled inside `hyperdb-api`; this
        // function only needs to pick the JSON shape.
        //
        // `Numeric::to_string()` uses the decoded scale and is exact.
        // Ordinary query results retain their established compact JSON
        // shape, but only while that shape is *faithful*: a value is
        // emitted as a JSON number when it survives an `f64` round-trip
        // (see `numeric_as_lossless_f64`) and as its exact decimal text
        // when it does not. The chart-only materializer below is a
        // separate concern — it always needs both an `f64` coordinate and
        // exact display text, so it keeps the two in adjacent fields
        // rather than choosing between them.
        return row.get::<Numeric>(idx).map_or(Value::Null, |n| {
            numeric_as_lossless_f64(&n)
                .and_then(serde_json::Number::from_f64)
                .map_or_else(|| Value::String(n.to_string()), Value::Number)
        });
    }
    if oid_val == oids::DATE.0 {
        // `Date`'s `Display` impl already formats as ISO 8601 `YYYY-MM-DD`.
        return row
            .get::<Date>(idx)
            .map_or(Value::Null, |d| Value::String(d.to_string()));
    }
    if oid_val == oids::TIMESTAMP.0 {
        return row
            .get::<Timestamp>(idx)
            .map_or(Value::Null, |t| Value::String(t.to_string()));
    }
    if oid_val == oids::TIMESTAMP_TZ.0 {
        return row
            .get::<OffsetTimestamp>(idx)
            .map_or(Value::Null, |t| Value::String(t.to_string()));
    }
    if oid_val == oids::TIME.0 {
        return row
            .get::<Time>(idx)
            .map_or(Value::Null, |t| Value::String(t.to_string()));
    }
    if oid_val == oids::INTERVAL.0 {
        return row
            .get::<Interval>(idx)
            .map_or(Value::Null, |i| Value::String(i.to_string()));
    }
    if oid_val == oids::BYTE_A.0 {
        // PostgreSQL's `bytea` text form (`\x` + hex), which is also what
        // `bytes_col::TEXT` yields in Hyper, so JSON output matches SQL.
        return row.get::<Vec<u8>>(idx).map_or(Value::Null, |b| {
            use std::fmt::Write as _;
            let mut out = String::with_capacity(2 + b.len() * 2);
            out.push_str("\\x");
            for byte in &b {
                // Writing to a String cannot fail.
                let _ = write!(out, "{byte:02x}");
            }
            Value::String(out)
        });
    }
    if oid_val == oids::TEXT.0 || oid_val == oids::VARCHAR.0 {
        return row.get::<String>(idx).map_or(Value::Null, Value::String);
    }
    // Fallback: try as string. Safe for textual types we didn't list;
    // produces garbage bytes for other binary types (GEOGRAPHY, …)
    // — add explicit branches above when those start appearing in
    // real queries.
    row.get::<String>(idx).map_or(Value::Null, Value::String)
}

/// The `f64` for `value`, but only when that `f64` still *is* `value`.
///
/// Returns `Some(f64)` when converting to `f64` and back to a decimal at
/// `value`'s own scale reproduces `value` exactly, and `None` when the
/// conversion loses information. Callers use `None` as the signal to emit
/// the exact decimal text instead of a rounded JSON number.
///
/// # Why the comparison is numeric rather than textual
///
/// The tempting check — format the `f64` back to a string and compare it to
/// `Numeric::to_string()` — is wrong here. `NUMERIC(8,2)` holding `9.50`
/// stringifies as `"9.50"` (`Display` zero-pads to full scale), becomes
/// `9.5` as an `f64`, and formats back as `"9.5"`: a string comparison
/// reports loss where none occurred, and every ordinary two-decimal money
/// value would turn into a JSON string. Comparing `Numeric` values instead
/// sidesteps that, along with the `{}`-on-`f64` exponent notation (`1e17`)
/// that a textual rule would additionally have to unpack.
///
/// Round-tripping at the original scale — rather than counting significant
/// digits — also keeps the rule exactly as tight as `f64` actually is.
/// 15 digits always survive and 18 never do, but the interesting cases sit
/// in between: `2^53` (16 digits) is exactly representable and stays a
/// number, while its immediate neighbour `2^53 + 1` is not and becomes a
/// string. A digit-count gate would have to stringify both.
///
/// The fallible `try_from_f64` is deliberate: `from_f64` *panics* when the
/// value coming back exceeds `Numeric`'s 38-digit ceiling, and an unscaled
/// value above that ceiling is constructible, since neither `Numeric::new`
/// nor `Numeric::decode` validates precision against the wire bytes. Here
/// that error is simply treated as loss — which it is — so a degenerate
/// value falls back to exact text instead of panicking a query result.
///
/// NaN and infinity need no branch of their own: `Numeric` is an `i128`
/// plus a `u8` scale, and `10^scale` for a `u8` tops out at `1e255`, so the
/// division in `to_f64` is always finite. The caller keeps its
/// `Number::from_f64` check anyway, as that is the API's contract.
fn numeric_as_lossless_f64(value: &hyperdb_api::Numeric) -> Option<f64> {
    use hyperdb_api::Numeric;

    let candidate = value.to_f64();
    // Same scale on the way back, so `Numeric`'s derived `PartialEq`
    // (unscaled value + scale) is a true numeric comparison here.
    (Numeric::try_from_f64(candidate, value.scale()).ok()? == *value).then_some(candidate)
}

fn chart_measure_value(
    row: &hyperdb_api::Row,
    idx: usize,
    sql_type: &SqlType,
) -> ChartMeasureValue {
    use hyperdb_api::Numeric;
    use hyperdb_api::oids;

    if row.is_null(idx) {
        return ChartMeasureValue::Null;
    }

    let oid = sql_type.internal_oid();
    if oid == oids::DOUBLE.0 || oid == oids::FLOAT.0 {
        return match row.get::<f64>(idx) {
            Some(value) if value.is_finite() => ChartMeasureValue::Finite {
                coordinate: value,
                display: serde_json::Number::from_f64(value)
                    .map_or_else(|| value.to_string(), |number| number.to_string()),
            },
            Some(_) => ChartMeasureValue::NonFinite,
            None => ChartMeasureValue::NonNumeric,
        };
    }
    if oid == oids::NUMERIC.0 {
        return row
            .get::<Numeric>(idx)
            .map_or(ChartMeasureValue::NonNumeric, |numeric| {
                let coordinate = numeric.to_f64();
                if coordinate.is_finite() {
                    ChartMeasureValue::Finite {
                        coordinate,
                        display: numeric.to_string(),
                    }
                } else {
                    ChartMeasureValue::NonFinite
                }
            });
    }

    let json_value = row_value_to_json(row, idx, sql_type);
    match json_value {
        Value::Bool(value) => ChartMeasureValue::Finite {
            coordinate: if value { 1.0 } else { 0.0 },
            display: value.to_string(),
        },
        Value::Number(number) => number
            .as_f64()
            .map_or(ChartMeasureValue::NonNumeric, |value| {
                ChartMeasureValue::Finite {
                    coordinate: value,
                    display: number.to_string(),
                }
            }),
        Value::Null | Value::String(_) | Value::Array(_) | Value::Object(_) => {
            ChartMeasureValue::NonNumeric
        }
    }
}

/// Name of the client-side log file written in [`resolve_log_dir`].
/// The MCP binary's `main` opens this file and sets it as a `tracing`
/// subscriber target so both startup errors and runtime events land here.
pub const CLIENT_LOG_FILE_NAME: &str = "hyperdb-mcp.log";

/// Name-prefix convention for tables that belong to the `HyperDB` MCP's
/// own infrastructure (currently the `_hyperdb_saved_queries` meta-table
/// used by `WorkspaceStore`). Hidden from [`Engine::describe_tables`]
/// and from [`Engine::status`]'s `table_count` / `total_rows`, so users
/// never see `HyperDB`'s own bookkeeping in the public catalog.
///
/// Any future internal table (watcher state, audit log, etc.) just
/// needs to follow this prefix and it disappears from the public view
/// automatically — no per-table filter list to keep in sync.
pub const HYPERDB_INTERNAL_PREFIX: &str = "_hyperdb_";

/// Reserved prefixes for short-lived scratch tables the server creates and
/// drops within a single tool call: `_tmp_` (`query_data` / `query_file`
/// staging), `__hyperdb_merge_` (`load_file` merge staging) and
/// `__hyperdb_copy_` (`copy_query` replace staging / backup). Filtered
/// from user-facing listings so an in-flight — or, after a mid-call
/// failure, leaked — scratch table never surfaces as if it were user data.
const INTERNAL_SCRATCH_PREFIXES: [&str; 3] = ["_tmp_", "__hyperdb_merge_", "__hyperdb_copy_"];

/// Returns true when `name` is one of `HyperDB`'s own internal tables:
/// a persistent internal table ([`HYPERDB_INTERNAL_PREFIX`]) or a
/// transient scratch table (`INTERNAL_SCRATCH_PREFIXES`). Factored into
/// a helper so every filter site calls the same predicate and a future
/// move to a more nuanced scheme (e.g. per-table allowlist) is a single
/// edit.
///
/// Note: `_table_catalog` lives in the persistent attachment, not the
/// ephemeral primary, so it doesn't show up in `describe_tables` even
/// without the filter — `describe_tables` only enumerates the primary.
#[must_use]
pub fn is_internal_table(name: &str) -> bool {
    name.starts_with(HYPERDB_INTERNAL_PREFIX)
        || INTERNAL_SCRATCH_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Compute the log directory for both `hyperd` output and the client-side
/// tracing log. Shared by [`Engine::new`] and `main` so both land in the
/// same place.
///
/// - When a persistent path is supplied: same directory as that file
///   (with `~` expansion applied). A project DB like
///   `~/projects/foo.hyper` gets logs in `~/projects/`.
/// - When no persistent path is supplied (ephemeral-only sessions):
///   `$TMPDIR/hyperdb-mcp-<pid>/`. Multiple engines in the same PID
///   share this log dir, which is fine — `tracing` is process-wide and
///   the `.hyper` files themselves live in distinct per-engine subdirs.
#[must_use]
pub fn resolve_log_dir(persistent_db_path: Option<&str>) -> PathBuf {
    match persistent_db_path {
        Some(p) => {
            let expanded = crate::paths::effective_persistent_db_path(std::ffi::OsStr::new(p));
            expanded
                .parent()
                .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
        }
        None => std::env::temp_dir().join(format!("hyperdb-mcp-{}", std::process::id())),
    }
}

/// Create the log directory returned by [`resolve_log_dir`].
///
/// An ephemeral session's directory (`hyperdb-mcp-<pid>` under the temp dir)
/// is ours alone, so it is created owner-only like the daemon's state
/// directory. A persistent session's log directory is the *parent of the
/// user's `.hyper` file* (for example `~/projects`), which belongs to the
/// user: restricting it would chmod the directory to `0700` and every regular
/// file in it to `0600`. There it is only created if missing, under the
/// umask.
///
/// # Errors
/// Returns an error if the directory cannot be created.
pub fn create_log_dir(log_dir: &std::path::Path, persistent: bool) -> std::io::Result<()> {
    if persistent {
        std::fs::create_dir_all(log_dir)
    } else {
        crate::daemon::state_perms::ensure_owner_only_dir(log_dir)
    }
}

/// Describe columns of `table_name` in attached database `db_alias` by
/// querying that database's `pg_catalog.pg_attribute` directly. Used when
/// the connection-bound `Catalog` API can't see the target database.
fn describe_columns_via_pg_catalog(
    engine: &Engine,
    db_alias: &str,
    table_name: &str,
) -> Result<Vec<Value>, McpError> {
    let esc_db = db_alias.replace('"', "\"\"");
    let esc_tbl = table_name.replace('\'', "''");
    let sql = format!(
        "SELECT a.attname AS name, \
                t.typname AS type_name, \
                NOT a.attnotnull AS nullable, \
                a.attnum AS ordinal \
         FROM \"{esc_db}\".pg_catalog.pg_attribute a \
         JOIN \"{esc_db}\".pg_catalog.pg_class c ON a.attrelid = c.oid \
         JOIN \"{esc_db}\".pg_catalog.pg_namespace n ON c.relnamespace = n.oid \
         JOIN \"{esc_db}\".pg_catalog.pg_type t ON a.atttypid = t.oid \
         WHERE n.nspname = 'public' \
           AND c.relname = '{esc_tbl}' \
           AND a.attnum > 0 \
         ORDER BY a.attnum"
    );
    let rows = engine.execute_query_to_json(&sql)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "name": r.get("name").cloned().unwrap_or(Value::Null),
                "type": r.get("type_name").cloned().unwrap_or(Value::Null),
                "nullable": r.get("nullable").cloned().unwrap_or(Value::Bool(true)),
            })
        })
        .collect())
}

/// Build the `{name, columns, row_count}` JSON for a single table, shared
/// between [`Engine::describe_tables`] (bulk) and [`Engine::describe_table`]
/// (single) so both paths emit byte-identical shapes. Callers check existence
/// first; a missing table surfaces as the underlying catalog error.
fn describe_table_with_catalog(catalog: &Catalog<'_>, name: &str) -> Result<Value, McpError> {
    let def = catalog.get_table_definition(name).map_err(McpError::from)?;
    let row_count = catalog.get_row_count(name).unwrap_or(0);
    let columns: Vec<Value> = def
        .columns()
        .iter()
        .map(|col| {
            json!({
                "name": col.name,
                "type": col.type_name(),
                "nullable": col.nullable,
            })
        })
        .collect();
    Ok(json!({
        "name": name,
        "columns": columns,
        "row_count": row_count,
    }))
}

/// Translate an "undefined table / relation does not exist" error from Hyper
/// into our own [`ErrorCode::TableNotFound`] with a consistent message.
/// Any other error is passed through unchanged.
fn translate_table_missing(err: McpError, table_name: &str) -> McpError {
    let m = err.message.to_lowercase();
    let looks_like_missing = m.contains("does not exist")
        || m.contains("relation")
        || m.contains("undefined table")
        || err.message.contains("42P01");
    if looks_like_missing {
        McpError::new(
            ErrorCode::TableNotFound,
            format!("Table '{table_name}' does not exist"),
        )
    } else {
        err
    }
}

/// Refuse `sql` unless [`is_read_only_sql`] accepts it, naming `tool` in
/// the error.
///
/// # Errors
///
/// Returns [`ErrorCode::SqlError`] for SQL that is not a single read-only
/// statement.
pub(crate) fn require_read_only_sql(tool: &str, sql: &str) -> Result<(), McpError> {
    if is_read_only_sql(sql) {
        return Ok(());
    }
    Err(McpError::new(
        ErrorCode::SqlError,
        format!(
            "The {tool} tool only accepts read-only SQL (SELECT, WITH, EXPLAIN, SHOW, VALUES). Use the execute tool for DDL/DML."
        ),
    ))
}

impl Drop for Engine {
    fn drop(&mut self) {
        // In daemon mode the shared hyperd holds the file handle even after
        // this engine is dropped, so detach the ephemeral primary first
        // (Windows enforces file locks; this is a no-op on Unix but keeps
        // behavior identical across platforms). The persistent attachment is
        // left in place in daemon mode — its lifetime outlives the engine.
        if self.daemon_endpoint.is_some() {
            let db_name = self.primary_db_name();
            let detach = format!("DETACH DATABASE \"{db_name}\"");
            let _ = self.connection.execute_command(&detach);
        }
        // In local mode we own the `hyperd` process. Detach the persistent
        // attachment before `connection` and `hyper` drop so Hyper flushes
        // and checkpoints any writes (e.g. saved queries) cleanly before
        // `HyperProcess::drop` initiates shutdown.
        if self.hyper.is_some() && self.persistent_path.is_some() {
            let detach = format!("DETACH DATABASE \"{}\"", Self::PERSISTENT_ALIAS);
            let _ = self.connection.execute_command(&detach);
        }
    }
}

/// Lock a shared engine slot, recovering it if a previous holder panicked
/// while the guard was alive.
///
/// This and its non-blocking sibling
/// [`try_lock_engine_recovering_poison`] are the **only** sanctioned ways to
/// lock the `Mutex<Option<Engine>>` that
/// [`crate::server::HyperMcpServer`] and the watcher tasks co-own via
/// `engine_handle()`. Every site must go through one of them: a panic
/// anywhere poisons the mutex for *every* holder, so a call site that maps
/// poisoning to an error (or to "busy") stays permanently broken until some
/// other holder happens to clear the flag.
///
/// `with_engine` runs each tool's closure with this mutex held (see its doc
/// comment), so a panic inside a tool handler unwinds through the guard's
/// `Drop` and marks the `Mutex` poisoned per `std`'s default behavior. Left
/// alone, every subsequent `.lock()` — i.e. every future tool call — would
/// keep returning `Err`, bricking the server for the rest of the process's
/// life ([#266]).
///
/// A poisoned guard may be observing an `Engine` that a panic caught
/// mid-mutation, so its invariants can't be trusted; unlike the
/// `ConnectionLost` recovery in `with_engine`, we cannot keep *using* the
/// guarded value. Instead we discard it — `*guard = None` drops the
/// (possibly broken) `Engine`, running its normal `Drop` teardown — clear
/// the poison flag, and leave the slot empty. The server's `ensure_engine`
/// then rebuilds through its existing single-flight path; a watcher instead
/// observes `None` and returns its transient, retryable "Engine not
/// initialized" error rather than a permanent poison error.
///
/// # Ephemeral data is destroyed
///
/// Discarding the `Engine` runs [`Engine`]'s `Drop`, which deletes the temp
/// directory holding the **ephemeral primary** database. Every table loaded
/// without `persist: true` is therefore lost, and the rebuilt engine starts
/// with an empty ephemeral primary. Attached databases survive: the server
/// replays its [`crate::attach::AttachRegistry`] onto the new engine and
/// re-attaches `persistent`.
///
/// This is a deliberate trade: unlike the `ConnectionLost` path — where
/// `hyperd` had already died and the data was gone regardless — here
/// `hyperd` is alive and the ephemeral data was intact, so recovery is what
/// throws it away. We accept that because an `Engine` a panic caught
/// mid-mutation cannot be trusted, and silently handing it back out is worse
/// than losing scratch tables. Callers who need data to survive a panicking
/// tool call must load it with `persist: true`.
///
/// [#266]: https://github.com/tableau/hyper-api-rust/issues/266
pub(crate) fn lock_engine_recovering_poison(
    engine: &Mutex<Option<Engine>>,
) -> MutexGuard<'_, Option<Engine>> {
    match engine.lock() {
        Ok(guard) => guard,
        Err(poisoned) => recover_poisoned_engine(engine, poisoned),
    }
}

/// Non-blocking sibling of [`lock_engine_recovering_poison`], for observers
/// that must never wait behind a slow data-plane call — `status`, per
/// [issue #118](https://github.com/tableau/hyper-api-rust/issues/118).
///
/// `None` means *genuinely contended* and nothing more. Distinguishing that
/// from poisoning matters: a bare `try_lock().ok()` conflates them, so after
/// a panicking tool call `status` would report `engine_busy: true` — telling
/// the client to "retry later" — for the rest of the process's life, even
/// with no call in flight, since the poison flag does not clear itself.
/// Poisoning is recovered here instead, yielding an empty slot that the
/// caller reports as degraded honestly, and leaving the mutex usable.
pub(crate) fn try_lock_engine_recovering_poison(
    engine: &Mutex<Option<Engine>>,
) -> Option<MutexGuard<'_, Option<Engine>>> {
    match engine.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(recover_poisoned_engine(engine, poisoned)),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The recovery shared by both lock helpers: discard the `Engine` a panic
/// may have caught mid-mutation and clear the poison flag. See
/// [`lock_engine_recovering_poison`] for why discarding is the safe default
/// and what it costs.
fn recover_poisoned_engine<'a>(
    engine: &'a Mutex<Option<Engine>>,
    poisoned: PoisonError<MutexGuard<'a, Option<Engine>>>,
) -> MutexGuard<'a, Option<Engine>> {
    tracing::warn!(
        "engine mutex was poisoned by a panicking tool call; \
         discarding the engine and rebuilding; tables in the \
         ephemeral primary are lost"
    );
    let mut guard = poisoned.into_inner();
    *guard = None;
    engine.clear_poison();
    guard
}

/// Decompose the libpq endpoint the engine is talking to into the several
/// forms a caller might need, without guessing at the transport.
///
/// The input is whatever `hyperdb_api::HyperProcess::endpoint` (local mode)
/// or the daemon's discovery file (daemon mode) holds. That string has
/// already been through `parse_connection_descriptor`, which strips the
/// scheme off the descriptor `hyperd` sends over its callback connection:
///
/// | `hyperd` descriptor                  | stored endpoint            |
/// |--------------------------------------|----------------------------|
/// | `tab.tcp://127.0.0.1:64687`          | `127.0.0.1:64687`          |
/// | `tab.domain://<dir>/domain/hyper`    | `<dir>/domain/hyper`       |
/// | `tab.pipe://./pipe/hyper-123`        | `\\.\pipe\hyper-123`       |
///
/// So the transport has to be recovered from the *shape* of the string. A
/// Windows pipe path and a Unix socket path are both absolute-ish and
/// neither parses as `host:port`, which makes the classification total:
///
/// 1. A `\\<host>\pipe\<name>` path is a named pipe.
/// 2. An absolute POSIX path is a Unix domain socket.
/// 3. Anything whose last `:`-delimited field parses as a port is TCP.
/// 4. Anything else is reported as `unknown` rather than guessed at.
///
/// `connection_descriptor` re-attaches the scheme, reproducing the exact
/// string `hyperd` emitted. That is the form the Hyper API family accepts as
/// an endpoint (the Python API calls the same value
/// `Endpoint.connection_descriptor`), so it is the one to hand to another
/// Hyper client. `host`/`port` are populated for TCP only and `socket_path`
/// for the two IPC transports only — a non-TCP endpoint reports `null` there
/// instead of a fabricated `host:port`.
#[must_use]
pub fn describe_endpoint(endpoint: &str) -> Value {
    // Windows named pipe: `\\<host>\pipe\<name>`, as rebuilt by
    // `parse_connection_descriptor` from `tab.pipe://<host>/pipe/<name>`.
    if let Some(rest) = endpoint.strip_prefix(r"\\")
        && let Some((host, name)) = rest.split_once(r"\pipe\")
    {
        return json!({
            "transport": "named_pipe",
            "endpoint": endpoint,
            "connection_descriptor": format!("tab.pipe://{host}/pipe/{name}"),
            "host": Value::Null,
            "port": Value::Null,
            "socket_path": endpoint,
        });
    }

    // Unix domain socket: the socket path, as rebuilt from
    // `tab.domain://<dir>/domain/<name>`. Checked before the `host:port`
    // rule because a hostname can never start with `/`.
    if endpoint.starts_with('/') {
        return json!({
            "transport": "unix_domain_socket",
            "endpoint": endpoint,
            "connection_descriptor": format!("tab.domain://{endpoint}"),
            "host": Value::Null,
            "port": Value::Null,
            "socket_path": endpoint,
        });
    }

    // TCP: split on the *last* colon so a bracketed IPv6 literal
    // (`[::1]:7483`) keeps its host intact.
    if let Some((host, port)) = endpoint.rsplit_once(':')
        && !host.is_empty()
        && let Ok(port) = port.parse::<u16>()
    {
        return json!({
            "transport": "tcp",
            "endpoint": endpoint,
            "connection_descriptor": format!("tab.tcp://{host}:{port}"),
            "host": host,
            "port": port,
            "socket_path": Value::Null,
        });
    }

    json!({
        "transport": "unknown",
        "endpoint": endpoint,
        "connection_descriptor": Value::Null,
        "host": Value::Null,
        "port": Value::Null,
        "socket_path": Value::Null,
    })
}

/// Cheap liveness probe for a daemon-mode `hyperd`: attempt a short connect
/// over whichever transport the `endpoint` names — a Unix domain socket path
/// (`/…`), a Windows named pipe (`\\…`), or a TCP `host:port` — and return
/// `true` if it succeeds (something is listening). A bare connect is sufficient
/// here: we only need to know whether hyperd is reachable right now, not to
/// perform a full protocol round-trip. The TCP branch bounds itself with a
/// short timeout; a local UDS/pipe connect is effectively instant.
fn probe_endpoint_alive(endpoint: &str) -> bool {
    // The cached endpoint is a loopback `127.0.0.1:PORT` (a current daemon's
    // engine, or a local engine's private hyperd) or, from an older daemon, a
    // Unix domain socket path / Windows named pipe. Probe over whichever transport the
    // endpoint names, mirroring how `Connection::connect` routes it, and drop
    // the connection immediately — this answers only "is hyperd reachable
    // now?". A local UDS/pipe connect is effectively instant, so unlike the
    // TCP branch it needs no timeout.
    #[cfg(unix)]
    if endpoint.starts_with('/') {
        return std::os::unix::net::UnixStream::connect(endpoint).is_ok();
    }
    #[cfg(windows)]
    if endpoint.starts_with(r"\\") {
        return std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
            .is_ok();
    }

    use std::net::ToSocketAddrs;
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);
    match endpoint.to_socket_addrs() {
        // Probe each resolved address, short-circuiting on the first that
        // accepts a connection. A TCP `daemon_endpoint` is normally a single
        // `127.0.0.1:PORT`, so this is one connect in the common case.
        Ok(mut addrs) => {
            addrs.any(|addr| std::net::TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok())
        }
        Err(_) => false,
    }
}

fn bootstrap_public_schema(connection: &Connection) -> Result<(), McpError> {
    connection
        .execute_command("CREATE SCHEMA IF NOT EXISTS public")
        .map(|_| ())
        .map_err(|e| {
            McpError::new(
                ErrorCode::InternalError,
                format!("Failed to bootstrap public schema: {e}"),
            )
        })
}

#[cfg(test)]
mod endpoint_description_tests {
    use super::*;

    /// The TCP shape a private `hyperd` uses (`--no-daemon` or the daemon
    /// fallback; `HyperProcess` defaults to TCP on every platform): the
    /// engine receives a `host:port` string. The descriptor must round-trip
    /// back to the `tab.tcp://` form `hyperd` sent over its callback connection.
    #[test]
    fn tcp_endpoint_decomposes_into_host_port_and_descriptor() {
        let described = describe_endpoint("127.0.0.1:64687");
        assert_eq!(described["transport"], "tcp");
        assert_eq!(described["endpoint"], "127.0.0.1:64687");
        assert_eq!(
            described["connection_descriptor"],
            "tab.tcp://127.0.0.1:64687"
        );
        assert_eq!(described["host"], "127.0.0.1");
        assert_eq!(described["port"], 64687);
        assert!(described["socket_path"].is_null());
    }

    /// A bracketed IPv6 literal must keep its brackets: splitting on the
    /// first colon instead of the last would report host `[` and drop the
    /// address.
    #[test]
    fn tcp_endpoint_keeps_bracketed_ipv6_host_intact() {
        let described = describe_endpoint("[::1]:7483");
        assert_eq!(described["transport"], "tcp");
        assert_eq!(described["host"], "[::1]");
        assert_eq!(described["port"], 7483);
    }

    /// `Parameters::set_transport_mode(TransportMode::Ipc)` makes `hyperd`
    /// listen on a Unix domain socket, and the endpoint becomes a filesystem
    /// path with no port at all. Reporting a `host:port` here would be a
    /// fabrication, so both fields stay null and the socket path is surfaced
    /// instead.
    #[test]
    fn unix_domain_socket_endpoint_reports_path_and_no_port() {
        let described = describe_endpoint("/tmp/hyper-4213/domain/hyper");
        assert_eq!(described["transport"], "unix_domain_socket");
        assert_eq!(
            described["connection_descriptor"],
            "tab.domain:///tmp/hyper-4213/domain/hyper"
        );
        assert!(described["host"].is_null());
        assert!(described["port"].is_null());
        assert_eq!(described["socket_path"], "/tmp/hyper-4213/domain/hyper");
    }

    /// The Windows IPC shape. `parse_connection_descriptor` turns
    /// `tab.pipe://./pipe/hyper-4213` into `\\.\pipe\hyper-4213`, so the
    /// descriptor has to be rebuilt by reversing that transformation.
    #[test]
    fn named_pipe_endpoint_rebuilds_its_descriptor() {
        let described = describe_endpoint(r"\\.\pipe\hyper-4213");
        assert_eq!(described["transport"], "named_pipe");
        assert_eq!(
            described["connection_descriptor"],
            "tab.pipe://./pipe/hyper-4213"
        );
        assert!(described["host"].is_null());
        assert!(described["port"].is_null());
        assert_eq!(described["socket_path"], r"\\.\pipe\hyper-4213");
    }

    /// Anything that matches no known transport is reported as `unknown`
    /// with a null descriptor. Emitting a `tab.tcp://` string for an
    /// unparseable endpoint would hand the caller a connection string that
    /// cannot work.
    #[test]
    fn unrecognized_endpoint_is_reported_as_unknown_not_guessed() {
        for endpoint in ["", "localhost", "localhost:notaport", "localhost:99999"] {
            let described = describe_endpoint(endpoint);
            assert_eq!(
                described["transport"], "unknown",
                "`{endpoint}` should not be classified"
            );
            assert!(
                described["connection_descriptor"].is_null(),
                "`{endpoint}` must not get a fabricated descriptor"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_internal_table_covers_persistent_and_scratch_prefixes() {
        // Persistent internals and transient scratch tables are hidden;
        // ordinary user tables are not.
        assert!(is_internal_table("_hyperdb_kv_store"));
        assert!(is_internal_table("_tmp_data_123456789"));
        assert!(is_internal_table("__hyperdb_merge_events_1_2_3"));
        assert!(!is_internal_table("sales"));
        assert!(!is_internal_table("data"));
        // A user table merely containing "tmp" is not filtered.
        assert!(!is_internal_table("tmp_sales"));
    }

    /// A lock conflict on a user-facing `attach_database` call must surface
    /// as `RESOURCE_BUSY` (with doctor-oriented guidance), mirroring the
    /// reserved persistent-attach path — the generic `From` conversion leaves
    /// such a `55006` as `SqlError`, so the attach-context mapper is the only
    /// place that reclassifies it for the user attach path.
    #[test]
    fn user_attach_55006_maps_resource_busy() {
        let attach_path = PathBuf::from("/tmp/task-user-attach.hyper");
        let upstream = hyperdb_api::Error::server(
            Some("55006".to_string()),
            "database is already attached by another client connection",
            None,
            None,
        );

        let mapped = attach_lock_error(upstream, &attach_path);

        assert_eq!(mapped.code, ErrorCode::ResourceBusy);
        assert!(
            mapped.message.contains("55006"),
            "must retain SQLSTATE evidence: {}",
            mapped.message
        );
        assert!(
            mapped.message.contains("already attached"),
            "must retain Hyper's raw diagnostic: {}",
            mapped.message
        );
        assert!(
            mapped.message.contains(attach_path.to_str().unwrap()),
            "must name the attach path: {}",
            mapped.message
        );
        let guidance = mapped
            .suggestion
            .expect("RESOURCE_BUSY needs recovery guidance");
        assert!(
            guidance.to_lowercase().contains("doctor"),
            "guidance must direct callers to doctor: {guidance}"
        );
    }

    /// `is_attach_lock_conflict` has two independent triggers, and the real
    /// engine message carries *both* — `server error (55006): ... The
    /// database file is locked by another process` matches the SQLSTATE
    /// check and the phrase fallback at once. Deleting either one alone is
    /// therefore invisible to every test that uses a realistic message.
    /// These two tests isolate the branches so each stays load-bearing.
    ///
    /// The SQLSTATE branch on its own: a `55006` with no lock wording must
    /// still classify, which is what makes the classification independent
    /// of hyperd's English.
    #[test]
    fn attach_lock_conflict_detects_sqlstate_without_lock_phrase() {
        let upstream = hyperdb_api::Error::server(
            Some("55006".to_string()),
            "object cannot be modified in this state",
            None,
            None,
        );
        assert!(
            !crate::error::is_resource_busy(&upstream.to_string()),
            "the fixture must not also trip the phrase fallback, or it \
             wouldn't isolate the SQLSTATE branch: {upstream}"
        );

        assert!(
            is_attach_lock_conflict(&upstream),
            "SQLSTATE 55006 alone must classify as an attach lock conflict"
        );
    }

    /// The phrase branch on its own: older hyperd versions report attach
    /// contention only in prose, with no structured SQLSTATE at all.
    #[test]
    fn attach_lock_conflict_detects_lock_phrase_without_sqlstate() {
        let upstream = hyperdb_api::Error::server(
            None,
            "The database file is locked by another process",
            None,
            None,
        );
        assert_eq!(
            upstream.sqlstate(),
            None,
            "the fixture must carry no SQLSTATE, or it wouldn't isolate the \
             phrase branch"
        );

        assert!(
            is_attach_lock_conflict(&upstream),
            "a legacy lock phrase with no SQLSTATE must still classify"
        );
    }

    /// An unrelated `55006` from ordinary SQL (not an attach) must keep its
    /// generic mapping even through the attach-context mapper — only genuine
    /// attach-lock phrasing / the attach call site should reclassify.
    #[test]
    fn user_attach_maps_non_lock_error_generically() {
        let upstream = hyperdb_api::Error::server(
            Some("42601".to_string()),
            "syntax error at or near \"ATTACH\"",
            None,
            None,
        );

        let mapped = attach_lock_error(upstream, &PathBuf::from("/tmp/task-user-attach.hyper"));

        assert_eq!(mapped.code, ErrorCode::SqlError);
        assert_ne!(mapped.code, ErrorCode::ResourceBusy);
    }

    /// SQLSTATE 55006 is only a lock conflict in the reserved persistent
    /// attachment path. The conversion must retain Hyper's diagnostics while
    /// adding actionable, non-accusatory recovery guidance for that path.
    #[test]
    fn persistent_attach_55006_maps_resource_busy() {
        let persistent_path = PathBuf::from("/tmp/task7-persistent-workspace.hyper");
        let upstream = hyperdb_api::Error::server(
            Some("55006".to_string()),
            "database is already attached by another client connection",
            None,
            None,
        );

        let mapped = persistent_attach_error(upstream, &persistent_path);

        assert_eq!(mapped.code, ErrorCode::ResourceBusy);
        assert!(
            mapped.message.contains("55006"),
            "must retain SQLSTATE evidence: {}",
            mapped.message
        );
        assert!(
            mapped.message.contains("already attached"),
            "must retain Hyper's raw diagnostic: {}",
            mapped.message
        );
        assert!(
            mapped.message.contains(persistent_path.to_str().unwrap()),
            "must name the exact effective persistent path: {}",
            mapped.message
        );
        let guidance = mapped
            .suggestion
            .expect("RESOURCE_BUSY needs recovery guidance");
        let lower = guidance.to_lowercase();
        assert!(
            lower.contains("doctor"),
            "guidance must direct callers to doctor: {guidance}"
        );
        assert!(
            lower.contains("possible") && (lower.contains("owner") || lower.contains("process")),
            "guidance must describe a possible owner without accusing one: {guidance}"
        );
    }

    /// The scale-preserving round-trip must accept every decimal an `f64`
    /// can carry, including the ones a textual comparison would reject.
    /// `9.50` is the load-bearing case: `Display` pads it to `"9.50"` while
    /// the `f64` formats back as `"9.5"`, so a string rule would call it
    /// lossy and turn ordinary money values into JSON strings.
    #[test]
    fn lossless_numerics_keep_their_f64() {
        use hyperdb_api::Numeric;

        let exact = [
            (Numeric::new(950, 2), 9.5, "9.50 despite Display padding"),
            (Numeric::new(1, 1), 0.1, "0.1 is not dyadic but round-trips"),
            (Numeric::new(0, 2), 0.0, "zero"),
            (Numeric::new(-225, 2), -2.25, "negative sub-unit"),
            (
                Numeric::new(999_999_999_999_999, 0),
                999_999_999_999_999.0,
                "15 digits always fit",
            ),
            (
                Numeric::new(9_007_199_254_740_992, 0),
                9_007_199_254_740_992.0,
                "2^53: 16 digits, still exact",
            ),
        ];

        for (value, want, why) in exact {
            let got = numeric_as_lossless_f64(&value)
                .unwrap_or_else(|| panic!("{value} must stay a number ({why})"));
            assert!(
                (got - want).abs() < f64::EPSILON * want.abs().max(1.0),
                "{value} round-tripped to {got}, want {want} ({why})"
            );
        }
    }

    /// Values an `f64` cannot carry must report loss so the caller emits
    /// exact text. `2^53 + 1` sits one unit from the accepted `2^53` above,
    /// which is what makes this a representability rule and not a
    /// digit-count rule.
    #[test]
    fn lossy_numerics_report_no_usable_f64() {
        use hyperdb_api::Numeric;

        let lossy = [
            (
                Numeric::new(9_999_999_999_999_999_999, 2),
                "99999999999999999.99 — the 1e17 defect",
            ),
            (
                Numeric::new(-9_999_999_999_999_999_999, 2),
                "the same magnitude, negative",
            ),
            (Numeric::new(9_007_199_254_740_993, 0), "2^53 + 1"),
            (
                Numeric::new(i128::from(i64::MAX), 0),
                "i64::MAX is 19 digits",
            ),
        ];

        for (value, why) in lossy {
            assert!(
                numeric_as_lossless_f64(&value).is_none(),
                "{value} must be reported lossy ({why}), got {:?}",
                numeric_as_lossless_f64(&value)
            );
        }
    }

    /// A value past `Numeric`'s 38-digit ceiling must degrade to exact text
    /// rather than panic. `Numeric::new` and `Numeric::decode` don't
    /// validate precision, so such a value is constructible from the wire,
    /// and `from_f64` would panic converting it back — which in this path
    /// would take down a query result rather than mis-format one cell.
    ///
    /// Also pins the two facts that let the helper skip a NaN/infinity
    /// branch: `10^scale` stays finite across the whole `u8` range, so
    /// `to_f64` on any `Numeric` is finite. The extreme scale is *not*
    /// lossy — `1e-255` recovers an unscaled `1` exactly — which is worth
    /// asserting so nobody "fixes" it into the lossy bucket.
    #[test]
    fn out_of_ceiling_value_reports_loss_rather_than_panicking() {
        use hyperdb_api::Numeric;

        let past_ceiling = Numeric::new(i128::MAX, 0);
        assert!(
            past_ceiling.to_f64().is_finite(),
            "Numeric can never hold NaN or infinity"
        );
        assert!(
            numeric_as_lossless_f64(&past_ceiling).is_none(),
            "a value past the 38-digit ceiling must degrade to exact text, not panic"
        );

        let extreme_scale = Numeric::new(1, 255);
        assert!(
            extreme_scale.to_f64().is_finite(),
            "10^255 is finite, so to_f64 stays finite at any u8 scale"
        );
        assert!(
            numeric_as_lossless_f64(&extreme_scale).is_some(),
            "1e-255 round-trips exactly; an extreme scale is not itself loss"
        );
    }
}
