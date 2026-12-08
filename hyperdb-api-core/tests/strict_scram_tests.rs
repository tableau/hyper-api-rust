// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Tests for strict SCRAM-SHA-256 authentication
//! ([`Config::with_require_scram_sha256`]).
//!
//! Most tests run against a tiny in-process fake server that replies to the
//! startup message with one canned authentication message, so they can prove
//! what the client did **not** send (a password or a password hash). The happy
//! path runs both against a fake SCRAM server and against a real `hyperd`
//! configured with a password-protected SCRAM user.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit, Mac};
use hyperdb_api_core::client::{AsyncClient, Client, Config, Error};
use sha2::{Digest, Sha256};

/// A password that must never show up on the wire or in an error message.
const SECRET: &str = "s3cr3t-do-not-leak-0xDEADBEEF";

// ---------------------------------------------------------------------------
// Wire helpers
// ---------------------------------------------------------------------------

fn be_i32(n: usize) -> [u8; 4] {
    i32::try_from(n)
        .expect("test message fits in i32")
        .to_be_bytes()
}

/// Reads a startup packet (`Int32 length` including itself, then payload).
fn read_startup(stream: &mut TcpStream) {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).expect("read startup length");
    let len = usize::try_from(i32::from_be_bytes(len)).expect("positive length");
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("read startup body");
}

/// Reads one tagged frontend message: `(tag, payload)`.
fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut tag = [0u8; 1];
    stream.read_exact(&mut tag).expect("read tag");
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).expect("read length");
    let len = usize::try_from(i32::from_be_bytes(len)).expect("positive length");
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).expect("read body");
    (tag[0], body)
}

/// Sends an `Authentication*` message: `R`, length, `Int32 code`, `extra`.
fn send_auth(stream: &mut TcpStream, code: i32, extra: &[u8]) {
    let mut msg = vec![b'R'];
    msg.extend_from_slice(&be_i32(4 + 4 + extra.len()));
    msg.extend_from_slice(&code.to_be_bytes());
    msg.extend_from_slice(extra);
    stream.write_all(&msg).expect("send auth");
}

fn send_ready(stream: &mut TcpStream) {
    stream
        .write_all(&[b'Z', 0, 0, 0, 5, b'I'])
        .expect("send ReadyForQuery");
}

/// Everything the client sent after its startup packet, until it hung up.
fn drain(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set timeout");
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest);
    rest
}

/// Binds `127.0.0.1:0` and runs `script` on the first connection. The handle
/// yields the bytes the client sent after the startup packet *and* after
/// `script` returned.
fn fake_server(script: impl FnOnce(&mut TcpStream) + Send + 'static) -> (u16, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        read_startup(&mut stream);
        script(&mut stream);
        drain(&mut stream)
    });
    (port, handle)
}

fn config(port: u16, strict: bool) -> Config {
    Config::new()
        .with_host("127.0.0.1")
        .with_port(port)
        .with_user("tester")
        .with_password(SECRET)
        .with_connect_timeout(Duration::from_secs(5))
        .with_require_scram_sha256(strict)
}

