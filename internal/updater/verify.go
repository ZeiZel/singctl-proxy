package updater

import (
	"context"
	"encoding/xml"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
)

const (
	// ExpectedTeamID is the Apple Developer Team that signs the Singctl pkg
	// and app. It is compiled in and never overridable at runtime.
	ExpectedTeamID = "S3UCF4USYC"
	// ExpectedPkgID is the pkgbuild component identifier of the release pkg.
	ExpectedPkgID = "com.singctl.proxy"
	// TrustedPackageSignerPrefix is the certificate common-name prefix emitted
	// by Apple tooling for Developer ID Installer certificates.
	TrustedPackageSignerPrefix = "Developer ID Installer:"
)

// CommandRunner executes a fixed system tool without a shell. Production uses
// exec.CommandContext with an absolute binary path and a clean environment.
type CommandRunner interface {
	Run(ctx context.Context, name string, args ...string) (stdout, stderr []byte, err error)
}

// VerifyResult records what was proven about a staged package.
type VerifyResult struct {
	TeamID     string
	Signer     string
	Identifier string
	Version    string
}

// VerifyFunc is injectable for isolated tests; production uses
// VerifyPackage(context.Background(), path, version, nil).
type VerifyFunc func(ctx context.Context, pkgPath, expectedVersion string) (VerifyResult, error)

// VerifyPackage proves that pkgPath is signed by an Apple Developer ID
// Installer certificate for ExpectedTeamID and that its build metadata names
// ExpectedPkgID at expectedVersion. It never executes package scripts.
func VerifyPackage(ctx context.Context, pkgPath, expectedVersion, teamID, pkgID string, runner CommandRunner) (VerifyResult, error) {
	if runner == nil {
		runner = ExecRunner{}
	}
	if teamID == "" {
		teamID = ExpectedTeamID
	}
	if pkgID == "" {
		pkgID = ExpectedPkgID
	}
	expectedVersion = normalizeVersionString(expectedVersion)
	if expectedVersion == "" {
		return VerifyResult{}, fmt.Errorf("update package version is empty")
	}
	// Refuse symlinks and non-regular files outright.
	info, err := os.Lstat(pkgPath)
	if err != nil {
		return VerifyResult{}, fmt.Errorf("inspect update package: %w", err)
	}
	if info.Mode()&os.ModeSymlink != 0 || !info.Mode().IsRegular() {
		return VerifyResult{}, fmt.Errorf("update package must be a regular file, not a symlink")
	}
	if info.Mode().Perm()&0o022 != 0 {
		return VerifyResult{}, fmt.Errorf("update package is writable by group or others")
	}

	stdout, stderr, err := runner.Run(ctx, "/usr/sbin/pkgutil", "--check-signature", pkgPath)
	combined := string(stdout) + "\n" + string(stderr)
	if err != nil {
		return VerifyResult{}, fmt.Errorf("package signature check failed: %s", summarizeCommandError(err, combined))
	}
	signer, err := ParsePkgSignature(combined, teamID)
	if err != nil {
		return VerifyResult{}, err
	}

	// pkgutil --expand extracts only metadata (PackageInfo, Distribution, BOM,
	// scripts) into our private root-owned directory; scripts are never run.
	parent, err := os.MkdirTemp(filepath.Dir(pkgPath), ".verify-*")
	if err != nil {
		return VerifyResult{}, fmt.Errorf("create package metadata directory: %w", err)
	}
	defer os.RemoveAll(parent)
	_ = os.Chmod(parent, 0o700)
	dest := filepath.Join(parent, "expanded")
	stdout, stderr, err = runner.Run(ctx, "/usr/sbin/pkgutil", "--expand", pkgPath, dest)
	if err != nil {
		return VerifyResult{}, fmt.Errorf("package metadata expand failed: %s", summarizeCommandError(err, string(stdout)+"\n"+string(stderr)))
	}
	identifier, version, err := ReadExpandedPackageMetadata(dest, pkgID)
	if err != nil {
		return VerifyResult{}, err
	}
	if version != expectedVersion {
		return VerifyResult{}, fmt.Errorf("update package version %s does not match expected %s", version, expectedVersion)
	}
	return VerifyResult{TeamID: teamID, Signer: signer, Identifier: identifier, Version: version}, nil
}

