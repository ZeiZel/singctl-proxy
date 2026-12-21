# singctl-update (`singctl-update` crate)

Consent-based, signed self-updater for the Rust `singctl` delivery (targets
macOS `.app` bundles and Linux single binaries; Rust 2024, crate version
`1.18.0-dev.0` placeholder). This is a standalone Cargo package — do **not**
add a `[workspace]` section. Build/test with `CARGO_BUILD_JOBS=3` and the
crate-local `target/` directory.

The crate does not provide a second executable. The root `rust/` package
(`singctl`) owns the single binary and calls:

```rust
singctl_update::run(&args) // args exclude the leading "update"; returns exit code
```

for `singctl update ...`. `run` uses production trust settings only: the
Ed25519 public key embedded at build time, fixed GitHub endpoints, Mozilla
webpki roots, and the current executable/app bundle as installation target.
Runtime environment variables cannot replace the trusted key, endpoints or
update URLs; `SINGCTL_CONFIG_DIR` / `HOME` only select the state directory.

## Shared CLI contract

```
singctl update check [--auto] [--json]
singctl update install --confirm TOKEN [--json]   # explicit click only
singctl update later TOKEN [--json]               # defer 24h
singctl update skip TOKEN [--json]                # skip this release
```

`--json` prints one JSON object to stdout:

* check: `{status, version, current, size, notes, url, token, message}` where
  `status` is `available|current|deferred|error`.
* install: `{status, message}` where `status` is `installed|deferred|error`
  (install returns `installed` or `error`).
* later/skip: `{status, message}` with `deferred` on success, `error` otherwise.
* Exit codes: `0` for `available/current/deferred/installed`, `1` for `error`,
  `2` for invalid CLI arguments.

`token` is a nonsecret SHA-256 digest (`u1-<64 hex>`) binding product, version,
target OS/arch/kind, filename, size and package SHA-256. `check` never
downloads the package; only metadata (release JSON + small signed manifest) is
fetched. `install` requires a persisted pending offer whose token equals
`--confirm`, revalidates the latest GitHub release, signed manifest, expiry and
version freshness, and re-fetches the manifest; any change of version,
platform or package hash requires a new confirmation.

