//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"errors"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const retirePath = "/fixture.Service/Retire"

type receiptFixture struct {
	mu       sync.Mutex
	evidence syntra.TerminalEvidence
	commits  int
}

func (f *receiptFixture) observe(ctx context.Context, b syntra.TerminalBinding, claim *syntra.TerminalTransition) (syntra.TerminalEvidence, error) {
	if _, ok := ctx.Deadline(); !ok || !b.Channel.Returning || b.Channel.Generation != fixtureGeneration || b.Principal != "terminal principal" {
		return syntra.TerminalEvidence{}, errors.New("missing binding or deadline")
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if claim == nil && f.evidence.Kind != syntra.TerminalActive {
		return syntra.TerminalEvidence{Kind: syntra.TerminalHardDenied}, nil
	}
	return f.evidence, nil
}

func (f *receiptFixture) record(c syntra.TerminalTransition, kind syntra.TerminalEvidenceKind, outcome uint8) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.evidence.Kind == syntra.TerminalActive && f.evidence.Revision == c.ExpectedRevision && c.Method == retirePath {
		f.commits++
		f.evidence = syntra.TerminalEvidence{Kind: kind, Owner: c.Owner, ExpectedRevision: c.ExpectedRevision, Revision: 11, OutcomeID: outcome}
	}
}

func terminalFixtureConfig(cfg syntra.TerminalReceiptConfig) syntra.ProviderGatewayConfig {
	return syntra.ProviderGatewayConfig{
		Terminal: &cfg,
		Provider: syntra.GatewayProvider{
			Lookup: func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(_ context.Context, c syntra.VerifiedChannel, _ []byte) (string, error) {
				if !c.Returning || c.Generation != fixtureGeneration {
					return "", syntra.RPCUnauthenticated
				}
				return "terminal principal", nil
			},
			Permit: func(ctx context.Context, r syntra.GatewayRequest, method string) error {
				if _, ok := ctx.Deadline(); !ok || r.Principal != "terminal principal" || method != retirePath {
					return syntra.RPCPermissionDenied
				}
				return nil
			},
		},
	}
}

func TestProviderTerminalFixedAndSelectedEvidence(t *testing.T) {
	for _, tc := range []struct {
		name                          string
		kind                          syntra.TerminalEvidenceKind
		requestedRevision             uint64
		selected, block, corruptOwner bool
		outcome                       uint8
		want                          []byte
	}{
		{name: "fixed", kind: syntra.TerminalOwnedCommitted, requestedRevision: 7, want: []byte("fixed")},
		{name: "selected_empty", kind: syntra.TerminalOwnedOutcome, requestedRevision: 7, selected: true, outcome: 1, want: []byte{}},
		{name: "selected_pending_then_final", kind: syntra.TerminalOwnedOutcome, requestedRevision: 7, selected: true, outcome: 2, block: true, want: []byte("choice two")},
		{name: "pending_is_not_a_receipt", kind: syntra.TerminalOwnedPending, requestedRevision: 7, selected: true},
		{name: "fixed_evidence_is_not_selected", kind: syntra.TerminalOwnedCommitted, requestedRevision: 7, selected: true},
		{name: "observed_owner_mismatch", kind: syntra.TerminalOwnedCommitted, requestedRevision: 7, corruptOwner: true},
		{name: "superseding_denial", kind: syntra.TerminalHardDenied, requestedRevision: 7},
		{name: "expected_revision_mismatch", requestedRevision: 6},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
			pendingRead := make(chan struct{}, 1)
			release := make(chan struct{})
			var once sync.Once
			unblock := func() { once.Do(func() { close(release) }) }
			var revisionDeadline atomic.Int64
			op := syntra.TerminalMethod{
				Fixed: []byte("fixed"),
				ExpectedRevision: func(ctx context.Context, _ syntra.GatewayRequest, _ []byte) (uint64, error) {
					deadline, ok := ctx.Deadline()
					if !ok {
						return 0, syntra.RPCInternal
					}
					revisionDeadline.Store(deadline.UnixNano())
					return tc.requestedRevision, nil
				},
			}
			if tc.selected {
				op.Fixed, op.Outcomes = nil, [][]byte{nil, []byte("choice two")}
			}
			cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
				ReadTimeout: 200 * time.Millisecond,
				Methods:     map[string]syntra.TerminalMethod{retirePath: op},
				Authority: syntra.TerminalAuthority{
					Observe: func(ctx context.Context, b syntra.TerminalBinding, claim *syntra.TerminalTransition) (syntra.TerminalEvidence, error) {
						e, err := f.observe(ctx, b, claim)
						if e.Kind == syntra.TerminalOwnedPending {
							select {
							case pendingRead <- struct{}{}:
							default:
							}
						}
						if tc.corruptOwner && e.Kind == syntra.TerminalOwnedCommitted {
							e.Owner[0] ^= 1
						}
						if e.Kind == syntra.TerminalHardDenied {
							e = syntra.TerminalEvidence{Kind: syntra.TerminalHardDenied}
						}
						return e, err
					},
					Commit: func(ctx context.Context, _ syntra.TerminalBinding, claim syntra.TerminalTransition) {
						d, ok := ctx.Deadline()
						if !ok || d.UnixNano() >= revisionDeadline.Load() || claim.Owner == ([32]byte{}) {
							return
						}
						kind, outcome := tc.kind, tc.outcome
						if tc.block {
							kind, outcome = syntra.TerminalOwnedPending, 0
						}
						f.record(claim, kind, outcome)
						if tc.block {
							select {
							case <-release:
							case <-ctx.Done():
								return
							}
							f.mu.Lock()
							f.evidence.Kind, f.evidence.OutcomeID = tc.kind, tc.outcome
							f.mu.Unlock()
						}
					},
				},
			})
			server, clientCfg := providerServer(t, cfg)
			defer unblock()
			client := ready(t, clientCfg)
			ctx, cancel := context.WithTimeout(bounded(t), 3*time.Second)
			defer cancel()
			type reply struct {
				payload []byte
				err     error
			}
			done := make(chan reply, 1)
			go func() { p, err := client.Call(ctx, retirePath, []byte("opaque request")); done <- reply{p, err} }()
			if tc.block {
				receive(t, pendingRead)
				select {
				case <-done:
					t.Fatal("result observed while commit callback is still pending")
				default:
				}
				unblock()
			}
			got := receive(t, done)
			if tc.want != nil {
				if got.err != nil || !bytes.Equal(got.payload, tc.want) {
					t.Fatalf("receipt: %q, %v", got.payload, got.err)
				}
			} else if got.err == nil || len(got.payload) != 0 {
				t.Fatalf("unsupported evidence emitted receipt: %q, %v", got.payload, got.err)
			}
			if tc.requestedRevision < 7 {
				f.mu.Lock()
				actual := f.commits
				f.mu.Unlock()
				if actual != 0 {
					t.Fatalf("stale revision reached commit %d times", actual)
				}
			} else {
				if err := server.CloseGeneration(bounded(t), fixtureGeneration); err != nil {
					t.Fatal(err)
				}
				f.mu.Lock()
				actual := f.commits
				f.mu.Unlock()
				if actual != 1 {
					t.Fatalf("commit count %d, want one", actual)
				}
			}
		})
	}
}

