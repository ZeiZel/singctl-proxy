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

var errHeaderTimeout = E.New("gRPC response header timeout")

type Client struct {
	ctx        context.Context
	serverAddr M.Socksaddr
	mu         sync.Mutex
	transports []clientTransport
	generation *clientGeneration
	dialer     N.Dialer
	tlsConfig  tls.Config
	options    option.V2RayGRPCOptions
	url        *url.URL
	host       string
}

func NewClient(ctx context.Context, dialer N.Dialer, serverAddr M.Socksaddr, options option.V2RayGRPCOptions, tlsConfig tls.Config) adapter.V2RayClientTransport {
	if ctx == nil {
		ctx = context.Background()
	}
	var host string
	if tlsConfig != nil && tlsConfig.ServerName() != "" {
		host = M.ParseSocksaddrHostPort(tlsConfig.ServerName(), serverAddr.Port).String()
	} else {
		host = serverAddr.String()
	}
	client := &Client{
		ctx:        ctx,
		serverAddr: serverAddr,
		dialer:     dialer,
		tlsConfig:  tlsConfig,
		options:    options,
		url: &url.URL{
			Scheme:  "https",
			Host:    serverAddr.String(),
			Path:    "/" + options.ServiceName + "/Tun",
			RawPath: "/" + url.PathEscape(options.ServiceName) + "/Tun",
		},
		host: host,
	}
	if tlsConfig != nil && len(tlsConfig.NextProtos()) == 0 {
		tlsConfig.SetNextProtos([]string{http2.NextProtoTLS})
	}
	client.generation = newClientGeneration(ctx)
	client.transports = client.newTransports(client.generation)
	return client
}

func (c *Client) newTransports(generation *clientGeneration) []clientTransport {
	limit := int(c.options.MaxTransports)
	if limit < 1 || limit > maxTransports {
		limit = 1
	}
	dialer := &generationDialer{dialer: c.dialer, gen: generation}
	var dialTLS func(context.Context, string, string, *tls.STDConfig) (net.Conn, error)
	if c.tlsConfig == nil {
		dialTLS = func(ctx context.Context, network, addr string, cfg *tls.STDConfig) (net.Conn, error) {
			return generation.withCancel(ctx, func(dialCtx context.Context) (net.Conn, error) {
				return dialer.DialContext(dialCtx, network, M.ParseSocksaddr(addr))
			})
		}
	} else {
		tlsDialer := tls.NewDialer(dialer, c.tlsConfig)
		dialTLS = func(ctx context.Context, network, addr string, cfg *tls.STDConfig) (net.Conn, error) {
			return generation.withCancel(ctx, func(dialCtx context.Context) (net.Conn, error) {
				return tlsDialer.DialTLSContext(dialCtx, M.ParseSocksaddr(addr))
			})
		}
	}
	slots := make([]clientTransport, limit)
	for i := range slots {
		transport := &http2.Transport{
			DialTLSContext:     dialTLS,
			ReadIdleTimeout:    time.Duration(c.options.IdleTimeout),
			PingTimeout:        time.Duration(c.options.PingTimeout),
			DisableCompression: true,
		}
		if limit > 1 {
			transport.IdleConnTimeout = transportIdleTimeout
			// Let HTTP/2 retire unresponsive connections even on quiet streams.
			if transport.ReadIdleTimeout == 0 {
				transport.ReadIdleTimeout = 30 * time.Second
			}
		}
		slots[i].transport = transport
	}

	return slots
}

func (c *Client) DialContext(ctx context.Context) (net.Conn, error) {
	pipeInReader, pipeInWriter := io.Pipe()
	requestCtx, cancelRequest := context.WithCancelCause(ctx)
	slot, release := c.acquire()
	// Parent cancellation can precede Close. Release synchronously on Close
	// as well, so a subsequent dial sees the slot as available immediately.
	stop := context.AfterFunc(requestCtx, release)
	cancel := func() {
		stop()
		cancelRequest(nil)
		release()
	}
	headerTimer := time.AfterFunc(responseHeaderTimeout, func() {
		cancelRequest(errHeaderTimeout)
	})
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
		response, err := slot.transport.RoundTrip(request)
		headerTimer.Stop()
		// A caller closing a stream or reaching its own deadline says
		// nothing about the health of the upstream connection.
		if cause := context.Cause(requestCtx); cause == nil || cause == errHeaderTimeout {
			c.record(slot, cause == nil && err == nil && response.StatusCode == http.StatusOK)
		}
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
	// Network resets reuse the client. Late releases and errors from the
	// previous network must not modify the new pool's health or counters.
	c.mu.Lock()
	previous := c.transports
	previousGeneration := c.generation
	generation := newClientGeneration(c.ctx)
	c.generation = generation
	c.transports = c.newTransports(generation)
	c.mu.Unlock()
	if previousGeneration != nil {
		previousGeneration.close()
	}
	for i := range previous {
		v2rayhttp.ResetTransport(previous[i].transport)
	}
	return nil
}
