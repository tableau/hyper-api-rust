// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Responsiveness probe for the shared `hyperd`.
//!
//! The daemon's monitor restarts `hyperd` when the process has exited or a
//! client reported a lost connection. Neither fires for a `hyperd` that is
//! alive but no longer serving (for example stopped with `SIGSTOP`, or wedged
//! in a deadlock): the kernel still completes TCP handshakes and answers
//! keepalives for it, so a client's query just blocks, and with it every other
//! tool call queued on the client's engine mutex.
//!
//! This module detects that case. It asks `hyperd` for the first reply to a
//! `PostgreSQL` startup packet from an unlisted user. A serving `hyperd`
//! answers at once, with an authentication request or an error; a wedged one
//! never does. The probe tests *liveness*, not duration: it never looks at what
//! a client's query is doing, so a legitimately long analytics query is never
//! mistaken for a hang.
//!
//! The probe is a raw socket exchange with hard connect and read timeouts. It
//! carries no credentials, opens no session, and does not depend on how the
//! connection builder bounds its own handshake.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// How long one probe may take, connect and reply together.
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Environment variable overriding how often the daemon probes `hyperd` while
/// a client is active, in whole seconds. `0` turns probing off. Read once, when
/// the daemon starts.
pub(super) const ENV_PROBE_INTERVAL: &str = "HYPERDB_DAEMON_PROBE_INTERVAL";

/// Environment variable overriding how many consecutive silent probes restart
/// `hyperd` (at least 1). Read once, when the daemon starts.
pub(super) const ENV_PROBE_FAILURES: &str = "HYPERDB_DAEMON_PROBE_FAILURES";

/// Environment variable overriding how often the daemon probes while no client
/// has been active for [`ENV_PROBE_ACTIVE_WINDOW`], in whole seconds. `0` means
/// no slowdown: probe at the active interval always. Read once, at start.
pub(super) const ENV_PROBE_IDLE_INTERVAL: &str = "HYPERDB_DAEMON_PROBE_IDLE_INTERVAL";

/// Environment variable overriding how long after a client's last heartbeat the
/// daemon keeps probing at the active interval, in whole seconds. Read once, at
/// start.
pub(super) const ENV_PROBE_ACTIVE_WINDOW: &str = "HYPERDB_DAEMON_PROBE_ACTIVE_WINDOW";

/// Default time between probes while a client is active.
const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// Default time between probes once the daemon has been idle.
///
/// `hyperd` logs every connection (about 11 lines, 2.5 KB for one probe), and
/// its log is capped at two 100 MB files. At the active interval a resident,
/// idle daemon would fill that in under five days with probe noise alone.
const DEFAULT_IDLE_PROBE_INTERVAL: Duration = Duration::from_secs(60);

/// Default time after the last client heartbeat during which the daemon is
/// still treated as active.
const DEFAULT_ACTIVE_WINDOW: Duration = Duration::from_secs(300);

/// Default for consecutive failed probes before `hyperd` is declared
/// unresponsive.
///
/// With the default 5 s interval and [`PROBE_TIMEOUT`] a wedged `hyperd` is
/// replaced after about 25 s. Several probes are required so one slow answer
/// from a heavily loaded host cannot restart an engine that is merely busy.
const DEFAULT_FAILURES_BEFORE_RESTART: u32 = 3;

/// How the daemon probes: how often, and how many silent probes it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProbeConfig {
    /// Time between probes while active; `None` disables probing.
    pub(super) interval: Option<Duration>,
    /// Consecutive silent probes that trigger a restart. Never zero.
    pub(super) failures: u32,
    /// Time between probes while idle. Never effectively below `interval`;
    /// zero means "no slowdown".
    pub(super) idle_interval: Duration,
    /// How long after the last client heartbeat the daemon counts as active.
    pub(super) active_window: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            interval: Some(DEFAULT_PROBE_INTERVAL),
            failures: DEFAULT_FAILURES_BEFORE_RESTART,
            idle_interval: DEFAULT_IDLE_PROBE_INTERVAL,
            active_window: DEFAULT_ACTIVE_WINDOW,
        }
    }
}

