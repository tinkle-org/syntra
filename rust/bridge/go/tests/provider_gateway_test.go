//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const providerScope = "provider-fixture"

var fixtureGeneration = syntra.ReturningGeneration{Handle: [8]byte{4}, Epoch: 12}
var fixtureKey = [32]byte{42}

func providerServer(t *testing.T, cfg syntra.ProviderGatewayConfig) (*syntra.Server, syntra.ClientConfig) {
	t.Helper()
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	cfg.Address, cfg.Scope, cfg.ServerKeyID = "127.0.0.1:0", providerScope, 19
	cfg.PrivateKey = [32]byte(key.Bytes())
	s, err := syntra.ListenProviderGateway(cfg)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, s.Shutdown)
	return s, syntra.ClientConfig{
		Address: s.Addr().String(), ServerPin: [32]byte(key.PublicKey().Bytes()),
		Enrollment: syntra.Enrollment{Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID,
			Handle: fixtureGeneration.Handle, Epoch: fixtureGeneration.Epoch,
			AuthorizationKey: fixtureKey, Credential: []byte("test login")},
	}
}

func TestProviderGatewayVerifiedPolicyAndDirectedSocket(t *testing.T) {
	ctx := bounded(t)
	verified := make(chan syntra.VerifiedChannel, 8)
	permit := make(chan syntra.GatewayRequest, 256)
	served := make(chan syntra.GatewayRequest, 256)
	var withdrawn atomic.Bool
	handle := func(ctx context.Context, payload []byte) ([]byte, error) {
		req, ok := syntra.GatewayRequestFromContext(ctx)
		if !ok {
			return nil, syntra.RPCInternal
		}
		served <- req
		return payload, nil
	}
	routes := make(map[string]syntra.Handler)
	for i := range 189 {
		routes[fmt.Sprintf("/fixture.Service/Route%d", i)] = handle
	}
	s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		BootstrapHandlers: map[string]syntra.Handler{echo: handle}, ReturningHandlers: routes,
		Provider: syntra.GatewayProvider{
			Lookup: func(_ context.Context, selector syntra.ReturningSelector) ([32]byte, error) {
				if selector.Scope != providerScope || selector.ServerKeyID != 19 || selector.Generation.Handle != fixtureGeneration.Handle {
					return [32]byte{}, syntra.RPCUnauthenticated
				}
				if withdrawn.Load() && selector.Generation == fixtureGeneration {
					return [32]byte{}, syntra.RPCUnauthenticated
				}
				return fixtureKey, nil
			},
			Authorize: func(_ context.Context, channel syntra.VerifiedChannel, credential []byte) (string, error) {
				if !(channel.Returning && string(credential) == "test login") && !(!channel.Returning && bytes.Equal(credential, bytes.Repeat([]byte{3}, 32))) {
					return "", syntra.RPCUnauthenticated
				}
				verified <- channel
				return "fixture principal", nil
			},
			Permit: func(_ context.Context, req syntra.GatewayRequest, _ string) error {
				permit <- req
				if withdrawn.Load() && req.Channel.Generation == fixtureGeneration {
					return syntra.RPCPermissionDenied
				}
				return nil
			},
		},
	})
	clear(routes) // registration was snapshotted at bind
	first := ready(t, cfg)
	sibling := ready(t, cfg)
	newer := cfg
	newer.Epoch++
	successor := ready(t, newer)
	for _, epoch := range []uint64{cfg.Epoch, cfg.Epoch, newer.Epoch} {
		v := receive(t, verified)
		if !v.Returning || v.Generation.Handle != fixtureGeneration.Handle || v.Generation.Epoch != epoch || v.Scope != providerScope || v.ServerKeyID != 19 {
			t.Fatalf("verified returning channel: %+v", v)
		}
	}
	bootstrap, err := syntra.OpenBootstrap(syntra.BootstrapConfig{Address: cfg.Address, Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID, ServerPin: cfg.ServerPin, Credential: bytes.Repeat([]byte{3}, 32)})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, bootstrap.Shutdown)
	if err := bootstrap.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	if v := receive(t, verified); v.Returning || v.Generation != (syntra.ReturningGeneration{}) {
		t.Fatalf("bootstrap unexpectedly enrolled: %+v", v)
	}
	call := func(client *syntra.Client, method string) syntra.GatewayRequest {
		t.Helper()
		if data, err := client.Call(ctx, method, []byte{5}); err != nil || !bytes.Equal(data, []byte{5}) {
			t.Fatalf("call %s: %v %v", method, data, err)
		}
		a, b := receive(t, permit), receive(t, served)
		if a != b || a.Principal != "fixture principal" {
			t.Fatal("permit and handler did not see the same verified binding")
		}
		return b
	}
	call(bootstrap, echo)
	for i := range 188 {
		call(first, fmt.Sprintf("/fixture.Service/Route%d", i))
	}
	const route = "/fixture.Service/Route188"
	a, b := call(first, route), call(sibling, route)
	if a.Connection == b.Connection {
		t.Fatal("same enrollment on two sockets reused a routing target")
	}
	if err := a.Connection.Notify([]byte("first only")); err != nil {
		t.Fatal(err)
	}
	if got, err := first.NextNotification(ctx); err != nil || string(got.Payload) != "first only" {
		t.Fatalf("directed notification: %+v, %v", got, err)
	}
	short, cancel := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancel()
	if _, err := sibling.NextNotification(short); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("sibling notification read: %v", err)
	}
	withdrawn.Store(true)
	if _, err := first.Call(ctx, route, nil); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("current permit denial: %v", err)
	}
	if req := receive(t, permit); req != a {
		t.Fatalf("wrong denied request binding: %+v", req)
	}
	select {
	case <-served:
		t.Fatal("handler ran after permit denied")
	default:
	}
	if err := s.CloseGeneration(ctx, fixtureGeneration); err != nil {
		t.Fatal(err)
	}
	for _, c := range []syntra.GatewayConnection{a.Connection, b.Connection} {
		if err := c.Notify(nil); !errors.Is(err, syntra.ErrStale) {
			t.Fatalf("retired connection accepted notification: %v", err)
		}
	}
	call(successor, route)
	call(bootstrap, echo)
}

