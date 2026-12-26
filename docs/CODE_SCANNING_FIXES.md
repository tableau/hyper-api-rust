# Code Scanning Alerts — Resolution Notes

Resolved all 25 GitHub CodeQL code scanning alerts in a single commit
plus API dismissals (2026-06-15).

## Workflow Permissions (14 alerts)

**Rule:** `actions/missing-workflow-permissions`

All four workflow files (`ci.yml`, `release.yml`, `npm-build-publish.yml`,
`verify-hyperd-pin.yml`) lacked an explicit `permissions:` block, causing
GitHub to grant the default (overly broad) token permissions.

**Fix:** Added `permissions: { contents: read }` at the workflow level in
each file. This is the minimal set — all jobs only checkout code, run
builds/tests, or poll the check-runs API (which `contents: read` covers).

## Path Injection & Rate Limiting (6 alerts)

**Rules:** `js/path-injection`, `js/missing-rate-limiting`

The `hyper-explorer` example server (`hyperdb-api-node/examples/`) accepts
user-supplied filesystem paths in its `/api/browse` and `/api/generate`
endpoints. CodeQL flags this as path injection.

**Verdict:** By design. hyper-explorer is a localhost-only development tool
whose entire purpose is letting users browse and create `.hyper` files
anywhere on their machine. Rate limiting is similarly irrelevant for a
local tool.

**Fix:** Added `// lgtm[js/path-injection]` and
`// lgtm[js/missing-rate-limiting]` suppression comments with explanatory
notes on the flagged lines.

## Hard-coded Cryptographic Values (5 alerts)

**Rule:** `rust/hard-coded-cryptographic-value`

All five alerts pointed to `#[cfg(test)]` modules containing test fixtures:

- `auth.rs` — MD5 password test vector from PostgreSQL docs
- `config.rs` — builder test with `"mypass"` literal
- `connection.rs` — test mock construction
- `pool.rs` — pool config builder test with `"pass"` literal

**Verdict:** False positive. These are test inputs, not secrets.

**Fix:** Dismissed via the GitHub code-scanning API with reason
`"used in tests"`.

## Policy for credential-looking test fixtures (2026-12)

CodeQL's `rust/hard-coded-cryptographic-value` and `rust/cleartext-logging`
fire on every deliberately fake credential in a test (`"not-a-real-password"`
fed to a SCRAM or JWT helper), and on a test that holds a password only to
assert it is redacted. Dismissing them one at a time never ended, because each
new test literal raised a new alert.

CodeQL now runs as an advanced setup
([`.github/workflows/codeql.yml`](../.github/workflows/codeql.yml)) because
GitHub's default setup cannot exclude paths. The configuration in
[`.github/codeql/codeql-config.yml`](../.github/codeql/codeql-config.yml)
excludes `**/tests/**` and `**/benches/**`; code under `src/` is still scanned
in full.

**Convention:** put a credential-looking fixture in a crate's `tests/`
directory (or `benches/`), not in an inline `#[cfg(test)] mod tests` inside
`src/`. A path filter cannot see into an inline module, so a fixture there is
still flagged and has to be dismissed by hand as "used in tests" (or
"false positive", with a comment saying why).

Two alerts in `src/` are genuine false positives rather than test fixtures:
`engine_auth.rs` allocates a zeroed salt buffer that `fill_random` overwrites
before it is used, and CodeQL does not model the overwrite. They are dismissed
as false positives rather than contorting production crypto code to satisfy the
scanner.
