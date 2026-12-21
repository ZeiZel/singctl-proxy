//go:build !darwin

package sysproxy

// New returns the explicit-unsupported NetworkSetup off macOS. Its marker
// method lets Manager.Apply reject only this implementation (not portable
// fakes injected in tests on non-darwin hosts).
func New() NetworkSetup { return unsupportedNetworkSetup{} }

type unsupportedNetworkSetup struct{}

func (unsupportedNetworkSetup) unsupported() {}

func (unsupportedNetworkSetup) SetAutoProxyURL(string, string) error { return ErrUnsupported }
func (unsupportedNetworkSetup) DisableAutoProxy(string) error        { return ErrUnsupported }
func (unsupportedNetworkSetup) DisableWebProxy(string) error         { return ErrUnsupported }
func (unsupportedNetworkSetup) SetWebProxyStates(string, bool, bool) error {
	return ErrUnsupported
}
func (unsupportedNetworkSetup) SetBypassDomains(string, []string) error { return ErrUnsupported }
func (unsupportedNetworkSetup) Status(string) (State, error)            { return State{}, ErrUnsupported }
func (unsupportedNetworkSetup) Services() ([]string, error)             { return nil, ErrUnsupported }

// NewPortDiagnostics returns explicit-unsupported port diagnostics off macOS.
func NewPortDiagnostics() PortDiagnostics { return unsupportedPortDiagnostics{} }

type unsupportedPortDiagnostics struct{}

func (unsupportedPortDiagnostics) HolderOf(int) (PortHolder, bool, error) {
	return PortHolder{}, false, ErrUnsupported
}
func (unsupportedPortDiagnostics) LegacyPACAgent() (bool, bool, string, error) {
	return false, false, "", ErrUnsupported
}
func (unsupportedPortDiagnostics) RemoveLegacyPACAgent() error { return ErrUnsupported }
