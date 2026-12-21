package v2raygrpclite

import (
	"context"
	"net"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/sagernet/sing-box/option"
	M "github.com/sagernet/sing/common/metadata"

	"golang.org/x/net/http2"
)

func newResetTestServer(t *testing.T) (string, <-chan string) {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	requests := make(chan string, 4)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case requests <- r.RemoteAddr:
		case <-r.Context().Done():
			return
		}
		w.WriteHeader(http.StatusOK)
		w.(http.Flusher).Flush()
		<-r.Context().Done()
	})
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go new(http2.Server).ServeConn(conn, &http2.ServeConnOpts{Handler: handler})
		}
	}()
	return listener.Addr().String(), requests
}

type closeSignalConn struct {
	net.Conn
	onClose func()
}

func (c *closeSignalConn) Close() error {
	c.onClose()
	return c.Conn.Close()
}

// lateSuccessDialer gates the first dial, ignores context cancellation while
// gated and returns a successful TCP connection after Close.
type lateSuccessDialer struct {
	started   chan struct{}
	release   chan struct{}
	closed    chan struct{}
	calls     atomic.Int32
	closeOnce sync.Once
}

func newLateSuccessDialer() *lateSuccessDialer {
	return &lateSuccessDialer{
		started: make(chan struct{}),
		release: make(chan struct{}),
		closed:  make(chan struct{}),
	}
}

func (d *lateSuccessDialer) signalClosed() {
	d.closeOnce.Do(func() { close(d.closed) })
}

func (d *lateSuccessDialer) DialContext(ctx context.Context, network string, dst M.Socksaddr) (net.Conn, error) {
	if d.calls.Add(1) == 1 {
		close(d.started)
		<-d.release
		conn, err := (&net.Dialer{}).DialContext(context.Background(), network, dst.String())
		if err != nil {
			return nil, err
		}
		return &closeSignalConn{Conn: conn, onClose: d.signalClosed}, nil
	}
	return (&net.Dialer{}).DialContext(ctx, network, dst.String())
}

func (d *lateSuccessDialer) ListenPacket(context.Context, M.Socksaddr) (net.PacketConn, error) {
	return nil, context.Canceled
}

func TestCloseCancelsInFlightDialAndClientStaysUsable(t *testing.T) {
	addr, requests := newResetTestServer(t)
	dialer := newLateSuccessDialer()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	client := NewClient(ctx, dialer, M.ParseSocksaddr(addr), option.V2RayGRPCOptions{}, nil).(*Client)
	t.Cleanup(func() { _ = client.Close() })

	first, err := client.DialContext(ctx)
	if err != nil {
		t.Fatal(err)
	}
	select {
	case <-dialer.started:
	case <-ctx.Done():
		t.Fatal("first dial did not start")
	}

	closeDone := make(chan struct{})
	go func() {
		_ = client.Close()
		close(closeDone)
	}()
	select {
	case <-closeDone:
	case <-ctx.Done():
		t.Fatal("Close waited for the in-flight dial")
	}

	close(dialer.release)
	select {
	case <-dialer.closed:
	case <-ctx.Done():
		t.Fatal("late successful dial left its raw connection open")
	}

	firstStream := first.(*GunConn)
	select {
	case <-firstStream.create:
		if firstStream.err == nil {
			t.Fatal("old-generation stream unexpectedly succeeded")
		}
	case <-ctx.Done():
		t.Fatal("old-generation stream was not failed")
	}
	select {
	case peer := <-requests:
		t.Fatalf("orphan request reached server from %s", peer)
	default:
	}

	second, err := client.DialContext(ctx)
	if err != nil {
		t.Fatal(err)
	}
	secondStream := second.(*GunConn)
	select {
	case <-secondStream.create:
		if secondStream.err != nil {
			t.Fatalf("healthy dial failed after reset: %v", secondStream.err)
		}
	case <-ctx.Done():
		t.Fatal("healthy dial did not complete after reset")
	}
	select {
	case <-requests:
	case <-ctx.Done():
		t.Fatal("healthy request did not reach server")
	}
	_ = first.Close()
	_ = second.Close()
}