/// The raw text of each probe setting, as read from the environment.
#[derive(Debug, Default, Clone, Copy)]
struct RawSettings<'a> {
    interval: Option<&'a str>,
    failures: Option<&'a str>,
    idle_interval: Option<&'a str>,
    active_window: Option<&'a str>,
}

impl ProbeConfig {
    /// Read the `HYPERDB_DAEMON_PROBE_*` variables. A value that does not parse
    /// falls back to its default and is reported as a warning rather than
    /// stopping the daemon over a tuning knob.
    pub(super) fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).ok();
        let interval = read(ENV_PROBE_INTERVAL);
        let failures = read(ENV_PROBE_FAILURES);
        let idle_interval = read(ENV_PROBE_IDLE_INTERVAL);
        let active_window = read(ENV_PROBE_ACTIVE_WINDOW);
        let (config, problems) = Self::parse(RawSettings {
            interval: interval.as_deref(),
            failures: failures.as_deref(),
            idle_interval: idle_interval.as_deref(),
            active_window: active_window.as_deref(),
        });
        for problem in problems {
            tracing::warn!("{problem}");
        }
        config
    }

    /// Parse the settings. Returns the resulting config and one message per
    /// value that had to be replaced by its default.
    fn parse(raw: RawSettings<'_>) -> (Self, Vec<String>) {
        let mut config = Self::default();
        let mut problems = Vec::new();
        let seconds = |text: &str| text.trim().parse::<u64>().ok().map(Duration::from_secs);
        let mut bad_seconds = |name: &str, text: &str, default: Duration| {
            problems.push(format!(
                "{name}={text:?} is not a whole number of seconds; using the default of {}s",
                default.as_secs()
            ));
        };
        if let Some(text) = raw.interval {
            match seconds(text) {
                Some(d) if d.is_zero() => config.interval = None,
                Some(d) => config.interval = Some(d),
                None => bad_seconds(ENV_PROBE_INTERVAL, text, DEFAULT_PROBE_INTERVAL),
            }
        }
        if let Some(text) = raw.idle_interval {
            match seconds(text) {
                Some(d) => config.idle_interval = d,
                None => bad_seconds(ENV_PROBE_IDLE_INTERVAL, text, DEFAULT_IDLE_PROBE_INTERVAL),
            }
        }
        if let Some(text) = raw.active_window {
            match seconds(text) {
                Some(d) => config.active_window = d,
                None => bad_seconds(ENV_PROBE_ACTIVE_WINDOW, text, DEFAULT_ACTIVE_WINDOW),
            }
        }
        if let Some(text) = raw.failures {
            match text.trim().parse::<u32>() {
                Ok(count) if count >= 1 => config.failures = count,
                _ => problems.push(format!(
                    "{ENV_PROBE_FAILURES}={text:?} is not a whole number of at least 1; \
                     using the default of {DEFAULT_FAILURES_BEFORE_RESTART}"
                )),
            }
        }
        (config, problems)
    }

    /// Whether a probe is due now.
    ///
    /// `idle` is how long since any client heartbeat, `since_last_probe` how
    /// long since the previous probe (`None` before the first), and `suspect`
    /// whether the previous probe went unanswered.
    ///
    /// An active daemon, or one that is already chasing a silent probe, uses
    /// the active interval, so a confirmed hang is replaced as fast as ever. A
    /// daemon nobody has used for a while probes at the idle interval, which is
    /// what keeps `hyperd`'s log from filling with probe entries.
    pub(super) fn probe_due(
        &self,
        idle: Duration,
        since_last_probe: Option<Duration>,
        suspect: bool,
    ) -> bool {
        let Some(active) = self.interval else {
            return false;
        };
        let cadence = if suspect || idle < self.active_window {
            active
        } else {
            self.idle_interval.max(active)
        };
        since_last_probe.is_none_or(|elapsed| elapsed >= cadence)
    }
}

