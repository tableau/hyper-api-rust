// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Daemon main loop: takes the single-instance lock, spawns `hyperd`, runs the
//! health listener, monitors hyperd liveness and optional idle timeout,
//! restarts hyperd if it dies.
//!
//! Startup order: create and check the state directory, take the
//! [`DaemonLock`], bind the control endpoint, start `hyperd`, write
//! `daemon.json`. Shutdown runs it backwards: remove the record, stop the
//! listener (which removes the socket), drop `hyperd`, and only then release
//! the lock. The lock is what a client waits on, so it must outlive everything
//! the next daemon could collide with.
//!
//! By default, the daemon never auto-shuts down due to inactivity (opt-in via
//! `--idle-timeout` flag or `HYPERDB_DAEMON_IDLE_TIMEOUT` env var). When enabled,
//! client HEARTBEAT commands reset the idle timer (see [`DaemonState`]).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::signal;
use tracing::{error, info, warn};

use hyperdb_api::{HyperProcess, ListenMode, Parameters, TransportMode};

use super::ENV_IDLE_TIMEOUT;
use super::control::HealthEndpoint;
use super::discovery::{self, DaemonInfo};
use super::engine_auth::EngineAuth;
use super::health::{DaemonState, HealthListener};
use super::liveness::{self, LivenessTracker, ProbeConfig};
use super::lock::DaemonLock;

/// How long startup keeps retrying for the daemon lock. A predecessor that was
/// just told to stop needs a moment to let go of it, and a fresh daemon should
/// wait it out rather than fail.
pub const STARTUP_WAIT: Duration = Duration::from_secs(10);

/// Pause between startup retries.
const STARTUP_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// A live daemon must answer for this long before startup believes it is
/// really running (and not merely finishing a shutdown) and gives up.
const ALREADY_RUNNING_DEBOUNCE: Duration = Duration::from_secs(1);

/// Configuration for the daemon process.
#[derive(Debug)]
pub struct DaemonConfig {
    /// Idle timeout duration. When `None`, the daemon never auto-shuts down due to
    /// inactivity (default behavior). When `Some`, the daemon shuts down after the
    /// specified duration without client activity.
    pub idle_timeout: Option<Duration>,
}

impl DaemonConfig {
    /// Construct a `DaemonConfig` from CLI args and environment variables.
    ///
    /// Idle-timeout resolution:
    /// 1. If `idle_timeout_secs` is `Some`, use that value.
    /// 2. Otherwise, if `HYPERDB_DAEMON_IDLE_TIMEOUT` env var is set and parseable, use it.
    /// 3. Otherwise, `None` (never auto-shutdown).
    pub fn from_args(idle_timeout_secs: Option<u64>) -> Self {
        let idle_timeout = idle_timeout_secs
            .or_else(|| {
                std::env::var(ENV_IDLE_TIMEOUT)
                    .ok()
                    .and_then(|v| v.parse().ok())
            })
            .map(Duration::from_secs);

        Self { idle_timeout }
    }
}

/// Restart-attempt rate limit: at most 3 attempts within this window.
/// The 4th attempt within the window is rejected and triggers daemon shutdown.
pub const RESTART_WINDOW: Duration = Duration::from_secs(60);
pub const RESTART_LIMIT: usize = 3;

/// Polling interval for the hyperd-liveness monitor.
const HYPERD_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// State the monitor task mutates and the main task drops on shutdown.
/// Holds the live `HyperProcess` and the rolling restart-attempt history.
struct HyperState {
    hyper: Option<HyperProcess>,
    restart_history: Vec<Instant>,
}

#[derive(Debug)]
enum RestartError {
    /// More than `RESTART_LIMIT` restart attempts within `RESTART_WINDOW`.
    TooManyRestarts,
    /// `HyperProcess::new` failed or the new process produced no endpoint.
    SpawnFailed(String),
}

