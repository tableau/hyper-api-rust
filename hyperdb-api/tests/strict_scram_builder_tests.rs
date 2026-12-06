// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The strict SCRAM-SHA-256 flag reaches the wire through the sync and async
//! connection builders and both pools. The wire-level cases (cleartext, MD5,
//! the server-signature check, the real-`hyperd` happy path) are in
//! `hyperdb-api-core/tests/strict_scram_tests.rs`; these tests only prove the
//! `hyperdb-api` surface forwards the flag.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;
use std::time::Duration;

use hyperdb_api::pool::{PoolConfig, SyncPoolConfig, create_pool};
use hyperdb_api::{AsyncConnectionBuilder, ConnectionBuilder, Error};

const SECRET: &str = "s3cr3t-do-not-leak-0xDEADBEEF";

/// Fake server that answers the startup packet with `AuthenticationOk` +
/// `ReadyForQuery` (a "trust" server) and records what the client then sends.
fn trust_server() -> (String, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!("127.0.0.1:{}", listener.local_addr().expect("addr").port());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).expect("startup length");
        let len = usize::try_from(i32::from_be_bytes(len)).expect("positive");
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).expect("startup body");
        stream
            .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
            .expect("reply");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
        rest
    });
    (endpoint, handle)
}

fn assert_strict_auth_error(err: &Error) {
    assert!(matches!(err, Error::Authentication(_)), "got {err:?}");
    assert!(!err.to_string().contains(SECRET), "leaked password: {err}");
}

#[test]
fn sync_builder_strict_rejects_trust_server() {
    let (endpoint, server) = trust_server();
    let err = ConnectionBuilder::new(&endpoint)
        .auth("u", SECRET)
        .require_scram_sha256(true)
        .build()
        .expect_err("strict build must fail");
    assert_strict_auth_error(&err);
    assert_eq!(server.join().expect("server"), Vec::<u8>::new());
}

#[test]
fn sync_builder_strict_without_password_fails_up_front() {
    // No listener: a connection attempt would not be an authentication error.
    let err = ConnectionBuilder::new("127.0.0.1:1")
        .require_scram_sha256(true)
        .build()
        .expect_err("must fail");
    assert!(matches!(err, Error::Authentication(_)), "got {err:?}");
}

#[test]
fn sync_builder_strict_rejects_grpc_endpoint() {
    let err = ConnectionBuilder::new("http://127.0.0.1:1")
        .require_scram_sha256(true)
        .build()
        .expect_err("must fail");
    assert!(matches!(err, Error::FeatureNotSupported(_)), "got {err:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn async_builder_strict_rejects_trust_server() {
    let (endpoint, server) = trust_server();
    let err = AsyncConnectionBuilder::new(&endpoint)
        .auth("u", SECRET)
        .require_scram_sha256(true)
        .build()
        .await
        .expect_err("strict build must fail");
    assert_strict_auth_error(&err);
    assert_eq!(server.join().expect("server"), Vec::<u8>::new());
}

#[tokio::test(flavor = "current_thread")]
async fn async_builder_strict_without_password_fails_up_front() {
    let err = AsyncConnectionBuilder::new("127.0.0.1:1")
        .require_scram_sha256(true)
        .build()
        .await
        .expect_err("must fail");
    assert!(matches!(err, Error::Authentication(_)), "got {err:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn async_builder_strict_rejects_grpc_endpoint() {
    let err = AsyncConnectionBuilder::new("http://127.0.0.1:1")
        .require_scram_sha256(true)
        .build()
        .await
        .expect_err("must fail");
    assert!(matches!(err, Error::FeatureNotSupported(_)), "got {err:?}");
}

#[test]
fn sync_pool_carries_strict_flag() {
    let (endpoint, server) = trust_server();
    let pool = SyncPoolConfig::new(&endpoint, "db.hyper")
        .auth("u", SECRET)
        .require_scram_sha256(true)
        .build();
    let err = pool.get().expect_err("strict pool must fail");
    assert_strict_auth_error(&err);
    assert_eq!(server.join().expect("server"), Vec::<u8>::new());
}

#[tokio::test(flavor = "current_thread")]
async fn async_pool_carries_strict_flag() {
    let (endpoint, server) = trust_server();
    let config = PoolConfig::new(&endpoint, "db.hyper")
        .auth("u", SECRET)
        .require_scram_sha256(true);
    let pool = create_pool(config).expect("pool");
    let err = pool.get().await.expect_err("strict pool must fail");
    assert_strict_auth_error(&err);
    assert_eq!(server.join().expect("server"), Vec::<u8>::new());
}

#[test]
fn builders_debug_output_redacts_the_password() {
    const SECRET: &str = "s3cr3t-debug-canary";
    let sync = format!(
        "{:?}",
        ConnectionBuilder::new("127.0.0.1:1").password(SECRET)
    );
    let asynch = format!(
        "{:?}",
        AsyncConnectionBuilder::new("127.0.0.1:1").password(SECRET)
    );
    for text in [sync, asynch] {
        assert!(!text.contains(SECRET), "password leaked via Debug: {text}");
        assert!(
            text.contains("<redacted>"),
            "expected a redaction marker: {text}"
        );
    }
}
