// Package smoke exercises the raw generated API from a separate Go package.
package smoke

import (
	"bytes"
	"crypto/ecdh"
	"errors"
	"sync"
	"testing"
	"time"

	syntra "example.com/syntra-uniffi-smoke/syntra"
)

const (
	// Use the same bootstrap inputs as the SDK loopback fixture.
	scope     = "fixture"
	principal = "fixture-principal"
	method    = "/fixture.Transport/Echo"
	timeoutMs = 5000
)

type callbacks struct {
	entered  chan struct{}
	release  chan struct{}
	returned chan struct{}
}

// LookupKey rejects Returning mode, which this fixture does not provision.
func (*callbacks) LookupKey(ctx *syntra.WorkContext, _ syntra.KeyLookup) (*[]byte, error) {
	defer ctx.Destroy()
	return nil, nil
}

// BindingActive reports that there is no Returning binding.
func (*callbacks) BindingActive(syntra.VerifiedChannel) (bool, error) {
	return false, nil
}

// Admit accepts only the expected loopback bootstrap credential.
func (*callbacks) Admit(ctx *syntra.WorkContext, channel syntra.VerifiedChannel, credential []byte) (*string, error) {
	defer ctx.Destroy()
	if ctx.IsCancelled() || channel.Mode != syntra.ChannelModeBootstrap || !bytes.Equal(credential, []byte("loopback")) {
		return nil, nil
	}
	value := principal
	return &value, nil
}

// Handle echoes the payload, blocking the second call until shutdown is tested.
func (cb *callbacks) Handle(ctx *syntra.WorkContext, peer syntra.BoundPeer, name string, payload []byte) (syntra.RpcReply, error) {
	if peer.Principal != principal || name != method || ctx.IsCancelled() {
		ctx.Destroy()
		return nil, syntra.NewCallbackErrorFailed()
	}
	if string(payload) == "hold" {
		defer close(cb.returned)
		close(cb.entered)
		<-cb.release
	}
	ctx.Destroy()
	return syntra.RpcReplyPayload{Bytes: payload}, nil
}

// TestTCPCallbackAndJoinedClose checks bytes across TCP and the foreign callback
// boundary, then verifies shutdown cannot succeed while Go work is still active.
func TestTCPCallbackAndJoinedClose(t *testing.T) {
	key, err := ecdh.X25519().NewPrivateKey(bytes.Repeat([]byte{42}, 32))
	if err != nil {
		t.Fatal(err)
	}
	cb := &callbacks{entered: make(chan struct{}), release: make(chan struct{}), returned: make(chan struct{})}
	host, err := syntra.ListenTcp(syntra.TcpHostConfig{
		Address: "127.0.0.1:0", Scope: scope, ServerKeyId: 5, ServerPrivateKey: key.Bytes(),
		Modes: []syntra.ChannelMode{syntra.ChannelModeBootstrap}, MaxConnections: 4,
		AttemptTimeoutMs: timeoutMs,
		MethodRules: []syntra.MethodRule{{Principal: principal, Mode: syntra.ChannelModeBootstrap,
			Method: method, Admission: syntra.AdmissionAllow}},
	}, cb)
	if err != nil {
		t.Fatalf("ListenTcp: %v", err)
	}
	t.Cleanup(func() {
		defer host.Destroy()
		if err := host.Close(timeoutMs); err != nil {
			t.Errorf("cleanup host.Close: %v", err)
		}
	})
	cancel := syntra.NewCancellation()
	t.Cleanup(cancel.Destroy)
	client, err := syntra.ConnectTcp(syntra.TcpClientConfig{
		Address: host.LocalAddress(), Scope: scope, ServerKeyId: 5, ServerPublicKey: key.PublicKey().Bytes(),
		Credential: []byte("loopback"), Mode: syntra.ChannelModeBootstrap, Handle: make([]byte, 8),
		AttemptTimeoutMs: timeoutMs,
	}, cancel)
	if err != nil {
		t.Fatalf("ConnectTcp: %v", err)
	}
	t.Cleanup(func() {
		defer client.Destroy()
		if err := client.Close(); err != nil {
			t.Errorf("client.Close: %v", err)
		}
	})
	payload := []byte{0, 0xff, 42}
	if got, err := client.Call(method, payload, timeoutMs, cancel); err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("echo: payload match=%t, err=%v", bytes.Equal(got, payload), err)
	}

	done := make(chan struct{})
	go func() {
		defer close(done)
		_, _ = client.Call(method, []byte("hold"), timeoutMs, cancel)
	}()
	unblock := sync.OnceFunc(func() { close(cb.release) })
	defer func() {
		unblock()
		<-done // Do not destroy the client or cancellation handle during Call.
	}()
	select {
	case <-cb.entered:
	case <-done:
		t.Fatal("call returned without entering the blocked callback")
	case <-time.After(time.Duration(timeoutMs) * time.Millisecond):
		t.Fatal("timed out waiting for the blocked callback")
	}
	if err := host.Close(25); !errors.Is(err, syntra.ErrTransportErrorShutdownIncomplete) {
		t.Fatalf("Close with callback blocked: want ShutdownIncomplete, got %v", err)
	}
	unblock()
	if err := host.Close(timeoutMs); err != nil {
		t.Fatalf("Close after releasing callback: %v", err)
	}
	select {
	case <-cb.returned:
	default:
		t.Fatal("Close succeeded before the Go callback returned")
	}
}

