//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"errors"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func wrapperMethodField(method string) []byte {
	return append([]byte{0x12, byte(len(method))}, method...)
}

func TestProviderTerminalRequestBudgetBeforePermit(t *testing.T) {
	const cap = 650 * time.Millisecond
	for _, tc := range []struct {
		name, path string
		input      []byte
	}{
		{"direct", retirePath, nil},
		{"wrapped", wrapperPath, wrapperMethodField(scopedRetire)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			entered := make(chan time.Duration, 1)
			stopped := make(chan struct{})
			release := make(chan struct{})
			var once sync.Once
			unblock := func() { once.Do(func() { close(release) }) }
			var afterPermit atomic.Int32
			f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
			method := syntra.TerminalMethod{RequestBudget: cap, ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
				afterPermit.Add(1)
				return 7, nil
			}}
			cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
				ReadTimeout: 200 * time.Millisecond,
				Methods:     map[string]syntra.TerminalMethod{retirePath: method},
				Wrappers: map[string]syntra.TerminalWrapper{wrapperPath: {
					BudgetMethodField: 2,
					Methods:           map[string]syntra.TerminalMethod{scopedRetire: method},
					Classify: func(context.Context, syntra.GatewayRequest, []byte) (string, error) {
						afterPermit.Add(1)
						return scopedRetire, nil
					},
				}},
				Authority: syntra.TerminalAuthority{Observe: f.observe, Commit: func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) { afterPermit.Add(1) }},
			})
			cfg.Provider.Permit = func(ctx context.Context, _ syntra.GatewayRequest, path string) error {
				if path != tc.path {
					afterPermit.Add(1)
					return nil
				}
				deadline, _ := ctx.Deadline()
				entered <- time.Until(deadline)
				<-ctx.Done()
				close(stopped)
				<-release
				return nil // late success must not advance the job
			}
			s, provision := providerServer(t, cfg)
			defer unblock()
			c := ready(t, provision)
			ctx := bounded(t)
			rpc := make(chan error, 1)
			go func() { _, err := c.Call(ctx, tc.path, tc.input); rpc <- err }()
			if left := receive(t, entered); left <= 0 || left > cap {
				t.Fatalf("Permit did not receive the scoped deadline: %v", left)
			}
			receive(t, stopped)
			if err := receive(t, rpc); !errors.Is(err, syntra.RPCDeadlineExceeded) {
				t.Fatalf("expected Rust deadline while Permit still blocked: %v", err)
			}
			unblock()
			if err := s.Shutdown(ctx); err != nil {
				t.Fatal(err)
			}
			if n := afterPermit.Load(); n != 0 {
				t.Fatalf("expired Permit advanced to %d subsequent callbacks", n)
			}
		})
	}
}

func TestProviderTerminalRequestBudgetLeavesOrdinaryAndChecksWrappedMatch(t *testing.T) {
	const cap = 500 * time.Millisecond
	var inner, revision atomic.Int32
	f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
	cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
		ReadTimeout: 200 * time.Millisecond,
		Wrappers: map[string]syntra.TerminalWrapper{wrapperPath: {
			BudgetMethodField: 2,
			Methods: map[string]syntra.TerminalMethod{scopedRetire: {
				RequestBudget: cap,
				ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
					revision.Add(1)
					return 0, syntra.RPCFailedPrecondition
				},
			}},
			Classify: func(_ context.Context, _ syntra.GatewayRequest, p []byte) (string, error) {
				if string(p) == string(wrapperMethodField(echo)) {
					return "", nil
				}
				return scopedRetire, nil
			},
			Ordinary: func(context.Context, []byte) ([]byte, error) { return []byte("ordinary"), nil },
		}},
		Authority: syntra.TerminalAuthority{Observe: f.observe, Commit: func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) { t.Error("unexpected commit") }},
	})
	cfg.ReturningHandlers = map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) { return []byte("ordinary"), nil }}
	outerBudgets := make(chan time.Duration, 4)
	cfg.Provider.Permit = func(ctx context.Context, _ syntra.GatewayRequest, path string) error {
		if path == scopedRetire {
			inner.Add(1)
		} else {
			deadline, _ := ctx.Deadline()
			outerBudgets <- time.Until(deadline)
		}
		return nil
	}
	_, provision := providerServer(t, cfg)
	c := ready(t, provision)
	for _, path := range []string{echo, wrapperPath} {
		got, err := c.Call(bounded(t), path, wrapperMethodField(echo))
		if err != nil || string(got) != "ordinary" || receive(t, outerBudgets) <= cap {
			t.Fatalf("ordinary %s was clamped or did not dispatch: %q %v", path, got, err)
		}
	}
	terminal := wrapperMethodField(scopedRetire)
	duplicate := append(wrapperMethodField(echo), terminal...)
	if _, err := c.Call(bounded(t), wrapperPath, duplicate); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("unbudgeted classification was allowed: %v", err)
	}
	receive(t, outerBudgets)
	if inner.Load() != 0 || revision.Load() != 0 {
		t.Fatal("mismatched classifier reached inner Permit or revision lookup")
	}
	// A shorter peer deadline survives both the native cap and the matched check.
	ctx, cancel := context.WithTimeout(bounded(t), 350*time.Millisecond)
	defer cancel()
	if _, err := c.Call(ctx, wrapperPath, terminal); !errors.Is(err, syntra.RPCFailedPrecondition) {
		t.Fatalf("matched classification did not reach revision lookup: %v", err)
	}
	if left := receive(t, outerBudgets); left <= 0 || left > 350*time.Millisecond || inner.Load() != 1 || revision.Load() != 1 {
		t.Fatalf("earlier peer deadline or post-Permit classification lost: remaining %v, inner %d, revision %d", left, inner.Load(), revision.Load())
	}
}
