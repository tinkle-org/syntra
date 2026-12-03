//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// TestProviderRouteMissPolicy checks that only the opt-in reaches Permit,
// neither kind of miss reaches a handler, and exact dispatch still works.
func TestProviderRouteMissPolicy(t *testing.T) {
	const (
		denied      = "/test.Service/echo" // case mismatch with the registered route
		absent      = "/test.Service/Absent"
		unsupported = "/test.Service/Unsupported"
		wrapped     = "/test.Service/Wrapped"
		registered  = "/test.Service/Registered"
		recovery    = "/syntra.v1.UpdateRecovery/Negotiate"
	)
	for _, tc := range []struct {
		name string
		opt  bool
	}{{"default", false}, {"opt-in", true}} {
		t.Run(tc.name, func(t *testing.T) {
			var handled atomic.Int32
			permits := make(chan string, 8)
			handler := func(_ context.Context, b []byte) ([]byte, error) {
				handled.Add(1)
				return b, nil
			}
			_, cfg := providerServer(t, syntra.ProviderGatewayConfig{
				PermitOnRouteMiss: tc.opt,
				ReturningHandlers: map[string]syntra.Handler{echo: handler, registered: handler},
				Provider: syntra.GatewayProvider{
					Lookup: func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
					Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) {
						return "bound", nil
					},
					Permit: func(ctx context.Context, req syntra.GatewayRequest, path string) error {
						bound, ok := syntra.GatewayRequestFromContext(ctx)
						if !ok || req != bound || req.Method != path || req.Principal != "bound" || !req.Channel.Returning {
							t.Errorf("unexpected Permit binding: %+v", req)
						}
						permits <- path
						switch path {
						case denied:
							return syntra.RPCUnavailable
						case unsupported, registered:
							return syntra.RPCUnimplemented
						case wrapped:
							return fmt.Errorf("private diagnostic: %w", syntra.RPCUnimplemented)
						}
						return nil
					},
				},
			})
			c, ctx := ready(t, cfg), bounded(t)
			if _, err := c.Call(ctx, "permit_route_miss", nil); !errors.Is(err, syntra.ErrInvalid) {
				t.Fatalf("malformed method: %v", err)
			}
			for _, path := range []string{denied, absent, unsupported, wrapped, registered, recovery} {
				want := syntra.RPCPermissionDenied
				if path == recovery {
					want = syntra.RPCUnimplemented
				} else if tc.opt {
					switch path {
					case denied:
						want = syntra.RPCUnavailable
					case unsupported, wrapped:
						want = syntra.RPCUnimplemented
					}
				}
				if got, err := c.Call(ctx, path, []byte("not dispatched")); len(got) != 0 || !errors.Is(err, want) {
					t.Fatalf("call %s: %q, %v; want no payload and %v", path, got, err, want)
				}
				if path == registered || (tc.opt && path != recovery) {
					if got := receive(t, permits); got != path {
						t.Fatalf("Permit saw %q, want exact wire path %q", got, path)
					}
				}
			}
			if n := handled.Load(); n != 0 {
				t.Fatalf("handler ran %d times for route misses", n)
			}
			if got, err := c.Call(ctx, echo, []byte("echo")); err != nil || string(got) != "echo" {
				t.Fatalf("registered route: %q %v", got, err)
			}
			if got := receive(t, permits); got != echo || handled.Load() != 1 {
				t.Fatalf("registered route did not dispatch exactly once: %q, %d", got, handled.Load())
			}
			select {
			case got := <-permits:
				t.Fatalf("unexpected extra Permit: %q", got)
			default:
			}
		})
	}
}

// TestProviderRouteMissKeepsDeadlineAndExecutionLease checks that expiry
// answers the RPC but does not free capacity until the callback returns.
func TestProviderRouteMissKeepsDeadlineAndExecutionLease(t *testing.T) {
	const blocked, excess = "/test.Service/Blocked", "/test.Service/Excess"
	const cap = 650 * time.Millisecond
	budget, err := syntra.NewProviderGatewayBudget(syntra.ProviderGatewayBudgetConfig{MaxConnections: 2, MaxExecutions: 1})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = budget.Close() })
	entered, stopped, release := make(chan time.Duration, 1), make(chan struct{}), make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	var permits atomic.Int32
	_, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		PermitOnRouteMiss: true,
		MaxRequestBudget:  cap,
		SharedBudget:      budget,
		ReturningHandlers: map[string]syntra.Handler{echo: func(_ context.Context, b []byte) ([]byte, error) { return b, nil }},
		Provider: syntra.GatewayProvider{
			Lookup: func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) {
				return "bound", nil
			},
			Permit: func(ctx context.Context, _ syntra.GatewayRequest, path string) error {
				permits.Add(1)
				if path == blocked {
					deadline, _ := ctx.Deadline()
					entered <- time.Until(deadline)
					<-ctx.Done()
					close(stopped)
					<-release // retain the lease until the callback acknowledges completion
				}
				return nil
			},
		},
	})
	defer unblock()
	c, ctx := ready(t, cfg), bounded(t)
	done := make(chan error, 1)
	go func() { _, err := c.Call(ctx, blocked, nil); done <- err }()
	if left := receive(t, entered); left <= 0 || left > cap {
		t.Fatalf("Permit budget = %v, cap %v", left, cap)
	}
	if err := receive(t, done); !errors.Is(err, syntra.RPCDeadlineExceeded) {
		t.Fatalf("route miss failed to expire while Permit was blocked: %v", err)
	}
	receive(t, stopped)
	if _, err := c.Call(ctx, excess, nil); !errors.Is(err, syntra.RPCResourceExhausted) {
		t.Fatalf("overloaded route miss: %v", err)
	}
	if n := permits.Load(); n != 1 {
		t.Fatalf("overloaded route miss invoked Permit: %d calls", n)
	}
}
