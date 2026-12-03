//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"errors"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func TestTwoPeers(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	if err := run(ctx); err != nil {
		t.Fatal(err)
	}
}

func TestEnrollmentRequiresDeviceProof(t *testing.T) {
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	s, cfg, err := listen(pub)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		var err error
		shutdown(s.Shutdown, &err)
		if err != nil {
			t.Error(err)
		}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	_, other, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	ticket := func(k ed25519.PrivateKey, scope string) []byte {
		t.Helper()
		b, err := issue(k, scope)
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	valid := ticket(key, scope)
	wrongBearer := append([]byte(nil), valid...)
	wrongBearer[0] ^= 1
	deny := func(name string, b []byte) {
		t.Helper()
		if _, err := bootstrap(ctx, cfg, b); !errors.Is(err, syntra.RPCPermissionDenied) {
			t.Fatalf("%s: want permission denied, got %v", name, err)
		}
	}
	deny("shared bootstrap credential", cfg.Credential)
	deny("untrusted issuer", ticket(other, scope))
	deny("wrong scope", ticket(key, "another-gateway"))
	deny("wrong device bearer", wrongBearer)
	if _, err := bootstrap(ctx, cfg, valid); err != nil {
		t.Fatal(err)
	}
	deny("replay on fresh bootstrap connection", valid)
}