fn async_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn assert_auth_error(err: &Error, must_mention: &str) {
    assert!(matches!(err, Error::Authentication(_)), "got {err:?}");
    let text = err.to_string();
    assert!(text.contains(must_mention), "got {text}");
    assert!(!text.contains(SECRET), "error leaked the password: {text}");
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Rejections (sync + async): the fake server must receive nothing
// ---------------------------------------------------------------------------

type Canned = fn(&mut TcpStream);

fn canned_ok(s: &mut TcpStream) {
    send_auth(s, 0, &[]);
    send_ready(s);
}
fn canned_cleartext(s: &mut TcpStream) {
    send_auth(s, 3, &[]);
}
fn canned_md5(s: &mut TcpStream) {
    send_auth(s, 5, &[1, 2, 3, 4]);
}
/// A server that skips authentication and goes straight to `ReadyForQuery`.
fn canned_ready_only(s: &mut TcpStream) {
    send_ready(s);
}

const REJECTIONS: &[(&str, Canned, &str)] = &[
    ("AuthenticationOk", canned_ok, "without SCRAM-SHA-256"),
    ("cleartext", canned_cleartext, "cleartext"),
    ("md5", canned_md5, "MD5"),
    ("ReadyForQuery", canned_ready_only, "without SCRAM-SHA-256"),
];

#[test]
fn strict_sync_rejects_non_scram_and_sends_nothing() {
    for (name, canned, mention) in REJECTIONS {
        let (port, server) = fake_server(*canned);
        let err = Client::connect(&config(port, true))
            .err()
            .unwrap_or_else(|| panic!("{name}: strict connect must fail"));
        assert_auth_error(&err, mention);
        let received = server.join().expect("server thread");
        assert!(received.is_empty(), "{name}: client sent {received:?}");
    }
}

#[test]
fn strict_async_rejects_non_scram_and_sends_nothing() {
    let rt = async_rt();
    for (name, canned, mention) in REJECTIONS {
        let (port, server) = fake_server(*canned);
        let err = rt
            .block_on(AsyncClient::connect(&config(port, true)))
            .err()
            .unwrap_or_else(|| panic!("{name}: strict connect must fail"));
        assert_auth_error(&err, mention);
        let received = server.join().expect("server thread");
        assert!(received.is_empty(), "{name}: client sent {received:?}");
    }
}

#[test]
fn strict_without_password_fails_before_connecting() {
    // Nothing listens on this port; a connection attempt would be an I/O or
    // connection error, not an authentication error.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");

    let cfg = Config::new()
        .with_host("127.0.0.1")
        .with_port(port)
        .with_user("tester")
        .with_require_scram_sha256(true);

    let err = Client::connect(&cfg).expect_err("sync must fail");
    assert_auth_error(&err, "requires a password");
    let err = async_rt()
        .block_on(AsyncClient::connect(&cfg))
        .expect_err("async must fail");
    assert_auth_error(&err, "requires a password");

    assert!(
        listener.accept().is_err(),
        "client must not connect when the strict precondition fails"
    );
}

// ---------------------------------------------------------------------------
// Flag off: behaviour unchanged (and the harness can see a leaked password)
// ---------------------------------------------------------------------------

#[test]
fn non_strict_accepts_authentication_ok() {
    let (port, server) = fake_server(canned_ok);
    let client = Client::connect(&config(port, false)).expect("non-strict connect");
    drop(client);
    server.join().expect("server thread");

    let (port, server) = fake_server(canned_ok);
    let client = async_rt()
        .block_on(AsyncClient::connect(&config(port, false)))
        .expect("non-strict async connect");
    drop(client);
    server.join().expect("server thread");
}

#[test]
fn non_strict_still_sends_cleartext_password() {
    // Control for the "sends nothing" tests: with the flag off the cleartext
    // password does reach the server, so the harness would notice a leak.
    let (port, server) = fake_server(canned_cleartext);
    let _ = Client::connect(&config(port, false));
    let received = server.join().expect("server thread");
    assert!(contains(&received, SECRET.as_bytes()), "got {received:?}");
}

// ---------------------------------------------------------------------------
// Happy path against a fake SCRAM server
// ---------------------------------------------------------------------------

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Server side of SCRAM-SHA-256 for `password`. With `skip_final`, replies
/// `AuthenticationOk` straight after the client's proof, without the
/// `AuthenticationSASLFinal` that carries the server signature.
fn scram_server(stream: &mut TcpStream, password: &str, skip_final: bool) {
    const ITERATIONS: u32 = 4096;
    let salt = b"0123456789abcdef";

    send_auth(stream, 10, b"SCRAM-SHA-256\0\0");

    // SASLInitialResponse: mechanism\0, Int32 length, client-first
    let (tag, body) = read_message(stream);
    assert_eq!(tag, b'p');
    let nul = body.iter().position(|&b| b == 0).expect("mechanism nul");
    let data = &body[nul + 1 + 4..];
    let client_first = std::str::from_utf8(data).expect("utf8");
    let client_first_bare = client_first.strip_prefix("n,,").expect("gs2 header");
    let client_nonce = client_first_bare
        .split(',')
        .find_map(|p| p.strip_prefix("r="))
        .expect("client nonce");

    let nonce = format!("{client_nonce}srvnonce");
    let server_first = format!("r={nonce},s={},i={ITERATIONS}", BASE64.encode(salt));
    send_auth(stream, 11, server_first.as_bytes());

    // SASLResponse: client-final
    let (tag, body) = read_message(stream);
    assert_eq!(tag, b'p');
    let client_final = std::str::from_utf8(&body).expect("utf8");
    let without_proof = client_final.rsplit_once(",p=").expect("proof").0;

    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, ITERATIONS, &mut salted);
    let server_key = hmac_sha256(&salted, b"Server Key");
    let auth_message = format!("{client_first_bare},{server_first},{without_proof}");
    let signature = hmac_sha256(&server_key, auth_message.as_bytes());

    if !skip_final {
        let v = format!("v={}", BASE64.encode(signature));
        send_auth(stream, 12, v.as_bytes());
    }
    send_auth(stream, 0, &[]);
    send_ready(stream);
}

