//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"sync"
)

// Provision the secret and its signature privately to one device. The signature
// alone cannot redeem the ticket: it covers a digest of the random bearer.
func issue(key ed25519.PrivateKey, scope string) ([]byte, error) {
	secret := make([]byte, 32)
	if _, err := rand.Read(secret); err != nil {
		return nil, err
	}
	return append(secret, ed25519.Sign(key, ticketMessage(scope, sha256.Sum256(secret)))...), nil
}

func ticketMessage(scope string, digest [32]byte) []byte {
	return append([]byte("twopeer/enroll/v1\x00"+scope), digest[:]...)
}

type tickets struct {
	key   ed25519.PublicKey // independently provisioned, never supplied by the RPC
	scope string
	mu    sync.Mutex
	spent map[[32]byte]bool
}

func (t *tickets) redeem(proof []byte) bool {
	if len(proof) != 32+ed25519.SignatureSize {
		return false
	}
	id := sha256.Sum256(proof[:32])
	if !ed25519.Verify(t.key, ticketMessage(t.scope, id), proof[32:]) {
		return false
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.spent[id] || len(t.spent) >= 32 {
		return false
	}
	// Burn before AddPeer: losing a reply must not authorize another enrollment.
	t.spent[id] = true
	return true
}
