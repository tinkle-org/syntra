//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"errors"
	"sync/atomic"
	"testing"

	"github.com/tinkle-org/syntra/go"
)

func emptyHelloRoute(address string) *syntra.TCPRoutePolicy {
	ep := syntra.TCPEndpoint{Kind: syntra.TCPDirect, Address: address}
	return &syntra.TCPRoutePolicy{Routes: []syntra.TCPRoute{{Endpoint: ep}}, Allowlist: []syntra.TCPEndpoint{ep}}
}

func TestTCPEmptyHelloRequiresExplicitOptInAndProvisioning(t *testing.T) {
	_, r := wssConfig(t, nil)
	r.Address, r.Credential = "127.0.0.1:1", nil
	b := syntra.BootstrapConfig{Address: r.Address, Scope: r.Scope, ServerKeyID: r.ServerKeyID, ServerPin: r.ServerPin}
	routes := emptyHelloRoute(r.Address)
	br, rr := b, r
	br.Address, rr.Address = "", ""
	_, root := wssIdentity(t, false)
	var opts syntra.TCPEmptyHelloOptions
	for _, tc := range []struct {
		name string
		open func() (*syntra.Client, error)
	}{
		{"default-bootstrap", func() (*syntra.Client, error) { return syntra.OpenBootstrap(b) }},
		{"default-returning", func() (*syntra.Client, error) { return syntra.Open(r) }},
		{"default-bootstrap-routed", func() (*syntra.Client, error) { return syntra.OpenBootstrapTCPRoutes(br, *routes) }},
		{"default-returning-routed", func() (*syntra.Client, error) { return syntra.OpenTCPRoutes(rr, *routes) }},
		{"ws", func() (*syntra.Client, error) { return syntra.OpenWS(r) }},
		{"wss", func() (*syntra.Client, error) {
			return syntra.OpenWSS(r, syntra.WSSClientTLS{ServerName: wssName, RootsDER: [][]byte{root}})
		}},
		{"bootstrap-recovery", func() (*syntra.Client, error) {
			return syntra.OpenBootstrapTCPEmptyHello(b, syntra.TCPEmptyHelloOptions{Recovery: &syntra.RecoveryConfig{}})
		}},
		{"missing-pin", func() (*syntra.Client, error) {
			cfg := b
			cfg.ServerPin = [32]byte{}
			return syntra.OpenBootstrapTCPEmptyHello(cfg, opts)
		}},
		{"missing-returning-key", func() (*syntra.Client, error) {
			cfg := r
			cfg.AuthorizationKey = [32]byte{}
			return syntra.OpenTCPEmptyHello(cfg, opts)
		}},
		{"nonempty-credential", func() (*syntra.Client, error) {
			cfg := r
			cfg.Credential = []byte("do not discard")
			return syntra.OpenTCPEmptyHello(cfg, opts)
		}},
		{"ambiguous-route", func() (*syntra.Client, error) {
			return syntra.OpenTCPEmptyHello(r, syntra.TCPEmptyHelloOptions{Routes: routes})
		}},
		{"unlisted-route", func() (*syntra.Client, error) {
			policy := *routes
			policy.Allowlist = emptyHelloRoute("127.0.0.1:2").Allowlist
			return syntra.OpenTCPEmptyHello(rr, syntra.TCPEmptyHelloOptions{Routes: &policy})
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c, err := tc.open()
			if c != nil {
				cleanup(t, c.Shutdown)
			}
			if c != nil || !errors.Is(err, syntra.ErrInvalid) {
				t.Fatalf("want local ErrInvalid and no client, got %v", err)
			}
		})
	}
}

func TestProviderTCPEmptyHello(t *testing.T) {
	for _, tc := range []struct {
		name                               string
		bootstrap, returning, routed, deny bool
	}{
		{name: "default-deny"},
		{name: "bootstrap-only", bootstrap: true},
		{name: "returning-only-routed", returning: true, routed: true},
		{name: "both-direct", bootstrap: true, returning: true},
		{name: "both-routed", bootstrap: true, returning: true, routed: true},
		{name: "authorize-can-deny", bootstrap: true, returning: true, deny: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var authorized [2]atomic.Int32
			var unexpectedHello atomic.Bool
			handler := func(_ context.Context, payload []byte) ([]byte, error) { return payload, nil }
			_, r := providerServer(t, syntra.ProviderGatewayConfig{
				AllowEmptyBootstrap: tc.bootstrap, AllowEmptyReturning: tc.returning,
				BootstrapHandlers: map[string]syntra.Handler{echo: handler}, ReturningHandlers: map[string]syntra.Handler{echo: handler},
				Provider: syntra.GatewayProvider{
					Lookup: func(_ context.Context, s syntra.ReturningSelector) ([32]byte, error) {
						if s.Generation != fixtureGeneration {
							return [32]byte{}, syntra.RPCUnauthenticated
						}
						return fixtureKey, nil
					},
					Authorize: func(_ context.Context, ch syntra.VerifiedChannel, credential []byte) (string, error) {
						mode := 0
						if ch.Returning {
							mode = 1
						}
						authorized[mode].Add(1)
						if len(credential) != 0 || ch.HandshakeHash == ([32]byte{}) ||
							(ch.Returning && ch.Generation != fixtureGeneration) || (!ch.Returning && ch.Generation != (syntra.ReturningGeneration{})) {
							unexpectedHello.Store(true)
							return "", syntra.RPCUnauthenticated
						}
						if tc.deny {
							return "", syntra.RPCUnauthenticated
						}
						return "empty-hello-fixture", nil
					},
					Permit: func(_ context.Context, req syntra.GatewayRequest, _ string) error {
						if req.Principal != "empty-hello-fixture" {
							return syntra.RPCPermissionDenied
						}
						return nil
					},
				},
			})
			r.Credential = nil
			b := syntra.BootstrapConfig{Address: r.Address, Scope: r.Scope, ServerKeyID: r.ServerKeyID, ServerPin: r.ServerPin}
			var opts syntra.TCPEmptyHelloOptions
			if tc.routed {
				opts.Routes = emptyHelloRoute(r.Address)
				b.Address, r.Address = "", ""
			}
			attempt := func(allowed bool, open func() (*syntra.Client, error)) {
				t.Helper()
				c, err := open()
				if err != nil {
					t.Fatal(err)
				}
				cleanup(t, c.Shutdown)
				ctx := bounded(t)
				err = c.WaitReady(ctx)
				if !allowed {
					var blocked syntra.ReadinessError
					if !errors.As(err, &blocked) || (blocked.State != syntra.Blocked && blocked.State != syntra.Exhausted) {
						t.Fatalf("want terminal readiness failure, got %v", err)
					}
					return
				}
				if err != nil {
					t.Fatal(err)
				}
				if reply, err := c.Call(ctx, echo, []byte("echo")); err != nil || string(reply) != "echo" {
					t.Fatalf("protected echo: %q %v", reply, err)
				}
			}
			attempt(tc.bootstrap && !tc.deny, func() (*syntra.Client, error) { return syntra.OpenBootstrapTCPEmptyHello(b, opts) })
			attempt(tc.returning && !tc.deny, func() (*syntra.Client, error) { return syntra.OpenTCPEmptyHello(r, opts) })
			for i, want := range []bool{tc.bootstrap, tc.returning} {
				if got := authorized[i].Load(); (got > 0) != want {
					t.Fatalf("mode %d: Authorize called %d times, enabled=%t", i, got, want)
				}
			}
			if unexpectedHello.Load() {
				t.Fatal("Authorize received a nonempty hello or an unexpected channel")
			}
		})
	}
}
