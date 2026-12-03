//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"io"
	"net"
	"sync"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func budgetFixture(b *syntra.ProviderGatewayBudget) syntra.ProviderGatewayConfig {
	return syntra.ProviderGatewayConfig{
		SharedBudget: b, MaxRPCsPerSocket: 16,
		ReturningHandlers: map[string]syntra.Handler{echo: func(_ context.Context, p []byte) ([]byte, error) { return p, nil }},
		Provider: syntra.GatewayProvider{
			Lookup:    func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) { return "fixture", nil },
			Permit:    func(context.Context, syntra.GatewayRequest, string) error { return nil },
		},
	}
}

func newBudget(t *testing.T, sockets, executions int) *syntra.ProviderGatewayBudget {
	t.Helper()
	b, err := syntra.NewProviderGatewayBudget(syntra.ProviderGatewayBudgetConfig{MaxConnections: sockets, MaxExecutions: executions})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := b.Close(); err != nil {
			t.Error(err)
		}
	})
	return b
}

func TestProviderSharedBudgetSocketsAcrossBinds(t *testing.T) {
	b := newBudget(t, 1, 16)
	a, cfgA := providerServer(t, budgetFixture(b))
	s, cfgB := providerServer(t, budgetFixture(b))
	ready(t, cfgA)
	if err := b.Close(); err != nil {
		t.Fatal(err)
	}
	// Closing the bind handle cannot split or reset the pool of the two servers.
	c, err := net.DialTimeout("tcp", s.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if err := c.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
		t.Fatalf("excess socket not rejected before handshake: %v", err)
	}
	if err := a.Shutdown(bounded(t)); err != nil {
		t.Fatal(err)
	}
	if got, err := ready(t, cfgB).Call(bounded(t), echo, []byte("reuse")); err != nil || string(got) != "reuse" {
		t.Fatalf("socket credit not reusable after shutdown: %q %v", got, err)
	}
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	cfg := budgetFixture(b)
	cfg.Address, cfg.Scope, cfg.PrivateKey = "127.0.0.1:0", providerScope, [32]byte(key.Bytes())
	if srv, err := syntra.ListenProviderGateway(cfg); !errors.Is(err, syntra.ErrInvalid) {
		if srv != nil {
			cleanup(t, srv.Shutdown)
		}
		t.Fatalf("closed pool admitted a new bind: %v", err)
	}
}

func TestProviderSharedBudgetPerSocketAndRetainedExecution(t *testing.T) {
	const hold = "/fixture.Service/HoldBudget"
	b := newBudget(t, 4, 17)
	entered := make(chan struct{}, 17)
	release := make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	cfg := budgetFixture(b)
	cfg.ReturningHandlers[hold] = func(context.Context, []byte) ([]byte, error) {
		entered <- struct{}{}
		<-release
		return nil, nil
	}
	a, cfgA := providerServer(t, cfg)
	_, cfgB := providerServer(t, budgetFixture(b))
	first, second, other := ready(t, cfgA), ready(t, cfgA), ready(t, cfgB)
	defer unblock()
	ctx := bounded(t)
	start := func(c *syntra.Client) {
		go func() { _, _ = c.Call(ctx, hold, nil) }()
		receive(t, entered)
	}
	rejected := func(c *syntra.Client) {
		t.Helper()
		if _, err := c.Call(ctx, echo, nil); !errors.Is(err, syntra.RPCResourceExhausted) {
			t.Fatalf("expected execution capacity refusal, got %v", err)
		}
	}
	for range 16 {
		start(first)
	}
	rejected(first) // One shared credit is still free; this is the socket cap.
	start(second)
	rejected(other) // Other is on a different listener and has no local work.
	if err := first.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	rejected(other) // Cancelling the client doesn't acknowledge stopped work.
	unblock()
	if err := a.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if got, err := other.Call(ctx, echo, []byte("reuse")); err != nil || string(got) != "reuse" {
		t.Fatalf("execution credit not reusable after acknowledgment: %q %v", got, err)
	}
}

func TestProviderSharedBudgetValidatesLargeConfiguration(t *testing.T) {
	attempts := &syntra.ProviderAttemptLimits{GlobalPerSecond: 10, GlobalBurst: 5, PerIPPerSecond: 2, PerIPBurst: 1, MaxTrackedIPs: 8}
	valid := syntra.ProviderGatewayBudgetConfig{MaxConnections: 4096, MaxExecutions: 1024, AttemptLimits: attempts, AttemptIdleTTL: time.Minute}
	b, err := syntra.NewProviderGatewayBudget(valid)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	cfg := budgetFixture(b)
	cfg.MaxConnections = 4096
	_, client := providerServer(t, cfg)
	ready(t, client)
	valid.AttemptIdleTTL = 0
	if _, err := syntra.NewProviderGatewayBudget(valid); !errors.Is(err, syntra.ErrInvalid) {
		t.Fatalf("accepted shared attempt limits without TTL: %v", err)
	}
}
