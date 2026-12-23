# singctl-ui (GPUI desktop client)

Rust edition 2024 library crate for the Singctl desktop window, version
`1.18.0-dev.0`. It is a standalone Cargo package (no `[workspace]`) and is
invoked from the `singctl` binary:

```rust
// inside the singctl binary when the user runs `singctl gui`
singctl_ui::run();
```

The public contract is `singctl_ui::run()` plus `SINGCTL_CONFIG_DIR`. No legacy
GUI sidecar, TUI, web view or shell is required.

## Implemented behaviour

- Eight Russian-language screens in the 1.17 navigation order: Обзор, Прокси,
  Системный прокси, Соединения, Приложения, Ключи, Журнал, Настройки.
- Text rendering uses GPUI's real platform text systems (the `font-kit`
  feature of `gpui_platform` is enabled so macOS is not built with
  `NoopTextSystem`). UI and monospace fonts carry explicit Cyrillic-capable
  fallback families (`DejaVu Sans`/`Noto Sans` and `DejaVu Sans Mono`/
  `Noto Sans Mono`/`Liberation Mono`), with Linux primaries that exist on
  typical distributions instead of macOS-only Menlo.
- Light, dark and system themes using the specified palette tokens; chrome
  opacity 80–100% (default 92%); tables, text, focus rings and dialogs stay
  opaque. On macOS the accessibility “Reduce transparency” preference is
  probed; on Wayland translucency is allowed, while X11/unknown compositors
  fall back to a solid background. `SINGCTL_UI_SOLID=1` forces solid mode.
- Responsive layout: full 208 px sidebar at ≥ 960 px, icon sidebar with
  tooltips at 760–959 px, wrapping summary cards on narrow windows, default
  1080 × 720 logical px.
- Control socket calls run only on worker threads. The UI timer drains results
  and polls status, active-screen data, connections, logs and update checks.
  Hidden windows poll status less frequently and pause telemetry.
- Startup and read-only polling never start a missing daemon. When an explicit
  control action is requested and the socket is definitively absent, the worker
  starts `<current_exe> --daemon` (no secrets in argv, explicit
  `SINGCTL_CONFIG_DIR`, process group detached), waits for STATUS, and retries
  the action once. A process-local launch lock plus a socket re-check prevents
  duplicate starts; a live or ambiguous socket never triggers a start. Failures
  return the concrete exit code/error instead of a fake success.
- All 1.17 control verbs needed by the screens are exposed through
  `src/control.rs`: service, profiles/subscriptions, proxies, system proxy,
  processes/apps, connections and firewall.
- Native application menus (`gpui::App::set_menus`) and native tray menu
  (macOS `NSStatusItem` / Linux StatusNotifier via `tray-icon` with `ksni`,
  no GTK dependency). Closing the window keeps the app and tray alive when a
  tray exists; without a tray, closing quits the UI while the service keeps
  running. Re-running `singctl gui` reconnects.
- Update consent dialog (400 px modal) with safe default focus on «Позже»:
  `update check [--auto] --json`, `update install --confirm TOKEN --json`,
  `update later TOKEN --json`, `update skip TOKEN --json`. The same executable
  is resolved via `std::env::current_exe()` and launched from a worker thread.
  CLI helper calls run in a dedicated process group with non-blocking bounded
  stdout/stderr reads; timeout cleanup and normal-exit cleanup kill only that
  helper process group, so inherited pipes from surviving children cannot
  extend the strict timeout. Available offers are de-duplicated by
  token/version/size/url; changed offers reset confirmation.
- Confirmed installation captures and verifies the installed GUI executable
  **before** replacement (canonical path; Linux `" (deleted)"` procfs suffix is
  stripped), runs the updater, then re-verifies the replaced executable (regular,
  non-empty, executable, not a symlink) and spawns `<verified-path> gui` in a
  detached process group with `SINGCTL_CONFIG_DIR` and no secrets in argv. The
  old GUI quits only after that spawn succeeds. Install failures, postponed or
  skipped prompts, preview mode, or post-install verification/spawn failures
  never close the old GUI; the latter show an `InstalledNotRestarted` warning
  instead of a retry-install button. Daemon state is not modified by the UI:
  the updater preserves running/stopped state and the old GUI only exits.
