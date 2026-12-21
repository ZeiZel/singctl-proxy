//go:build !darwin

package runtime

// FailClosedSupported reports whether the opt-in fail-closed emergency blocking
// TUN is available on this platform.
const FailClosedSupported = false