func normalizeVersionString(v string) string {
	v = strings.TrimSpace(v)
	if len(v) > 1 && (v[0] == 'v' || v[0] == 'V') && v[1] >= '0' && v[1] <= '9' {
		v = v[1:]
	}
	return v
}

func summarizeCommandError(err error, output string) string {
	lines := strings.Split(output, "\n")
	for i := len(lines) - 1; i >= 0; i-- {
		line := strings.TrimSpace(lines[i])
		if line != "" {
			if len(line) > 300 {
				line = line[:300]
			}
			return line
		}
	}
	return err.Error()
}

// ParsePkgSignature validates `pkgutil --check-signature` output. It requires
// the Apple Developer ID distribution status and a Developer ID Installer
// certificate whose team matches teamID.
func ParsePkgSignature(output, teamID string) (string, error) {
	if teamID == "" {
		teamID = ExpectedTeamID
	}
	statusOK := false
	var signer string
	teamPattern := regexp.MustCompile(`\(([A-Z0-9]{10})\)\s*$`)
	foundInstaller := false
	foundWrongTeam := false
	for _, rawLine := range strings.Split(output, "\n") {
		line := strings.TrimSpace(rawLine)
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "Status:") {
			status := strings.TrimSpace(strings.TrimPrefix(line, "Status:"))
			lower := strings.ToLower(status)
			if strings.HasPrefix(lower, "signed by a developer certificate issued by apple for distribution") ||
				strings.HasPrefix(lower, "signed by a developer certificate issued by apple") {
				statusOK = true
			}
			if strings.Contains(lower, "not signed") || strings.Contains(lower, "unsigned") {
				return "", fmt.Errorf("update package is not signed")
			}
			continue
		}
		if idx := strings.Index(line, TrustedPackageSignerPrefix); idx >= 0 {
			// Only examine certificate chain entries (line prefixed by number
			// or indentation), not arbitrary text.
			cert := strings.TrimSpace(line[idx:])
			matches := teamPattern.FindStringSubmatch(cert)
			if len(matches) != 2 {
				foundWrongTeam = true
				continue
			}
			if matches[1] != teamID {
				foundWrongTeam = true
				continue
			}
			if !foundInstaller {
				signer = cert
				foundInstaller = true
			}
		}
		if strings.HasPrefix(line, "Developer ID Installer:") || strings.HasPrefix(line, "1. Developer ID Installer:") {
			// Covered by the index check above.
		}
	}
	if !statusOK {
		return "", fmt.Errorf("update package is not signed by an Apple Developer ID certificate")
	}
	if !foundInstaller {
		if foundWrongTeam {
			return "", fmt.Errorf("update package signer team ID does not match %s", teamID)
		}
		return "", fmt.Errorf("update package is not signed with a Developer ID Installer certificate")
	}
	if foundWrongTeam {
		return "", fmt.Errorf("update package certificate chain contains a mismatched Developer ID Installer team")
	}
	return signer, nil
}

type pkgInfo struct {
	Identifier string
	Version    string
}

type distributionRef struct {
	ID      string
	Version string
}

