package v2raygrpclite

import (
	"context"
	"io"
	"net"
	"net/http"
	"net/url"
	"sync"
	"time"

	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/common/tls"
	"github.com/sagernet/sing-box/option"
	"github.com/sagernet/sing-box/transport/v2rayhttp"
	E "github.com/sagernet/sing/common/exceptions"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"

	"golang.org/x/net/http2"
)

var _ adapter.V2RayClientTransport = (*Client)(nil)

var defaultClientHeader = http.Header{
	"Content-Type": []string{"application/grpc"},
	"User-Agent":   []string{"grpc-go/1.48.0"},
	"TE":           []string{"trailers"},
}

const responseHeaderTimeout = 30 * time.Second

// Each transport owns an independent HTTP/2 connection pool. A stalled TCP
// connection then affects only a subset of concurrent tunnels.
const transportCount = 4

type clientTransport struct {
	transport *http2.Transport
	active    int
}

type Client struct {
	ctx        context.Context
	serverAddr M.Socksaddr
	mu         sync.Mutex
	transports [transportCount]clientTransport
	options    option.V2RayGRPCOptions
	url        *url.URL
	host       string
}

func NewClient(ctx context.Context, dialer N.Dialer, serverAddr M.Socksaddr, options option.V2RayGRPCOptions, tlsConfig tls.Config) adapter.V2RayClientTransport {
	var host string
	if tlsConfig != nil && tlsConfig.ServerName() != "" {
		host = M.ParseSocksaddrHostPort(tlsConfig.ServerName(), serverAddr.Port).String()
	} else {
		host = serverAddr.String()
	}
	client := &Client{
		ctx:        ctx,
		serverAddr: serverAddr,
		options:    options,
		url: &url.URL{
			Scheme:  "https",
			Host:    serverAddr.String(),
			Path:    "/" + options.ServiceName + "/Tun",
			RawPath: "/" + url.PathEscape(options.ServiceName) + "/Tun",
		},
		host: host,
	}
	var dialTLS func(context.Context, string, string, *tls.STDConfig) (net.Conn, error)
	if tlsConfig == nil {
		dialTLS = func(ctx context.Context, network, addr string, cfg *tls.STDConfig) (net.Conn, error) {
			return dialer.DialContext(ctx, network, M.ParseSocksaddr(addr))
		}
	} else {
		if len(tlsConfig.NextProtos()) == 0 {
			tlsConfig.SetNextProtos([]string{http2.NextProtoTLS})
		}
		tlsDialer := tls.NewDialer(dialer, tlsConfig)
		dialTLS = func(ctx context.Context, network, addr string, cfg *tls.STDConfig) (net.Conn, error) {
			return tlsDialer.DialTLSContext(ctx, M.ParseSocksaddr(addr))
		}
	}
	for i := range client.transports {
		client.transports[i].transport = &http2.Transport{
			DialTLSContext:     dialTLS,
			ReadIdleTimeout:    time.Duration(options.IdleTimeout),
			PingTimeout:        time.Duration(options.PingTimeout),
			DisableCompression: true,
			IdleConnTimeout:    90 * time.Second,
		}
	}

	return client
}

// Prefer the first minimum so sequential requests keep reusing one connection.
// Count pending requests too, before their RoundTrip goroutines start.
func (c *Client) acquire() (*http2.Transport, func()) {
	c.mu.Lock()
	defer c.mu.Unlock()
	slot := &c.transports[0]
	for i := 1; i < len(c.transports); i++ {
		if c.transports[i].active < slot.active {
			slot = &c.transports[i]
		}
	}
	slot.active++
	return slot.transport, sync.OnceFunc(func() {
		c.mu.Lock()
		slot.active--
		c.mu.Unlock()
	})
}

func (c *Client) DialContext(ctx context.Context) (net.Conn, error) {
	pipeInReader, pipeInWriter := io.Pipe()
	requestCtx, cancelRequest := context.WithCancel(ctx)
	transport, release := c.acquire()
	// Parent cancellation can precede Close. Release synchronously on Close
	// as well, so a subsequent dial sees the slot as available immediately.
	stop := context.AfterFunc(requestCtx, release)
	cancel := func() {
		stop()
		cancelRequest()
		release()
	}
	headerTimer := time.AfterFunc(responseHeaderTimeout, cancel)
	request := &http.Request{
		Method: http.MethodPost,
		Body:   pipeInReader,
		URL:    c.url,
		Header: defaultClientHeader,
		Host:   c.host,
	}
	request = request.WithContext(requestCtx)
	conn := newLateGunConn(pipeInWriter, pipeInReader, cancel)
	go func() {
		response, err := transport.RoundTrip(request)
		headerTimer.Stop()
		if err != nil {
			_ = pipeInReader.CloseWithError(err)
			conn.setup(nil, err)
			cancel()
		} else if response.StatusCode != 200 {
			response.Body.Close()
			statusErr := E.New("v2ray-grpc: unexpected status: ", response.Status)
			_ = pipeInReader.CloseWithError(statusErr)
			conn.setup(nil, statusErr)
			cancel()
		} else {
			conn.setup(response.Body, nil)
		}
	}()
	return conn, nil
}

func (c *Client) Close() error {
	for i := range c.transports {
		v2rayhttp.ResetTransport(c.transports[i].transport)
	}
	return nil
}