/// The user the probe presents. It is not in the engine's `authorized_users`,
/// so a serving `hyperd` refuses it; the refusal is the evidence of life.
const PROBE_USER: &str = "hyperdb_liveness_probe";

/// Result of one probe.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Probe {
    /// `hyperd` answered the startup packet.
    Responsive,
    /// `hyperd` did not answer in time, or refused the connection.
    Unresponsive(String),
    /// The probe could not be made (an endpoint this module does not
    /// understand). Says nothing about `hyperd`, so it never counts toward a
    /// restart.
    Inconclusive(String),
}

/// A `PostgreSQL` protocol 3.0 startup packet for [`PROBE_USER`].
fn startup_packet() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608_u32.to_be_bytes()); // protocol 3.0
    for (key, value) in [("user", PROBE_USER), ("database", PROBE_USER)] {
        body.extend_from_slice(key.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let length = u32::try_from(body.len() + 4).expect("a startup packet is a few dozen bytes");
    let mut packet = length.to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    packet
}

/// Probe the `hyperd` at `endpoint` (`host:port`), allowing `timeout` for the
/// connect and, separately, for the reply.
pub(super) fn probe_engine(endpoint: &str, timeout: Duration) -> Probe {
    let addr: SocketAddr = match endpoint.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(addr)) => addr,
        Ok(None) => return Probe::Inconclusive(format!("no address for {endpoint}")),
        Err(error) => return Probe::Inconclusive(format!("unusable endpoint {endpoint}: {error}")),
    };
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => stream,
        Err(error) => return Probe::Unresponsive(format!("connect failed: {error}")),
    };
    if let Err(error) = stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
    {
        return Probe::Inconclusive(format!("could not set socket timeouts: {error}"));
    }
    if let Err(error) = stream.write_all(&startup_packet()) {
        return Probe::Unresponsive(format!("startup packet not accepted: {error}"));
    }
    let mut first = [0_u8; 1];
    match stream.read(&mut first) {
        // Any reply, or an orderly close, proves the process is running its
        // socket code. Only silence is evidence of a wedge.
        Ok(_) => Probe::Responsive,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Probe::Unresponsive(format!("no reply within {timeout:?}"))
        }
        // A reset or abort is the peer talking.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            Probe::Responsive
        }
        // Anything else (e.g. `Interrupted`) is local and says nothing about
        // hyperd, so it neither proves life nor counts as silence.
        Err(error) => Probe::Inconclusive(format!("probe read failed: {error}")),
    }
}

/// Counts consecutive unresponsive probes and says when to restart.
#[derive(Debug)]
pub(super) struct LivenessTracker {
    consecutive_failures: u32,
    threshold: u32,
}

impl LivenessTracker {
    /// A tracker that trips after `threshold` consecutive unresponsive probes.
    pub(super) fn new(threshold: u32) -> Self {
        Self {
            consecutive_failures: 0,
            threshold,
        }
    }