Auto checks: one check after launch (fresh state has no schedule), then every
24 hours with a random shift of ±30 minutes. The service/worker calls
`check --auto --json` at startup and periodically; it never calls `install`.
Manual checks bypass throttling, backoff, deferral and skip (re-showing a
skipped release and lifting that version's skip marker). `later` defers for
24 h; `skip` suppresses that version for auto checks only. A failed network
request is reported as `error`, never as `current`. HTTP 403/429 with
`Retry-After` or `x-ratelimit-reset` persists `backoff_until`; auto checks
return `deferred` while backed off. 5xx/transient errors use bounded retries
(initial + 2 by default).

State lives under `$SINGCTL_CONFIG_DIR` (default `~/.config/singctl`):

* `update/update-state.json` (0600, atomic replace) — cached release/ETag,
  latest verified offer, last/next auto check, deferral, skipped version,
  rate-limit backoff.
* `update/lock` (0600, `flock`) — exclusive lock for checks, install,
  later/skip and crash recovery. Concurrent checks get `deferred` (auto) or an
  error (manual/install).
* `update/operation.json` — durable install journal used for automatic
  rollback/recovery after an interruption.

`update/` is forced to 0700; state/journal/temp files are 0600; symlinked
state/operation paths, wrong-owner files and group/world-writable state
directories are refused. Corrupt state is reported with its path and preserved.

### GUI / service integration API

In addition to the CLI bridge:

```rust
let reply: singctl_update::CheckReply = singctl_update::check(RuntimeOptions::production(), false);
let reply: singctl_update::ActionResult = singctl_update::install(opts, &token);
let reply = singctl_update::later(opts, &token);
let reply = singctl_update::skip(opts, &token);
```

`RunOptions::production()` can be cloned and given a `progress` callback
(`UpdateProgress { stage, message, downloaded, total }`) and a `cancel`
(`Arc<AtomicBool>` via `new_cancel_flag()`). Cancellation is honoured during
download and before replacement, never after the replacement begins. The
service should call `check(..., true)` (or `update check --auto --json`) at
startup and periodically; the GUI calls `check(..., false)` for "Check now"
and `install` only from the main update button. The persisted offer is
returned from cached auto checks so a headless service can save it and the GUI
can present it at next open. Closing the dialog / Esc calls `later`; "Skip
version" calls `skip`.

## Trust and update source

1. GitHub stable release: `GET
   https://api.github.com/repos/ZeiZel/singctl-proxy/releases/latest` over real
   HTTPS (rustls + webpki roots). Supports ETag/304 (cached release metadata),
   timeouts, redirects only to allowlisted GitHub hosts, response size limits,
   bounded retries, HTTP-date/seconds `Retry-After`, `x-ratelimit-reset`,
   drafts/prereleases ignored, optional leading `v`/`V` normalized SemVer,
   same/older versions ignored. Network failures are errors, not "current".
2. Signed manifest attached to the same GitHub release as
   `singctl-update-manifest.json`. The envelope carries the exact base64 raw
   manifest bytes and an Ed25519 signature over those exact bytes:
   ```json
   {
     "format": 1, "algorithm": "ed25519", "key_id": "<sha256(pubkey)>",
     "manifest": "<base64 raw manifest bytes>", "signature": "<base64 64-byte sig>"
   }
   ```
   Manifest schema (`deny_unknown_fields`):
   ```json
   {
     "format": 1, "product": "singctl", "version": "1.18.0",
     "issued_at": "2026-12-21T00:00:00Z",
     "expires_at": "2027-01-20T00:00:00Z",
     "artifacts": [{
       "os": "linux", "arch": "x86_64", "kind": "linux-binary",
       "filename": "singctl-1.18.0-linux-x86_64",
       "size": 1234567, "sha256": "<64 lowercase hex>"
     }]
   }
   ```
   Allowed targets: `macos/aarch64|x86_64/macos-app` (zip containing one
   top-level `Singctl.app`) and `linux/aarch64|x86_64/linux-binary` (raw
   executable). Exactly one artifact must match the host target. `key_id` must
   equal the compiled-in key fingerprint; expired manifests are rejected.
   Package URL is **derived** from the GitHub release asset list by matching
   `filename` (and size); the manifest never supplies a URL, and redirects are
   re-validated against the HTTPS host allowlist. This binds metadata, hash
   and package to one release and blocks source/path substitution, downgrade
   and same/older versions. Releases without a signed manifest fail with a
   specific error and are never auto-installed.
3. Package download: HTTPS, redirects allowlisted, hard size limit equal to the
   signed size, SHA-256 verified before any extraction or execution. Release
   notes are display-only text (control characters stripped, capped).
4. Staging on the same filesystem as the target in a private 0700
   `.singctl-update-op-*` directory. Free-space probe, exclusive lock, target
   ownership/permission checks, whole-unit replacement (`.app` bundle rename or
   atomic Linux binary rename with a same-filesystem backup hardlink), previous
   permissions preserved, backup deleted only after verification succeeds.
5. macOS: real verifier runs `codesign --verify --deep --strict`,
   `codesign -d --verbose=4` (Developer ID Application, TeamIdentifier,
   Identifier) and `spctl --assess --type execute` (no Gatekeeper bypass, no
   xattr/quarantine stripping). The installed bundle must already verify; the
   staged bundle must be signed by Developer ID with the **same Team ID and
   bundle identifier** as the installed bundle, its `Info.plist`
   `CFBundleShortVersionString` must match the manifest, and its executable
   must report that version to `--version`. Symlinks/special files/traversal
   entries in the zip are rejected; bundle is replaced as a whole.
6. Linux: refuses package-manager prefixes (`/usr`, `/opt`, `/snap`, `/nix`,
   `/var/lib`, `/etc`, ...), root/foreign-owned files, non-user-owned install
   directories, non-writable directories, setuid/setgid targets, symlinks and
   non-executable targets. User-owned installs are updated in place; otherwise
   the CLI explains to use the package manager.
7. Service preservation: before replacing, the updater snapshots
   `profile.txt`, `subscriptions.json`, `firewall.json`, `sysproxy.ini`,
   `vpn-fail-closed`, `autostart-mode.txt`, `intro-shown` (private 0600 backup;
   contents are never logged or put in the journal) and queries existing
   1.17-compatible `$SINGCTL_CONFIG_DIR/control.sock` via `STATUS` (owner-checked
   Unix socket). If running, it sends `STOP`, waits for socket/process exit,
   replaces, verifies the new binary, starts the installed binary with
   `--daemon` (same executable, `SINGCTL_CONFIG_DIR` env only, no keys in argv),
   waits for `STATUS`, and restores the previous `off|proxy|vpn` mode with
   `MODE`, verifying the reply. If the service was stopped before update it
   stays stopped. Any failure after replacement stops the new service, restores
   the previous unit, config snapshot and service (if previously running) and
   reports either `previous version X restored` or an explicit
   `rollback failed ... backup preserved at ...`. Crash/interruption is
   recovered from `update/operation.json` on the next update invocation.

## Production key configuration (build time)

Production builds must embed the publisher's Ed25519 public key at compile
time; there is no runtime override. If it is missing or invalid, `check` and
`install` fail closed with a specific "no trusted update public key is
configured in this build" / "automatic updates are unavailable" error.

```sh
export SINGCTL_UPDATE_PUBLIC_KEY='<base64 of 32 raw Ed25519 public key bytes>'
# Optional release version label; defaults to CARGO_PKG_VERSION (1.18.0-dev.0 placeholder)
export SINGCTL_VERSION='1.18.0'
CARGO_BUILD_JOBS=3 cargo build --release -p singctl-update
```

Do not commit private keys. Only the public key is embedded.

## Operator manifest generation and signing

Publisher tooling is provided as an example (not part of the `singctl`
executable):

```sh
cd rust/update
# 1. Generate an offline Ed25519 key once; move private key to secure storage.
CARGO_BUILD_JOBS=3 cargo run --example sign_manifest -- keygen \
  --private-key /path/to/private/singctl-update.key
# prints public_key_base64=... and key_id=...
# 2. Build release artifacts and compute sizes/hashes (example Linux/macOS).
sha256sum dist/singctl-1.18.0-linux-x86_64
# For macOS, zip a signed Singctl.app: (cd dist && ditto -c -k --keepParent Singctl.app singctl-1.18.0-macos-aarch64.zip)
# 3. Write manifest.json:
cat > manifest.json <<'JSON'
{
  "format": 1,
  "product": "singctl",
  "version": "1.18.0",
  "issued_at": "2026-12-21T00:00:00Z",
  "expires_at": "2027-01-20T00:00:00Z",
  "artifacts": [
    {"os":"linux","arch":"x86_64","kind":"linux-binary","filename":"singctl-1.18.0-linux-x86_64","size":0,"sha256":"..."},
    {"os":"macos","arch":"aarch64","kind":"macos-app","filename":"singctl-1.18.0-macos-aarch64.zip","size":0,"sha256":"..."}
  ]
}
JSON
# 4. Sign the exact manifest bytes into an envelope.
CARGO_BUILD_JOBS=3 cargo run --example sign_manifest -- sign \
  --key /path/to/private/singctl-update.key --manifest manifest.json \
  --out dist/singctl-update-manifest.json
# 5. Verify before upload.
CARGO_BUILD_JOBS=3 cargo run --example sign_manifest -- verify \
  --public-key "$SINGCTL_UPDATE_PUBLIC_KEY" --envelope dist/singctl-update-manifest.json
```

Attach the envelope as release asset `singctl-update-manifest.json` and each
package with the exact filename/size/hash from the manifest to the GitHub
release tagged `v1.18.0` (or `1.18.0`). The updater derives package URLs from
those GitHub release assets. No release is performed by the crate, and no
real keys are included.

## Tests

All tests use only isolated temporary directories, synthetic data, a temporary
Ed25519 key, synthetic `singctl` helper binaries compiled with `rustc`, and a
localhost TLS mock GitHub server with a temporary CA. No real config, keys,
running `singctl`, network services or installations are touched.

```sh
cd rust/update
CARGO_BUILD_JOBS=3 cargo fmt --check
CARGO_BUILD_JOBS=3 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=3 cargo test -- --test-threads=3
```

Coverage includes: no package download before consent; token binding on
version/platform/hash change; JSON reply shapes; 200/304/403/429/500/503,
Retry-After, x-ratelimit-reset, bounded retries, offline errors, redirects
(allowed and disallowed hosts), chunked download, truncated/corrupted package,
insufficient space, cancellation, concurrent lock; bad signature, wrong key,
expired manifest, missing manifest, version/target mismatch; successful Linux
binary replacement; running service stop/restart/mode restore; previously
stopped service stays stopped; startup/status/mode failure rollback restoring
binary, config and service; simulated crash recovery from journal; later,
skip, manual override, auto throttling/ETag; macOS whole-bundle replacement,
wrong Team ID/bundle ID/version/unsigned bundle, symlink/traversal archive
rejection, zip-bomb/size limit, real verifier rejection of unsigned bundle;
codesign output parsing; Linux ownership/package-manager refusal; archive
CVE-style path checks; private/atomic state files and symlink/corruption
handling.

## Remaining gaps / not exercised here

* Real Developer ID/notarized/Gatekeeper acceptance of a production-signed
  macOS bundle is not exercised in isolated tests (it would require real
  signing material/network); tests inject a synthetic bundle signature
  verifier and separately verify that the real verifier rejects unsigned
  bundles and that codesign parsing enforces Developer ID/Team ID/identifier.
  The `codesign`/`spctl` production path must be validated on a test release
  signed with a temporary/real Developer ID before shipping.
* Linux systemd `.desktop`/unit installation and system-wide package-manager
  integration are outside this crate; updater intentionally refuses
  package-manager locations. Linux flow is tested on macOS via the target
  override against real helper executables; a native Linux build/VM run is
  still required for acceptance.
* No real GitHub network call is made in tests (loopback HTTPS mock only).
* Windows is unsupported (targets are macOS and Linux only).
* Release-signing secrets, GitHub release publishing and any real installation
  are intentionally out of scope; no root/GUI elevation flow exists.