#[test]
fn strict_sync_accepts_verified_scram() {
    let (port, server) = fake_server(|s| scram_server(s, SECRET, false));
    let client = Client::connect(&config(port, true)).expect("strict SCRAM connect");
    drop(client);
    server.join().expect("server thread");
}

#[test]
fn strict_async_accepts_verified_scram() {
    let (port, server) = fake_server(|s| scram_server(s, SECRET, false));
    let client = async_rt()
        .block_on(AsyncClient::connect(&config(port, true)))
        .expect("strict SCRAM async connect");
    drop(client);
    server.join().expect("server thread");
}

#[test]
fn strict_rejects_ok_after_sasl_without_final() {
    let (port, server) = fake_server(|s| scram_server(s, SECRET, true));
    let err = Client::connect(&config(port, true)).expect_err("sync must fail");
    assert_auth_error(&err, "without SCRAM-SHA-256");
    drop(server);

    let (port, server) = fake_server(|s| scram_server(s, SECRET, true));
    let err = async_rt()
        .block_on(AsyncClient::connect(&config(port, true)))
        .expect_err("async must fail");
    assert_auth_error(&err, "without SCRAM-SHA-256");
    drop(server);
}

// ---------------------------------------------------------------------------
// Happy path against a real hyperd with a password-protected SCRAM user
// ---------------------------------------------------------------------------

/// PostgreSQL SCRAM-SHA-256 verifier, as `hyperd`'s `authorized_users` expects.
fn scram_verifier(password: &str, salt: &[u8]) -> String {
    const ITERATIONS: u32 = 4096;
    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, ITERATIONS, &mut salted);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(&client_key);
    let server_key = hmac_sha256(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256${ITERATIONS}:{}${}:{}",
        BASE64.encode(salt),
        BASE64.encode(stored_key),
        BASE64.encode(server_key)
    )
}

#[test]
fn strict_connects_to_real_hyperd_with_scram_user() {
    use hyperdb_api::{HyperProcess, Parameters};

    const USER: &str = "strict_scram_user";
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("hyperd-auth.json");
    let verifier = scram_verifier(SECRET, b"fedcba9876543210");
    let json = serde_json::json!({
        "authorized_users": [{
            "name": USER,
            "superuser": true,
            "authentication": {
                "method": "scram_sha256",
                "encrypted_password": verifier,
            },
        }],
    });
    std::fs::write(&config_path, serde_json::to_vec(&json).expect("json")).expect("write config");

    // Only documented HyperProcess parameters: `config` and the valueless
    // `strict_settings_mode` flag (see the hyperd `--help`).
    let mut params = Parameters::new();
    params.set("config", config_path.to_string_lossy().to_string());
    params.set("strict_settings_mode", "");
    let hyper = HyperProcess::new(None, Some(&params)).expect("start hyperd");
    let endpoint = hyper.require_endpoint().expect("endpoint").to_string();
    let (host, port) = endpoint.rsplit_once(':').expect("host:port endpoint");
    let port: u16 = port.parse().expect("port");

    let cfg = Config::new()
        .with_host(host)
        .with_port(port)
        .with_user(USER)
        .with_password(SECRET)
        .with_require_scram_sha256(true);

    // Sync.
    let client = Client::connect(&cfg).expect("strict sync connect");
    let rows = client.query("SELECT 1").expect("query");
    assert_eq!(rows.len(), 1);
    client.close().expect("close");

    // Async.
    async_rt().block_on(async {
        let client = AsyncClient::connect(&cfg)
            .await
            .expect("strict async connect");
        let rows = client.query("SELECT 1").await.expect("query");
        assert_eq!(rows.len(), 1);
    });

    // A wrong password is still rejected in strict mode.
    let err =
        Client::connect(&cfg.clone().with_password("wrong")).expect_err("wrong password must fail");
    assert!(!err.to_string().contains(SECRET), "got {err}");
}

#[test]
fn config_debug_output_redacts_the_password() {
    const SECRET: &str = "s3cr3t-debug-canary";
    let text = format!("{:?}", Config::new().with_password(SECRET));
    assert!(!text.contains(SECRET), "password leaked via Debug: {text}");
    assert!(
        text.contains("<redacted>"),
        "expected a redaction marker: {text}"
    );
}
