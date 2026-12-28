package updater

import (
	"fmt"
	"strings"
	"time"
)

// AutoSettings is the persisted opt-in unattended update policy. Auto-install
// is OFF by default and must be explicitly enabled in Settings or through
// UPDATE-CONFIGURE. Mode is "every" (install every new stable release as soon
// as it is verified) or "window" (install only during the local time interval
// [Start, End), wrapping past midnight when Start > End).
type AutoSettings struct {
	Enabled bool   `json:"enabled"`
	Mode    string `json:"mode"`
	Start   string `json:"start"`
	End     string `json:"end"`
}

// DefaultAutoSettings is the safe default: automatic installation disabled.
func DefaultAutoSettings() AutoSettings {
	return AutoSettings{Enabled: false, Mode: "every", Start: "00:00", End: "06:00"}
}

// NormalizeAutoSettings validates and canonicalizes settings.
func NormalizeAutoSettings(in AutoSettings) (AutoSettings, error) {
	out := in
	switch strings.ToLower(strings.TrimSpace(out.Mode)) {
	case "", "every", "always", "anytime":
		out.Mode = "every"
	case "window", "scheduled", "schedule":
		out.Mode = "window"
	default:
		return AutoSettings{}, fmt.Errorf("auto-install mode must be \"every\" or \"window\"")
	}
	if out.Start == "" {
		out.Start = "00:00"
	}
	if out.End == "" {
		out.End = "06:00"
	}
	startMin, err := parseLocalTime(out.Start)
	if err != nil {
		return AutoSettings{}, fmt.Errorf("auto-install start: %w", err)
	}
	endMin, err := parseLocalTime(out.End)
	if err != nil {
		return AutoSettings{}, fmt.Errorf("auto-install end: %w", err)
	}
	out.Start = formatLocalMinute(startMin)
	out.End = formatLocalMinute(endMin)
	if out.Mode == "window" && startMin == endMin {
		return AutoSettings{}, fmt.Errorf("auto-install window start and end must differ")
	}
	return out, nil
}

func parseLocalTime(raw string) (int, error) {
	raw = strings.TrimSpace(raw)
	parts := strings.Split(raw, ":")
	if len(parts) != 2 || len(parts[0]) != 2 || len(parts[1]) != 2 {
		return 0, fmt.Errorf("time %q must be HH:MM", raw)
	}
	h, err1 := parseTwoDigits(parts[0])
	m, err2 := parseTwoDigits(parts[1])
	if err1 != nil || err2 != nil || h > 23 || m > 59 {
		return 0, fmt.Errorf("time %q must be HH:MM between 00:00 and 23:59", raw)
	}
	return h*60 + m, nil
}

func parseTwoDigits(s string) (int, error) {
	if len(s) != 2 || s[0] < '0' || s[0] > '9' || s[1] < '0' || s[1] > '9' {
		return 0, fmt.Errorf("invalid digits")
	}
	return int(s[0]-'0')*10 + int(s[1]-'0'), nil
}

func formatLocalMinute(m int) string {
	return fmt.Sprintf("%02d:%02d", m/60, m%60)
}

// ShouldAutoInstall reports whether the unattended install policy permits
// installing at now (in now's local timezone). Disabled settings always return
// false.
func ShouldAutoInstall(now time.Time, cfg AutoSettings) bool {
	if !cfg.Enabled {
		return false
	}
	norm, err := NormalizeAutoSettings(cfg)
	if err != nil {
		return false
	}
	if norm.Mode == "every" {
		return true
	}
	start, _ := parseLocalTime(norm.Start)
	end, _ := parseLocalTime(norm.End)
	cur := now.Hour()*60 + now.Minute()
	if start < end {
		return cur >= start && cur < end
	}
	// Overnight window (e.g. 22:00–06:00).
	return cur >= start || cur < end
}

// AutoWindowDescription renders a concise display string for errors/logs.
func AutoWindowDescription(cfg AutoSettings) string {
	norm, err := NormalizeAutoSettings(cfg)
	if err != nil {
		return "invalid auto-install schedule"
	}
	if !norm.Enabled {
		return "off"
	}
	if norm.Mode == "every" {
		return "every new release"
	}
	return norm.Start + "–" + norm.End
}
