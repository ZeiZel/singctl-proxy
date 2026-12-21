package v2raygrpclite

import (
	"context"
	"net"
	"sync"

	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

// clientGeneration owns dial cancellation and the raw connections created for
// one set of HTTP/2 transports. Closing it cancels every in-flight dial and
// closes raw connections even if they have not reached the http2 pool yet.
type clientGeneration struct {
	ctx    context.Context
	cancel context.CancelFunc

	mu     sync.Mutex
	closed bool
	conns  map[*trackedConn]struct{}
}

func newClientGeneration(parent context.Context) *clientGeneration {
	if parent == nil {
		parent = context.Background()
	}
	ctx, cancel := context.WithCancel(parent)
	return &clientGeneration{
		ctx:    ctx,
		cancel: cancel,
		conns:  make(map[*trackedConn]struct{}),
	}
}

// withCancel gates a whole DialTLS call on the generation context so a reset
// cancels TLS handshakes as well as raw dials, and rejects a connection that
// completes just as the generation closes.
func (g *clientGeneration) withCancel(ctx context.Context, dial func(context.Context) (net.Conn, error)) (net.Conn, error) {
	g.mu.Lock()
	closed := g.closed
	g.mu.Unlock()
	if closed {
		return nil, context.Canceled
	}
	dialCtx, cancelDial := context.WithCancel(ctx)
	stop := context.AfterFunc(g.ctx, cancelDial)
	defer func() {
		stop()
		cancelDial()
	}()
	conn, err := dial(dialCtx)
	if err != nil {
		return nil, err
	}
	g.mu.Lock()
	closed = g.closed
	g.mu.Unlock()
	if closed {
		_ = conn.Close()
		return nil, context.Canceled
	}
	return conn, nil
}

func (g *clientGeneration) trackDial(ctx context.Context, dial func(context.Context) (net.Conn, error)) (net.Conn, error) {
	g.mu.Lock()
	closed := g.closed
	g.mu.Unlock()
	if closed {
		return nil, context.Canceled
	}

	dialCtx, cancelDial := context.WithCancel(ctx)
	stop := context.AfterFunc(g.ctx, cancelDial)
	defer func() {
		stop()
		cancelDial()
	}()

	conn, err := dial(dialCtx)
	if err != nil {
		return nil, err
	}

	g.mu.Lock()
	if g.closed {
		g.mu.Unlock()
		_ = conn.Close()
		return nil, context.Canceled
	}
	tracked := &trackedConn{Conn: conn, gen: g}
	g.conns[tracked] = struct{}{}
	g.mu.Unlock()
	return tracked, nil
}

func (g *clientGeneration) close() {
	g.mu.Lock()
	if g.closed {
		g.mu.Unlock()
		return
	}
	g.closed = true
	conns := make([]*trackedConn, 0, len(g.conns))
	for conn := range g.conns {
		conns = append(conns, conn)
	}
	g.mu.Unlock()

	g.cancel()
	for _, conn := range conns {
		_ = conn.Close()
	}
}

func (g *clientGeneration) unregister(conn *trackedConn) {
	g.mu.Lock()
	delete(g.conns, conn)
	g.mu.Unlock()
}

type trackedConn struct {
	net.Conn
	gen       *clientGeneration
	closeOnce sync.Once
}

func (c *trackedConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		c.gen.unregister(c)
		err = c.Conn.Close()
	})
	return err
}

// generationDialer applies the generation's cancellation and tracking below
// TLS so the final *tls.Conn returned to http2.Transport keeps its concrete
// type and optional interfaces.
type generationDialer struct {
	dialer N.Dialer
	gen    *clientGeneration
}

func (d *generationDialer) DialContext(ctx context.Context, network string, destination M.Socksaddr) (net.Conn, error) {
	return d.gen.trackDial(ctx, func(dialCtx context.Context) (net.Conn, error) {
		return d.dialer.DialContext(dialCtx, network, destination)
	})
}

func (d *generationDialer) ListenPacket(ctx context.Context, destination M.Socksaddr) (net.PacketConn, error) {
	return d.dialer.ListenPacket(ctx, destination)
}
