package urltest

import (
	"context"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"testing"
	"time"

	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

type loopbackDialer struct{}

func (loopbackDialer) DialContext(ctx context.Context, network string, dst M.Socksaddr) (net.Conn, error) {
	return (&net.Dialer{}).DialContext(ctx, network, dst.String())
}

func (loopbackDialer) ListenPacket(context.Context, M.Socksaddr) (net.PacketConn, error) {
	return nil, context.Canceled
}

var _ N.Dialer = loopbackDialer{}

func TestClampDelay(t *testing.T) {
	cases := []struct {
		name string
		in   time.Duration
		want uint16
	}{
		{"zero rounds up to 1ms", 0, 1},
		{"sub-millisecond rounds up to 1ms", 250 * time.Microsecond, 1},
		{"just under 1ms rounds up to 1ms", 999 * time.Microsecond, 1},
		{"exact 1ms stays 1", time.Millisecond, 1},
		{"fractional ms truncates", 1500 * time.Microsecond, 1},
		{"ordinary sample", 42 * time.Millisecond, 42},
		{"max stable sample", 65535 * time.Millisecond, 65535},
		{"overflow saturates", 65536 * time.Millisecond, 65535},
		{"very large saturates", 24 * time.Hour, 65535},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := clampDelay(tc.in); got != tc.want {
				t.Fatalf("clampDelay(%v) = %d, want %d", tc.in, got, tc.want)
			}
		})
	}
}

func TestURLTestSuccessfulLoopbackIsNeverZero(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodHead {
			t.Errorf("method = %s, want HEAD", r.Method)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer srv.Close()

	u, err := url.Parse(srv.URL)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	delay, err := URLTest(ctx, srv.URL, loopbackDialer{})
	if err != nil {
		t.Fatalf("URLTest(%s): %v", u.Host, err)
	}
	if delay == 0 {
		t.Fatal("successful URLTest returned 0 (reserved for failure/unknown)")
	}
}

func TestURLTestFailureStaysZero(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := ln.Addr().String()
	ln.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	delay, err := URLTest(ctx, "http://"+addr+"/health", loopbackDialer{})
	if err == nil {
		t.Fatal("URLTest against closed listener unexpectedly succeeded")
	}
	if delay != 0 {
		t.Fatalf("failed URLTest delay = %d, want 0", delay)
	}
}
