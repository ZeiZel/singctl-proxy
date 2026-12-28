package updater

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"
)

// Offer is a verified release offer. Token binds the exact version, asset
// name, size and SHA-256 so a changed release requires fresh confirmation.
type Offer struct {
	Version      string `json:"version"`
	TagName      string `json:"tag_name"`
	ReleaseName  string `json:"release_name,omitempty"`
	ReleaseNotes string `json:"release_notes,omitempty"`
	ReleaseURL   string `json:"release_url,omitempty"`
	PublishedAt  string `json:"published_at,omitempty"`
	AssetName    string `json:"asset_name"`
	AssetSize    int64  `json:"asset_size"`
	SHA256       string `json:"sha256"`
	Token        string `json:"token"`
}

// OfferToken derives the non-secret consent token binding the release asset.
func OfferToken(repo, version, assetName string, size int64, sha256Hex string) string {
	sum := sha256.Sum256([]byte(fmt.Sprintf("singctl-update-v1|%s|%s|%s|%d|%s", repo, version, assetName, size, strings.ToLower(sha256Hex))))
	return "u1-" + hex.EncodeToString(sum[:])
}

type persistedState struct {
	ETag           string       `json:"etag,omitempty"`
	Offer          *Offer       `json:"offer,omitempty"`
	CheckedAt      time.Time    `json:"checked_at,omitempty"`
	NextCheckAt    time.Time    `json:"next_check_at,omitempty"`
	BackoffUntil   time.Time    `json:"backoff_until,omitempty"`
	LastError      string       `json:"last_error,omitempty"`
	Auto           AutoSettings `json:"auto"`
	SkippedVersion string       `json:"skipped_version,omitempty"`
	LaterVersion   string       `json:"later_version,omitempty"`
	LaterUntil     time.Time    `json:"later_until,omitempty"`
	// ConfirmedVersion is the release the daemon last handed to the system
	// installer. Unlike Offer (discarded at the next check) it survives restarts
	// so the post-upgrade "What's new" note can be produced even before a new
	// release check completes.
	ConfirmedVersion string `json:"confirmed_version,omitempty"`
	// Confirmed release display notes, persisted so the "What's new" note
	// survives a restart even after the cached Offer is dropped on success.
	ConfirmedName  string `json:"confirmed_name,omitempty"`
	ConfirmedNotes string `json:"confirmed_notes,omitempty"`
	ConfirmedURL   string `json:"confirmed_url,omitempty"`
	// InstallConfirmations counts how many times an install of
	// ConfirmedVersion has been handed to the installer. It bounds retries so a
	// failing installer cannot turn into an endless install loop.
	InstallConfirmations int `json:"install_confirmations,omitempty"`
	// ActiveMode records the mode that was running when the upgrade was
	// confirmed, so the upgraded daemon can restore it even when the user's
	// persisted autostart setting is "off".
	ActiveMode string `json:"upgrade_active_mode,omitempty"`
	// UpgradePending is set when an install of ConfirmedVersion was handed to the
	// installer and cleared once this build is running ConfirmedVersion.
	UpgradePending bool `json:"upgrade_pending,omitempty"`
	// UpgradeFailed, when set, records that the system installer reported a
	// failure for UpgradeFailedVersion (as observed by this daemon).
	UpgradeFailed        bool   `json:"upgrade_failed,omitempty"`
	UpgradeFailedVersion string `json:"upgrade_failed_version,omitempty"`
	// AutoSuppressedVersion records a release for which the unattended loop
	// stopped retrying after a user cancellation or a repeated download error.
	// Manual "Install" stays available; a fresh Check by the user clears it.
	AutoSuppressedVersion string    `json:"auto_suppressed_version,omitempty"`
	AutoRetryNotBefore    time.Time `json:"auto_retry_not_before,omitempty"`
	AutoErrorCount        int       `json:"auto_error_count,omitempty"`
}

type installRuntime struct {
	installing bool
	stage      string
	stageMsg   string
	downloaded int64
	total      int64
	progress   float64
	pending    string
	installErr string
	canCancel  bool
	cancel     func()
	// startedAt is when the install was launched; a detached installer that has
	// not booted the daemon within installWatchdog must not leave the manager
	// reporting "installing" forever.
	startedAt time.Time
	// notesName/notesNotes/notesURL cache the confirmed release's display notes
	// for the whole install so they survive an app that reattaches mid-install.
	notesName  string
	notesNotes string
	notesURL   string
}

func (r installRuntime) active() bool {
	inProgress := r.stage == "validating" || r.stage == "downloading" ||
		r.stage == "verifying" || r.stage == "staging"
	return r.installing || inProgress
}

