package group

import (
	"context"
	"net"
	"sync/atomic"
	"testing"
	"time"

	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/adapter/outbound"
	"github.com/sagernet/sing-box/common/interrupt"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

type selectorFakeOutbound struct {
	outbound.Adapter
	dial   func(ctx context.Context, network string, destination M.Socksaddr) (net.Conn, error)
	listen func(ctx context.Context, destination M.Socksaddr) (net.PacketConn, error)
}

func (f *selectorFakeOutbound) DialContext(ctx context.Context, network string, destination M.Socksaddr) (net.Conn, error) {
	return f.dial(ctx, network, destination)
}

func (f *selectorFakeOutbound) ListenPacket(ctx context.Context, destination M.Socksaddr) (net.PacketConn, error) {
	if f.listen != nil {
		return f.listen(ctx, destination)
	}
	return nil, nil
}

type selectorFakeHandler struct {
	selectorFakeOutbound
	handlerCalled atomic.Bool
}

func (f *selectorFakeHandler) NewConnectionEx(context.Context, net.Conn, adapter.InboundContext, N.CloseHandlerFunc) {
	f.handlerCalled.Store(true)
}

type closeTrackingConn struct {
	net.Conn
	closed atomic.Bool
}

func (c *closeTrackingConn) Close() error {
	c.closed.Store(true)
	return c.Conn.Close()
}

func newSelectorForTest(selected adapter.Outbound, alternative adapter.Outbound) *Selector {
	s := &Selector{
		Adapter:                      outbound.NewAdapter("selector", "", []string{N.NetworkTCP, N.NetworkUDP}, nil),
		tags:                         []string{"old", "new"},
		defaultTag:                   "old",
		outbounds:                    map[string]adapter.Outbound{"old": selected, "new": alternative},
		interruptGroup:               interrupt.NewGroup(),
		interruptExternalConnections: true,
	}
	s.selected.Store(selected)
	return s
}

func TestSelector_SelectOutboundRetiresTrackedConnection(t *testing.T) {
	var oldClosed atomic.Bool
	var newUsed atomic.Bool
	mkConn := func(track *atomic.Bool) net.Conn {
		left, right := net.Pipe()
		go func() {
			buf := make([]byte, 1)
			_, _ = right.Read(buf)
			_ = right.Close()
		}()
		c := &closeTrackingConn{Conn: left}
		if track != nil {
			// Wrap Close to also set caller's flag.
			return &flagConn{Conn: c, flag: track}
		}
		return c
	}
	oldOut := &selectorFakeOutbound{Adapter: outbound.NewAdapter("fake", "old", nil, nil), dial: func(context.Context, string, M.Socksaddr) (net.Conn, error) {
		return mkConn(&oldClosed), nil
	}}
	newOut := &selectorFakeOutbound{Adapter: outbound.NewAdapter("fake", "new", nil, nil), dial: func(context.Context, string, M.Socksaddr) (net.Conn, error) {
		newUsed.Store(true)
		return mkConn(nil), nil
	}}
	s := newSelectorForTest(oldOut, newOut)
	conn, err := s.DialContext(interrupt.ContextWithIsExternalConnection(context.Background()), N.NetworkTCP, M.Socksaddr{})
	if err != nil || conn == nil {
		t.Fatalf("initial DialContext = (%v,%v)", conn, err)
	}
	if !s.SelectOutbound("new") {
		t.Fatal("SelectOutbound(new) failed")
	}
	if !oldClosed.Load() {
		t.Fatal("switch did not close established old connection")
	}
	conn2, err := s.DialContext(interrupt.ContextWithIsExternalConnection(context.Background()), N.NetworkTCP, M.Socksaddr{})
	if err != nil || conn2 == nil {
		t.Fatalf("new DialContext = (%v,%v)", conn2, err)
	}
	if !newUsed.Load() {
		t.Fatal("new DialContext did not use new selected outbound")
	}
	_ = conn2.Close()
}

type flagConn struct {
	net.Conn
	flag *atomic.Bool
}

func (c *flagConn) Close() error {
	c.flag.Store(true)
	return c.Conn.Close()
}

func TestSelector_DoesNotPublishInFlightDialAfterSwitch(t *testing.T) {
	entered := make(chan struct{})
	release := make(chan struct{})
	var oldClosed atomic.Bool
	oldOut := &selectorFakeOutbound{Adapter: outbound.NewAdapter("fake", "old", nil, nil), dial: func(context.Context, string, M.Socksaddr) (net.Conn, error) {
		close(entered)
		<-release
		left, right := net.Pipe()
		_ = right.Close()
		return &flagConn{Conn: left, flag: &oldClosed}, nil
	}}
	newOut := &selectorFakeOutbound{Adapter: outbound.NewAdapter("fake", "new", nil, nil), dial: func(context.Context, string, M.Socksaddr) (net.Conn, error) {
		left, right := net.Pipe()
		_ = right.Close()
		return left, nil
	}}
	s := newSelectorForTest(oldOut, newOut)

	type result struct {
		conn net.Conn
		err  error
	}
	done := make(chan result, 1)
	go func() {
		conn, err := s.DialContext(interrupt.ContextWithIsExternalConnection(context.Background()), N.NetworkTCP, M.Socksaddr{})
		done <- result{conn, err}
	}()
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		t.Fatal("old dial never started")
	}
	if !s.SelectOutbound("new") {
		t.Fatal("SelectOutbound(new) failed")
	}
	close(release)
	select {
	case r := <-done:
		if r.err == nil || r.conn != nil {
			t.Fatalf("in-flight old dial published conn=%v err=%v, want error and closed conn", r.conn, r.err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("DialContext did not finish after switch")
	}
	if !oldClosed.Load() {
		t.Fatal("in-flight old connection was not closed")
	}
}

func TestSelector_LegacyHandlerPathUnchangedWhenInterruptDisabled(t *testing.T) {
	handler := &selectorFakeHandler{
		selectorFakeOutbound: selectorFakeOutbound{
			Adapter: outbound.NewAdapter("fake", "old", nil, nil),
			dial: func(context.Context, string, M.Socksaddr) (net.Conn, error) {
				t.Fatal("legacy handler path unexpectedly dialed through selector")
				return nil, nil
			},
		},
	}
	other := &selectorFakeOutbound{Adapter: outbound.NewAdapter("fake", "new", nil, nil)}
	s := &Selector{
		Adapter:                      outbound.NewAdapter("selector", "", []string{N.NetworkTCP, N.NetworkUDP}, nil),
		tags:                         []string{"old", "new"},
		outbounds:                    map[string]adapter.Outbound{"old": handler, "new": other},
		interruptGroup:               interrupt.NewGroup(),
		interruptExternalConnections: false,
	}
	s.selected.Store(handler)
	var nilConn net.Conn
	// Deliberately no connection manager wired: delegating to the selected
	// ConnectionHandlerEx must work even without the tracked path.
	s.NewConnectionEx(context.Background(), nilConn, adapter.InboundContext{}, nil)
	if !handler.handlerCalled.Load() {
		t.Fatal("legacy ConnectionHandlerEx was not invoked when interrupt is disabled")
	}
}