// terminalCallbacks supplies exact durable evidence from the fixture's recorded mutation.
type terminalCallbacks struct {
	mu        sync.Mutex
	committed *syntra.TerminalClaim
}

// LookupKey provides a fixture key only for the configured Returning binding.
func (*terminalCallbacks) LookupKey(ctx *syntra.WorkContext, lookup syntra.KeyLookup) (*[]byte, error) {
	defer ctx.Destroy()
	if ctx.IsCancelled() || lookup.Epoch != 1 || !bytes.Equal(lookup.Handle, bytes.Repeat([]byte{1}, 8)) {
		return nil, nil
	}
	key := bytes.Repeat([]byte{7}, 32)
	return &key, nil
}

// BindingActive rejects: the opt-in listener must use typed evidence instead.
func (*terminalCallbacks) BindingActive(syntra.VerifiedChannel) (bool, error) { return false, nil }

// Admit binds the fixture credential to one Returning peer.
func (*terminalCallbacks) Admit(ctx *syntra.WorkContext, ch syntra.VerifiedChannel, credential []byte) (*string, error) {
	defer ctx.Destroy()
	if ctx.IsCancelled() || ch.Mode != syntra.ChannelModeReturning || string(credential) != "loopback" {
		return nil, nil
	}
	p := principal
	return &p, nil
}

// Handle must not run for expired or retiring requests in this smoke test.
func (*terminalCallbacks) Handle(ctx *syntra.WorkContext, _ syntra.BoundPeer, _ string, _ []byte) (syntra.RpcReply, error) {
	defer ctx.Destroy()
	return nil, syntra.NewCallbackErrorFailed()
}

// RequestCap expires only the fixture's first request.
func (*terminalCallbacks) RequestCap(ctx *syntra.WorkContext, _ syntra.BoundPeer, _ string, payload []byte) (*uint32, error) {
	defer ctx.Destroy()
	if string(payload) != "expire" {
		return nil, nil
	}
	var expired uint32
	return &expired, nil
}

// PrepareTerminal validates the opaque request without mutating fixture authority.
func (*terminalCallbacks) PrepareTerminal(ctx *syntra.WorkContext, _ syntra.BoundPeer, _ string, payload []byte) (syntra.TerminalDecision, error) {
	defer ctx.Destroy()
	if ctx.IsCancelled() || string(payload) != "retire" {
		return syntra.TerminalDecisionReject{}, nil
	}
	return syntra.TerminalDecisionRetire{ExpectedRevision: 7, Operation: []byte("recorded-op")}, nil
}