- Confirmed installation uses the direct `singctl-update` production API from
  a worker thread (`RuntimeOptions::production()` plus only `progress` and
  `cancel`), while check/later/skip keep the shared CLI bridge and synthetic
  mocks can inject a CLI or fake installer. Progress events are copied into a
  bounded queue drained by the UI tick (raw updater text is not forwarded);
  the 400 px popup shows localized Russian stage labels, numeric download
  progress/bar and real pre-replacement cancellation. Cancel is disabled once
  the updater enters replacement/verification/restart stages; success, clean
  cancellation, late-cancel success and rollback failures are reported
  distinctly. Consent places the primary action on its own row with «Позже»
  and «Пропустить версию» on the second row, with keyboard focus preserved.
- Modals are single-instance: an update offer arriving while a confirm/rename
  modal is open is queued and promoted only after that modal closes; manual
  checks still return postponed offers. Synchronous dialogs restore focus to
  their invoker; an asynchronous manual-check prompt keeps the invoking focus
  until it closes or is dismissed. Closing the window or quitting the app is
  blocked while installation is in flight so the relaunch cannot be lost.
- Secrets are masked by default (stored keys and subscription URLs), share
  links/WireGuard configuration inputs are masked, log lines are redacted
  before display/copy, and no keys are passed on process arguments or logged.
- UI preferences live in `<SINGCTL_CONFIG_DIR>/ui-prefs.json` (0600, atomic
  temp-file rename, symlink refusal). Preview mode (`SINGCTL_UI_PREVIEW=1`)
  uses only deterministic in-memory data: no control socket, no config/prefs
  files, no updater/daemon/browser subprocesses, no macOS `defaults` probe and
  no native tray creation; all mutating preview actions fail explicitly.

## Files

- `src/lib.rs` — public `run()` and version.
- `src/gpui_app.rs` — GPUI application shell, actions, keyboard, worker
  polling, tray/menu coordination, dialog focus handling.
- `src/views.rs` — eight screens and dialog layout.
- `src/input.rs` — IME-aware single-line input and multiline editor.
- `src/model.rs` — pure state machine, validation, formatting and update
  consent rules (tested without a display).
- `src/backend.rs` — backend trait, real control/update service, worker pool,
  preview backend, fail-closed unavailable backend.
- `src/control.rs` — 1.17 Unix-socket protocol, bounded replies, log-tail
  safety and redaction.
- `src/update.rs` — current-executable update CLI bridge, JSON parsing, verified
  relaunch target capture/spawn and timeouts.
- `src/types.rs` — wire payload types.
- `src/theme.rs` — palette, contrast and opacity resolution.
- `src/prefs.rs` — UI preference persistence and config-dir resolution.
- `src/tray.rs` — native tray/menu.
- `vendor/gpui`, `vendor/gpui-macros` — crates.io `gpui 0.3.0` and
  `gpui-macros 0.3.0` with minimal Rust 1.99 build-compatibility patches (see
  below).

## Vendored sources

Only two upstream crates are vendored, both unchanged crates.io `0.3.0` except
for the compatibility edits below:

- `vendor/gpui` — upstream `gpui 0.3.0` (Apache-2.0). `src/app.rs` replaces the
  unstable `std::mem::DropGuard` used by `GpuiBorrow` with an equivalent local
  `LocalDropGuard` implementing `Drop`, `Deref` and `DerefMut`. No other source
  changes. Examples/tests/test fonts were omitted.
- `vendor/gpui-macros` — upstream `gpui-macros 0.3.0` (Apache-2.0).
  `src/derive_inspector_reflection.rs` replaces `str::trim_prefix(' ')` with the
  stable equivalent `strip_prefix(' ').unwrap_or(&line)`.

These avoid requiring Rust 1.100 (`DropGuard`/`trim_prefix`) on the Rust 1.99.1
toolchain. The root `rust/Cargo.toml` already contains the matching
`[patch.crates-io]` entries for both paths, and this crate's standalone
manifest carries the same entries for crate-local builds/tests.

