//go:build linux && cgo && (amd64 || arm64)

// Loopback-only WS uses Noise even when there is no outer TLS.
package syntra_test

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"sync/atomic"
	"testing"

	"github.com/tinkle-org/syntra/go"
)

func TestWSRejectsNonLoopbackAddresses(t *testing.T) {
	s, c := wssConfig(t, map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) { return nil, nil }})
	for _, address := range []string{"0.0.0.0:34567", "[::]:34567", "192.0.2.1:34567", "[2001:db8::1]:34567", "localhost:34567", "[::ffff:127.0.0.1]:34567"} {
		s.Address, c.Address = address, address
		if _, err := syntra.OpenWS(c); !errors.Is(err, syntra.ErrInvalid) {
			t.Errorf("OpenWS(%s): %v", address, err)
		}
		if _, err := syntra.ListenWS(s); !errors.Is(err, syntra.ErrInvalid) {
			t.Errorf("ListenWS(%s): %v", address, err)
		}
	}
}

func TestWSAndWSSDoNotSubstituteForNoiseOrEachOther(t *testing.T) {
	for _, name := range []string{"WS interactive RPC", "WS wrong Noise pin", "WSS client against WS", "WS client against WSS"} {
		t.Run(name, func(t *testing.T) {
			var calls atomic.Int32
			s, c := wssConfig(t, map[string]syntra.Handler{echo: func(_ context.Context, payload []byte) ([]byte, error) {
				calls.Add(1)
				return payload, nil
			}})
			stls, root := wssIdentity(t, false)
			var server *syntra.Server
			var err error
			if name == "WS client against WSS" {
				server, err = syntra.ListenWSS(s, stls)
			} else {
				server, err = syntra.ListenWS(s)
			}
			if err != nil {
				t.Fatal(err)
			}
			cleanup(t, server.Shutdown)
			c.Address = server.Addr().String()
			if name == "WS wrong Noise pin" {
				other, err := ecdh.X25519().GenerateKey(rand.Reader)
				if err != nil {
					t.Fatal(err)
				}
				c.ServerPin = [32]byte(other.PublicKey().Bytes())
			}
			var client *syntra.Client
			if name == "WSS client against WS" {
				client, err = syntra.OpenWSS(c, syntra.WSSClientTLS{ServerName: wssName, RootsDER: [][]byte{root}})
			} else {
				client, err = syntra.OpenWS(c)
			}
			if err != nil {
				t.Fatal(err)
			}
			cleanup(t, client.Shutdown)
			ctx := bounded(t)
			err = client.WaitReady(ctx)
			if name == "WS interactive RPC" {
				if err != nil {
					t.Fatal(err)
				}
				got, err := client.Call(ctx, echo, []byte("ws\x00fixture"))
				if err != nil || string(got) != "ws\x00fixture" || calls.Load() != 1 {
					t.Fatalf("unexpected WS reply %q, calls %d, error %v", got, calls.Load(), err)
				}
				if _, err := client.CallBulk(ctx, echo, nil); !errors.Is(err, syntra.ErrInvalid) {
					t.Fatalf("bulk on WS: %v", err)
				}
			} else {
				var readiness syntra.ReadinessError
				if !errors.As(err, &readiness) || calls.Load() != 0 {
					t.Fatalf("expected terminal readiness failure with no dispatch, got %v (calls %d)", err, calls.Load())
				}
			}
		})
	}
}
