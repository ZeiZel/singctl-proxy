package v2raygrpclite

import (
	"context"
	"encoding/binary"
	"fmt"
	"net"
	"net/http"
	"sort"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/sagernet/sing-box/option"
	M "github.com/sagernet/sing/common/metadata"
	"golang.org/x/net/http2"
)

// writeGate applies controlled backpressure to the first (busy) TCP socket.
// Once armed it holds the next server write until released, which stalls every
// HTTP/2 stream sharing that connection without touching a second socket.
type writeGate struct {
	armed   atomic.Bool
	blocked chan struct{}
	release chan struct{}
	once    sync.Once
	relOnce sync.Once
}

func newWriteGate() *writeGate {
	return &writeGate{blocked: make(chan struct{}), release: make(chan struct{})}
}

type gatedConn struct {
	net.Conn
	gate *writeGate
}

func (c *gatedConn) Write(p []byte) (int, error) {
	if c.gate.armed.Load() {
		c.gate.once.Do(func() { close(c.gate.blocked) })
		<-c.gate.release
	}
	return c.Conn.Write(p)
}

type firstConnListener struct {
	net.Listener
	gate       *writeGate
	wrapped    atomic.Bool
	accepted   *atomic.Int32
	secondOpen chan struct{}
	secondOnce sync.Once
}

func (l *firstConnListener) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	n := l.accepted.Add(1)
	if n == 2 {
		l.secondOnce.Do(func() { close(l.secondOpen) })
	}
	if l.wrapped.CompareAndSwap(false, true) {
		return &gatedConn{Conn: c, gate: l.gate}, nil
	}
	return c, nil
}

type countDialer struct{ dials *atomic.Int32 }

func (d countDialer) DialContext(ctx context.Context, network string, dst M.Socksaddr) (net.Conn, error) {
	d.dials.Add(1)
	return (&net.Dialer{}).DialContext(ctx, network, dst.String())
}

func (countDialer) ListenPacket(context.Context, M.Socksaddr) (net.PacketConn, error) {
	return nil, context.Canceled
}

func grpcFrame(payload []byte) []byte {
	frame := make([]byte, 6+binary.MaxVarintLen64+len(payload))
	frame[0] = 0
	var lenBuf [binary.MaxVarintLen64]byte
	n := binary.PutUvarint(lenBuf[:], uint64(len(payload)))
	binary.BigEndian.PutUint32(frame[1:5], uint32(1+n+len(payload)))
	frame[5] = 0x0A
	copy(frame[6:], lenBuf[:n])
	copy(frame[6+n:], payload)
	return frame[:6+n+len(payload)]
}

type isolationEnv struct {
	listener       net.Listener
	client         *Client
	gate           *writeGate
	dials          atomic.Int32
	accepted       atomic.Int32
	requests       atomic.Int32
	busyStarted    chan struct{}
	busyFirstFrame chan struct{}
	busyRead       chan struct{}
	smallStarted   chan struct{}
	secondOpen     chan struct{}
	busyOnce       sync.Once
	firstOnce      sync.Once
	busyReadOnce   sync.Once
	smallOnce      sync.Once
	cancel         context.CancelFunc
	closeOnce      sync.Once
}

// startIsolationEnv serves real HTTP/2 (h2c) over loopback. The first request
// is a sustained DOWNLOAD: the server continuously writes valid gRPC data
// frames. The first accepted TCP socket is wrapped by writeGate so a test can
// arm backpressure after the download begins.
func startIsolationEnv(t testing.TB, limit uint8) *isolationEnv {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	env := &isolationEnv{
		gate:           newWriteGate(),
		busyStarted:    make(chan struct{}),
		busyFirstFrame: make(chan struct{}),
		busyRead:       make(chan struct{}),
		smallStarted:   make(chan struct{}),
		secondOpen:     make(chan struct{}),
	}
	listener := &firstConnListener{
		Listener:   ln,
		gate:       env.gate,
		accepted:   &env.accepted,
		secondOpen: env.secondOpen,
	}
	env.listener = listener
	bigPayload := make([]byte, 32*1024)
	bigFrame := grpcFrame(bigPayload)
	smallFrame := grpcFrame([]byte("pong"))
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		idx := env.requests.Add(1)
		flusher, _ := w.(http.Flusher)
		if idx == 1 {
			w.Header().Set("Content-Type", "application/grpc")
			w.WriteHeader(http.StatusOK)
			if flusher != nil {
				flusher.Flush()
			}
			env.busyOnce.Do(func() { close(env.busyStarted) })
			if _, err := w.Write(bigFrame); err != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
			env.firstOnce.Do(func() { close(env.busyFirstFrame) })
			for {
				if r.Context().Err() != nil {
					return
				}
				if _, err := w.Write(bigFrame); err != nil {
					return
				}
				if flusher != nil {
					flusher.Flush()
				}
			}
		}
		env.smallOnce.Do(func() { close(env.smallStarted) })
		w.Header().Set("Content-Type", "application/grpc")
		w.WriteHeader(http.StatusOK)
		if flusher != nil {
			flusher.Flush()
		}
		buf := make([]byte, 4096)
		n, err := r.Body.Read(buf)
		if err != nil || n == 0 {
			return
		}
		_, _ = w.Write(smallFrame)
		if flusher != nil {
			flusher.Flush()
		}
	})
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				new(http2.Server).ServeConn(c, &http2.ServeConnOpts{Handler: handler})
			}(conn)
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	env.cancel = cancel
	env.client = NewClient(
		ctx,
		countDialer{dials: &env.dials},
		M.ParseSocksaddr(ln.Addr().String()),
		option.V2RayGRPCOptions{MaxTransports: limit},
		nil,
	).(*Client)
	t.Cleanup(env.close)
	return env
}

