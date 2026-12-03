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

func TestProviderOwnedCloseRetainsOnlyExactLiveReservation(t *testing.T) {
	for _, scenario := range []string{"exact", "exact_report", "mismatch", "superseding_close", "group_close"} {
		t.Run(scenario, func(t *testing.T) {
			f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
			bindings := make(chan syntra.GatewayConnection, 2)
			owner := make(chan [32]byte, 1)
			release := make(chan struct{})
			var once sync.Once
			unblock := func() { once.Do(func() { close(release) }) }
			const hold = "/fixture.Service/HoldSibling"
			siblingStarted, siblingReleased := make(chan struct{}), make(chan struct{})
			var siblingOnce sync.Once
			unblockSibling := func() { siblingOnce.Do(func() { close(siblingReleased) }) }
			cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
				ReadTimeout: 250 * time.Millisecond,
				Methods: map[string]syntra.TerminalMethod{retirePath: {
					Fixed:            []byte("retired"),
					ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) { return 7, nil },
				}},
				Authority: syntra.TerminalAuthority{
					Observe: func(ctx context.Context, b syntra.TerminalBinding, claim *syntra.TerminalTransition) (syntra.TerminalEvidence, error) {
						// Leave the sibling's ordinary policy stable until the explicit
						// close, so that closing it is not a watchdog side effect.
						if claim == nil {
							return syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}, nil
						}
						return f.observe(ctx, b, claim)
					},
					Commit: func(_ context.Context, _ syntra.TerminalBinding, claim syntra.TerminalTransition) {
						f.record(claim, syntra.TerminalOwnedCommitted, 0)
						owner <- claim.Owner
						<-release // Deliberately retain the commit lease even after cancellation.
					},
				},
			})
			cfg.ReturningHandlers = map[string]syntra.Handler{
				echo: func(ctx context.Context, _ []byte) ([]byte, error) {
					binding, _ := syntra.GatewayRequestFromContext(ctx)
					bindings <- binding.Connection
					return nil, nil
				},
				hold: func(ctx context.Context, _ []byte) ([]byte, error) {
					close(siblingStarted)
					<-ctx.Done()
					<-siblingReleased
					return nil, ctx.Err()
				},
			}
			cfg.Provider.Permit = func(context.Context, syntra.GatewayRequest, string) error { return nil }
			if scenario == "group_close" {
				authorize := cfg.Provider.Authorize
				cfg.Provider.Authorize = nil
				cfg.Provider.AuthorizeWithConnection = func(ctx context.Context, a syntra.GatewayAuthorization, hello []byte) (string, error) {
					principal, err := authorize(ctx, a.Channel, hello)
					if err != nil {
						return "", err
					}
					return principal, a.SetAuthorizationScope(syntra.AuthorizationScope{Group: "fixture", Epoch: 1})
				}
			}
			s, clientCfg := providerServer(t, cfg)
			defer unblock()
			defer unblockSibling()
			first, sibling := ready(t, clientCfg), ready(t, clientCfg)
			ctx := bounded(t)
			if _, err := first.Call(ctx, echo, nil); err != nil {
				t.Fatal(err)
			}
			initiating := receive(t, bindings)
			if _, err := sibling.Call(ctx, echo, nil); err != nil {
				t.Fatal(err)
			}
			other := receive(t, bindings)
			if scenario == "exact" {
				go func() { _, _ = sibling.Call(ctx, hold, nil) }()
				receive(t, siblingStarted)
			}
			type reply struct {
				data []byte
				err  error
			}
			result := make(chan reply, 1)
			go func() { data, err := first.Call(ctx, retirePath, nil); result <- reply{data, err} }()
			private := receive(t, owner)
			defer clear(private[:])
			if scenario == "mismatch" {
				private[0] ^= 1
			}
			if scenario == "exact" {
				short, cancel := context.WithTimeout(ctx, 60*time.Millisecond)
				defer cancel()
				if report, err := s.CloseGenerationWithTerminalOwnerReport(short, fixtureGeneration, private); report != (syntra.GatewayCloseReport{}) || !errors.Is(err, context.DeadlineExceeded) {
					t.Fatalf("owner-aware close did not retain sibling execution accounting: %+v %v", report, err)
				}
				unblockSibling()
			}
			closeCtx, stop := context.WithTimeout(ctx, 500*time.Millisecond)
			defer stop()
			report, err := s.CloseGenerationWithTerminalOwnerConnectionsReport(closeCtx, fixtureGeneration, private)
			if scenario == "mismatch" {
				if !errors.Is(err, context.DeadlineExceeded) || report.GatewayCloseReport != (syntra.GatewayCloseReport{}) || report.JoinedConnections != nil {
					t.Fatalf("mismatch bypassed join: %+v, %v", report, err)
				}
			} else if err != nil || !report.TerminalRetained {
				t.Fatalf("exact reservation not retained: %+v, %v", report, err)
			}
			if scenario == "exact_report" && (report.JoinedCount != 1 || len(report.JoinedConnections) != 1 || report.JoinedConnections[0] != other) {
				t.Fatalf("only the sibling socket should count: %+v", report)
			}
			if err := other.WaitSocketClosed(ctx); err != nil {
				t.Fatal(err)
			}
			if scenario == "superseding_close" {
				short, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
				defer cancel()
				if err := s.CloseGeneration(short, fixtureGeneration); !errors.Is(err, context.DeadlineExceeded) {
					t.Fatalf("superseding close acknowledged running commit: %v", err)
				}
				// Retrying with the originally correct owner cannot revive the grant.
				short2, cancel2 := context.WithTimeout(context.Background(), 50*time.Millisecond)
				defer cancel2()
				if report, err := s.CloseGenerationWithTerminalOwner(short2, fixtureGeneration, private); report.TerminalRetained || !errors.Is(err, context.DeadlineExceeded) {
					t.Fatalf("superseded owner revived: %+v %v", report, err)
				}
			}
			if scenario == "group_close" {
				cutoff := syntra.AuthorizationScope{Group: "fixture", Epoch: 2}
				options := syntra.AuthorizationCloseOptions{}
				assertLifecyclePending(t, func(ctx context.Context) error { return s.CloseAuthorizationBefore(ctx, cutoff, options) })
				if err := initiating.WaitSocketClosed(ctx); err != nil {
					t.Fatal(err)
				}
				unblock()
				if err := s.CloseAuthorizationBefore(ctx, cutoff, options); err != nil {
					t.Fatal(err)
				}
			}
			if scenario != "exact" && scenario != "exact_report" {
				if err := initiating.WaitSocketClosed(ctx); err != nil {
					t.Fatal(err)
				}
			}
			unblock()
			got := receive(t, result)
			if scenario == "exact" || scenario == "exact_report" {
				if got.err != nil || string(got.data) != "retired" {
					t.Fatalf("exact retained receipt: %q %v", got.data, got.err)
				}
			} else if got.err == nil || len(got.data) != 0 {
				t.Fatalf("fenced owner emitted a receipt: %q %v", got.data, got.err)
			}
			if err := s.CloseGeneration(ctx, fixtureGeneration); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestProviderMaxRequestBudgetAppliesBeforePermit(t *testing.T) {
	const cap = 180 * time.Millisecond
	remaining := make(chan time.Duration, 1)
	var effects atomic.Int32
	_, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		MaxRequestBudget: cap,
		ReturningHandlers: map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) {
			effects.Add(1)
			return nil, nil
		}},
		Provider: syntra.GatewayProvider{
			Lookup:    func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) { return "fixture", nil },
			Permit: func(ctx context.Context, _ syntra.GatewayRequest, _ string) error {
				cutoff, ok := ctx.Deadline()
				if !ok {
					return syntra.RPCInternal
				}
				remaining <- time.Until(cutoff)
				<-ctx.Done()
				return nil
			},
		},
	})
	c := ready(t, cfg)
	ctx, stop := context.WithTimeout(bounded(t), 3*time.Second)
	defer stop()
	if _, err := c.Call(ctx, echo, nil); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("deadline not enforced before handler: %v", err)
	}
	if got := receive(t, remaining); got <= 0 || got > cap {
		t.Fatalf("Permit saw %v remaining, want at most %v", got, cap)
	}
	if effects.Load() != 0 {
		t.Fatal("expired Permit reached handler")
	}
}