// ObserveTerminal selects the second predeclared result only after commit.
func (cb *terminalCallbacks) ObserveTerminal(ctx *syntra.WorkContext, _ syntra.VerifiedChannel, _ *syntra.TerminalClaim) (syntra.TerminalEvidence, error) {
	defer ctx.Destroy()
	cb.mu.Lock()
	defer cb.mu.Unlock()
	if cb.committed == nil {
		return syntra.TerminalEvidenceActive{Revision: 7}, nil
	}
	return syntra.TerminalEvidenceOwnedOutcome{Reservation: cb.committed.Reservation, ExpectedRevision: 7, Revision: 8, OutcomeId: 2}, nil
}

// CommitTerminal records only the exact reservation received from Rust.
func (cb *terminalCallbacks) CommitTerminal(ctx *syntra.WorkContext, _ syntra.VerifiedChannel, claim syntra.TerminalClaim) error {
	defer ctx.Destroy()
	cb.mu.Lock()
	defer cb.mu.Unlock()
	if ctx.IsCancelled() || cb.committed != nil || claim.ExpectedRevision != 7 || claim.Principal != principal || claim.Method != method || len(claim.Reservation) != 32 || string(claim.Operation) != "recorded-op" {
		return syntra.NewCallbackErrorFailed()
	}
	cb.committed = &claim
	return nil
}

// TestTCPRequestTimingAndTerminalReceipt exercises both new hooks over generated cgo bindings.
func TestTCPRequestTimingAndTerminalReceipt(t *testing.T) {
	key, err := ecdh.X25519().NewPrivateKey(bytes.Repeat([]byte{42}, 32))
	if err != nil {
		t.Fatal(err)
	}
	cb := &terminalCallbacks{}
	mode := syntra.ChannelModeReturning
	host, err := syntra.ListenTcpWithRequestPolicy(syntra.TcpHostConfig{
		Address: "127.0.0.1:0", Scope: scope, ServerKeyId: 5, ServerPrivateKey: key.Bytes(),
		Modes: []syntra.ChannelMode{mode}, MaxConnections: 4, AttemptTimeoutMs: timeoutMs,
		MethodRules: []syntra.MethodRule{{Principal: principal, Mode: mode, Method: method, Admission: syntra.AdmissionAllow}},
	}, cb, syntra.TcpRequestPolicy{BudgetMethods: []string{method}, TerminalMethods: []syntra.TerminalMethod{{Method: method, Payloads: [][]byte{[]byte("wrong"), []byte("exact")}}}}, cb)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		defer host.Destroy()
		if err := host.Close(timeoutMs); err != nil {
			t.Error(err)
		}
	}()
	cancel := syntra.NewCancellation()
	defer cancel.Destroy()
	authorizationKey := bytes.Repeat([]byte{7}, 32)
	client, err := syntra.ConnectTcp(syntra.TcpClientConfig{
		Address: host.LocalAddress(), Scope: scope, ServerKeyId: 5, ServerPublicKey: key.PublicKey().Bytes(),
		Credential: []byte("loopback"), Mode: mode, Handle: bytes.Repeat([]byte{1}, 8), Epoch: 1,
		AuthorizationKey: &authorizationKey, AttemptTimeoutMs: timeoutMs,
	}, cancel)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		defer client.Destroy()
		if err := client.Close(); err != nil {
			t.Error(err)
		}
	}()
	var deadline *syntra.TransportErrorRemoteRpc
	if _, err := client.Call(method, []byte("expire"), timeoutMs, cancel); !errors.As(err, &deadline) || deadline.Code != 4 {
		t.Fatalf("want remote deadline, got %v", err)
	}
	if payload, err := client.Call(method, []byte("retire"), timeoutMs, cancel); err != nil || string(payload) != "exact" {
		t.Fatalf("want exact receipt, got %q, %v", payload, err)
	}
	if _, err := client.Call(method, []byte("retire"), timeoutMs, cancel); err == nil {
		t.Fatal("retirement did not close the initiating peer")
	}
}
