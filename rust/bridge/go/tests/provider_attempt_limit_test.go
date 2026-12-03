//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"testing"

	"github.com/tinkle-org/syntra/go"
)

func TestProviderAttemptLimitsValidateAndServeProtectedTCP(t *testing.T) {
	opts := syntra.ProviderAttemptLimits{
		GlobalPerSecond: 10, GlobalBurst: 4,
		PerIPPerSecond: 2, PerIPBurst: 2, MaxTrackedIPs: 8,
	}
	cfg := syntra.ProviderGatewayConfig{
		ReturningHandlers: map[string]syntra.Handler{echo: func(_ context.Context, payload []byte) ([]byte, error) { return payload, nil }},
		Provider: syntra.GatewayProvider{
			Lookup:    func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) { return "fixture", nil },
			Permit:    func(context.Context, syntra.GatewayRequest, string) error { return nil },
		},
		AttemptLimits: &opts,
	}
	_, clientCfg := providerServer(t, cfg)
	c := ready(t, clientCfg)
	if got, err := c.Call(bounded(t), echo, []byte("fixture")); err != nil || string(got) != "fixture" {
		t.Fatalf("protected RPC with rate limiting: %q %v", got, err)
	}
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	cfg.Address, cfg.Scope, cfg.PrivateKey = "127.0.0.1:0", providerScope, [32]byte(key.Bytes())
	for _, invalid := range []syntra.ProviderAttemptLimits{
		{},
		{GlobalPerSecond: 1, GlobalBurst: 1, PerIPPerSecond: 2, PerIPBurst: 1, MaxTrackedIPs: 1},
		{GlobalPerSecond: 1, GlobalBurst: 1, PerIPPerSecond: 1, PerIPBurst: 1, MaxTrackedIPs: 16385},
	} {
		cfg.AttemptLimits = &invalid
		s, err := syntra.ListenProviderGateway(cfg)
		if s != nil {
			cleanup(t, s.Shutdown)
		}
		if !errors.Is(err, syntra.ErrInvalid) {
			t.Fatalf("invalid attempt policy accepted: %+v %v", invalid, err)
		}
	}
}
