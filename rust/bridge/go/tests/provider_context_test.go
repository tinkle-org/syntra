//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"net/netip"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func TestProviderContextUsesAcceptedPeerAndVerifiedHandshake(t *testing.T) {
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	type callObservation struct {
		binding  syntra.GatewayRequest
		deadline time.Time
	}
	authorized := make(chan syntra.VerifiedChannel, 4)
	permitted, handled := make(chan callObservation, 4), make(chan callObservation, 4)
	loopback := netip.MustParseAddr("127.0.0.1")
	observe := func(ctx context.Context, req syntra.GatewayRequest, output chan<- callObservation) error {
		cutoff, ok := ctx.Deadline()
		if !ok || req.Channel.PeerIP != loopback || req.Channel.HandshakeHash == ([32]byte{}) || req.Method != echo {
			return syntra.RPCInternal
		}
		output <- callObservation{req, cutoff}
		return nil
	}
	handler := func(ctx context.Context, input []byte) ([]byte, error) {
		req, ok := syntra.GatewayRequestFromContext(ctx)
		if !ok {
			return nil, syntra.RPCInternal
		}
		return input, observe(ctx, req, handled)
	}
	cfg := syntra.ProviderGatewayConfig{
		Address: "0.0.0.0:0", Scope: providerScope, PrivateKey: [32]byte(key.Bytes()), ServerKeyID: 19,
		MaxConnections: 2, AllowWildcardBind: true,
		BootstrapHandlers: map[string]syntra.Handler{echo: handler}, ReturningHandlers: map[string]syntra.Handler{echo: handler},
		Provider: syntra.GatewayProvider{
			Lookup: func(ctx context.Context, selector syntra.ReturningSelector) ([32]byte, error) {
				deadline, ok := ctx.Deadline()
				if !ok || time.Until(deadline) > 5*time.Second || selector.PeerIP != loopback || selector.Generation != fixtureGeneration {
					return [32]byte{}, syntra.RPCUnauthenticated
				}
				return fixtureKey, nil
			},
			Authorize: func(ctx context.Context, channel syntra.VerifiedChannel, _ []byte) (string, error) {
				deadline, ok := ctx.Deadline()
				if !ok || time.Until(deadline) > 15*time.Second || channel.PeerIP != loopback || channel.HandshakeHash == ([32]byte{}) {
					return "", syntra.RPCUnauthenticated
				}
				authorized <- channel
				return "fixture principal", nil
			},
			Permit: func(ctx context.Context, req syntra.GatewayRequest, _ string) error {
				return observe(ctx, req, permitted)
			},
		},
	}
	for _, bad := range []struct {
		address string
		cap     int
		allow   bool
	}{
		{"0.0.0.0:0", 2, false}, {"[::]:0", 0, true}, {"[::ffff:0.0.0.0]:0", 2, true},
		{"127.0.0.1:0", syntra.MaxProviderConnections + 1, false}, {"127.0.0.1:0", -1, false},
	} {
		invalid := cfg
		invalid.Address, invalid.MaxConnections, invalid.AllowWildcardBind = bad.address, bad.cap, bad.allow
		if server, err := syntra.ListenProviderGateway(invalid); !errors.Is(err, syntra.ErrInvalid) {
			if server != nil {
				cleanup(t, server.Shutdown)
			}
			t.Fatalf("invalid socket options accepted: %+v (%v)", bad, err)
		}
	}
	s, err := syntra.ListenProviderGateway(cfg)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, s.Shutdown)
	if !s.Addr().Addr().IsUnspecified() || s.Addr().Port() == 0 {
		t.Fatalf("bind address: %v", s.Addr())
	}
	address := netip.AddrPortFrom(loopback, s.Addr().Port()).String()
	pin := [32]byte(key.PublicKey().Bytes())
	b, err := syntra.OpenBootstrap(syntra.BootstrapConfig{Address: address, Scope: cfg.Scope, ServerPin: pin, ServerKeyID: cfg.ServerKeyID, Credential: bytes.Repeat([]byte{4}, 32)})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, b.Shutdown)
	if err := b.WaitReady(bounded(t)); err != nil {
		t.Fatal(err)
	}
	bootstrap := receive(t, authorized)
	if bootstrap.Returning || bootstrap.Generation != (syntra.ReturningGeneration{}) {
		t.Fatal("Bootstrap was treated as enrolled")
	}
	r := ready(t, syntra.ClientConfig{Address: address, ServerPin: pin, Enrollment: syntra.Enrollment{
		Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID, Handle: fixtureGeneration.Handle, Epoch: fixtureGeneration.Epoch,
		AuthorizationKey: fixtureKey, Credential: []byte("fixture returning"),
	}})
	returning := receive(t, authorized)
	if !returning.Returning || returning.Generation != fixtureGeneration || returning.HandshakeHash == bootstrap.HandshakeHash {
		t.Fatal("Returning proof did not have a distinct transcript")
	}
	for _, tc := range []struct {
		client  *syntra.Client
		channel syntra.VerifiedChannel
	}{{b, bootstrap}, {r, returning}} {
		ctx, cancel := context.WithTimeout(bounded(t), time.Second)
		payload := []byte("opaque fixture payload")
		got, err := tc.client.Call(ctx, echo, payload)
		cutoff, _ := ctx.Deadline()
		cancel()
		if err != nil || !bytes.Equal(got, payload) {
			t.Fatalf("protected echo: %q %v", got, err)
		}
		permit, handle := receive(t, permitted), receive(t, handled)
		if permit != handle || permit.binding.Channel != tc.channel || permit.deadline.After(cutoff.Add(10*time.Millisecond)) {
			t.Fatal("Authorize, Permit and handler did not share the same verified channel or original request budget")
		}
	}
}
