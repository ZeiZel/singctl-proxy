# SingctlPreview

`SingctlPreview` is a deterministic command-line renderer for visual QA and
local semantic checks. It compiles the real SwiftUI `App` sources with
`SCREENSHOT_HARNESS`, which omits the shipping app entry point. All data comes
from fixed in-memory fixtures (`DemoBackend`, a fixture `ControlClient`, and
fixed `InstalledApps`), and the preview preference singleton uses its own
suite. It never constructs `DaemonBackend`, opens a control socket, reads log
files or OSLogStore, enumerates real applications, touches proxy settings,
starts the daemon, or reads production defaults.

From `macos/Singctl` on macOS (temporary, isolated derived data — no signing):

```sh
xcodegen generate
DERIVED=$(mktemp -d "${TMPDIR:-/tmp}/singctl-preview.XXXXXX")
xcodebuild -project Singctl.xcodeproj -scheme SingctlPreview -configuration Debug -derivedDataPath "$DERIVED" CODE_SIGNING_ALLOWED=NO build -quiet
"$DERIVED/Build/Products/Debug/SingctlPreview" --screen dashboard --output "$DERIVED/singctl-dashboard.png"
```

`--screen` supports all nine screens (`dashboard`, `proxies`, `routing`,
`sysproxy` / `system-proxy`, `connections`, `apps`, `keys`, `logs`, `settings`)
plus `tray` for the real menu-bar popover content with full-width action
buttons. Pass `--appearance light` for Light captures or `--width narrow` for
the compact layout. The default and README hero appearance is Dark; System is
the default theme preference so `--appearance` stays in control.

Local semantic checks (no screen capture, all against in-memory fixtures;
run in the same shell so `DERIVED` still points at the temp build directory):

```sh
"$DERIVED/Build/Products/Debug/SingctlPreview" --proxies-checks
"$DERIVED/Build/Products/Debug/SingctlPreview" --tray-checks
"$DERIVED/Build/Products/Debug/SingctlPreview" --mode-switch-checks
"$DERIVED/Build/Products/Debug/SingctlPreview" --energy-checks
"$DERIVED/Build/Products/Debug/SingctlPreview" --theme-checks
"$DERIVED/Build/Products/Debug/SingctlPreview" --screen-checks
```

- `--proxies-checks` runs synthetic failover-group regressions: additive
  `warning` JSON decoding (with legacy payloads and warned automatic
  selection), stale poll results during and after a pin, selection-error
  preservation, Auto-off pinning the effective node, warned automatic
  selection keeping Auto on and exposing the new effective node/tag without
  any poll mutation, a single-member `available == false` warning, and
  hosted window frame stability while switching tabs and resizing at ordinary
  (`1120x760`) and compact (`720x680`) sizes with 12 and 80 nodes, long
  names/diagnostics, pinned badges, and a long warning. It also checks the
  Proxies screen alone at a tight `720x520` viewport; the compact-height
  window check stays at `720x680` because the shared sidebar has a
  pre-existing 671 pt minimum. All backend/control interactions are local
  suspended/returned fixtures; no socket, daemon, network, or real profile is
  touched.
- `--tray-checks` focuses the real `MenuBarContentView` in running and offline
  installed states and checks that Open window, Stop daemon and Start daemon
  fill the 208 pt popover content width (16 pt side padding), including the
  drawn background and border, in normal/loading/disabled states. It also
  clicks both far edges of Stop daemon in an off-screen fixture window to prove
  the entire styled width is hit-testable, and confirms a regular `AppButton`
  without `fullWidth` keeps its compact intrinsic width.
- `--mode-switch-checks` focuses the real Dashboard mode selector in a hidden
  window and checks the first switch, repeated input, rejection, rollback,
  transitioning presentation, acknowledgement publication, and the
  unavailable/stale presentation after going offline from a last-active mode.
- `--energy-checks` checks hidden-window polling gating, publication before a
  suspended latency request, zero-rate samples, console retention/draining,
  and daemon restart handling.
- `--theme-checks` checks System/Light/Dark persistence in a disposable suite,
  invalid-value fallback, and that the fixture never writes production
  defaults.
- `--screen-checks` lays out all nine screens with the capture fixtures and
  verifies their fixture loads complete without opening a visible window or
  capturing the screen.

Developer ID build check (again unsigned and with isolated derived data):

```sh
xcodegen generate
DERIVED=$(mktemp -d "${TMPDIR:-/tmp}/singctl-dev.XXXXXX")
xcodebuild -project Singctl.xcodeproj -scheme Singctl -configuration Debug \
  -derivedDataPath "$DERIVED" CODE_SIGNING_ALLOWED=NO build -quiet
```

The control-client lifecycle fixture is a separate Foundation-only executable;
it injects endpoint discovery and transport and never opens a socket:

```sh
/Library/Developer/CommandLineTools/usr/bin/swiftc -sdk /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk \
  -target arm64-apple-macos26 -D CONTROL_CLIENT_FIXTURE \
  App/Core/Models.swift App/Core/InstanceDiscovery.swift App/Core/ControlClient.swift App/Core/DaemonLauncher.swift \
  PreviewHarness/ControlClientFixture.swift -o /tmp/control-client-fixture
/tmp/control-client-fixture
```

Window captures use `screencapture -l <fixture-window-id>` after the fixture
has loaded. If macOS denies capture, grant Screen Recording permission to the
terminal or Xcode process running the fixture.
