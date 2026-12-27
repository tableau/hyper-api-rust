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

/// Environment variable overriding how often the daemon probes `hyperd`, in
/// whole seconds. `0` turns probing off. Read once, when the daemon starts.
pub(super) const ENV_PROBE_INTERVAL: &str = "HYPERDB_DAEMON_PROBE_INTERVAL";

/// Environment variable overriding how many consecutive silent probes restart
/// `hyperd` (at least 1). Read once, when the daemon starts.
pub(super) const ENV_PROBE_FAILURES: &str = "HYPERDB_DAEMON_PROBE_FAILURES";

/// Default time between probes.
const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(5);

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
    /// Time between probes; `None` disables probing.
    pub(super) interval: Option<Duration>,
    /// Consecutive silent probes that trigger a restart. Never zero.
    pub(super) failures: u32,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            interval: Some(DEFAULT_PROBE_INTERVAL),
            failures: DEFAULT_FAILURES_BEFORE_RESTART,
        }
    }
}

impl ProbeConfig {
    /// Read [`ENV_PROBE_INTERVAL`] and [`ENV_PROBE_FAILURES`]. A value that does
    /// not parse falls back to its default and is reported as a warning rather
    /// than stopping the daemon over a tuning knob.
    pub(super) fn from_env() -> Self {
        let interval = std::env::var(ENV_PROBE_INTERVAL).ok();
        let failures = std::env::var(ENV_PROBE_FAILURES).ok();
        let (config, problems) = Self::parse(interval.as_deref(), failures.as_deref());
        for problem in problems {
            tracing::warn!("{problem}");
        }
        config
    }

    /// Parse the two settings. Returns the resulting config and one message per
    /// value that had to be replaced by its default.
    fn parse(interval: Option<&str>, failures: Option<&str>) -> (Self, Vec<String>) {
        let mut config = Self::default();
        let mut problems = Vec::new();
        if let Some(raw) = interval {
            match raw.trim().parse::<u64>() {
                Ok(0) => config.interval = None,
                Ok(secs) => config.interval = Some(Duration::from_secs(secs)),
                Err(_) => problems.push(format!(
                    "{ENV_PROBE_INTERVAL}={raw:?} is not a whole number of seconds; \
                     using the default of {}s",
                    DEFAULT_PROBE_INTERVAL.as_secs()
                )),
            }
        }
        if let Some(raw) = failures {
            match raw.trim().parse::<u32>() {
                Ok(count) if count >= 1 => config.failures = count,
                _ => problems.push(format!(
                    "{ENV_PROBE_FAILURES}={raw:?} is not a whole number of at least 1; \
                     using the default of {DEFAULT_FAILURES_BEFORE_RESTART}"
                )),
            }
        }
        (config, problems)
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
        // A reset is the peer talking.
        Err(_) => Probe::Responsive,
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

    #[test]
    fn probe_config_defaults_when_nothing_is_set() {
        let (config, problems) = ProbeConfig::parse(None, None);
        assert_eq!(config, ProbeConfig::default());
        assert_eq!(config.interval, Some(Duration::from_secs(5)));
        assert_eq!(config.failures, 3);
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn probe_config_accepts_valid_overrides() {
        let (config, problems) = ProbeConfig::parse(Some(" 2 "), Some("5"));
        assert_eq!(config.interval, Some(Duration::from_secs(2)));
        assert_eq!(config.failures, 5);
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn a_zero_interval_disables_probing_without_complaint() {
        let (config, problems) = ProbeConfig::parse(Some("0"), None);
        assert_eq!(config.interval, None);
        assert_eq!(problems, Vec::<String>::new());
    }

    #[test]
    fn unusable_values_fall_back_to_the_defaults_and_say_so() {
        for (interval, failures) in [("fast", "3"), ("5", "0"), ("-1", "x"), ("1.5", "2.5")] {
            let (config, problems) = ProbeConfig::parse(Some(interval), Some(failures));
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
        let (config, problems) = ProbeConfig::parse(Some("fast"), Some("0"));
        assert_eq!(config, ProbeConfig::default());
        assert_eq!(problems.len(), 2);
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
