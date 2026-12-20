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

// Each dial observes the actual TCP peer. A zero status holds headers back,
// so the next dial races neither the server nor a sleep-based assertion.
func poolServer(t *testing.T, limit uint8) (*Client, func(int) (*GunConn, string)) {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	t.Cleanup(cancel)
	t.Cleanup(func() { listener.Close() })
	type request struct {
		peer  string
		reply chan int
	}
	requests := make(chan request)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		req := request{r.RemoteAddr, make(chan int, 1)}
		select {
		case requests <- req:
		case <-ctx.Done():
			return
		}
		select {
		case code := <-req.reply:
			if code != 0 {
				w.WriteHeader(code)
				w.(http.Flusher).Flush()
			}
		case <-ctx.Done():
			return
		}
		select {
		case <-r.Context().Done():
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
	client := NewClient(ctx, testDialer{}, M.ParseSocksaddr(listener.Addr().String()), option.V2RayGRPCOptions{MaxTransports: limit}, nil).(*Client)
	t.Cleanup(func() { client.Close() })
	dial := func(status int) (*GunConn, string) {
		t.Helper()
		conn, err := client.DialContext(ctx)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		stream := conn.(*GunConn)
		select {
		case req := <-requests:
			req.reply <- status
			if status != 0 {
				select {
				case <-stream.create:
					if (stream.err == nil) != (status == http.StatusOK) {
						t.Fatalf("status %d yielded %v", status, stream.err)
					}
				case <-ctx.Done():
					t.Fatal(ctx.Err())
				}
			}
			return stream, req.peer
		case <-ctx.Done():
			t.Fatal(ctx.Err())
			return nil, ""
		}
	}
	return client, dial
}

func TestSingleTransportByDefault(t *testing.T) {
	for _, limit := range []uint8{0, 1} {
		_, dial := poolServer(t, limit)
		_, first := dial(200)
		if _, peer := dial(200); peer != first {
			t.Fatalf("limit %d opened another transport", limit)
		}
	}
}

func TestColdStartAndStalledExpansion(t *testing.T) {
	_, dial := poolServer(t, 4)
	_, first := dial(0)
	if _, peer := dial(200); peer != first {
		t.Fatal("expanded before the first successful response")
	}
	pending, second := dial(0)
	if second == first {
		t.Fatal("no isolation after the first transport succeeded")
	}
	if _, peer := dial(200); peer != first {
		t.Fatal("a stalled expansion should leave the working transport available")
	}
	pending.Close()
	if _, peer := dial(200); peer != second {
		t.Fatal("caller cancellation penalized the extra transport")
	}
}

func TestFailedExpansionBacksOff(t *testing.T) {
	_, dial := poolServer(t, 4)
	_, first := dial(200)
	if _, peer := dial(503); peer == first {
		t.Fatal("expected an independent connection")
	}
	if _, peer := dial(200); peer != first {
		t.Fatal("expanded again immediately after an upstream failure")
	}
}

func TestTransportLimitAndReuse(t *testing.T) {
	client, dial := poolServer(t, 2)
	_, first := dial(200)
	conn, second := dial(200)
	if first == second {
		t.Fatal("concurrent streams shared one connection")
	}
	conn.Close()
	if _, peer := dial(200); peer != second {
		t.Fatal("did not reuse the free connection")
	}
	if _, peer := dial(200); peer != first && peer != second {
		t.Fatal("exceeded limit of two transports")
	}
	prev := client.transports[0].transport
	client.Close()
	if client.transports[0].transport == prev {
		t.Fatal("late connection attempts can populate the reset pool")
	}
	if _, peer := dial(200); peer == first || peer == second {
		t.Fatal("reset reused an old connection")
	}
}

func TestTransportCooldownAndIdleExpiry(t *testing.T) {
	client, _ := poolServer(t, 3)
	now := time.Now()
	primary := &client.transports[0]
	secondary := &client.transports[1]
	primary.ready, primary.active = true, 1
	secondary.retryAfter = now.Add(expansionBackoff)
	if client.pick(now) != primary {
		t.Fatal("an unused slot bypassed the cooldown")
	}
	if client.pick(secondary.retryAfter) != secondary {
		t.Fatal("did not allow expansion after cooldown")
	}
	primary.active, primary.idleSince = 0, now
	secondary.ready, secondary.active = true, 1
	if client.pick(now.Add(transportIdleTimeout)) != primary || primary.ready {
		t.Fatal("expired transport must be revalidated")
	}
	primary.active = 1
	if client.pick(now.Add(transportIdleTimeout)) != secondary {
		t.Fatal("expanded again during revalidation")
	}
}

func TestAllTransportsReset(t *testing.T) {
	client, dial := poolServer(t, 4)
	var streams []*GunConn
	seen := make(map[string]bool)
	for i := 0; i < 4; i++ {
		stream, peer := dial(200)
		seen[peer] = true
		streams = append(streams, stream)
	}
	if len(seen) != 4 {
		t.Fatalf("got %d transports under sustained concurrency", len(seen))
	}
	client.Close()
	for _, stream := range streams {
		if _, err := stream.Read(make([]byte, 1)); err == nil {
			t.Fatal("stream survived reset")
		}
		stream.Close()
	}
	_, first := dial(0)
	if _, peer := dial(0); peer != first || seen[peer] {
		t.Fatal("reset did not return to a single cold transport")
	}
}
