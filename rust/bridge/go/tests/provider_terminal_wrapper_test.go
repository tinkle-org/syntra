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

const wrapperPath = "/fixture.Router/Invoke"
const otherWrapperPath = "/fixture.Router/Other"
const scopedRetire = "/fixture.Operation/Retire"
const scopedOther = "/fixture.Operation/Other"

func TestProviderTerminalWrapperClassifiesExactPayloadAndScopesOperation(t *testing.T) {
	var ordinary, revises, commits atomic.Int32
	var denied atomic.Bool
	var classifierCutoff atomic.Int64
	var state sync.Mutex
	evidence := syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}
	wantPayload := []byte{'T', 0, 255, 7, 42}
	method := syntra.TerminalMethod{
		Outcomes: [][]byte{[]byte("first"), []byte("scoped receipt")},
		ExpectedRevision: func(ctx context.Context, _ syntra.GatewayRequest, payload []byte) (uint64, error) {
			cutoff, ok := ctx.Deadline()
			if !ok || classifierCutoff.Load() != cutoff.UnixNano() || !bytes.Equal(payload, wantPayload) {
				return 0, syntra.RPCInvalidArgument
			}
			revises.Add(1)
			return 7, nil
		},
	}
	terminal := syntra.TerminalReceiptConfig{
		ReadTimeout: 200 * time.Millisecond,
		Wrappers: map[string]syntra.TerminalWrapper{
			wrapperPath: {
				Methods: map[string]syntra.TerminalMethod{scopedRetire: method},
				Ordinary: func(_ context.Context, payload []byte) ([]byte, error) {
					ordinary.Add(1)
					return payload, nil
				},
				Classify: func(ctx context.Context, req syntra.GatewayRequest, payload []byte) (string, error) {
					cutoff, ok := ctx.Deadline()
					if !ok || req.Channel.Generation != fixtureGeneration || len(payload) == 0 {
						return "", syntra.RPCInvalidArgument
					}
					classifierCutoff.Store(cutoff.UnixNano())
					switch payload[0] {
					case 'O':
						payload[0] = 0 // The ordinary handler must see the original bytes.
						return "", nil
					case 'X':
						return scopedOther, nil // Exists elsewhere but not under this outer path.
					case 'T':
						if bytes.Equal(payload, wantPayload) {
							payload[0] = 0 // Revision and commit still see the original.
							return scopedRetire, nil
						}
					}
					return "", syntra.RPCInvalidArgument
				},
			},
			otherWrapperPath: {
				Methods:  map[string]syntra.TerminalMethod{scopedOther: method},
				Classify: func(context.Context, syntra.GatewayRequest, []byte) (string, error) { return "", nil },
			},
		},
		Authority: syntra.TerminalAuthority{
			Observe: func(_ context.Context, b syntra.TerminalBinding, claim *syntra.TerminalTransition) (syntra.TerminalEvidence, error) {
				if b.Channel.Generation != fixtureGeneration || (claim != nil && (claim.OuterMethod != wrapperPath || claim.Method != scopedRetire || claim.OuterPayload != nil)) {
					return syntra.TerminalEvidence{Kind: syntra.TerminalHardDenied}, nil
				}
				state.Lock()
				defer state.Unlock()
				if claim == nil && evidence.Kind != syntra.TerminalActive {
					return syntra.TerminalEvidence{Kind: syntra.TerminalHardDenied}, nil
				}
				return evidence, nil
			},
			Commit: func(ctx context.Context, _ syntra.TerminalBinding, claim syntra.TerminalTransition) {
				cutoff, ok := ctx.Deadline()
				if !ok || cutoff.UnixNano() >= classifierCutoff.Load() || claim.OuterMethod != wrapperPath || claim.Method != scopedRetire || !bytes.Equal(claim.OuterPayload, wantPayload) || claim.Owner == ([32]byte{}) {
					return
				}
				state.Lock()
				defer state.Unlock()
				if evidence.Kind == syntra.TerminalActive && evidence.Revision == claim.ExpectedRevision {
					commits.Add(1)
					evidence = syntra.TerminalEvidence{Kind: syntra.TerminalOwnedOutcome, Owner: claim.Owner, ExpectedRevision: claim.ExpectedRevision, Revision: 11, OutcomeID: 2}
				}
			},
		},
	}
	cfg := terminalFixtureConfig(terminal)
	cfg.Provider.Permit = func(_ context.Context, req syntra.GatewayRequest, path string) error {
		if (req.Method == path && (path == wrapperPath || path == otherWrapperPath)) || (req.Method == wrapperPath && path == scopedRetire && !denied.Load()) {
			return nil
		}
		return syntra.RPCPermissionDenied
	}
	server, clientCfg := providerServer(t, cfg)
	clear(terminal.Wrappers)
	c := ready(t, clientCfg)
	ctx := bounded(t)
	if got, err := c.Call(ctx, wrapperPath, []byte{'O', 0, 5}); err != nil || !bytes.Equal(got, []byte{'O', 0, 5}) {
		t.Fatalf("ordinary branch did not see original payload: %x %v", got, err)
	}
	for _, tc := range []struct {
		path string
		data []byte
		want error
	}{
		{wrapperPath, []byte("X"), syntra.RPCPermissionDenied},
		{otherWrapperPath, []byte("O"), syntra.RPCPermissionDenied},
		{scopedRetire, wantPayload, syntra.RPCPermissionDenied},
		{wrapperPath, []byte("T"), syntra.RPCInvalidArgument},
	} {
		if _, err := c.Call(ctx, tc.path, tc.data); !errors.Is(err, tc.want) {
			t.Fatalf("unexpected result for %s: %v", tc.path, err)
		}
	}
	denied.Store(true)
	if _, err := c.Call(ctx, wrapperPath, wantPayload); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("missing scoped Permit refusal: %v", err)
	}
	if ordinary.Load() != 1 || revises.Load() != 0 || commits.Load() != 0 {
		t.Fatal("denied or malformed branch executed a callback")
	}
	denied.Store(false)
	if got, err := c.Call(ctx, wrapperPath, wantPayload); err != nil || string(got) != "scoped receipt" {
		t.Fatalf("wrapped receipt: %q %v", got, err)
	}
	if err := server.CloseGeneration(ctx, fixtureGeneration); err != nil {
		t.Fatal(err)
	}
	if ordinary.Load() != 1 || revises.Load() != 1 || commits.Load() != 1 {
		t.Fatal("wrapped operation did not execute exactly once")
	}
}