func (e *isolationEnv) releaseGate() { e.gate.relOnce.Do(func() { close(e.gate.release) }) }

func (e *isolationEnv) close() {
	e.closeOnce.Do(func() {
		e.releaseGate()
		e.cancel()
		_ = e.client.Close()
		_ = e.listener.Close()
	})
}

// startBusy opens the long-lived download stream and arms first-socket
// backpressure only after the download has started. Returns the live busy conn
// and a cancel func for the test.
func (e *isolationEnv) startBusy(t testing.TB) (net.Conn, context.CancelFunc) {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	conn, err := e.client.DialContext(ctx)
	if err != nil {
		cancel()
		t.Fatal(err)
	}
	waitEvent := func(name string, ch <-chan struct{}) {
		t.Helper()
		select {
		case <-ch:
		case <-time.After(3 * time.Second):
			cancel()
			t.Fatalf("timed out waiting for %s", name)
		}
	}
	waitEvent("busy download start", e.busyStarted)
	// Consume download bytes through the real gRPC framing so the transfer is a
	// genuine ongoing download, not an idle request.
	go func() {
		buf := make([]byte, 64*1024)
		first := true
		for {
			if _, err := conn.Read(buf); err != nil {
				return
			}
			if first {
				first = false
				e.busyReadOnce.Do(func() { close(e.busyRead) })
			}
		}
	}()
	waitEvent("busy first download frame", e.busyFirstFrame)
	// Wait until the CLIENT consumed that first frame: response headers have
	// then been recorded, so the transport slot is marked ready before the
	// concurrent small request is started. Without this, a slow (e.g. -race)
	// scheduler could start the second request while the first slot is still
	// pending, which intentionally shares the cold-start transport.
	waitEvent("busy first download frame on client", e.busyRead)
	e.gate.armed.Store(true)
	waitEvent("controlled first-socket backpressure", e.gate.blocked)
	return conn, cancel
}

func (e *isolationEnv) smallRequest(t testing.TB, ctx context.Context) (time.Duration, error) {
	t.Helper()
	start := time.Now()
	conn, err := e.client.DialContext(ctx)
	if err != nil {
		return time.Since(start), err
	}
	defer conn.Close()
	if _, err := conn.Write([]byte("ping")); err != nil {
		return time.Since(start), err
	}
	buf := make([]byte, 64)
	n, err := conn.Read(buf)
	if err != nil {
		return time.Since(start), err
	}
	if string(buf[:n]) != "pong" {
		return time.Since(start), fmt.Errorf("small response = %q, want pong", buf[:n])
	}
	return time.Since(start), nil
}

func percentiles(samples []time.Duration) (p50, p95 time.Duration) {
	sorted := append([]time.Duration(nil), samples...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i] < sorted[j] })
	if len(sorted) == 0 {
		return 0, 0
	}
	p50 = sorted[len(sorted)/2]
	idx95 := (len(sorted)*95 + 99) / 100
	if idx95 > len(sorted) {
		idx95 = len(sorted)
	}
	p95 = sorted[idx95-1]
	return p50, p95
}