// Status is the JSON snapshot returned over the control socket.
type Status struct {
	Supported      bool         `json:"supported"`
	CurrentVersion string       `json:"current_version"`
	Limitation     string       `json:"limitation,omitempty"`
	LatestVersion  string       `json:"latest_version,omitempty"`
	Available      bool         `json:"available"`
	ReleaseName    string       `json:"release_name,omitempty"`
	ReleaseNotes   string       `json:"release_notes,omitempty"`
	ReleaseURL     string       `json:"release_url,omitempty"`
	PublishedAt    string       `json:"published_at,omitempty"`
	AssetName      string       `json:"asset_name,omitempty"`
	AssetSize      int64        `json:"asset_size,omitempty"`
	SHA256         string       `json:"sha256,omitempty"`
	Token          string       `json:"token,omitempty"`
	CheckedAt      string       `json:"checked_at,omitempty"`
	NextCheckAt    string       `json:"next_check_at,omitempty"`
	BackoffUntil   string       `json:"backoff_until,omitempty"`
	LastError      string       `json:"last_error,omitempty"`
	Checking       bool         `json:"checking"`
	Deferred       bool         `json:"deferred,omitempty"`
	Auto           AutoSettings `json:"auto"`
	SkippedVersion string       `json:"skipped_version,omitempty"`
	LaterVersion   string       `json:"later_version,omitempty"`
	LaterUntil     string       `json:"later_until,omitempty"`
	Installing     bool         `json:"installing"`
	Stage          string       `json:"stage"`
	StageMessage   string       `json:"stage_message,omitempty"`
	Progress       float64      `json:"progress"`
	Downloaded     int64        `json:"downloaded,omitempty"`
	Total          int64        `json:"total,omitempty"`
	PendingVersion string       `json:"pending_version,omitempty"`
	InstallError   string       `json:"install_error,omitempty"`
	CanCancel      bool         `json:"can_cancel"`
	// UpdateConfirmedVersion is the release whose installation was last
	// confirmed and persisted; ConfirmedName/Notes/URL carry the sanitized
	// release notes so the GUI can persist and later show the post-upgrade
	// "What's new" note even if the running app restarted before saving.
	UpdateConfirmedVersion string `json:"update_confirmed_version,omitempty"`
	ConfirmedName          string `json:"confirmed_release_name,omitempty"`
	ConfirmedNotes         string `json:"confirmed_release_notes,omitempty"`
	ConfirmedURL           string `json:"confirmed_release_url,omitempty"`
	UpgradePending         bool   `json:"upgrade_pending,omitempty"`
	UpgradeFailed          bool   `json:"upgrade_failed,omitempty"`
	UpgradeFailedVersion   string `json:"upgrade_failed_version,omitempty"`
	// RestoredMode is the pre-upgrade active mode this process restored after
	// startup (empty when nothing was restored).
	RestoredMode string `json:"restored_mode,omitempty"`
	RestoredNote string `json:"restored_note,omitempty"`
}

func statePath(configDir string) string {
	return filepath.Join(configDir, "update-state.json")
}

func loadPersistedState(configDir string) (persistedState, error) {
	st := persistedState{Auto: DefaultAutoSettings()}
	if configDir == "" {
		return st, nil
	}
	data, err := os.ReadFile(statePath(configDir))
	if err != nil {
		if os.IsNotExist(err) {
			return st, nil
		}
		return st, err
	}
	if err := json.Unmarshal(data, &st); err != nil {
		return persistedState{Auto: DefaultAutoSettings()}, fmt.Errorf("update state is corrupt: %w", err)
	}
	if norm, err := NormalizeAutoSettings(st.Auto); err == nil {
		st.Auto = norm
	} else {
		st.Auto = DefaultAutoSettings()
	}
	return st, nil
}

func savePersistedState(configDir string, st persistedState, uid, gid int) error {
	if configDir == "" {
		return nil
	}
	if err := os.MkdirAll(configDir, 0o700); err != nil {
		return err
	}
	data, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	tmp, tmpName, err := createTempNoFollow(configDir, ".update-state-*.tmp")
	if err != nil {
		return err
	}
	defer os.Remove(tmpName)
	if uid >= 0 {
		_ = tmp.Chown(uid, gid)
	}
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, statePath(configDir)); err != nil {
		return err
	}
	if uid >= 0 {
		_ = os.Chown(statePath(configDir), uid, gid)
	}
	return nil
}

// createTempNoFollow creates a new 0600 file in dir with a random name and
// O_EXCL|O_NOFOLLOW, so a symlink planted in a user-writable directory can
// never redirect the write. The name always ends in .tmp so other tools never
// mistake it for an installer package.
func createTempNoFollow(dir, pattern string) (*os.File, string, error) {
	for i := 0; i < 8; i++ {
		var b [12]byte
		if _, err := rand.Read(b[:]); err != nil {
			return nil, "", err
		}
		prefix := strings.TrimSuffix(pattern, "*.tmp")
		if !strings.HasSuffix(prefix, ".") {
			prefix = strings.TrimSuffix(prefix, "*")
		}
		name := filepath.Join(dir, prefix+hex.EncodeToString(b[:])+".tmp")
		f, err := os.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_EXCL|osNoFollow, 0o600)
		if err == nil {
			return f, name, nil
		}
		if !os.IsExist(err) {
			return nil, "", err
		}
	}
	return nil, "", fmt.Errorf("could not allocate a unique temporary file in %s", dir)
}
