# SingctlPreview

`SingctlPreview` is a deterministic command-line renderer for visual QA and
local semantic checks. It compiles the real SwiftUI `App` sources with
`SCREENSHOT_HARNESS`, which omits the shipping app entry point. All data comes
from fixed in-memory fixtures (`DemoBackend`, a fixture `ControlClient`, and
fixed `InstalledApps`), and the preview preference singleton uses its own
suite. It never constructs `DaemonBackend`, opens a control socket, reads log
files or OSLogStore, enumerates real applications, touches proxy settings,
starts the daemon, or reads production defaults.

From `macos/Singctl` on macOS:

```sh
xcodegen generate
xcodebuild -project Singctl.xcodeproj -scheme SingctlPreview -configuration Debug -derivedDataPath "$PWD/build" CODE_SIGNING_ALLOWED=NO build -quiet
./build/Build/Products/Debug/SingctlPreview --screen dashboard --output /tmp/singctl-dashboard.png
```

`--screen` supports all eight screens: `dashboard`, `proxies`, `sysproxy`
(`system-proxy`), `connections`, `apps`, `keys`, `logs`, `settings`. Pass
`--appearance light` for Light captures or `--width narrow` for the compact
layout. The default and README hero appearance is Dark; System is the default
theme preference so `--appearance` stays in control.

Local semantic checks (no screen capture):

```sh
./build/Build/Products/Debug/SingctlPreview --mode-switch-checks
./build/Build/Products/Debug/SingctlPreview --energy-checks
./build/Build/Products/Debug/SingctlPreview --theme-checks
./build/Build/Products/Debug/SingctlPreview --screen-checks
```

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
- `--screen-checks` lays out all eight screens with the capture fixtures and
  verifies their fixture loads complete without opening a visible window or
  capturing the screen.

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
