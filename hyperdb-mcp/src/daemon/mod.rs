// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Single-instance daemon for sharing a `hyperd` process across MCP clients.
//!
//! A daemon is identified by its state directory (`~/.hyperdb`, or
//! `HYPERDB_STATE_DIR`): the single-instance lock is `daemon.lock` in it, the
//! health channel is a per-user Unix socket or named pipe (see [`control`]), and
//! `daemon.json` tells clients where to find both. The control channel has no TCP
//! port; the shared `hyperd` engine does, on loopback, behind a generated password
//! (see [`engine_auth`]).
//!
//! # Trust model
//!
//! The boundary is the owning user account; the state directory carries it.
//!
//! - **State directory** (`0700`, owned by the user) and `daemon.json`
//!   (`0600`): whoever can read `daemon.json` can use the engine. It holds the
//!   engine endpoint, user name and password.
//! - **Engine**: `hyperd` listens on `127.0.0.1` only, in `PostgreSQL`-protocol
//!   mode only (no gRPC, no IPC), and admits one user with a password generated
//!   per daemon start. `hyperd` is handed only the SCRAM-SHA-256 verifier, in an
//!   owner-only config file written before it starts. The daemon publishes the
//!   endpoint only after confirming that password-less connections, as the engine
//!   user and as an unlisted user, are refused.
//! - **Clients** trust a record only if the endpoint is exactly
//!   `127.0.0.1:<port>` and a password is present, and they connect with strict
//!   SCRAM, which also verifies the server's signature. A process that merely
//!   squats on the port cannot complete the handshake.
//! - **Control channel** (`daemon.sock` / named pipe): `PING`, `HEARTBEAT` and
//!   `STATUS` are open to the same user; `STOP` and `REPORT_HYPERD_ERROR`
//!   require the per-daemon token from `daemon.json`.
//! - **Secrecy**: the password appears only in `daemon.json`. It is not in
//!   `STATUS`, `doctor`, logs, or `hyperd`'s command line or environment.
//!
//! Clients older than this model are unsupported against a daemon that has it
//! (see the changelog); there is no compatibility layer.

pub mod control;
pub mod discovery;
pub mod engine_auth;
pub mod health;
mod legacy;
mod liveness;
pub mod lock;
pub mod run;
pub mod spawn;
pub mod state_perms;

/// Suggested idle timeout value (30 minutes) for use with the `--idle-timeout` flag
/// or `HYPERDB_DAEMON_IDLE_TIMEOUT` env var. By default (when neither is set), the
/// daemon never auto-shuts down due to inactivity.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 30 * 60;

/// Environment variable to override the idle timeout (seconds).
pub const ENV_IDLE_TIMEOUT: &str = "HYPERDB_DAEMON_IDLE_TIMEOUT";
