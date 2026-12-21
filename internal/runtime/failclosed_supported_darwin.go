//go:build darwin

package runtime

// FailClosedSupported reports whether the opt-in fail-closed emergency blocking
// TUN is available on this platform. The passive loss detector and macOS route
// integration are macOS-only; other platforms do not advertise the feature.
const FailClosedSupported = true