## Isolated preview (safe, no sockets/network/real config)

```bash
cd rust/ui
CARGO_BUILD_JOBS=3 cargo run --example preview
# or for visual acceptance with a chosen screen/theme:
SINGCTL_PREVIEW_SCREEN=dashboard SINGCTL_PREVIEW_THEME=dark cargo run --example preview
SINGCTL_PREVIEW_SCREEN=update SINGCTL_PREVIEW_THEME=light cargo run --example preview
```

`examples/preview.rs` sets `SINGCTL_UI_PREVIEW=1` before GPUI starts. That
backend returns deterministic synthetic data only and displays a permanent
«ПРЕДПРОСМОТР · ДЕМО-ДАННЫЕ» banner. Preview-only launch overrides are honored
**only** when `SINGCTL_UI_PREVIEW=1`; outside preview they are ignored:

* `SINGCTL_PREVIEW_SCREEN=dashboard|overview|proxies|sysproxy|system-proxy|connections|apps|keys|logs|settings|update`
  selects the initial screen (`update` selects Settings and immediately opens
  the real consent popup backed by the synthetic preview offer).
* `SINGCTL_PREVIEW_THEME=dark|light` selects the preview theme; invalid/missing
  values keep the system theme.

Mutating actions return an explicit preview-denied error, never a fake success;
the direct updater, daemon, browser opener, control socket, network and real
config files are never touched by preview. The preview was compiled (debug and
release) but **not launched** during the isolated implementation run in
accordance with the “no live launches” rule.

For integration screenshots in a disposable environment, the same variable
can be set on a real binary before `singctl gui`:

```bash
SINGCTL_UI_PREVIEW=1 SINGCTL_CONFIG_DIR=/tmp/singctl-ui-preview singctl gui
```

## Verification performed (macOS arm64, Rust 1.99.1)

```bash
cd rust/ui
CARGO_BUILD_JOBS=3 cargo fmt -- --check
CARGO_BUILD_JOBS=3 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=3 cargo test --lib
CARGO_BUILD_JOBS=3 cargo build --example preview
CARGO_BUILD_JOBS=3 cargo build --release --example preview
```

The unit suite uses only temp directories, synthetic payloads, loopback Unix
socket fakes and synthetic shell helpers for the update CLI, fake daemon and
fake relaunched GUI (no real GUI, service, updater, network or user directory
is invoked). Current suite: 79 tests covering state/actions, preview screen/
theme/consent overrides (and ignoring them outside preview), launch-error
diagnostic bounds, font fallback lists, update JSON cross-boundary parsing,
update-helper process-group cleanup with surviving children and strict
timeouts, direct progress/cancel (safe cancellation, unsafe-stage cancel
disabled/late flag ignored, localized outcomes, rollback-error classification),
relaunch success/failure/postpone/preview paths, Linux deleted-path
normalization, consent/modal/focus policy, on-demand daemon start
(single/concurrent/read-only non-start/failure) and secret redaction.

## Known gaps / not verified here

- Linux (`x86_64`/`aarch64`) was not compiled or launched in this macOS-only
  environment; Wayland/X11 features and the `ksni` tray backend are enabled,
  but Linux system libraries, tray hosts and runtime behaviour still need a
  Linux runner.
- No live GUI, tray, screenshot, assistive-technology or real control-socket
  launch was performed (explicitly forbidden in this task). State/action tests
  cover logic; visual screenshot acceptance, keyboard/focus behaviour under a
  real event loop and native tray clicks still need the acceptance harness.
- Cancellation is intentionally available only before replacement; once the
  updater enters `replacing`/verification/restart the control is disabled and
  late requests are reported as outrun rather than cancelling. Synthetic CLI
  helper installs have no progress/cancel API and show an indeterminate phase;
  production confirmed installs use the direct `singctl-update` API.
- Chromium-style Linux X11 compositor detection is intentionally conservative
  (solid fallback on X11, translucent on Wayland).
- A second `singctl gui` launch while the window is hidden relies on the
  service/CLI launcher to raise the existing window; the UI exposes tray/menu
  «Открыть Singctl» and keeps state for reopening.