    /// Record one probe. Returns `true` when the threshold's worth of
    /// consecutive probes have found `hyperd` unresponsive.
    pub(super) fn record(&mut self, probe: &Probe) -> bool {
        match probe {
            Probe::Responsive => self.consecutive_failures = 0,
            Probe::Unresponsive(_) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            }
            // No evidence either way: leave the count where it is.
            Probe::Inconclusive(_) => {}
        }
        self.consecutive_failures >= self.threshold
    }

    /// Consecutive failures so far.
    pub(super) fn failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Forget the count, after `hyperd` has been replaced.
    pub(super) fn reset(&mut self) {
        self.consecutive_failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    const SHORT: Duration = Duration::from_millis(400);

    #[test]
    fn a_peer_that_answers_is_responsive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 256];
            let n = conn.read(&mut buf).unwrap();
            // The startup packet: length, protocol 3.0, then `user`.
            assert_eq!(&buf[4..8], &196_608_u32.to_be_bytes());
            assert_eq!(
                usize::try_from(u32::from_be_bytes(buf[..4].try_into().unwrap())).unwrap(),
                n
            );
            assert!(buf[8..n].starts_with(b"user\0hyperdb_liveness_probe\0"));
            // An ErrorResponse, as a serving hyperd refuses the unlisted user.
            conn.write_all(b"E\0\0\0\x04").unwrap();
        });
        assert_eq!(probe_engine(&endpoint, SHORT), Probe::Responsive);
        server.join().unwrap();
    }

    #[test]
    fn a_peer_that_accepts_but_stays_silent_is_unresponsive_within_the_timeout() {
        // The kernel completes the handshake for a listening socket whose owner
        // never calls accept, which is exactly what a stopped process looks like.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let started = Instant::now();
        let probe = probe_engine(&endpoint, SHORT);
        assert!(
            matches!(probe, Probe::Unresponsive(_)),
            "a silent peer must be unresponsive, got {probe:?}"
        );
        assert!(
            started.elapsed() < SHORT * 5,
            "the probe must be bounded by its timeout, took {:?}",
            started.elapsed()
        );
        drop(listener);
    }

    #[test]
    fn a_closed_port_is_unresponsive() {
        let endpoint = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().to_string()
        };
        assert!(matches!(
            probe_engine(&endpoint, SHORT),
            Probe::Unresponsive(_)
        ));
    }

    #[test]
    fn a_peer_that_closes_the_connection_is_responsive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            drop(conn);
        });
        assert_eq!(probe_engine(&endpoint, SHORT), Probe::Responsive);
        server.join().unwrap();
    }

    #[test]
    fn an_endpoint_that_does_not_parse_is_inconclusive() {
        assert!(matches!(
            probe_engine("not an endpoint", SHORT),
            Probe::Inconclusive(_)
        ));
    }

    #[test]
    fn restart_needs_consecutive_failures_and_one_answer_resets_the_count() {
        let down = Probe::Unresponsive("x".into());
        const THRESHOLD: u32 = 3;
        let mut tracker = LivenessTracker::new(THRESHOLD);
        for _ in 1..THRESHOLD {
            assert!(!tracker.record(&down));
        }
        assert_eq!(tracker.failures(), THRESHOLD - 1);
        // One answer, and the run starts over.
        assert!(!tracker.record(&Probe::Responsive));
        assert_eq!(tracker.failures(), 0);
        for _ in 1..THRESHOLD {
            assert!(!tracker.record(&down));
        }
        assert!(tracker.record(&down), "the final failure trips the tracker");
    }

    fn parse(interval: Option<&str>, failures: Option<&str>) -> (ProbeConfig, Vec<String>) {
        ProbeConfig::parse(RawSettings {
            interval,
            failures,
            ..RawSettings::default()
        })
    }

    #[test]
    fn probe_config_defaults_when_nothing_is_set() {
        let (config, problems) = ProbeConfig::parse(RawSettings::default());
        assert_eq!(config, ProbeConfig::default());
        assert_eq!(config.interval, Some(Duration::from_secs(5)));
        assert_eq!(config.failures, 3);
        assert_eq!(config.idle_interval, Duration::from_secs(60));
        assert_eq!(config.active_window, Duration::from_secs(300));
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn probe_config_accepts_valid_overrides() {
        let (config, problems) = ProbeConfig::parse(RawSettings {
            interval: Some(" 2 "),
            failures: Some("5"),
            idle_interval: Some("30"),
            active_window: Some("0"),
        });
        assert_eq!(config.interval, Some(Duration::from_secs(2)));
        assert_eq!(config.failures, 5);
        assert_eq!(config.idle_interval, Duration::from_secs(30));
        assert_eq!(config.active_window, Duration::ZERO);
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn a_zero_interval_disables_probing_without_complaint() {
        let (config, problems) = parse(Some("0"), None);
        assert_eq!(config.interval, None);
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn unusable_values_fall_back_to_the_defaults_and_say_so() {
        for (interval, failures) in [("fast", "3"), ("5", "0"), ("-1", "x"), ("1.5", "2.5")] {
            let (config, problems) = parse(Some(interval), Some(failures));
            // A bad value never leaves a zero count or probing switched off.
            assert!(config.failures >= 1);
            assert!(
                config.interval.is_some(),
                "{interval:?}/{failures:?} must keep probing on"
            );
            assert!(
                !problems.is_empty(),
                "{interval:?}/{failures:?} should have been reported"
            );
        }
        let (config, problems) = parse(Some("fast"), Some("0"));
        assert_eq!(config, ProbeConfig::default());
        assert_eq!(problems.len(), 2);

        let (config, problems) = ProbeConfig::parse(RawSettings {
            idle_interval: Some("soon"),
            active_window: Some("-5"),
            ..RawSettings::default()
        });
        assert_eq!(config, ProbeConfig::default());
        assert_eq!(problems.len(), 2);
    }

    const ACTIVE: Duration = Duration::from_secs(5);
    const IDLE: Duration = Duration::from_secs(60);
    const WINDOW: Duration = Duration::from_secs(300);
    const JUST_UNDER_ACTIVE: Duration = Duration::from_secs(4);
    const JUST_UNDER_IDLE: Duration = Duration::from_secs(59);

    fn schedule() -> ProbeConfig {
        ProbeConfig {
            interval: Some(ACTIVE),
            failures: 3,
            idle_interval: IDLE,
            active_window: WINDOW,
        }
    }

    #[test]
    fn the_first_probe_is_always_due() {
        assert!(schedule().probe_due(Duration::ZERO, None, false));
        assert!(schedule().probe_due(WINDOW * 10, None, false));
    }

    #[test]
    fn an_active_daemon_probes_at_the_active_interval() {
        let recent = Duration::from_secs(10);
        assert!(!schedule().probe_due(recent, Some(JUST_UNDER_ACTIVE), false));
        assert!(schedule().probe_due(recent, Some(ACTIVE), false));
    }

    #[test]
    fn an_idle_daemon_probes_at_the_idle_interval() {
        let idle = WINDOW; // the window is exclusive: exactly this is idle
        assert!(!schedule().probe_due(idle, Some(ACTIVE), false));
        assert!(!schedule().probe_due(idle, Some(JUST_UNDER_IDLE), false));
        assert!(schedule().probe_due(idle, Some(IDLE), false));
    }

    #[test]
    fn a_silent_probe_brings_back_the_active_interval_even_when_idle() {
        // Confirming a suspected hang must not wait out the idle interval.
        assert!(schedule().probe_due(WINDOW * 4, Some(ACTIVE), true));
        assert!(!schedule().probe_due(WINDOW * 4, Some(JUST_UNDER_ACTIVE), true));
    }

    #[test]
    fn a_zero_idle_interval_means_no_slowdown() {
        let config = ProbeConfig {
            idle_interval: Duration::ZERO,
            ..schedule()
        };
        assert!(config.probe_due(WINDOW * 4, Some(ACTIVE), false));
    }

    #[test]
    fn an_idle_interval_below_the_active_one_is_raised_to_it() {
        let config = ProbeConfig {
            idle_interval: Duration::from_secs(1),
            ..schedule()
        };
        assert!(!config.probe_due(WINDOW * 4, Some(Duration::from_secs(2)), false));
        assert!(config.probe_due(WINDOW * 4, Some(ACTIVE), false));
    }

    #[test]
    fn disabled_probing_is_never_due() {
        let config = ProbeConfig {
            interval: None,
            ..schedule()
        };
        assert!(!config.probe_due(Duration::ZERO, None, true));
    }

    #[test]
    fn a_threshold_of_one_trips_on_the_first_silent_probe() {
        let mut tracker = LivenessTracker::new(1);
        assert!(tracker.record(&Probe::Unresponsive("x".into())));
    }

    #[test]
    fn inconclusive_probes_neither_count_nor_clear() {
        let down = Probe::Unresponsive("x".into());
        let mut tracker = LivenessTracker::new(3);
        tracker.record(&down);
        tracker.record(&Probe::Inconclusive("y".into()));
        assert_eq!(tracker.failures(), 1);
        tracker.reset();
        assert_eq!(tracker.failures(), 0);
    }
}