/// Take the daemon lock, retrying for up to `deadline`.
///
/// A held lock means another daemon is running, starting, or stopping. Only a
/// daemon that keeps answering an identified `PING` for
/// [`ALREADY_RUNNING_DEBOUNCE`] counts as running: one that is mid-shutdown
/// stops answering within that time and the lock frees up behind it.
async fn acquire_lock(state_dir: &Path, deadline: Instant) -> Result<DaemonLock, String> {
    let mut seen_alive_since: Option<Instant> = None;
    loop {
        match DaemonLock::try_acquire(state_dir) {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "Failed to take the daemon lock in {}: {error}",
                    state_dir.display()
                ));
            }
        }

        if discovery::discover_in(state_dir).is_some() {
            let since = *seen_alive_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= ALREADY_RUNNING_DEBOUNCE {
                return Err("Another hyperdb daemon is already running. \
                     Use `hyperdb-mcp daemon status` to check or `hyperdb-mcp daemon stop` to stop it."
                    .to_string());
            }
        } else {
            seen_alive_since = None;
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out after {}s waiting for another hyperdb daemon in {} to release \
                 the daemon lock",
                STARTUP_WAIT.as_secs(),
                state_dir.display()
            ));
        }
        tokio::time::sleep(STARTUP_RETRY_INTERVAL).await;
    }
}

/// Start the shared engine and prove it demands the password.
///
/// Builds the parameters ([`build_params`]), starts `hyperd`, and runs the
/// startup self-check ([`EngineAuth::self_check`]) before returning, so no
/// caller publishes an endpoint of an engine that would let a client in without
/// the password. On a failed check `hyperd` is stopped (the returned error
/// owns nothing that outlives it) and an `error` is logged.
///
/// Returns the process and the endpoint to publish, `127.0.0.1:<port>`.
fn start_engine(
    state_dir: &Path,
    auth: &EngineAuth,
) -> Result<(HyperProcess, String), Box<dyn std::error::Error>> {
    let hyper = HyperProcess::new(None, Some(&build_params(state_dir, auth)?))?;
    let endpoint = hyper
        .connection_endpoint_string()
        .ok_or("hyperd did not report a connection endpoint")?;
    if let Err(error) = auth.self_check(&endpoint) {
        error!(%error, "shared engine failed its startup authentication check; stopping hyperd");
        drop(hyper);
        return Err(error.into());
    }
    Ok((hyper, endpoint))
}

