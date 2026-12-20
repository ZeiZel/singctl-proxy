package v2raygrpclite

import (
	"sync"
	"time"

	"golang.org/x/net/http2"
)

const (
	maxTransports        = 4
	transportIdleTimeout = 90 * time.Second
	expansionBackoff     = 30 * time.Second
)

// Each slot owns a separate HTTP/2 connection pool. A slot becomes ready
// only after receiving successful response headers from the gRPC peer.
type clientTransport struct {
	transport  *http2.Transport
	active     int
	ready      bool
	idleSince  time.Time
	retryAfter time.Time
}

// pick runs under c.mu. Grow only when all ready transports are busy.
// Probe one extra transport with a real request and keep routing other
// streams to known working transports while its headers are pending.
func (c *Client) pick(now time.Time) *clientTransport {
	var best, pending, unused *clientTransport
	canGrow := true
	for i := range c.transports {
		slot := &c.transports[i]
		if now.Before(slot.retryAfter) {
			canGrow = false
		}
		if slot.ready && slot.active == 0 && now.Sub(slot.idleSince) >= transportIdleTimeout {
			slot.ready = false
		}
		switch {
		case slot.ready:
			if best == nil || slot.active < best.active {
				best = slot
			}
		case slot.active > 0:
			pending = slot
		case unused == nil:
			unused = slot
		}
	}
	if best == nil {
		// During cold start or a complete outage, share one transport.
		if pending != nil {
			return pending
		}
		return unused
	}
	if best.active > 0 && canGrow && pending == nil && unused != nil {
		return unused
	}
	return best
}

func (c *Client) acquire() (*clientTransport, func()) {
	c.mu.Lock()
	defer c.mu.Unlock()
	slot := c.pick(time.Now())
	slot.active++
	return slot, sync.OnceFunc(func() {
		c.mu.Lock()
		slot.active--
		if slot.active == 0 {
			slot.idleSince = time.Now()
		}
		c.mu.Unlock()
	})
}

func (c *Client) record(slot *clientTransport, success bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	slot.ready = success
	if !success {
		// Pause expansion across the client, even if another slot is unused.
		slot.retryAfter = time.Now().Add(expansionBackoff)
	}
}
