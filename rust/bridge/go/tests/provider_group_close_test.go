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

func TestProviderAuthorizationGroupSnapshot(t *testing.T) {
	const group = "fixture\x00\xff"
	const otherGroup = "fixture\x00\xfe"
	cutoff := syntra.AuthorizationScope{Group: group, Epoch: 2}
	pending := make(chan syntra.GatewayAuthorization, 1)
	results := make(chan error, 1)
	release := make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	seen := make(chan syntra.GatewayAuthorization, 8)
	var pendingOnce, withdrawn atomic.Bool
	echoHandler := func(_ context.Context, body []byte) ([]byte, error) { return body, nil }
	s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		BootstrapHandlers: map[string]syntra.Handler{echo: echoHandler},
		ReturningHandlers: map[string]syntra.Handler{echo: echoHandler},
		Provider: lifecycleProvider(func(ctx context.Context, a syntra.GatewayAuthorization, payload []byte) (string, error) {
			if !a.Channel.Returning {
				if err := a.SetAuthorizationScope(cutoff); !errors.Is(err, syntra.ErrStale) {
					return "", syntra.RPCInternal
				}
				seen <- a
				return "bootstrap", nil
			}
			scope := syntra.AuthorizationScope{Group: group, Epoch: 1}
			switch string(payload) {
			case "pending":
				if !pendingOnce.CompareAndSwap(false, true) {
					return "", syntra.RPCUnauthenticated
				}
				pending <- a
				<-ctx.Done()
				<-release
				err := a.SetAuthorizationScope(scope)
				results <- err
				return "late", nil // Even ignoring a stale result must not send Ready.
			case "current":
				scope.Epoch = 2
			case "newer":
				scope.Epoch = 3
			case "other":
				scope.Group = otherGroup
			}
			if scope.Group == group && scope.Epoch < cutoff.Epoch && withdrawn.Load() {
				return "", syntra.RPCUnauthenticated
			}
			if err := a.SetAuthorizationScope(scope); err != nil {
				return "", err
			}
			if err := a.SetAuthorizationScope(cutoff); !errors.Is(err, syntra.ErrInvalid) {
				return "", syntra.RPCInternal
			}
			seen <- a
			return "fixture", nil
		}),
	})
	defer unblock()
	ctx := bounded(t)
	connect := func(hello string) (*syntra.Client, syntra.GatewayAuthorization) {
		t.Helper()
		c := cfg
		c.Credential = []byte(hello)
		return ready(t, c), receive(t, seen)
	}
	old, oldBinding := connect("old")
	current, _ := connect("current")
	newer, newerBinding := connect("newer")
	other, otherBinding := connect("other")
	bootstrap, err := syntra.OpenBootstrap(syntra.BootstrapConfig{
		Address: cfg.Address, Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID,
		ServerPin: cfg.ServerPin, Credential: bytes.Repeat([]byte{1}, 32),
	})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, bootstrap.Shutdown)
	if err := bootstrap.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	bootstrapBinding := receive(t, seen)

	cfg.Credential = []byte("pending")
	handshaking := open(t, cfg)
	selected := receive(t, pending)
	withdrawn.Store(true)
	if report, err := s.CloseAuthorizationBeforeConnectionsReport(ctx, cutoff, syntra.AuthorizationCloseOptions{}); err != nil ||
		report.GatewayCloseReport != (syntra.GatewayCloseReport{JoinedCount: 1}) ||
		len(report.JoinedConnections) != 1 || report.JoinedConnections[0] != oldBinding.Connection {
		t.Fatalf("classified group report: %+v, %v", report, err)
	}
	if err := oldBinding.Connection.WaitSocketClosed(ctx); err != nil {
		t.Fatal(err)
	}
	if err := old.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	assertLifecyclePending(t, selected.Connection.WaitSocketClosed) // Option off leaves it alone.
	if err := current.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	current, currentBinding := connect("current") // A fresh accept still uses application auth.

	options := syntra.AuthorizationCloseOptions{AbortUnclassified: true}
	for range 2 {
		assertLifecyclePending(t, func(ctx context.Context) error {
			report, err := s.CloseAuthorizationBeforeConnectionsReport(ctx, cutoff, options)
			if report.GatewayCloseReport != (syntra.GatewayCloseReport{}) || report.JoinedConnections != nil {
				t.Fatalf("pending work was reported as joined: %+v", report)
			}
			return err
		})
	}
	if err := selected.Connection.WaitSocketClosed(ctx); err != nil {
		t.Fatal(err)
	}
	unblock()
	if err := receive(t, results); !errors.Is(err, syntra.ErrStale) {
		t.Fatalf("late scope installation: %v", err)
	}
	if err := s.CloseAuthorizationBefore(ctx, cutoff, options); err != nil {
		t.Fatal(err)
	}
	if report, err := s.CloseAuthorizationBeforeConnectionsReport(ctx, cutoff, options); err != nil ||
		report.GatewayCloseReport != (syntra.GatewayCloseReport{}) || report.JoinedConnections != nil {
		t.Fatalf("retry recounted retired sockets: %+v, %v", report, err)
	}
	short, cancel := context.WithTimeout(ctx, 60*time.Millisecond)
	defer cancel()
	if err := handshaking.WaitReady(short); err == nil {
		t.Fatal("selected handshake became ready")
	}
	for _, a := range []syntra.GatewayAuthorization{bootstrapBinding, currentBinding, newerBinding, otherBinding} {
		assertLifecyclePending(t, a.Connection.WaitSocketClosed)
	}
	for _, c := range []*syntra.Client{bootstrap, current, newer, other} {
		if reply, err := c.Call(ctx, echo, []byte("live")); err != nil || string(reply) != "live" {
			t.Fatalf("unmatched connection did not survive: %q %v", reply, err)
		}
	}
}
