// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Authentication for the daemon's shared `hyperd` engine.
//!
//! The shared engine listens on TCP loopback (never IPC or gRPC) and admits one
//! user, [`ENGINE_USER`], who must present a password generated afresh for each
//! daemon start. The password gives the TCP listener the boundary the IPC
//! transports get from file permissions: connecting needs the owner-only
//! `daemon.json`.
//!
//! # How the engine learns the password
//!
//! `hyperd` is given only the SCRAM-SHA-256 *verifier*, never the password:
//!
//! 1. [`EngineAuth::prepare`] draws a password from the OS RNG, derives the
//!    PostgreSQL verifier `SCRAM-SHA-256$4096:<salt>$<StoredKey>:<ServerKey>`
//!    (random 16-byte salt) and writes
//!    `<state-dir>/engine/hyperd-auth.json`, owner-only from the moment it is
//!    created, **before** `hyperd` starts.
//! 2. `run::build_params` starts `hyperd` with `--config=<that file>` and
//!    `--strict-settings-mode`. The file's `authorized_users` entry overrides
//!    the `--no-password` that `HyperProcess` adds by default. Strict mode is
//!    mandatory: without it `hyperd` only warns about an unrecognised setting
//!    name and would start with the default, password-less user.
//! 3. [`EngineAuth::self_check`] connects with no password and requires a
//!    rejection before the daemon publishes `daemon.json`, so any other way the
//!    engine could come up unauthenticated stops the daemon instead.
//! 4. The password itself goes only into the owner-only `daemon.json`, next to
//!    the user name, for clients. It is never in `STATUS`, the doctor report,
//!    logs, or `hyperd`'s arguments and environment. Clients connect with
//!    strict SCRAM (`require_scram_sha256`), so a downgrade to a weaker method
//!    fails instead of leaking the password.
//!
//! The password is stable for the daemon's lifetime: a supervisor restart of
//! `hyperd` reuses the same config file (rewritten only if it went missing),
//! so clients holding the record keep working.
//!
//! `authorized_users` is not listed in `hyperd --help`; it appears in publicly
//! visible Hyper configurations. The `hyperd_auth_config_strict_mode_guard`
//! test (`run.rs`) fails when a `hyperd` bump stops honouring
//! it, which is the signal to switch to the fallback below.
//!
//! # Fallback: the `HYPER_INITIAL_USER_PASSWORD` environment variable
//!
//! Not implemented. If a `hyperd` bump breaks the guard test, or the Hyper team
//! advises against `authorized_users`, the same design works with
//! `HYPER_INITIAL_USER_PASSWORD` (also absent from `--help`):
//!
//! - the password is then in `hyperd`'s initial environment, visible to the same
//!   user through `ps eww`; that is no new exposure, since the same user can
//!   read `daemon.json`;
//! - the default `--no-password` must be omitted and the variable must always
//!   be set, or `hyperd` prompts on the terminal; a test must show a missing
//!   variable fails startup rather than hangs;
//! - `HyperProcess` needs two additions in `hyperdb-api`: a way to suppress the
//!   default `--no-password`, and a way to set the child's environment (both
//!   public API changes);
//! - only [`run::build_params`](super::run) and this module change: the config
//!   file and verifier go away, the self-check and the client side stay.

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::{Zeroize, Zeroizing};

/// The one user the shared engine admits. `hyperd`'s own default initial user
/// name, so a client that never read the record still names a user that exists.
pub const ENGINE_USER: &str = "tableau_internal_user";

/// PBKDF2 iterations PostgreSQL uses by default for SCRAM-SHA-256 verifiers.
const SCRAM_ITERATIONS: u32 = 4096;

/// Random salt length in bytes.
const SALT_BYTES: usize = 16;

/// Random bytes behind a generated password.
const PASSWORD_BYTES: usize = 32;

/// Fill `bytes` from the operating system's RNG.
fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    use rand::TryRng as _;

    rand::rngs::SysRng
        .try_fill_bytes(bytes)
        .map_err(|e| io::Error::other(format!("OS random number generator failed: {e}")))
}

/// The shared engine's password: 32 bytes from the OS RNG as URL-safe text.
///
/// `Debug` is redacted so a `{:?}` of a record, a credential pair or an error
/// cannot put it in a log or a doctor report. The buffer is zeroized on drop,
/// so every clone is wiped too.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EnginePassword(String);

