//go:build !darwin

package netext

import (
	"context"
)

// Supported is false off darwin: there is no macOS system extension to host.
const Supported = false

func Available() bool                 { return false }
func Cached() bool                    { return false }
func Invalidate()                     {}
func RefreshLoop(ctx context.Context) {}

// New returns an unavailable controller off macOS. Per-app system-extension
// capture is macOS-only; callers either use the env/flag launch fallback or
// receive ErrUnsupported when attempting extension-only mutations.
func New(socksHost string, socksPort int) Controller { return unsupportedController{} }

type unsupportedController struct{}

func (unsupportedController) Available() bool           { return false }
func (unsupportedController) AddTarget(string) error    { return ErrUnsupported }
func (unsupportedController) RemoveTarget(string) error { return ErrUnsupported }
func (unsupportedController) SetTargets([]string) error { return ErrUnsupported }
func (unsupportedController) Targets() []string         { return nil }

func BundleID(string) string    { return "" }
func BundleIDForPID(int) string { return "" }
