//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"errors"
	"net"
	"sync/atomic"
	"testing"

	"github.com/tinkle-org/syntra/go"
)

func TestTCPRoutesRotateOnConnectionLoss(t *testing.T) {
	_, cfg := listen(t, map[string]syntra.Handler{
		echo: func(_ context.Context, b []byte) ([]byte, error) { return b, nil },
	})
	dead, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	// Drop both lanes' first sockets before Syntra setup, without releasing the
	// loopback port to another test or letting any RPC reach the first route.
	first := syntra.TCPEndpoint{Kind: syntra.TCPDirect, Address: dead.Addr().String()}
	var attempts atomic.Int32
	joined := make(chan struct{})
	t.Cleanup(func() {
		dead.Close()
		<-joined
	})
	go func() {
		defer close(joined)
		for {
			conn, err := dead.Accept()
			if err != nil {
				return
			}
			attempts.Add(1)
			conn.Close()
		}
	}()
	second := syntra.TCPEndpoint{Kind: syntra.TCPDirect, Address: cfg.Address}
	cfg.Address = ""
	policy := syntra.TCPRoutePolicy{Routes: []syntra.TCPRoute{{Endpoint: first}, {Endpoint: second}}, Allowlist: []syntra.TCPEndpoint{first, second}}
	c, err := syntra.OpenTCPRoutes(cfg, policy)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, c.Shutdown)
	clear(policy.Routes)
	clear(policy.Allowlist)
	ctx := bounded(t)
	if err := c.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	payload := []byte{0, 0xff}
	if reply, err := c.Call(ctx, echo, payload); err != nil || !bytes.Equal(reply, payload) {
		t.Fatalf("interactive call: %x, %v", reply, err)
	}
	reply := retryMediaAdmission(t, ctx, func() ([]byte, error) { return c.CallBulk(ctx, echo, payload) })
	if !bytes.Equal(reply, payload) || attempts.Load() != 2 {
		t.Fatalf("media reply: %x; attempts on first route: %d", reply, attempts.Load())
	}
}

func TestTCPRoutesRejectImplicitTrust(t *testing.T) {
	cfg := syntra.ClientConfig{ServerPin: [32]byte{9}, Enrollment: syntra.Enrollment{
		Scope: "test", Handle: [8]byte{1}, Epoch: 1, AuthorizationKey: [32]byte{1}, Credential: []byte("test"),
	}}
	proxy := syntra.TCPEndpoint{Kind: syntra.TCPSOCKS5, Address: "127.0.0.1:1", TargetHost: "fixture.invalid", TargetPort: 443}
	otherKind := proxy
	otherKind.Kind = syntra.TCPHTTPConnect
	for _, policy := range []syntra.TCPRoutePolicy{
		{},
		{Routes: []syntra.TCPRoute{{Endpoint: proxy}}, Allowlist: []syntra.TCPEndpoint{otherKind}},
		{Routes: []syntra.TCPRoute{{Endpoint: proxy, ProxyUsername: []byte("proxy-only")}}, Allowlist: []syntra.TCPEndpoint{proxy}},
		{Routes: make([]syntra.TCPRoute, syntra.MaxTCPRoutes+1), Allowlist: []syntra.TCPEndpoint{proxy}},
	} {
		if c, err := syntra.OpenTCPRoutes(cfg, policy); c != nil || !errors.Is(err, syntra.ErrInvalid) {
			t.Fatalf("invalid route registered: %v", err)
		}
	}
	cfg.Address = "127.0.0.1:1"
	if c, err := syntra.OpenTCPRoutes(cfg, syntra.TCPRoutePolicy{Routes: []syntra.TCPRoute{{Endpoint: proxy}}, Allowlist: []syntra.TCPEndpoint{proxy}}); c != nil || !errors.Is(err, syntra.ErrInvalid) {
		t.Fatalf("implicit direct address accepted: %v", err)
	}
}