impl Zeroize for EnginePassword {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for EnginePassword {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl EnginePassword {
    /// Draw a fresh password from the operating system's RNG.
    ///
    /// # Errors
    /// Returns an error if the OS RNG is unavailable; the daemon then refuses to
    /// start rather than run with a guessable password.
    pub fn generate() -> io::Result<Self> {
        let mut bytes = Zeroizing::new([0_u8; PASSWORD_BYTES]);
        fill_random(bytes.as_mut())?;
        Ok(Self(URL_SAFE_NO_PAD.encode(*bytes)))
    }

    /// Wrap an existing password (a record read from `daemon.json`).
    #[must_use]
    pub fn new(password: impl Into<String>) -> Self {
        Self(password.into())
    }

    /// The password, for building a connection. Never log it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for EnginePassword {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("EnginePassword(<redacted>)")
    }
}

/// What a client needs to connect to the shared engine: the user and password
/// the daemon published in `daemon.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineCredentials {
    /// The `authorized_users` name to connect as.
    pub user: String,
    /// That user's password.
    pub password: EnginePassword,
}

/// The PostgreSQL SCRAM-SHA-256 verifier for `password`, in the form `hyperd`'s
/// `authorized_users` `encrypted_password` expects:
/// `SCRAM-SHA-256$<iterations>:<b64 salt>$<b64 StoredKey>:<b64 ServerKey>`.
///
/// `hyperd scram-sha256-hash` is not used: it reads the password from the
/// terminal and hangs when its input is piped.
#[must_use]
pub fn scram_verifier(password: &str, salt: &[u8]) -> String {
    fn hmac_sha256(key: &[u8], data: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a key of any size");
        mac.update(data);
        Zeroizing::new(mac.finalize().into_bytes().to_vec())
    }

    let mut salted = Zeroizing::new([0_u8; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, SCRAM_ITERATIONS, salted.as_mut());
    let client_key = hmac_sha256(salted.as_ref(), b"Client Key");
    let stored_key = Zeroizing::new(Sha256::digest(client_key.as_slice()).to_vec());
    let server_key = hmac_sha256(salted.as_ref(), b"Server Key");
    format!(
        "SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}",
        BASE64.encode(salt),
        BASE64.encode(stored_key.as_slice()),
        BASE64.encode(server_key.as_slice())
    )
}

/// The `hyperd` settings file that admits [`ENGINE_USER`] with `verifier`.
fn auth_config_json(verifier: &str) -> String {
    serde_json::json!({
        "authorized_users": [{
            "name": ENGINE_USER,
            "superuser": true,
            "authentication": {
                "method": "scram_sha256",
                "encrypted_password": verifier,
            },
        }],
    })
    .to_string()
}

/// Why the engine did not come up the way the daemon requires.
#[derive(Debug, thiserror::Error)]
pub enum EngineAuthError {
    /// The engine let a client in without a password.
    #[error(
        "the shared hyperd engine accepted a connection without a password; refusing to run an \
         unauthenticated engine"
    )]
    AcceptsPasswordless,
    /// The password-less probe failed for a reason other than authentication,
    /// so the engine's behaviour could not be established.
    #[error("could not verify that the shared hyperd engine requires a password: {0}")]
    ProbeInconclusive(String),
    /// The engine rejected the daemon's own password.
    #[error("the shared hyperd engine rejected the daemon's own credentials: {0}")]
    OwnCredentialsRejected(String),
}

/// The engine's credentials and the settings file that installs them.
#[derive(Debug)]
pub struct EngineAuth {
    credentials: EngineCredentials,
    config_path: PathBuf,
    /// Rendered settings file, kept so a deleted file can be restored with the
    /// same verifier (and so the same password keeps working).
    config_contents: String,
}

impl EngineAuth {
    /// Generate a password, derive its verifier and write the settings file to
    /// `<state_dir>/engine/hyperd-auth.json`, owner-only from creation. Call it
    /// before starting `hyperd`.
    ///
    /// # Errors
    /// Returns an error if the OS RNG fails or the file cannot be written
    /// owner-only. The password is never written anywhere else by this call.
    pub fn prepare(state_dir: &Path) -> io::Result<Self> {
        let password = EnginePassword::generate()?;
        let mut salt = [0_u8; SALT_BYTES];
        fill_random(&mut salt)?;
        let config_contents = auth_config_json(&scram_verifier(password.as_str(), &salt));
        Self::install(state_dir, password, config_contents)
    }

