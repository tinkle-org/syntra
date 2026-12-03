//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"crypto/ed25519"
	"crypto/rand"
	"testing"
)

func TestConcurrentRedemption(t *testing.T) {
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	policy := tickets{key: pub, scope: "gateway", spent: make(map[[32]byte]bool)}
	proof, err := issue(key, policy.scope)
	if err != nil {
		t.Fatal(err)
	}
	result := make(chan bool, 2)
	for range 2 {
		go func() { result <- policy.redeem(proof) }()
	}
	if <-result == <-result {
		t.Fatal("exactly one redemption must succeed")
	}
}