func TestProviderTerminalWrapperExpiredClassifierRetainsLease(t *testing.T) {
	entered, expired, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	var effects atomic.Int32
	f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
	cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
		ReadTimeout: 200 * time.Millisecond,
		Wrappers: map[string]syntra.TerminalWrapper{wrapperPath: {
			Classify: func(ctx context.Context, _ syntra.GatewayRequest, _ []byte) (string, error) {
				close(entered)
				<-ctx.Done()
				close(expired)
				<-release
				return scopedRetire, nil
			},
			Methods: map[string]syntra.TerminalMethod{scopedRetire: {ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
				effects.Add(1)
				return 7, nil
			}}},
		}},
		Authority: syntra.TerminalAuthority{
			Observe: f.observe,
			Commit:  func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) { effects.Add(1) },
		},
	})
	cfg.Provider.Permit = func(context.Context, syntra.GatewayRequest, string) error { return nil }
	s, provision := providerServer(t, cfg)
	defer unblock()
	c := ready(t, provision)
	ctx, cancel := context.WithTimeout(bounded(t), 700*time.Millisecond)
	defer cancel()
	rpc := make(chan error, 1)
	go func() { _, err := c.Call(ctx, wrapperPath, []byte("fixture")); rpc <- err }()
	receive(t, entered)
	receive(t, expired)
	if err := receive(t, rpc); err == nil {
		t.Fatal("expired classifier completed the original call")
	}
	join, stop := context.WithTimeout(context.Background(), 70*time.Millisecond)
	defer stop()
	if err := s.CloseGeneration(join, fixtureGeneration); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("classifier stopped accounting before acknowledgement: %v", err)
	}
	unblock()
	if err := s.CloseGeneration(bounded(t), fixtureGeneration); err != nil {
		t.Fatal(err)
	}
	if effects.Load() != 0 {
		t.Fatal("expired classification reached revision or commit")
	}
}