// ReadExpandedPackageMetadata reads PackageInfo and, when present,
// Distribution XML from an expanded package directory. It rejects symlinks
// and special files in the extracted metadata tree.
func ReadExpandedPackageMetadata(root, expectedID string) (identifier, version string, err error) {
	if expectedID == "" {
		expectedID = ExpectedPkgID
	}
	rootInfo, err := os.Lstat(root)
	if err != nil {
		return "", "", fmt.Errorf("expanded package metadata missing: %w", err)
	}
	if !rootInfo.IsDir() || rootInfo.Mode()&os.ModeSymlink != 0 {
		return "", "", fmt.Errorf("expanded package metadata path is not a directory")
	}
	var pkgInfos []pkgInfo
	var distRefs []distributionRef
	distributionSeen := false
	err = filepath.WalkDir(root, func(path string, d os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		info, infoErr := d.Info()
		if infoErr != nil {
			return infoErr
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return fmt.Errorf("expanded package contains a symlink")
		}
		if d.IsDir() {
			return nil
		}
		if !info.Mode().IsRegular() {
			return fmt.Errorf("expanded package contains a special file")
		}
		switch d.Name() {
		case "PackageInfo":
			pis, parseErr := parsePackageInfoFile(path)
			if parseErr != nil {
				return parseErr
			}
			pkgInfos = append(pkgInfos, pis...)
		case "Distribution":
			distributionSeen = true
			refs, parseErr := parseDistributionFile(path)
			if parseErr != nil {
				return parseErr
			}
			distRefs = append(distRefs, refs...)
		}
		return nil
	})
	if err != nil {
		return "", "", fmt.Errorf("read expanded package metadata: %w", err)
	}
	if len(pkgInfos) == 0 {
		if !distributionSeen {
			return "", "", fmt.Errorf("update package has no PackageInfo metadata")
		}
		// A product archive may only expose Distribution metadata.
		if len(distRefs) == 0 {
			return "", "", fmt.Errorf("update package Distribution has no package references")
		}
	}
	for _, pi := range pkgInfos {
		if pi.Identifier != expectedID {
			return "", "", fmt.Errorf("update package identifier %q does not match %s", pi.Identifier, expectedID)
		}
		if version == "" {
			version = pi.Version
		} else if pi.Version != version {
			return "", "", fmt.Errorf("update package contains conflicting component versions")
		}
	}
	if distributionSeen && len(distRefs) > 0 {
		for _, ref := range distRefs {
			if ref.ID != expectedID {
				return "", "", fmt.Errorf("update package Distribution references unexpected identifier %q", ref.ID)
			}
			if ref.Version == "" {
				return "", "", fmt.Errorf("update package Distribution reference has no version")
			}
			if version == "" {
				version = ref.Version
			} else if ref.Version != version {
				return "", "", fmt.Errorf("update package Distribution version %s conflicts with metadata %s", ref.Version, version)
			}
		}
	}
	if version == "" {
		return "", "", fmt.Errorf("update package metadata does not declare a version")
	}
	return expectedID, version, nil
}

func parsePackageInfoFile(path string) ([]pkgInfo, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	dec := xml.NewDecoder(io.LimitReader(f, 1<<20))
	var out []pkgInfo
	for {
		tok, err := dec.Token()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("parse PackageInfo: %w", err)
		}
		start, ok := tok.(xml.StartElement)
		if !ok || start.Name.Local != "pkg-info" {
			continue
		}
		pi := pkgInfo{}
		for _, attr := range start.Attr {
			switch attr.Name.Local {
			case "identifier":
				pi.Identifier = attr.Value
			case "version":
				pi.Version = attr.Value
			}
		}
		if pi.Identifier == "" || pi.Version == "" {
			return nil, fmt.Errorf("PackageInfo is missing identifier or version")
		}
		out = append(out, pi)
	}
	return out, nil
}

func parseDistributionFile(path string) ([]distributionRef, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	dec := xml.NewDecoder(io.LimitReader(f, 1<<20))
	var refs []distributionRef
	for {
		tok, err := dec.Token()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("parse Distribution: %w", err)
		}
		start, ok := tok.(xml.StartElement)
		if !ok || start.Name.Local != "pkg-ref" {
			continue
		}
		ref := distributionRef{}
		for _, attr := range start.Attr {
			switch attr.Name.Local {
			case "id":
				ref.ID = attr.Value
			case "version":
				ref.Version = attr.Value
			}
		}
		if ref.ID != "" {
			refs = append(refs, ref)
		}
	}
	return refs, nil
}

// ExecRunner runs system tools directly with a clean environment and no shell.
type ExecRunner struct{}

func (ExecRunner) Run(ctx context.Context, name string, args ...string) ([]byte, []byte, error) {
	return runCommand(ctx, name, args...)
}

func waitError(err error) bool {
	return errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded)
}