/// Run the daemon. This function blocks until shutdown is triggered.
///
/// # Errors
/// Returns an error if the state directory is not private to the current user,
/// another daemon holds the lock, the control endpoint cannot be bound,
/// `hyperd` fails to start, or the discovery file cannot be written.
pub async fn run_daemon(config: DaemonConfig) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + STARTUP_WAIT;

    // Step 1: Create the state directory, refuse one that others can write to,
    // and take the single-instance lock.
    let state_dir = discovery::state_dir()?;
    super::state_perms::ensure_owner_only_dir(&state_dir)?;
    super::state_perms::verify_state_dir_trusted(&state_dir)?;
    let lock = acquire_lock(&state_dir, deadline).await?;

    // Step 2: Bind the control endpoint. We hold the lock, so anything still
    // sitting at the socket path is a dead daemon's leftover.
    let endpoint = HealthEndpoint::for_new_daemon(&state_dir)?;
    let listener = HealthListener::bind(&endpoint)
        .map_err(|e| format!("Failed to bind the health endpoint {endpoint}: {e}"))?;
    info!(endpoint = %endpoint, "daemon health listener bound");

    // Step 3: Write the engine's auth config (owner-only, before hyperd runs),
    // spawn hyperd on loopback TCP behind the generated password, and check
    // that it refuses a password-less client. Nothing is published until the
    // check passes.
    let engine_auth = EngineAuth::prepare(&state_dir)?;
    let (hyper, hyperd_endpoint) = start_engine(&state_dir, &engine_auth)?;
    info!(endpoint = %hyperd_endpoint, "hyperd started");

    // Step 4: Build DaemonInfo and write discovery file
    let info = DaemonInfo {
        pid: std::process::id(),
        hyperd_endpoint,
        health_endpoint: endpoint.as_str().to_string(),
        started_at: chrono::Utc::now().to_rfc3339(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    // The state owns the control token; publish it in the record before anyone
    // can discover the daemon.
    // A failing OS RNG is a startup error, never a daemon with a weak token.
    let state = Arc::new(DaemonState::with_control_token(
        endpoint,
        discovery::ControlToken::generate()?,
    ));
    discovery::write_enriched_discovery_file_in(
        &state_dir,
        &info,
        state.control_token(),
        Some(engine_auth.credentials()),
    )?;
    info!(path = %state_dir.join("daemon.json").display(), "discovery file written");

    // Step 5: Build the shared state.
    // - `info_arc` is shared with the health listener so STATUS reports the
    //   current endpoint even after a restart.
    // - `hyper_state` is owned by the monitor task; the listener never touches it.
    let info_arc = Arc::new(Mutex::new(info));
    let hyper_state = Arc::new(Mutex::new(HyperState {
        hyper: Some(hyper),
        restart_history: Vec::new(),
    }));

    // Step 6: Start health listener in a background thread
    let health_state = Arc::clone(&state);
    let health_info = Arc::clone(&info_arc);
    let health_handle = std::thread::spawn(move || {
        listener.run(health_state, health_info);
    });

    // Log idle-timeout status at startup
    if let Some(d) = config.idle_timeout {
        info!(idle_timeout_secs = d.as_secs(), "idle shutdown enabled");
    } else {
        info!("idle shutdown disabled (daemon will stay resident)");
    }

    // Step 7: Run the three monitors concurrently. Whichever completes first
    // triggers shutdown. If `idle_timeout` is `None`, the idle monitor never fires.
    let idle_fut = async {
        match config.idle_timeout {
            Some(d) => idle_monitor(Arc::clone(&state), d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        () = idle_fut => {}
        () = hyperd_monitor(Arc::clone(&state), Arc::clone(&hyper_state), Arc::clone(&info_arc), &state_dir, &engine_auth) => {}
        () = shutdown_signal() => {
            info!("received shutdown signal");
        }
        // A `STOP` from a client: act now rather than at the next 5 s monitor
        // poll, so a successor waiting on the lock is not kept waiting.
        () = state.shutdown_requested() => {
            info!("shutdown requested");
        }
    }
    state.request_shutdown();

    // Step 8: Graceful shutdown.
    // `tokio::select!` already cancelled the monitor and idle-monitor futures
    // when one branch completed, releasing their `hyper_state` Arc clones.
    // When this function returns, the last Arc drops, which drops the inner
    // `HyperState`, which drops the `HyperProcess`, which closes the callback
    // connection and lets hyperd exit cleanly. We don't lock-and-clear here
    // because that would gain nothing — the same drop happens via Arc refcount.
    info!("shutting down daemon");
    discovery::remove_discovery_file_in(&state_dir);
    let _ = health_handle.join();
    // The listener's drop removed the socket when `run` returned. Drop hyperd
    // next, and release the lock last: it is what the next daemon waits on.
    drop(hyper_state); // explicit ordering: drop after health-listener join
    drop(lock);

    Ok(())
}

/// Outcome of a single rate-limit check on the restart-history vector.
#[derive(Debug, PartialEq, Eq)]
pub enum RestartAttempt {
    /// The attempt is within the allowed budget; recorded.
    Recorded,
    /// `RESTART_LIMIT` attempts already happened in the current window.
    LimitExceeded,
}

/// Prune restart-history entries older than `RESTART_WINDOW`, then either
/// record `now` as a new attempt or report that the limit is already
/// exceeded.
///
/// Pulled out as a standalone function so the rate-limit policy can be
/// tested directly without spinning up a real daemon.
pub fn try_record_restart_attempt(history: &mut Vec<Instant>, now: Instant) -> RestartAttempt {
    history.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
    if history.len() >= RESTART_LIMIT {
        return RestartAttempt::LimitExceeded;
    }
    history.push(now);
    RestartAttempt::Recorded
}

/// Build the Parameters used for every hyperd spawn (initial start and restarts).
///
/// `state_dir` is the resolved daemon state directory (from
/// [`discovery::state_dir`]). Taking it as an argument rather than resolving it
/// internally keeps this unit-testable without touching the process
/// environment.
///
/// The engine's trust model, in one place:
///
/// - **Transport: loopback TCP only.** [`TransportMode::Tcp`] and
///   [`ListenMode::LibPq`] (the PostgreSQL protocol, set explicitly rather than
///   inherited from `HyperProcess`'s default). There is no IPC listener and no
///   gRPC listener: `hyperd`'s gRPC service only accepts trusted users, which
///   would need a password-less user that any local process could use over TCP.
/// - **Authentication:** `config` names the owner-only settings file from
///   [`EngineAuth`] whose `authorized_users` entry holds a SCRAM-SHA-256
///   verifier, and `strict_settings_mode` makes an unrecognised setting fail
///   startup. Without strict mode `hyperd` would only warn about a misspelt
///   setting and start with the default, password-less user. The default
///   `--no-password` stays: `authorized_users` overrides it, and the startup
///   self-check ([`EngineAuth::self_check`]) covers the case where it does not.
fn build_params(state_dir: &Path, auth: &EngineAuth) -> std::io::Result<Parameters> {
    // The state directory holds `daemon.json`; `logs/` holds `hyperd`'s own
    // diagnostic logs, which name the endpoint just as `daemon.json` does.
    // `hyperd` is a separate process writing under its own umask, so
    // restricting the directory is what covers those files. Both levels are
    // restricted here so the daemon's own startup establishes the invariant
    // instead of it depending on the later discovery-file write.
    super::state_perms::ensure_owner_only_dir(state_dir)?;
    let log_dir = state_dir.join("logs");
    super::state_perms::ensure_owner_only_dir(&log_dir)?;

    let mut params = Parameters::new();
    params.set("log_file_max_count", "2");
    params.set("log_file_size_limit", "100M");
    params.set("log_dir", log_dir.to_string_lossy().as_ref());

    params.set_transport_mode(TransportMode::Tcp);
    params.set_listen_mode(ListenMode::LibPq);

    params.set("config", auth.config_path().to_string_lossy().as_ref());
    // A valueless flag: `HyperProcess` emits `--strict-settings-mode` for an
    // empty value.
    params.set("strict_settings_mode", "");

    Ok(params)
}

/// Watches for idle timeout. Triggers shutdown when no activity for
/// `idle_timeout`. Wakes every 10 seconds.
async fn idle_monitor(state: Arc<DaemonState>, idle_timeout: Duration) {
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        if state.should_shutdown() {
            return;
        }
        if state.idle_duration() >= idle_timeout {
            info!(
                idle_secs = idle_timeout.as_secs(),
                "idle timeout reached, shutting down"
            );
            return;
        }
    }
}

/// Watches hyperd's liveness. If hyperd has exited (or a client reported it as
/// dead), restarts it and rewrites the discovery file. If restarts exceed the
/// rate limit, returns and lets the main task initiate shutdown.
async fn hyperd_monitor(
    state: Arc<DaemonState>,
    hyper_state: Arc<Mutex<HyperState>>,
    info_arc: Arc<Mutex<DaemonInfo>>,
    state_dir: &Path,
    engine_auth: &EngineAuth,
) {
    let probe_config = ProbeConfig::from_env();
    let mut liveness = LivenessTracker::new(probe_config.failures);
    let mut last_probe: Option<Instant> = None;
    // The tick also drives the exit check, so it never slows below the default;
    // a probe interval shorter than that speeds the whole monitor up.
    let tick = probe_config
        .interval
        .map_or(HYPERD_POLL_INTERVAL, |i| i.min(HYPERD_POLL_INTERVAL));
    if let Some(interval) = probe_config.interval {
        info!(
            interval_secs = interval.as_secs(),
            idle_interval_secs = probe_config.idle_interval.max(interval).as_secs(),
            active_window_secs = probe_config.active_window.as_secs(),
            failures = probe_config.failures,
            "hyperd liveness probing enabled"
        );
    } else {
        info!("hyperd liveness probing disabled");
    }
    loop {
        tokio::time::sleep(tick).await;
        if state.should_shutdown() {
            return;
        }

        // Check liveness and consume the restart-request flag *atomically* with
        // the decision: we only swap-to-false when we're actually committing to
        // act, so a flag set after this point survives to the next tick.
        let mut needs_restart = {
            let mut guard = hyper_state.lock().expect("HyperState mutex poisoned");
            let process_dead = guard.hyper.as_mut().is_none_or(HyperProcess::has_exited);
            // Only consume the flag when we're going to restart anyway, OR
            // when the process is alive and we want to honor a client report.
            if process_dead {
                // Drain the flag so a stale post-death report doesn't cause a
                // spurious double-restart on the next tick.
                let _ = state.consume_restart_request();
                true
            } else {
                state.consume_restart_request()
            }
        };

        // A process that is running but no longer serving trips neither of the
        // checks above (a stopped or deadlocked `hyperd` is alive, and its
        // clients block rather than error, so none reports it). Probe it. Killing
        // the unresponsive process also closes the socket a blocked client is
        // waiting on, which turns that client's hang into a `ConnectionLost` and
        // lets it reconnect to the replacement.
        //
        // How often depends on whether a client has been around: the active
        // interval while one has (or while a silent probe is being confirmed),
        // the idle interval otherwise, since every probe is a connection that
        // `hyperd` writes about a dozen log lines for.
        let probe_due = probe_config.probe_due(
            state.idle_duration(),
            last_probe.map(|at| at.elapsed()),
            liveness.failures() > 0,
        );
        if !needs_restart && probe_due {
            last_probe = Some(Instant::now());
            let endpoint = info_arc
                .lock()
                .expect("DaemonInfo mutex poisoned")
                .hyperd_endpoint
                .clone();
            let probe = tokio::task::spawn_blocking(move || {
                liveness::probe_engine(&endpoint, liveness::PROBE_TIMEOUT)
            })
            .await
            .unwrap_or_else(|e| liveness::Probe::Inconclusive(format!("probe task failed: {e}")));
            if let liveness::Probe::Unresponsive(reason) = &probe {
                warn!(
                    %reason,
                    consecutive_failures = liveness.failures() + 1,
                    limit = probe_config.failures,
                    "hyperd did not answer a liveness probe"
                );
            }
            if liveness.record(&probe) {
                error!(
                    probes = probe_config.failures,
                    "hyperd is running but unresponsive; restarting it"
                );
                needs_restart = true;
            }
        }

        if !needs_restart {
            continue;
        }
        // Whatever happens next replaces the engine the count was about.
        liveness.reset();

        match try_restart_hyperd(
            &hyper_state,
            &info_arc,
            state_dir,
            state.control_token(),
            engine_auth,
        ) {
            Ok(new_endpoint) => {
                info!(endpoint = %new_endpoint, "hyperd restarted");
                // Drain any reports that landed *during* the restart — those
                // clients were complaining about the now-replaced hyperd, not
                // the freshly spawned one. Without this, the next tick would
                // see an alive process + a stale flag and trigger a spurious
                // double-restart.
                let _ = state.consume_restart_request();
            }
            Err(RestartError::TooManyRestarts) => {
                error!(
                    limit = RESTART_LIMIT,
                    window_secs = RESTART_WINDOW.as_secs(),
                    "hyperd restart limit exceeded — daemon shutting down"
                );
                return;
            }
            Err(RestartError::SpawnFailed(e)) => {
                warn!(error = %e, "hyperd spawn failed during restart; will retry on next tick");
            }
        }
    }
}

/// Attempt one restart of hyperd. Drops the old process, spawns a new one,
/// rewrites the discovery file, and only then updates the `DaemonInfo` that
/// STATUS serves — see the publish-order comment in the body for why that
/// sequence is load-bearing rather than incidental.
///
/// Every call (success or spawn-failure) consumes one slot from the rate-limit
/// window — a broken hyperd binary should not spin forever.
fn try_restart_hyperd(
    hyper_state: &Mutex<HyperState>,
    info_arc: &Mutex<DaemonInfo>,
    state_dir: &Path,
    control_token: &discovery::ControlToken,
    engine_auth: &EngineAuth,
) -> Result<String, RestartError> {
    let mut guard = hyper_state.lock().expect("HyperState mutex poisoned");

    // Rate-limit check: prune-check-push.
    if try_record_restart_attempt(&mut guard.restart_history, Instant::now())
        == RestartAttempt::LimitExceeded
    {
        return Err(RestartError::TooManyRestarts);
    }

    // Drop the old hyperd. For an already-exited process this is near-instant;
    // for a still-alive process, Drop waits up to ~5s for graceful shutdown.
    //
    // Load-bearing ordering: this drop MUST precede the respawn below. A
    // SIGKILLed hyperd leaves a zombie until its `Child` handle is reaped, and a
    // zombie still looks alive to hyperd's pid-liveness check (on
    // `<dir>/hyper.pid`). Dropping the handle here reaps the child so the
    // replacement can start cleanly; reordering the respawn before this line
    // wedges the new hyperd for the full 60-second callback timeout.
    guard.hyper = None;

    // Spawn the replacement. The auth config is reused as it is (restored only
    // if it vanished), so the password stays the one clients already hold, and
    // the replacement must pass the same startup self-check.
    engine_auth
        .ensure_config_file()
        .map_err(|e| RestartError::SpawnFailed(format!("engine auth config: {e}")))?;
    let (new_hyper, new_endpoint) = start_engine(state_dir, engine_auth)
        .map_err(|e| RestartError::SpawnFailed(e.to_string()))?;

    // Publish the new endpoint, discovery file first and STATUS second.
    //
    // Two independent channels advertise the endpoint: the `daemon.json`
    // discovery file that `discovery::discover()` reads — the path every
    // client's `Engine::new` takes — and the in-memory `DaemonInfo` that the
    // health channel's STATUS command serves. Updating STATUS first and the file
    // afterwards left a window in which STATUS announced the freshly spawned
    // `hyperd` while the file still named the one we just dropped, so a client
    // discovering during that window connected to a dead port. Persisting
    // first inverts that: whichever channel an observer reads, seeing the new
    // endpoint now implies a live `hyperd` behind it.
    //
    // Both steps happen under a single `info_arc` lock so the pair is atomic
    // to STATUS readers — no reader can catch STATUS already advertising an
    // endpoint the file has not committed yet. The critical section is one
    // small serialize-and-rename, and the only contender is `status_json`,
    // whose own critical section is a single clone.
    // `write_enriched_discovery_file_in` never touches `info_arc`, so holding it
    // here cannot deadlock.
    //
    // Failing the write before mutating `DaemonInfo` also matters: the `?`
    // below drops `new_hyper` on the way out, and STATUS must not be left
    // advertising the endpoint of a `hyperd` this function just killed.
    {
        let mut info_guard = info_arc.lock().expect("DaemonInfo mutex poisoned");
        let mut snapshot = info_guard.clone();
        snapshot.hyperd_endpoint.clone_from(&new_endpoint);
        discovery::write_enriched_discovery_file_in(
            state_dir,
            &snapshot,
            control_token,
            Some(engine_auth.credentials()),
        )
        .map_err(|e| RestartError::SpawnFailed(format!("discovery write: {e}")))?;
        info_guard.hyperd_endpoint.clone_from(&new_endpoint);
    }

    guard.hyper = Some(new_hyper);
    Ok(new_endpoint)
}

async fn shutdown_signal() {
    let ctrl_c = signal::ctrl_c();

    #[cfg(unix)]
    {
        let mut sigterm =
            signal::unix::signal(signal::unix::SignalKind::terminate()).expect("sigterm handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await.ok();
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// A later edit must not quietly add an IPC or gRPC listener, or drop the
    /// authentication switches: the engine is loopback TCP over the
    /// PostgreSQL protocol only, started from the owner-only auth config in
    /// strict settings mode.
    #[test]
    fn build_params_is_tcp_libpq_only_with_the_auth_config_in_strict_mode() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let auth = EngineAuth::prepare(&state_dir).expect("prepare engine auth");

        let params = build_params(&state_dir, &auth).expect("build_params");

        assert_eq!(params.transport_mode(), Some(TransportMode::Tcp));
        assert_eq!(params.listen_mode(), Some(ListenMode::LibPq));
        #[cfg(unix)]
        assert_eq!(
            params.domain_socket_directory(),
            None,
            "a Unix socket directory would mean an IPC listener"
        );
        assert_eq!(
            params.get("config"),
            Some(auth.config_path().to_string_lossy().as_ref())
        );
        assert_eq!(
            auth.config_path(),
            state_dir.join("engine/hyperd-auth.json")
        );
        assert_eq!(
            params.get("strict_settings_mode"),
            Some(""),
            "strict settings mode is mandatory (a misspelt setting must fail startup)"
        );
        // Not a gRPC listener under any other spelling.
        assert!(params.get("grpc").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn build_params_keeps_the_state_and_log_directories_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let auth = EngineAuth::prepare(&state_dir).expect("prepare engine auth");
        build_params(&state_dir, &auth).expect("build_params");

        for dir in [
            state_dir.clone(),
            state_dir.join("logs"),
            state_dir.join("engine"),
        ] {
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode,
                0o700,
                "{} must be owner-only, got {mode:04o}",
                dir.display()
            );
        }
    }

    /// The startup self-check refuses an engine that lets a client in without a
    /// password. The engine is made to do so through the settings file (the
    /// seam), not by touching the production startup path: `start_engine` runs
    /// exactly as the daemon runs it.
    #[test]
    fn startup_fails_when_the_engine_accepts_a_passwordless_engine_user() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let trusted = serde_json::json!({"authorized_users": [{
            "name": super::super::engine_auth::ENGINE_USER,
            "superuser": true,
            "authentication": {"method": "trusted"},
        }]})
        .to_string();
        let auth = EngineAuth::prepare_with_config(&state_dir, trusted).expect("prepare");

        let error = start_engine(&state_dir, &auth)
            .expect_err("an engine that accepts a password-less client must fail startup");
        assert!(
            error.to_string().contains("without a password"),
            "got {error}"
        );
    }

    /// An engine that admits some *other* user without a password (as
    /// `hyperd`'s default `--init-user ... --no-password` would, if it were
    /// honoured) fails the self-check, even though the engine user is protected.
    #[test]
    fn self_check_fails_when_the_engine_trusts_an_unlisted_user() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let auth =
            EngineAuth::prepare_with_trusted_extra_user(&state_dir, "probe_seam").expect("prepare");
        let hyper = HyperProcess::new(None, Some(&build_params(&state_dir, &auth).unwrap()))
            .expect("engine starts");
        let endpoint = hyper.connection_endpoint_string().expect("endpoint");

        let error = auth
            .self_check_as(&endpoint, "probe_seam")
            .expect_err("an engine that trusts another user must fail the check");
        assert!(
            error.to_string().contains("without a password"),
            "got {error}"
        );
        // The real probe uses a random name the engine does not know, so only
        // the seam above can reach the trusted user; the genuine engine passes.
        auth.self_check_as(&endpoint, "probe_not_trusted")
            .expect("an unlisted user must be rejected");
    }

    /// The engine is loopback TCP with no gRPC listener, and it demands the
    /// password: no password and a wrong one are both rejected as
    /// authentication failures, the generated one gets in.
    #[test]
    fn engine_is_loopback_tcp_without_grpc_and_demands_the_password() {
        use hyperdb_api::{ConnectionBuilder, Error};

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let auth = EngineAuth::prepare(&state_dir).expect("prepare engine auth");
        let (hyper, endpoint) = start_engine(&state_dir, &auth).expect("engine starts");

        let port = endpoint
            .strip_prefix("127.0.0.1:")
            .unwrap_or_else(|| panic!("endpoint {endpoint} is not 127.0.0.1:<port>"));
        assert!(
            port.parse::<u16>().is_ok_and(|p| p != 0),
            "port in {endpoint}"
        );
        assert_eq!(
            hyper.grpc_endpoint(),
            None,
            "the engine must not serve gRPC"
        );

        let user = super::super::engine_auth::ENGINE_USER;
        match ConnectionBuilder::new(endpoint.as_str()).user(user).build() {
            Err(Error::Authentication(_)) => {}
            other => panic!("a password-less connection must be rejected, got {other:?}"),
        }
        // The engine reports a wrong password as a server error (SQLSTATE
        // 42501) rather than as an authentication-phase failure.
        match ConnectionBuilder::new(endpoint.as_str())
            .user(user)
            .password("not-the-password")
            .build()
        {
            Err(Error::Authentication(_)) => {}
            Err(Error::Server {
                sqlstate: Some(state),
                ..
            }) if state == "42501" => {}
            other => panic!("a wrong password must be rejected, got {other:?}"),
        }
        let connection = ConnectionBuilder::new(endpoint.as_str())
            .user(user)
            .password(auth.credentials().password.as_str())
            .require_scram_sha256(true)
            .build()
            .expect("the daemon's own password must connect");
        let one: i32 = connection.fetch_scalar("SELECT 1").expect("SELECT 1");
        assert_eq!(one, 1);
    }

    /// Pin-bump guard. The auth settings (`authorized_users`) are not in
    /// `hyperd --help`; this proves the pinned engine still (a) starts with the
    /// real config under `--strict-settings-mode` and (b) fails startup on a
    /// misspelt setting. It does not prove `authorized_users` is enforced; the
    /// self-check tests do. The negative case waits out hyperd's startup
    /// timeout (about 60 s). If it fails after a `hyperd` bump, `authorized_users` changed:
    /// see the "Fallback" section of `engine_auth` (`HYPER_INITIAL_USER_PASSWORD`).
    #[test]
    fn hyperd_auth_config_strict_mode_guard() {
        // Positive control: the real config starts under strict mode, so the
        // negative case below fails because of the misspelling, not because
        // strict mode or the harness is broken.
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("control");
        let good = EngineAuth::prepare(&state_dir).expect("prepare engine auth");
        let params = build_params(&state_dir, &good).expect("build_params");
        assert_eq!(params.get("strict_settings_mode"), Some(""));
        let _running = HyperProcess::new(None, Some(&params))
            .expect("positive control: the valid auth config must start under strict mode");

        // A misspelt setting plus strict mode must fail startup.
        let state_dir = tmp.path().join("misspelt");
        let bad_json = serde_json::json!({"authorized_userz": [{
            "name": super::super::engine_auth::ENGINE_USER,
            "superuser": true,
            "authentication": {"method": "trusted"},
        }]})
        .to_string();
        let bad = EngineAuth::prepare_with_config(&state_dir, bad_json).expect("prepare");
        let params = build_params(&state_dir, &bad).expect("build_params");
        let started = HyperProcess::new(None, Some(&params));
        assert!(
            started.is_err(),
            "a misspelt setting under strict settings mode must fail hyperd startup"
        );
    }
}
