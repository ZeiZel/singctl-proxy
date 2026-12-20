package v2raygrpclite

import (
	"context"
	"net"
	"net/http"
	"testing"
	"time"

	"github.com/sagernet/sing-box/option"
	M "github.com/sagernet/sing/common/metadata"

	"golang.org/x/net/http2"
)

func TestConcurrentStreamsUseIndependentConnections(t *testing.T) {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	peers := make(chan string)
	closed := make(chan struct{}, 6)
	// Keep every stream open, including its response headers. A second
	// request must be able to use a different TCP connection immediately.
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case peers <- r.RemoteAddr:
		case <-ctx.Done():
			return
		}
		select {
		case <-r.Context().Done():
			closed <- struct{}{}
		case <-ctx.Done():
		}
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
	client := NewClient(ctx, testDialer{}, M.ParseSocksaddr(listener.Addr().String()), option.V2RayGRPCOptions{}, nil)
	defer client.Close()
	dial := func() (net.Conn, string) {
		t.Helper()
		conn, err := client.DialContext(ctx)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		select {
		case peer := <-peers:
			return conn, peer
		case <-ctx.Done():
			t.Fatal(ctx.Err())
			return nil, ""
		}
	}
	_, first := dial()
	secondConn, second := dial()
	if first == second {
		t.Fatal("two pending streams shared a TCP connection")
	}
	secondConn.Close()
	_, reused := dial()
	if reused != second {
		t.Fatal("did not reuse the free connection")
	}
	unique := make(map[string]bool)
	unique[first], unique[second] = true, true
	for i := 0; i < 2; i++ {
		_, peer := dial()
		unique[peer] = true
	}
	if len(unique) != 4 {
		t.Fatalf("got %d TCP connections for four concurrent streams, want 4", len(unique))
	}
	if _, peer := dial(); !unique[peer] {
		t.Fatal("fifth stream did not share an existing connection")
	}
	client.Close()
	for i := 0; i < 6; i++ {
		select {
		case <-closed:
		case <-ctx.Done():
			t.Fatalf("only %d of 6 requests closed", i)
		}
	}
}
