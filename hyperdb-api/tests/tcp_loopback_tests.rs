// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A TCP `hyperd` listens on the numeric IPv4 loopback address.
//!
//! `HyperProcess` used to ask for `tab.tcp://localhost:0`, leaving `hyperd` to
//! resolve the name. On a host where `localhost` resolves to `::1` first, the
//! engine would then listen on `[::1]:<port>` and clients that expect an IPv4
//! loopback endpoint could not use the address it reported.

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use hyperdb_api::{HyperProcess, TransportMode};

fn tcp_hyper(name: &str) -> HyperProcess {
    let mut params = common::test_hyper_params(name).expect("test params");
    params.set_transport_mode(TransportMode::Tcp);
    HyperProcess::new(None, Some(&params)).expect("start hyperd")
}

/// The reported endpoint names the IPv4 loopback address, not a host name or
/// `::1`.
#[test]
fn tcp_endpoint_is_reported_on_the_ipv4_loopback_address() {
    let hyper = tcp_hyper("tcp_loopback_reported");
    let endpoint = hyper.require_endpoint().expect("endpoint").to_string();

    let address = endpoint
        .strip_prefix("tab.tcp://")
        .unwrap_or(endpoint.as_str());
    let (host, port) = address
        .rsplit_once(':')
        .unwrap_or_else(|| panic!("no port in {endpoint}"));
    assert_eq!(host, "127.0.0.1", "unexpected host in {endpoint}");
    let port: u16 = port
        .parse()
        .unwrap_or_else(|_| panic!("unparseable port in {endpoint}"));
    assert_ne!(port, 0, "the OS must have assigned a port: {endpoint}");
}

/// The engine accepts a plain TCP connection on that exact IPv4 address, so
/// the reported endpoint is what it is actually bound to.
#[test]
fn tcp_engine_accepts_connections_on_the_ipv4_loopback_address() {
    let hyper = tcp_hyper("tcp_loopback_accepts");
    let endpoint = hyper.require_endpoint().expect("endpoint").to_string();
    let port: u16 = endpoint
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or_else(|| panic!("no port in {endpoint}"));

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, Duration::from_secs(10))
        .unwrap_or_else(|e| panic!("hyperd is not listening on {address} ({endpoint}): {e}"));
}