    /// [`Self::prepare`] with a caller-supplied settings file instead of the
    /// real one: the seam the tests use to start an engine that does *not*
    /// require the password.
    #[cfg(test)]
    pub(crate) fn prepare_with_config(
        state_dir: &Path,
        config_contents: String,
    ) -> io::Result<Self> {
        Self::install(state_dir, EnginePassword::generate()?, config_contents)
    }

    /// [`Self::prepare`] plus one extra user the engine admits without a
    /// password: lets a test prove the self-check catches an engine that trusts
    /// a user other than the engine user.
    #[cfg(test)]
    pub(crate) fn prepare_with_trusted_extra_user(
        state_dir: &Path,
        extra_user: &str,
    ) -> io::Result<Self> {
        let password = EnginePassword::generate()?;
        let mut salt = [0_u8; SALT_BYTES];
        fill_random(&mut salt)?;
        let mut config: serde_json::Value =
            serde_json::from_str(&auth_config_json(&scram_verifier(password.as_str(), &salt)))
                .expect("auth_config_json is valid JSON");
        config["authorized_users"]
            .as_array_mut()
            .expect("authorized_users is an array")
            .push(serde_json::json!({
                "name": extra_user,
                "superuser": false,
                "authentication": {"method": "trusted"},
            }));
        Self::install(state_dir, password, config.to_string())
    }

    fn install(
        state_dir: &Path,
        password: EnginePassword,
        config_contents: String,
    ) -> io::Result<Self> {
        let dir = state_dir.join("engine");
        super::state_perms::ensure_owner_only_dir(&dir)?;
        let auth = Self {
            credentials: EngineCredentials {
                user: ENGINE_USER.to_string(),
                password,
            },
            config_path: dir.join("hyperd-auth.json"),
            config_contents,
        };
        auth.write_config()?;
        Ok(auth)
    }

    /// The user and password clients connect with.
    #[must_use]
    pub fn credentials(&self) -> &EngineCredentials {
        &self.credentials
    }

    /// The settings file `hyperd` is started with (`--config`).
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Before a supervisor restart of `hyperd`: rewrite the settings file from
    /// the in-memory copy (same verifier, same password, owner-only, atomic), so
    /// a missing, truncated or altered file cannot wedge the restart.
    ///
    /// # Errors
    /// Returns an error if the file cannot be written.
    pub fn ensure_config_file(&self) -> io::Result<()> {
        self.write_config()
    }

    fn write_config(&self) -> io::Result<()> {
        let tmp = self.config_path.with_extension("json.tmp");
        super::state_perms::write_owner_only_atomic(
            &self.config_path,
            &tmp,
            self.config_contents.as_bytes(),
        )
    }

    /// The startup self-check, run against the engine at `endpoint` before the
    /// daemon publishes `daemon.json`: a password-less connection as the engine
    /// user, and one as a random user that is not listed, must each fail with an
    /// authentication error (the engine still gets `hyperd`'s default
    /// `--init-user` with no password, which this proves is not honoured), and a
    /// connection with the password and strict SCRAM must succeed and answer
    /// `SELECT 1`.
    ///
    /// # Errors
    /// [`EngineAuthError::AcceptsPasswordless`] if the engine admits a
    /// password-less client, [`EngineAuthError::ProbeInconclusive`] if that
    /// probe fails for a non-authentication reason, and
    /// [`EngineAuthError::OwnCredentialsRejected`] if the real connection fails.
    pub fn self_check(&self, endpoint: &str) -> Result<(), EngineAuthError> {
        let mut suffix = [0_u8; 8];
        fill_random(&mut suffix)
            .map_err(|e| EngineAuthError::ProbeInconclusive(format!("probe user name: {e}")))?;
        let mut probe_user = String::from("probe_");
        for byte in suffix {
            use std::fmt::Write as _;
            write!(probe_user, "{byte:02x}").expect("writing to a String cannot fail");
        }
        self.self_check_as(endpoint, &probe_user)
    }

