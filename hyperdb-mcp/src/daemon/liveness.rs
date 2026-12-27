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

/// Consecutive failed probes before `hyperd` is declared unresponsive.
///
/// The monitor probes once per tick, so with its 5 s poll interval and
/// [`PROBE_TIMEOUT`] a wedged `hyperd` is replaced after about 25 s. Several
/// probes are required so one slow answer from a heavily loaded host cannot
/// restart an engine that is merely busy.
pub(super) const FAILURES_BEFORE_RESTART: u32 = 3;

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
#[derive(Debug, Default)]
pub(super) struct LivenessTracker {
    consecutive_failures: u32,
}

impl LivenessTracker {
    /// Record one probe. Returns `true` when [`FAILURES_BEFORE_RESTART`]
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
        self.consecutive_failures >= FAILURES_BEFORE_RESTART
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
        let mut tracker = LivenessTracker::default();
        for _ in 1..FAILURES_BEFORE_RESTART {
            assert!(!tracker.record(&down));
        }
        assert_eq!(tracker.failures(), FAILURES_BEFORE_RESTART - 1);
        // One answer, and the run starts over.
        assert!(!tracker.record(&Probe::Responsive));
        assert_eq!(tracker.failures(), 0);
        for _ in 1..FAILURES_BEFORE_RESTART {
            assert!(!tracker.record(&down));
        }
        assert!(tracker.record(&down), "the final failure trips the tracker");
    }

    #[test]
    fn inconclusive_probes_neither_count_nor_clear() {
        let down = Probe::Unresponsive("x".into());
        let mut tracker = LivenessTracker::default();
        tracker.record(&down);
        tracker.record(&Probe::Inconclusive("y".into()));
        assert_eq!(tracker.failures(), 1);
        tracker.reset();
        assert_eq!(tracker.failures(), 0);
    }
}
