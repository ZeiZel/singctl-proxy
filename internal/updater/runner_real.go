package updater

import (
	"bytes"
	"context"
	"os/exec"
)

// runCommand executes a trusted absolute-path system tool without a shell and
// with a minimal environment. No argument ever comes from an unvalidated URL
// or path; callers pass the staged package path and fixed flags only.
func runCommand(ctx context.Context, name string, args ...string) ([]byte, []byte, error) {
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Env = []string{
		"PATH=/usr/bin:/bin:/usr/sbin:/sbin",
		"HOME=/var/root",
		"LC_ALL=C",
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	return stdout.Bytes(), stderr.Bytes(), err
}