type blockingHandshakeConn struct {
	started   chan struct{}
	closed    chan struct{}
	startOnce sync.Once
	closeOnce sync.Once
}

func newBlockingHandshakeConn() *blockingHandshakeConn {
	return &blockingHandshakeConn{
		started: make(chan struct{}),
		closed:  make(chan struct{}),
	}
}

func (c *blockingHandshakeConn) Read([]byte) (int, error) {
	<-c.closed
	return 0, net.ErrClosed
}

func (c *blockingHandshakeConn) Write([]byte) (int, error) {
	c.startOnce.Do(func() { close(c.started) })
	<-c.closed
	return 0, net.ErrClosed
}

func (c *blockingHandshakeConn) Close() error {
	c.closeOnce.Do(func() { close(c.closed) })
	return nil
}

func (c *blockingHandshakeConn) LocalAddr() net.Addr              { return nil }
func (c *blockingHandshakeConn) RemoteAddr() net.Addr             { return nil }
func (c *blockingHandshakeConn) SetDeadline(time.Time) error      { return nil }
func (c *blockingHandshakeConn) SetReadDeadline(time.Time) error  { return nil }
func (c *blockingHandshakeConn) SetWriteDeadline(time.Time) error { return nil }

type preRegistrationDialer struct {
	blocked *blockingHandshakeConn
	calls   atomic.Int32
}

func (d *preRegistrationDialer) DialContext(_ context.Context, network string, dst M.Socksaddr) (net.Conn, error) {
	if d.calls.Add(1) == 1 {
		return d.blocked, nil
	}
	return (&net.Dialer{}).DialContext(context.Background(), network, dst.String())
}

func (d *preRegistrationDialer) ListenPacket(context.Context, M.Socksaddr) (net.PacketConn, error) {
	return nil, context.Canceled
}

// TestCloseClosesDialReturnedConnBeforeRegistration stops http2 while it is
// writing the preface, after DialTLS returned but before the connection can be
// added to the transport pool.
func TestCloseClosesDialReturnedConnBeforeRegistration(t *testing.T) {
	addr, requests := newResetTestServer(t)
	blocked := newBlockingHandshakeConn()
	dialer := &preRegistrationDialer{blocked: blocked}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	client := NewClient(ctx, dialer, M.ParseSocksaddr(addr), option.V2RayGRPCOptions{}, nil).(*Client)
	t.Cleanup(func() { _ = client.Close() })

	first, err := client.DialContext(ctx)
	if err != nil {
		t.Fatal(err)
	}
	select {
	case <-blocked.started:
	case <-ctx.Done():
		t.Fatal("http2 never started using the dialed connection")
	}
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	select {
	case <-blocked.closed:
	default:
		t.Fatal("Close left the dial-returned connection open")
	}
	firstStream := first.(*GunConn)
	select {
	case <-firstStream.create:
		if firstStream.err == nil {
			t.Fatal("pre-registration stream unexpectedly succeeded")
		}
	case <-ctx.Done():
		t.Fatal("pre-registration stream was not failed")
	}
	select {
	case peer := <-requests:
		t.Fatalf("orphan request reached server from %s", peer)
	default:
	}

	second, err := client.DialContext(ctx)
	if err != nil {
		t.Fatal(err)
	}
	secondStream := second.(*GunConn)
	select {
	case <-secondStream.create:
		if secondStream.err != nil {
			t.Fatalf("healthy dial failed after reset: %v", secondStream.err)
		}
	case <-ctx.Done():
		t.Fatal("healthy dial did not complete after reset")
	}
	select {
	case <-requests:
	case <-ctx.Done():
		t.Fatal("healthy request did not reach server")
	}
	_ = first.Close()
	_ = second.Close()
}