func TestProviderTerminalDeadlineRetainsCommitUntilStopped(t *testing.T) {
	entered, expired, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
	s, cfg := providerServer(t, terminalFixtureConfig(syntra.TerminalReceiptConfig{
		ReadTimeout: 200 * time.Millisecond,
		Methods:     map[string]syntra.TerminalMethod{retirePath: {ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) { return 7, nil }}},
		Authority: syntra.TerminalAuthority{
			Observe: f.observe,
			Commit: func(ctx context.Context, _ syntra.TerminalBinding, _ syntra.TerminalTransition) {
				close(entered)
				<-ctx.Done()
				close(expired)
				<-release
			},
		},
	}))
	defer unblock()
	c := ready(t, cfg)
	ctx, cancel := context.WithTimeout(bounded(t), 900*time.Millisecond)
	defer cancel()
	rpc := make(chan error, 1)
	go func() { _, err := c.Call(ctx, retirePath, nil); rpc <- err }()
	receive(t, entered)
	receive(t, expired)
	if err := receive(t, rpc); err == nil {
		t.Fatal("expired callback produced a result")
	}
	short, stop := context.WithTimeout(context.Background(), 65*time.Millisecond)
	defer stop()
	if err := s.CloseGeneration(short, fixtureGeneration); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("unacknowledged commit not retained: %v", err)
	}
	unblock()
	if err := s.CloseGeneration(bounded(t), fixtureGeneration); err != nil {
		t.Fatal(err)
	}
}

func TestProviderTerminalPermitDenialDoesNotInvokeRevisionOrCommit(t *testing.T) {
	var effects atomic.Int32
	f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
	cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
		ReadTimeout: 200 * time.Millisecond,
		Methods: map[string]syntra.TerminalMethod{retirePath: {ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
			effects.Add(1)
			return 7, nil
		}}},
		Authority: syntra.TerminalAuthority{
			Observe: f.observe,
			Commit:  func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) { effects.Add(1) },
		},
	})
	cfg.Provider.Permit = func(context.Context, syntra.GatewayRequest, string) error { return syntra.RPCPermissionDenied }
	_, clientCfg := providerServer(t, cfg)
	c := ready(t, clientCfg)
	if _, err := c.Call(bounded(t), retirePath, nil); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("terminal permit denial: %v", err)
	}
	if effects.Load() != 0 {
		t.Fatal("denied terminal call invoked revision or commit")
	}
	if status, err := c.Status(); err != nil || status.State != syntra.Ready {
		t.Fatalf("pre-reservation refusal unexpectedly retired socket: %+v %v", status, err)
	}
}
