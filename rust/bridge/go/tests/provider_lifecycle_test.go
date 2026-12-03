//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"errors"
	"runtime"
	"sync"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

type socketRegistration struct {
	a    syntra.GatewayAuthorization
	join *syntra.GatewayCleanup
	err  error
}

func lifecycleProvider(authorize func(context.Context, syntra.GatewayAuthorization, []byte) (string, error)) syntra.GatewayProvider {
	return syntra.GatewayProvider{
		Lookup:                  func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
		AuthorizeWithConnection: authorize,
		Permit:                  func(context.Context, syntra.GatewayRequest, string) error { return nil },
	}
}

func assertLifecyclePending(t *testing.T, wait func(context.Context) error) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Millisecond)
	defer cancel()
	if err := wait(ctx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("wait should still be pending: %v", err)
	}
}

func TestProviderLifecycleBeforeReadyAndWithoutRPC(t *testing.T) {
	registered := make(chan socketRegistration, 4)
	cleaning := make(chan syntra.GatewayConnection, 4)
	served := make(chan syntra.GatewayRequest, 1)
	allow, release := make(chan struct{}), make(chan struct{})
	allowReady, allowCleanup := sync.OnceFunc(func() { close(allow) }), sync.OnceFunc(func() { close(release) })
	cleanupFailure := errors.New("fixture cleanup error")
	s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		ReturningHandlers: map[string]syntra.Handler{echo: func(ctx context.Context, payload []byte) ([]byte, error) {
			req, _ := syntra.GatewayRequestFromContext(ctx)
			served <- req
			return payload, nil
		}},
		Provider: lifecycleProvider(func(ctx context.Context, a syntra.GatewayAuthorization, hello []byte) (string, error) {
			join, err := a.RegisterCleanup(func() error {
				cleaning <- a.Connection
				<-release
				return cleanupFailure
			})
			if err == nil {
				if _, duplicate := a.RegisterCleanup(func() error { return nil }); !errors.Is(duplicate, syntra.ErrInvalid) {
					err = errors.New("duplicate cleanup was not refused")
				}
			}
			registered <- socketRegistration{a, join, err}
			if err != nil || string(hello) != "test login" {
				return "", syntra.RPCUnauthenticated
			}
			select {
			case <-ctx.Done():
				return "", ctx.Err()
			case <-allow:
				return "fixture", nil
			}
		}),
	})
	defer allowReady()
	defer allowCleanup()
	first := open(t, cfg)
	a := receive(t, registered)
	if a.err != nil || a.a.Connection == (syntra.GatewayConnection{}) || !a.a.Channel.Returning || a.a.Channel.Generation != fixtureGeneration || a.a.Channel.HandshakeHash == ([32]byte{}) {
		t.Fatalf("unverified or unusable admission: %v", a.err)
	}
	if err := a.a.Connection.Notify(nil); !errors.Is(err, syntra.ErrStale) {
		t.Fatalf("pre-Ready notification: %v", err)
	}
	assertLifecyclePending(t, first.WaitReady)
	assertLifecyclePending(t, a.a.Connection.WaitSocketClosed)
	allowReady()
	ctx := bounded(t)
	if err := first.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := a.a.RegisterCleanup(func() error { return nil }); !errors.Is(err, syntra.ErrStale) {
		t.Fatalf("late cleanup registration: %v", err)
	}
	sibling := ready(t, cfg)
	b := receive(t, registered)
	if b.err != nil || b.a.Connection == a.a.Connection {
		t.Fatalf("sibling reused admission: %v", b.err)
	}
	if _, err := sibling.Call(ctx, echo, nil); err != nil {
		t.Fatal(err)
	}
	if req := receive(t, served); req.Connection != b.a.Connection || req.Channel != b.a.Channel || req.Principal != "fixture" {
		t.Fatal("RPC did not keep its verified pre-Ready binding")
	}
	if err := first.Shutdown(ctx); err != nil {
		t.Fatal(err)
	} // No RPC on first.
	if got := receive(t, cleaning); got != a.a.Connection {
		t.Fatal("cleaned a different socket")
	}
	if err := a.a.Connection.WaitSocketClosed(ctx); err != nil {
		t.Fatal(err)
	}
	assertLifecyclePending(t, a.join.Wait)
	assertLifecyclePending(t, b.a.Connection.WaitSocketClosed)
	report, err := s.CloseGenerationConnectionsReport(ctx, fixtureGeneration)
	if err != nil || report.GatewayCloseReport != (syntra.GatewayCloseReport{JoinedCount: 1}) ||
		len(report.JoinedConnections) != 1 || report.JoinedConnections[0] != b.a.Connection {
		t.Fatalf("generation report (cleanup is not SDK work): %+v, %v", report, err)
	}
	if report, err := s.CloseGenerationReport(ctx, fixtureGeneration); err != nil || report != (syntra.GatewayCloseReport{}) {
		t.Fatalf("retry recounted retired sockets: %+v, %v", report, err)
	}
	assertLifecyclePending(t, b.join.Wait)
	if err := s.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if got := receive(t, cleaning); got != b.a.Connection {
		t.Fatal("listener stop missed the sibling")
	}
	assertLifecyclePending(t, b.join.Wait)
	allowCleanup()
	for _, j := range []*syntra.GatewayCleanup{a.join, b.join} {
		if err := j.Wait(ctx); !errors.Is(err, cleanupFailure) {
			t.Fatalf("cleanup result: %v", err)
		}
	}
	// A was cleanup-only at selection; B was in both joins.
	joined := map[syntra.GatewayConnection]struct{}{report.JoinedConnections[0]: {}}
	joined[a.a.Connection] = struct{}{}
	joined[b.a.Connection] = struct{}{}
	if len(joined) != 2 {
		t.Fatalf("SDK and Go cleanup union has %d distinct sockets, want 2", len(joined))
	}
}

