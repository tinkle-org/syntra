//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func TestProviderGatewayRestartsWithDurableAuthority(t *testing.T) {
	type grant struct {
		Generation            syntra.ReturningGeneration
		Key                   [32]byte
		Principal, Credential string
	}
	old := grant{fixtureGeneration, fixtureKey, "first", "first login"}
	next := grant{syntra.ReturningGeneration{Handle: old.Generation.Handle, Epoch: old.Generation.Epoch + 1}, [32]byte{43}, old.Principal, "rotated login"}
	peer := grant{syntra.ReturningGeneration{Handle: [8]byte{5}, Epoch: old.Generation.Epoch}, [32]byte{44}, "second", "second login"}
	path := filepath.Join(t.TempDir(), "authority.json")
	// One writer publishes whole snapshots; this fixture tests listener restart, not crash recovery.
	publish := func(grants ...grant) {
		t.Helper()
		data, err := json.Marshal(grants)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path+".next", data, 0600); err != nil {
			t.Fatal(err)
		}
		if err := os.Rename(path+".next", path); err != nil {
			t.Fatal(err)
		}
	}
	const keyID = 29
	lookup := func(scope string, id uint32, generation syntra.ReturningGeneration) (grant, error) {
		if scope != providerScope || id != keyID {
			return grant{}, syntra.RPCUnauthenticated
		}
		data, err := os.ReadFile(path)
		if err != nil {
			return grant{}, err
		}
		var grants []grant
		if err := json.Unmarshal(data, &grants); err != nil {
			return grant{}, err
		}
		for _, g := range grants {
			if g.Generation == generation {
				return g, nil
			}
		}
		return grant{}, syntra.RPCUnauthenticated
	}
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	entered, cancelled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	defer unblock()
	served := make(chan syntra.GatewayRequest, 1)
	listen := func() *syntra.Server {
		t.Helper()
		s, err := syntra.ListenProviderGateway(syntra.ProviderGatewayConfig{
			Address: "127.0.0.1:0", Scope: providerScope, ServerKeyID: keyID, PrivateKey: [32]byte(key.Bytes()),
			Provider: syntra.GatewayProvider{
				Lookup: func(_ context.Context, s syntra.ReturningSelector) ([32]byte, error) {
					g, err := lookup(s.Scope, s.ServerKeyID, s.Generation)
					return g.Key, err
				},
				Authorize: func(_ context.Context, c syntra.VerifiedChannel, credential []byte) (string, error) {
					g, err := lookup(c.Scope, c.ServerKeyID, c.Generation)
					if err != nil {
						return "", err
					}
					if !c.Returning || string(credential) != g.Credential {
						return "", syntra.RPCUnauthenticated
					}
					return g.Principal, nil
				},
				Permit: func(_ context.Context, r syntra.GatewayRequest, _ string) error {
					g, err := lookup(r.Channel.Scope, r.Channel.ServerKeyID, r.Channel.Generation)
					if err != nil {
						return err
					}
					if g.Principal != r.Principal {
						return syntra.RPCPermissionDenied
					}
					return nil
				},
			},
			ReturningHandlers: map[string]syntra.Handler{echo: func(ctx context.Context, payload []byte) ([]byte, error) {
				r, ok := syntra.GatewayRequestFromContext(ctx)
				if !ok {
					return nil, syntra.RPCInternal
				}
				if string(payload) == "hold" {
					close(entered)
					<-ctx.Done()
					close(cancelled)
					<-release
					return nil, ctx.Err()
				}
				served <- r
				return []byte(r.Principal), nil
			}},
		})
		if err != nil {
			t.Fatal(err)
		}
		cleanup(t, s.Shutdown)
		return s
	}
	config := func(s *syntra.Server, g grant) syntra.ClientConfig {
		return syntra.ClientConfig{Address: s.Addr().String(), ServerPin: [32]byte(key.PublicKey().Bytes()),
			Enrollment: syntra.Enrollment{Scope: providerScope, ServerKeyID: keyID, Handle: g.Generation.Handle,
				Epoch: g.Generation.Epoch, AuthorizationKey: g.Key, Credential: []byte(g.Credential)}}
	}
	check := func(c *syntra.Client, g grant) syntra.GatewayConnection {
		t.Helper()
		if data, err := c.Call(bounded(t), echo, nil); err != nil || string(data) != g.Principal {
			t.Fatalf("returning RPC for %s epoch %d: %v", g.Principal, g.Generation.Epoch, err)
		}
		r := receive(t, served)
		if !r.Channel.Returning || r.Channel.Generation != g.Generation || r.Principal != g.Principal {
			t.Fatal("RPC did not carry the verified generation and principal")
		}
		return r.Connection
	}
	deniedReady := func(s *syntra.Server, g grant) {
		t.Helper()
		var state syntra.ReadinessError
		if err := open(t, config(s, g)).WaitReady(bounded(t)); !errors.As(err, &state) || state.State != syntra.Exhausted {
			t.Fatalf("returning connection should exhaust retries, got %v", err)
		}
	}

	publish(old, peer)
	s := listen()
	retiring, other := ready(t, config(s, old)), ready(t, config(s, peer))
	retiredSocket, otherSocket := check(retiring, old), check(other, peer)
	ctx := bounded(t)
	done := make(chan error, 1)
	go func() { _, err := retiring.Call(ctx, echo, []byte("hold")); done <- err }()
	receive(t, entered)

	publish(next, peer) // Withdraw the old epoch before fencing it in the listener.
	replacement := ready(t, config(s, next))
	replacementSocket := check(replacement, next)
	short, cancel := context.WithTimeout(ctx, 100*time.Millisecond)
	defer cancel()
	if err := s.CloseGeneration(short, old.Generation); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("close must wait for the retiring handler: %v", err)
	}
	receive(t, cancelled)
	unblock()
	if err := s.CloseGeneration(ctx, old.Generation); err != nil {
		t.Fatalf("join retired generation: %v", err)
	}
	if err := receive(t, done); err == nil {
		t.Fatal("retired RPC completed successfully")
	}
	if err := retiredSocket.Notify(nil); !errors.Is(err, syntra.ErrStale) {
		t.Fatalf("retired socket still reachable: %v", err)
	}
	if check(replacement, next) != replacementSocket || check(other, peer) != otherSocket {
		t.Fatal("closing the old epoch replaced an unrelated socket")
	}

	if err := s.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	s = listen()
	replacement, other = ready(t, config(s, next)), ready(t, config(s, peer))
	check(replacement, next)
	check(other, peer)
	deniedReady(s, old) // A fresh listener has no in-memory tombstone.

	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	for _, c := range []*syntra.Client{replacement, other} {
		if data, err := c.Call(bounded(t), echo, nil); !errors.Is(err, syntra.RPCPermissionDenied) || len(data) != 0 {
			t.Fatalf("RPC with unavailable authority should be denied: %v", err)
		}
	}
	select {
	case <-served:
		t.Fatal("handler ran without authority")
	default:
	}
	deniedReady(s, next)
}