    /// [`Self::self_check`] with the unlisted probe user's name supplied, so a
    /// test can aim it at a user it has made the engine trust.
    pub(super) fn self_check_as(
        &self,
        endpoint: &str,
        probe_user: &str,
    ) -> Result<(), EngineAuthError> {
        use hyperdb_api::{ConnectionBuilder, Error};

        for user in [self.credentials.user.as_str(), probe_user] {
            match ConnectionBuilder::new(endpoint).user(user).build() {
                Ok(_) => return Err(EngineAuthError::AcceptsPasswordless),
                Err(Error::Authentication(_)) => {}
                // For a user the settings file does not list, `hyperd` refuses
                // with a server error (SQLSTATE 42501) instead of asking for
                // a password; that is a rejection too.
                Err(Error::Server {
                    sqlstate: Some(state),
                    ..
                }) if state == "42501" => {}
                Err(other) => return Err(EngineAuthError::ProbeInconclusive(other.to_string())),
            }
        }

        let connection = ConnectionBuilder::new(endpoint)
            .user(self.credentials.user.as_str())
            .password(self.credentials.password.as_str())
            .require_scram_sha256(true)
            .build()
            .map_err(|e| EngineAuthError::OwnCredentialsRejected(e.to_string()))?;
        let one: i32 = connection
            .fetch_scalar("SELECT 1")
            .map_err(|e| EngineAuthError::OwnCredentialsRejected(e.to_string()))?;
        if one == 1 {
            Ok(())
        } else {
            Err(EngineAuthError::OwnCredentialsRejected(format!(
                "SELECT 1 returned {one}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known-answer test. The expected string was computed independently of
    /// [`scram_verifier`], with Python's `hashlib`/`hmac`:
    /// `PBKDF2-HMAC-SHA256("pencil", "0123456789abcdef", 4096, 32)`, then
    /// `StoredKey = SHA256(HMAC(salted, "Client Key"))` and
    /// `ServerKey = HMAC(salted, "Server Key")`.
    #[test]
    fn verifier_matches_an_independently_computed_vector() {
        assert_eq!(
            scram_verifier("pencil", b"0123456789abcdef"),
            "SCRAM-SHA-256$4096:MDEyMzQ1Njc4OWFiY2RlZg==$nQpbZ77WudtqufPwikHXGRt6g2QJ4zns8bZLw273DRM=:jn2amWP1q1h+jgjy0YTO14S6/F02SV7taipOeB7ef20="
        );
        // Different salt or password gives a different verifier.
        let base = scram_verifier("pencil", b"0123456789abcdef");
        assert_ne!(base, scram_verifier("pencil", b"fedcba9876543210"));
        assert_ne!(base, scram_verifier("pen", b"0123456789abcdef"));
    }

    /// Drop-wiping is not observable safely, so exercise the `Zeroize` impl
    /// that `Drop` calls: the buffer is emptied, and `Debug` stays redacted.
    #[test]
    fn zeroize_wipes_the_password_and_debug_stays_redacted() {
        let mut password = EnginePassword::new("hunter2-secret");
        let clone = password.clone();
        assert_eq!(format!("{password:?}"), "EnginePassword(<redacted>)");
        password.zeroize();
        assert_eq!(password.as_str(), "");
        assert_eq!(format!("{password:?}"), "EnginePassword(<redacted>)");
        // A clone is an independent buffer, unaffected by wiping the original.
        assert_eq!(clone.as_str(), "hunter2-secret");
    }

    #[test]
    fn generated_passwords_are_distinct_url_safe_and_redacted() {
        let a = EnginePassword::generate().unwrap();
        let b = EnginePassword::generate().unwrap();
        assert_ne!(a, b);
        // 32 bytes, unpadded URL-safe base64.
        assert_eq!(a.as_str().len(), 43);
        assert!(
            a.as_str()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert!(!format!("{a:?}").contains(a.as_str()));
        let credentials = EngineCredentials {
            user: ENGINE_USER.to_string(),
            password: a.clone(),
        };
        assert!(!format!("{credentials:?}").contains(a.as_str()));
    }

    #[test]
    fn restoring_the_config_rewrites_a_truncated_file_owner_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = EngineAuth::prepare(tmp.path()).unwrap();
        let original = std::fs::read_to_string(auth.config_path()).unwrap();
        assert_ne!(original, "");

        std::fs::write(auth.config_path(), "").unwrap();
        auth.ensure_config_file().unwrap();
        assert_eq!(
            std::fs::read_to_string(auth.config_path()).unwrap(),
            original
        );

        std::fs::write(auth.config_path(), "{\"authorized_users\": []}").unwrap();
        auth.ensure_config_file().unwrap();
        assert_eq!(
            std::fs::read_to_string(auth.config_path()).unwrap(),
            original
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(auth.config_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn config_json_matches_the_design() {
        let value: serde_json::Value =
            serde_json::from_str(&auth_config_json("SCRAM-SHA-256$4096:s$k:v")).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"authorized_users": [{
                "name": "tableau_internal_user",
                "superuser": true,
                "authentication": {
                    "method": "scram_sha256",
                    "encrypted_password": "SCRAM-SHA-256$4096:s$k:v",
                },
            }]})
        );
    }
}
