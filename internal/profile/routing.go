package profile

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"singctl/internal/routing"
)

// Routing persistence layout (all under the real user's ~/.config/singctl):
//
//	routing/state.json                         atomic pointer + source/freshness
//	routing/snapshots/<snapshot-id>/profile.json   exact last-good profile JSON
//	routing/snapshots/<snapshot-id>/compiled.json  compiled route policy
//	routing/snapshots/<snapshot-id>/rulesets/*.json generated sing-box rule-sets
//
// A new snapshot is fully written to a temporary directory and renamed into
// place before state.json is atomically switched to it. A failed refresh never
// touches the old snapshot or state pointer; it only atomically records
// LastAttempt/LastError.

type routingSnapshotFS interface {
	AtomicFileFS
	MkdirAll(path string, perm os.FileMode) error
	Chown(path string, uid, gid int) error
	Rename(oldpath, newpath string) error
	RemoveAll(path string) error
	ReadDir(path string) ([]os.DirEntry, error)
}

func (s *Store) routingDir() string          { return filepath.Join(s.dir, "routing") }
func (s *Store) routingStatePath() string    { return filepath.Join(s.routingDir(), "state.json") }
func (s *Store) routingSnapshotsDir() string { return filepath.Join(s.routingDir(), "snapshots") }

// SaveRoutingState atomically persists routing state and chowns it back to
// the real user.
func (s *Store) SaveRoutingState(state routing.State) error {
	if err := routing.ValidateState(state); err != nil {
		return err
	}
	data, err := json.MarshalIndent(state, "", "  ")
	if err != nil {
		return err
	}
	if err := s.fs.MkdirAll(s.routingDir(), 0o700); err != nil {
		return err
	}
	if atomicFS, ok := s.fs.(AtomicFileFS); ok {
		if err := atomicFS.WriteFileAtomic(s.routingStatePath(), data, 0o600, s.uid, s.gid); err != nil {
			return err
		}
	} else {
		if err := s.fs.WriteFile(s.routingStatePath(), data, 0o600); err != nil {
			return err
		}
		_ = s.fs.Chown(s.routingStatePath(), s.uid, s.gid)
	}
	_ = s.fs.Chown(s.routingDir(), s.uid, s.gid)
	return nil
}

// LoadRoutingState returns the persisted state, or nil when no routing profile
// has ever been enabled. A corrupt record is reported as an error without
// echoing arbitrary content.
func (s *Store) LoadRoutingState() (*routing.State, error) {
	data, err := s.fs.ReadFile(s.routingStatePath())
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	var state routing.State
	if err := json.Unmarshal(data, &state); err != nil {
		return nil, fmt.Errorf("profile: %s is corrupt", s.routingStatePath())
	}
	if err := routing.ValidateState(state); err != nil {
		return nil, fmt.Errorf("profile: invalid routing state: %w", err)
	}
	return &state, nil
}

// SaveRoutingSnapshot writes a complete snapshot into a versioned directory
// and atomically publishes the directory rename. Existing snapshots are not
// overwritten; callers generate a fresh snapshot id.
func (s *Store) SaveRoutingSnapshot(id string, snap routing.Snapshot) error {
	if err := routing.ValidateSnapshotID(id); err != nil {
		return err
	}
	if snap.Version != routing.SnapshotVersion || len(snap.ProfileJSON) == 0 {
		return fmt.Errorf("profile: invalid routing snapshot")
	}
	sf, ok := s.fs.(routingSnapshotFS)
	if !ok {
		return fmt.Errorf("profile: routing snapshots require the real filesystem")
	}
	if err := routing.ValidateState(routing.State{
		Version: routing.StateVersion, Enabled: true, SnapshotID: id,
		Source: routing.Source{Kind: routing.SourcePreset, Value: routing.PresetURL},
	}); err != nil {
		return err
	}
	if err := sf.MkdirAll(s.routingSnapshotsDir(), 0o700); err != nil {
		return err
	}
	_ = sf.Chown(s.routingSnapshotsDir(), s.uid, s.gid)
	finalDir := filepath.Join(s.routingSnapshotsDir(), id)
	if _, err := sf.ReadDir(finalDir); err == nil {
		return fmt.Errorf("profile: routing snapshot %s already exists", id)
	}
	tmpDir := filepath.Join(s.routingSnapshotsDir(), ".tmp-"+id)
	_ = sf.RemoveAll(tmpDir)
	rulesetsDir := filepath.Join(tmpDir, "rulesets")
	cleanup := func() { _ = sf.RemoveAll(tmpDir) }
	if err := sf.MkdirAll(rulesetsDir, 0o700); err != nil {
		return err
	}
	chownDir := func(path string) error {
		if s.uid >= 0 && s.gid >= 0 {
			return sf.Chown(path, s.uid, s.gid)
		}
		return nil
	}
	if err := chownDir(tmpDir); err != nil {
		cleanup()
		return err
	}
	if err := chownDir(rulesetsDir); err != nil {
		cleanup()
		return err
	}
	fail := func(err error) error {
		cleanup()
		return err
	}
	if err := sf.WriteFileAtomic(filepath.Join(tmpDir, "profile.json"), append([]byte(nil), snap.ProfileJSON...), 0o600, s.uid, s.gid); err != nil {
		return fail(err)
	}
	compiledData, err := json.MarshalIndent(snap.Compiled, "", "  ")
	if err != nil {
		return fail(err)
	}
	if err := sf.WriteFileAtomic(filepath.Join(tmpDir, "compiled.json"), compiledData, 0o600, s.uid, s.gid); err != nil {
		return fail(err)
	}
	for _, def := range snap.Compiled.RuleSets {
		if filepath.Base(def.File) != def.File || strings.Contains(def.File, "..") || def.File == "" {
			return fail(fmt.Errorf("profile: invalid rule-set file name"))
		}
		content, ok := snap.RuleSetFiles[def.File]
		if !ok {
			return fail(fmt.Errorf("profile: routing snapshot is missing rule-set %s", def.File))
		}
		if err := sf.WriteFileAtomic(filepath.Join(rulesetsDir, def.File), content, 0o600, s.uid, s.gid); err != nil {
			return fail(err)
		}
	}
	if err := sf.Rename(tmpDir, finalDir); err != nil {
		return fail(err)
	}
	_ = chownDir(finalDir)
	return nil
}