func TestProviderGatewayCloseJoinsLookupAuthorizeAndHandler(t *testing.T) {
	for _, stage := range []string{"lookup", "authorize", "permit", "handler"} {
		t.Run(stage, func(t *testing.T) {
			entered, cancelled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
			var once sync.Once
			var withdrawn atomic.Bool
			unblock := func() { once.Do(func() { close(release) }) }
			var blockOnce sync.Once
			block := func(ctx context.Context, where string) {
				if stage == where {
					blockOnce.Do(func() {
						close(entered)
						<-ctx.Done()
						close(cancelled)
						<-release
					})
				}
			}
			s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
				ReturningHandlers: map[string]syntra.Handler{echo: func(ctx context.Context, _ []byte) ([]byte, error) {
					block(ctx, "handler")
					return nil, ctx.Err()
				}},
				Provider: syntra.GatewayProvider{
					Lookup: func(ctx context.Context, _ syntra.ReturningSelector) ([32]byte, error) {
						block(ctx, "lookup")
						if withdrawn.Load() {
							return [32]byte{}, syntra.RPCUnauthenticated
						}
						return fixtureKey, ctx.Err()
					},
					Authorize: func(ctx context.Context, _ syntra.VerifiedChannel, _ []byte) (string, error) {
						block(ctx, "authorize")
						return "bound", ctx.Err()
					},
					Permit: func(ctx context.Context, _ syntra.GatewayRequest, _ string) error {
						block(ctx, "permit")
						return ctx.Err()
					},
				},
			})
			defer unblock() // do not strand the fixture if an assertion fails
			c := open(t, cfg)
			ctx := bounded(t)
			var rpc <-chan struct{}
			if stage == "handler" || stage == "permit" {
				if err := c.WaitReady(ctx); err != nil {
					t.Fatal(err)
				}
				done := make(chan struct{})
				rpc = done
				go func() { _, _ = c.Call(ctx, echo, nil); close(done) }()
			}
			receive(t, entered)
			withdrawn.Store(true)
			short, cancel := context.WithTimeout(ctx, 60*time.Millisecond)
			defer cancel()
			if err := s.CloseGeneration(short, fixtureGeneration); !errors.Is(err, context.DeadlineExceeded) {
				t.Fatalf("join did not retain %s lease: %v", stage, err)
			}
			receive(t, cancelled)
			unblock()
			if err := s.CloseGeneration(ctx, fixtureGeneration); err != nil {
				t.Fatalf("second join: %v", err)
			}
			if rpc != nil {
				receive(t, rpc)
			}
		})
	}
}
