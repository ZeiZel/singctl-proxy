//go:build !darwin

package proclist

import (
	"context"
	"errors"
)

// ErrUnsupported is returned where process/socket enumeration has no
// implementation; returning an empty nil-error list would falsely claim no
// processes are running.
var ErrUnsupported = errors.New("proclist: process enumeration is not supported on this platform")

// NewLister returns an explicit-unsupported lister off macOS.
func NewLister() Lister { return unsupportedLister{} }

type unsupportedLister struct{}

func (unsupportedLister) List(context.Context) ([]App, error) { return nil, ErrUnsupported }
