package updater

import (
	"context"
	"fmt"
	"os"
	"regexp"
	"strings"
	"time"
)

// installerSuccessLine is what /usr/sbin/installer writes (via osascript) once
// the package is fully processed.
const installerSuccessLine = "installer: The install was successful."

// installerFailureLines are the unambiguous failure markers printed by Apple's
// installer / Installer.app. A partial log that contains none of them is treated
// as "outcome unknown", never as success.
var installerFailureLines = []string{
	"installer: The install failed",
	"the install failed",
	"the install was cancelled",
}

var osascriptErrorRe = regexp.MustCompile(`(?m)^.*execution error:.*$`)

// inspectInstallerLog reports whether an installer log proves that an install
// failed, and a bounded, path-free reason when it does. It returns false when
// the file is missing or the log records no definite failure (in which case the
// caller must keep waiting or treat the hand-off as unconfirmed).
func inspectInstallerLog(path string) (bool, string) {
	data, err := os.ReadFile(path)
	if err != nil {
		return false, ""
	}
	text := string(data)
	lower := strings.ToLower(text)
	if strings.Contains(lower, strings.ToLower(installerSuccessLine)) {
		return false, ""
	}
	failed := false
	for _, marker := range installerFailureLines {
		if strings.Contains(lower, marker) {
			failed = true
			break
		}
	}
	if !failed {
		if match := osascriptErrorRe.FindString(text); match != "" {
			failed = true
		}
	}
	if !failed {
		return false, ""
	}
	return true, summarizeInstallerFailure(text)
}

// installerLogTime returns the modification time of an installer log, or the
// zero time when it does not exist.
func installerLogTime(path string) time.Time {
	info, err := os.Stat(path)
	if err != nil {
		return time.Time{}
	}
	return info.ModTime()
}

// RestoreModeFunc re-enables a previously active mode via the daemon's own
// executor path (never by editing the user's autostart setting). It returns an
// error only when the mode could not be enabled.
type RestoreModeFunc func(ctx context.Context, mode string) error

// RestorePreUpgradeMode restores the mode that was active when this running
// version was installed, then clears the one-shot marker (persisted either
// way, so a stale marker is never replayed). It only acts when a confirmed
// upgrade actually landed (the running version is at least the confirmed one).
// The user's persisted autostart setting is never read or written here: the
// upgraded daemon comes up with autostart "off" (the LaunchDaemon passes no
// --vpn/--proxy), yet the mode the person was actually using is brought back.
// It never panics — a failure to restore leaves the daemon up in "off" and is
// reported through Status().
func (m *Manager) RestorePreUpgradeMode(ctx context.Context, restore RestoreModeFunc) {
	if m == nil || restore == nil || !m.supported {
		return
	}
	m.mu.Lock()
	mode := normalizeActiveMode(m.state.ActiveMode)
	confirmed := m.state.ConfirmedVersion
	if mode == "" {
		m.state.ActiveMode = ""
		m.persistLocked()
		m.mu.Unlock()
		return
	}
	// Only restore if this process is really running the confirmed (or a newer)
	// build. A failed or still-pending hand-off, and the old daemon that has not
	// yet been replaced, must keep the marker so the upgraded daemon can act on
	// it — it must not silently switch modes here.
	if confirmed != "" {
		if cmp, err := CompareVersions(m.opts.CurrentVersion, confirmed); err != nil || cmp < 0 {
			m.mu.Unlock()
			return
		}
	}
	// Consume the marker now: this is the single restart allowed to act on it.
	m.state.ActiveMode = ""
	m.mu.Unlock()

	err := restore(ctx, mode)
	note := "Restored " + strings.ToUpper(mode) + " mode that was active before the update."
	if err != nil {
		note = fmt.Sprintf("Could not restore %s mode from before the update: %v — the daemon is running in off mode.", strings.ToUpper(mode), err)
		m.logf("updater: %s", note)
	}
	m.mu.Lock()
	m.restored = mode
	m.restoredNo = note
	if err != nil {
		m.restored = ""
	}
	m.persistLocked()
	m.mu.Unlock()
}