// LoadRoutingSnapshot reads a snapshot and pins Compiled.RuleSetDir to the
// snapshot's rulesets directory.
func (s *Store) LoadRoutingSnapshot(id string) (*routing.Snapshot, error) {
	if err := routing.ValidateSnapshotID(id); err != nil {
		return nil, err
	}
	base := filepath.Join(s.routingSnapshotsDir(), id)
	profileRaw, err := s.fs.ReadFile(filepath.Join(base, "profile.json"))
	if err != nil {
		return nil, fmt.Errorf("profile: load routing snapshot profile %s: %w", id, err)
	}
	compiledRaw, err := s.fs.ReadFile(filepath.Join(base, "compiled.json"))
	if err != nil {
		return nil, fmt.Errorf("profile: load routing snapshot compiled %s: %w", id, err)
	}
	var compiled routing.Compiled
	if err := json.Unmarshal(compiledRaw, &compiled); err != nil {
		return nil, fmt.Errorf("profile: routing snapshot %s compiled.json is corrupt", id)
	}
	if compiled.Name == "" || compiled.DomainStrategy != "IPIfNonMatch" ||
		compiled.RouteOrder != "block-proxy-direct" || compiled.DefaultOutbound != "proxy" {
		return nil, fmt.Errorf("profile: routing snapshot %s has an unsupported compiled policy", id)
	}
	rulesetsDir := filepath.Join(base, "rulesets")
	for _, def := range compiled.RuleSets {
		if filepath.Base(def.File) != def.File || strings.Contains(def.File, "..") {
			return nil, fmt.Errorf("profile: routing snapshot %s has an invalid rule-set path", id)
		}
		if def.Format != "source" {
			return nil, fmt.Errorf("profile: routing snapshot %s has an unsupported rule-set format", id)
		}
		if _, err := s.fs.ReadFile(filepath.Join(rulesetsDir, def.File)); err != nil {
			return nil, fmt.Errorf("profile: routing snapshot %s is missing rule-set %s", id, def.File)
		}
	}
	compiled.RuleSetDir = rulesetsDir
	return &routing.Snapshot{
		Version:     routing.SnapshotVersion,
		ID:          id,
		ProfileJSON: append(json.RawMessage(nil), profileRaw...),
		Compiled:    compiled,
	}, nil
}

// PruneRoutingSnapshots removes every snapshot except keepID (best effort for
// older versions). Temp directories are removed as well.
func (s *Store) PruneRoutingSnapshots(keepID string) error {
	sf, ok := s.fs.(routingSnapshotFS)
	if !ok {
		return nil
	}
	entries, err := sf.ReadDir(s.routingSnapshotsDir())
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		return err
	}
	var errs []error
	for _, entry := range entries {
		if entry.Name() == keepID {
			continue
		}
		if err := sf.RemoveAll(filepath.Join(s.routingSnapshotsDir(), entry.Name())); err != nil && !os.IsNotExist(err) {
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}

// RemoveRouting deletes the state pointer first, then every snapshot. After
// state.json is gone the daemon will not restore any routing profile even if a
// snapshot directory cleanup is interrupted.
func (s *Store) RemoveRouting() error {
	var errs []error
	if err := s.fs.Remove(s.routingStatePath()); err != nil && !os.IsNotExist(err) {
		errs = append(errs, err)
	}
	if sf, ok := s.fs.(routingSnapshotFS); ok {
		if err := sf.RemoveAll(s.routingSnapshotsDir()); err != nil && !os.IsNotExist(err) {
			errs = append(errs, err)
		}
	}
	return errors.Join(errs...)
}
