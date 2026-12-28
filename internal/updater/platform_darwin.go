//go:build darwin

package updater

// platformSupported reports whether signed .pkg installation is available on
// this build target. Only macOS ships the signed universal pkg.
const platformSupported = true