// TestSmallRequestIsolation drives one sustained DOWNLOAD and one concurrent
// small request. Socket separation is asserted by server/client events while
// the first socket is held under controlled backpressure; elapsed time is
// logged for diagnostics only (no wall-clock pass/fail threshold).
func TestSmallRequestIsolation(t *testing.T) {
	for _, tc := range []struct {
		limit       uint8
		wantSockets int32
	}{
		{limit: 1, wantSockets: 1},
		{limit: 2, wantSockets: 2},
	} {
		t.Run(fmt.Sprintf("transports-%d", tc.limit), func(t *testing.T) {
			env := startIsolationEnv(t, tc.limit)
			busy, cancelBusy := env.startBusy(t)
			defer func() {
				cancelBusy()
				_ = busy.Close()
				env.close()
			}()

			reqCtx, cancelReq := context.WithTimeout(context.Background(), 8*time.Second)
			defer cancelReq()
			type result struct {
				lat time.Duration
				err error
			}
			done := make(chan result, 1)
			start := time.Now()
			go func() {
				lat, err := env.smallRequest(t, reqCtx)
				done <- result{lat, err}
			}()
			select {
			case <-env.smallStarted:
			case <-time.After(3 * time.Second):
				t.Fatal("small request did not reach server")
			}

			if tc.limit == 1 {
				// Same transport: the small response is blocked behind the
				// gated first socket; no second socket may open.
				select {
				case <-env.secondOpen:
					t.Fatal("limit 1 unexpectedly opened a second TCP socket")
				default:
				}
				select {
				case r := <-done:
					t.Fatalf("limit 1 small request completed while first socket was gated: lat=%v err=%v", r.lat, r.err)
				default:
				}
				if got := env.accepted.Load(); got != 1 {
					t.Fatalf("limit 1 accepted sockets while gated = %d, want 1", got)
				}
				env.releaseGate()
				r := <-done
				if r.err != nil {
					t.Fatalf("small request after gate release: %v", r.err)
				}
				if got := env.accepted.Load(); got != tc.wantSockets {
					t.Fatalf("limit 1 accepted sockets = %d, want 1", got)
				}
				if got := env.dials.Load(); got != 1 {
					t.Fatalf("limit 1 dials = %d, want 1", got)
				}
				if got := len(env.client.transports); got != 1 {
					t.Fatalf("limit 1 transport slots = %d, want 1", got)
				}
				t.Logf("limit 1: small request completed after first-socket gate release in %v (request started %v ago)", r.lat, time.Since(start))
				return
			}

			// Adaptive 2: the busy slot is active, so the small request must
			// open and use the second socket and complete BEFORE gate release.
			select {
			case <-env.secondOpen:
			case <-time.After(3 * time.Second):
				t.Fatal("adaptive 2 did not open a second TCP socket for the concurrent small request")
			}
			r := <-done
			if r.err != nil {
				t.Fatalf("small request on second socket: %v", r.err)
			}
			if got := env.accepted.Load(); got != tc.wantSockets {
				t.Fatalf("adaptive 2 accepted sockets = %d, want 2", got)
			}
			if got := env.dials.Load(); got != 2 {
				t.Fatalf("adaptive 2 dials = %d, want 2", got)
			}
			if got := len(env.client.transports); got != 2 {
				t.Fatalf("adaptive 2 transport slots = %d, want 2", got)
			}
			t.Logf("limit 2: small request isolated on second socket in %v while first socket remained gated", r.lat)
		})
	}
}

// BenchmarkSmallRequestIsolation measures p50/p95 with production adaptive
// options under a controlled download/backpressure hold; metrics are reported,
// not asserted.
func BenchmarkSmallRequestIsolation(b *testing.B) {
	for _, limit := range []uint8{1, 2} {
		b.Run(fmt.Sprintf("transports-%d", limit), func(b *testing.B) {
			const releaseAfter = 20 * time.Millisecond
			latencies := make([]time.Duration, 0, b.N)
			var sockets, dials, transports int
			for i := 0; i < b.N; i++ {
				env := startIsolationEnv(b, limit)
				busy, cancelBusy := env.startBusy(b)
				reqCtx, cancelReq := context.WithTimeout(context.Background(), 5*time.Second)
				type result struct {
					lat time.Duration
					err error
				}
				done := make(chan result, 1)
				go func() {
					lat, err := env.smallRequest(b, reqCtx)
					done <- result{lat, err}
				}()
				select {
				case <-env.smallStarted:
				case <-time.After(3 * time.Second):
					b.Fatal("small request did not reach server")
				}
				released := false
				release := func() {
					if !released {
						released = true
						env.releaseGate()
					}
				}
				var r result
				select {
				case r = <-done:
					release()
				case <-time.After(releaseAfter):
					release()
					r = <-done
				}
				if r.err != nil {
					b.Fatal(r.err)
				}
				latencies = append(latencies, r.lat)
				sockets = int(env.accepted.Load())
				dials = int(env.dials.Load())
				transports = len(env.client.transports)
				cancelReq()
				cancelBusy()
				_ = busy.Close()
				env.close()
			}
			p50, p95 := percentiles(latencies)
			b.ReportMetric(float64(p50.Microseconds())/1000, "p50-ms")
			b.ReportMetric(float64(p95.Microseconds())/1000, "p95-ms")
			b.ReportMetric(float64(sockets), "sockets")
			b.ReportMetric(float64(dials), "dials")
			b.ReportMetric(float64(transports), "transports")
		})
	}
}