func TestProviderLifecycleJoinsAfterFailedAuthorization(t *testing.T) {
	for _, name := range []string{"denied", "panic", "goexit", "fenced"} {
		t.Run(name, func(t *testing.T) {
			registered := make(chan socketRegistration, 4)
			cleaning := make(chan syntra.GatewayConnection, 4)
			proceed := make(chan struct{})
			release := sync.OnceFunc(func() { close(proceed) })
			s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
				ReturningHandlers: map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) { return nil, syntra.RPCInternal }},
				Provider: lifecycleProvider(func(ctx context.Context, a syntra.GatewayAuthorization, _ []byte) (string, error) {
					join, err := a.RegisterCleanup(func() error {
						cleaning <- a.Connection
						return nil
					})
					registered <- socketRegistration{a, join, err}
					if name == "fenced" {
						<-ctx.Done()
					}
					<-proceed
					switch name {
					case "panic":
						panic("fixture auth panic")
					case "goexit":
						runtime.Goexit()
					case "fenced":
						return "discarded", nil
					}
					return "", syntra.RPCUnauthenticated
				}),
			})
			defer release()
			c := open(t, cfg)
			a := receive(t, registered)
			if a.err != nil {
				t.Fatal(a.err)
			}
			ctx := bounded(t)
			if name == "fenced" {
				assertLifecyclePending(t, func(ctx context.Context) error { return s.CloseGeneration(ctx, fixtureGeneration) })
				if err := a.a.Connection.WaitSocketClosed(ctx); err != nil {
					t.Fatal(err)
				}
				assertLifecyclePending(t, a.join.Wait) // The callback has not exited even though the socket has.
			}
			release()
			if err := a.join.Wait(ctx); err != nil {
				t.Fatal(err)
			}
			if got := receive(t, cleaning); got != a.a.Connection {
				t.Fatal("failed authorization cleaned a different socket")
			}
			short, cancel := context.WithTimeout(ctx, 60*time.Millisecond)
			defer cancel()
			if err := c.WaitReady(short); err == nil {
				t.Fatal("failed authorization allowed Ready")
			}
		})
	}
}

func TestProviderLifecycleCleanupSlotsHeldUntilCallbackExit(t *testing.T) {
	registered := make(chan socketRegistration, 8)
	entered, release := make(chan struct{}, 2), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	_, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		MaxConnections:    1,
		ReturningHandlers: map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) { return nil, nil }},
		Provider: lifecycleProvider(func(_ context.Context, a syntra.GatewayAuthorization, _ []byte) (string, error) {
			join, err := a.RegisterCleanup(func() error {
				entered <- struct{}{}
				<-release
				panic("fixture cleanup panic")
			})
			registered <- socketRegistration{a, join, err}
			return "fixture", err
		}),
	})
	defer unblock()
	ctx := bounded(t)
	first := ready(t, cfg)
	a := receive(t, registered)
	if err := first.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	receive(t, entered)
	second := open(t, cfg)
	b := receive(t, registered)
	if b.join != nil || !errors.Is(b.err, syntra.ErrBusy) {
		t.Fatalf("cleanup slot released early: %v", b.err)
	}
	if err := second.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	unblock()
	if err := a.join.Wait(ctx); !errors.Is(err, syntra.ErrInternal) {
		t.Fatalf("cleanup panic was not reported: %v", err)
	}
	third := ready(t, cfg)
	c := receive(t, registered)
	if c.err != nil || c.a.Connection == a.a.Connection {
		t.Fatalf("cleanup slot not reusable by a fresh socket: %v", c.err)
	}
	if err := third.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if err := c.join.Wait(ctx); !errors.Is(err, syntra.ErrInternal) {
		t.Fatalf("second cleanup panic was not reported: %v", err)
	}
}

func TestProviderLifecycleRequiresProofAndPreservesBootstrapSemantics(t *testing.T) {
	admissions := make(chan syntra.GatewayAuthorization, 8)
	echoHandler := func(context.Context, []byte) ([]byte, error) { return nil, nil }
	_, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		BootstrapHandlers: map[string]syntra.Handler{echo: echoHandler},
		ReturningHandlers: map[string]syntra.Handler{echo: echoHandler},
		Provider: lifecycleProvider(func(_ context.Context, a syntra.GatewayAuthorization, _ []byte) (string, error) {
			admissions <- a
			return "fixture", nil
		}),
	})
	ctx := bounded(t)
	wrongKey := cfg
	wrongKey.AuthorizationKey[0] ^= 1
	bad := open(t, wrongKey)
	var failure syntra.ReadinessError
	if err := bad.WaitReady(ctx); !errors.As(err, &failure) {
		t.Fatalf("expected readiness failure from wrong key: %v", err)
	}
	if err := bad.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	select {
	case <-admissions:
		t.Fatal("unproved Returning channel reached authorization")
	default:
	}
	b, err := syntra.OpenBootstrap(syntra.BootstrapConfig{
		Address: cfg.Address, Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID,
		ServerPin: cfg.ServerPin, Credential: bytes.Repeat([]byte{1}, 32),
	})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, b.Shutdown)
	if err := b.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	a := receive(t, admissions)
	if a.Channel.Returning || a.Channel.Generation != (syntra.ReturningGeneration{}) || a.Channel.HandshakeHash == ([32]byte{}) || a.Connection == (syntra.GatewayConnection{}) {
		t.Fatal("Bootstrap did not expose an exact proved socket without an enrollment generation")
	}
}
