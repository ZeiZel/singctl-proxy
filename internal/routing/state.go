package routing

import (
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"regexp"
	"time"
)

// Persistence is the durable routing state/snapshot store implemented by
// internal/profile.Store.
type Persistence interface {
	SaveRoutingState(State) error
	SaveRoutingSnapshot(id string, snap Snapshot) error
	LoadRoutingSnapshot(id string) (*Snapshot, error)
	PruneRoutingSnapshots(keepID string) error
	RemoveRouting() error
}

// StateVersion is the persisted routing state format version.
const StateVersion = 1

// RefreshInterval is the automatic daily refresh interval.
const RefreshInterval = 24 * time.Hour

// State is the durable routing profile state: source and last good snapshot
// pointer plus freshness/error metadata. A failed refresh updates LastAttempt
// and LastError but never changes SnapshotID, LastSuccess or the snapshot.
type State struct {
	Version     int       `json:"version"`
	Enabled     bool      `json:"enabled"`
	Source      Source    `json:"source"`
	Name        string    `json:"name"`
	SnapshotID  string    `json:"snapshot_id"`
	AddedAt     time.Time `json:"added_at"`
	LastAttempt time.Time `json:"last_attempt"`
	LastSuccess time.Time `json:"last_success"`
	LastError   string    `json:"last_error,omitempty"`
	GeositeURL  string    `json:"geosite_url,omitempty"`
	GeoIPURL    string    `json:"geoip_url,omitempty"`
	Summary     Summary   `json:"summary"`
}

// Fresh reports whether the last successful snapshot is younger than one
// daily refresh interval.
func (s State) Fresh(now time.Time) bool {
	if !s.Enabled || s.SnapshotID == "" || s.LastSuccess.IsZero() {
		return false
	}
	return now.Before(s.LastSuccess.Add(RefreshInterval))
}

// Due reports whether the profile is enabled and the next daily refresh slot
// has arrived. Cadence is anchored to LastAttempt so a failed refresh backs off
// until the next daily slot instead of hammering a failing endpoint.
func (s State) Due(now time.Time) bool {
	if !s.Enabled || s.SnapshotID == "" {
		return false
	}
	if s.LastAttempt.IsZero() {
		return true
	}
	return !now.Before(s.LastAttempt.Add(RefreshInterval))
}

// NextRefresh returns the next automatic refresh time.
func (s State) NextRefresh() time.Time {
	if !s.Enabled || s.SnapshotID == "" || s.LastAttempt.IsZero() {
		return time.Time{}
	}
	return s.LastAttempt.Add(RefreshInterval)
}

var snapshotIDPattern = regexp.MustCompile(`^[a-z0-9][a-z0-9-]{7,63}$`)

// ValidateSnapshotID accepts only safe single path components.
func ValidateSnapshotID(id string) error {
	if !snapshotIDPattern.MatchString(id) {
		return fmt.Errorf("routing: invalid snapshot id")
	}
	return nil
}

// NewSnapshotID returns a unique, filesystem-safe snapshot identifier.
func NewSnapshotID(now time.Time) string {
	var b [6]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "snap-" + now.UTC().Format("20060102t150405z") + "-fallback"
	}
	return "snap-" + now.UTC().Format("20060102t150405z") + "-" + hex.EncodeToString(b[:])
}

// ValidateState checks a loaded state record before it is trusted.
func ValidateState(s State) error {
	if s.Version != StateVersion {
		return fmt.Errorf("routing: unsupported state version %d", s.Version)
	}
	if !s.Enabled {
		return fmt.Errorf("routing: persisted state is disabled")
	}
	if err := ValidateSnapshotID(s.SnapshotID); err != nil {
		return err
	}
	if s.Source.Value == "" {
		return fmt.Errorf("routing: state has no source")
	}
	switch s.Source.Kind {
	case SourcePreset, SourceHTTPS, SourceHapp:
	default:
		return fmt.Errorf("routing: unknown source kind %q", s.Source.Kind)
	}
	return nil
}
