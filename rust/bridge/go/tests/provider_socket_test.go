//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func TestProviderSocketClosedDoesNotJoinWorkOrTargetSibling(t *testing.T) {
	const hold = "/fixture.Service/Hold"
	held, sibling := make(chan syntra.GatewayConnection, 1), make(chan syntra.GatewayConnection, 1)
	stopping, release := make(chan struct{}), make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		ReturningHandlers: map[string]syntra.Handler{
			hold: func(ctx context.Context, _ []byte) ([]byte, error) {
				r, _ := syntra.GatewayRequestFromContext(ctx)
				held <- r.Connection
				<-ctx.Done()
				close(stopping)
				<-release
				return nil, ctx.Err()
			},
			echo: func(ctx context.Context, payload []byte) ([]byte, error) {
				r, _ := syntra.GatewayRequestFromContext(ctx)
				sibling <- r.Connection
				return payload, nil
			},
		},
		Provider: syntra.GatewayProvider{
			Lookup:    func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) { return "fixture", nil },
			Permit:    func(context.Context, syntra.GatewayRequest, string) error { return nil },
		},
	})
	defer unblock()
	first, second := ready(t, cfg), ready(t, cfg)
	call := make(chan error, 1)
	ctx := bounded(t)
	go func() { _, err := first.Call(ctx, hold, nil); call <- err }()
	a := receive(t, held)
	if _, err := second.Call(ctx, echo, nil); err != nil {
		t.Fatal(err)
	}
	b := receive(t, sibling)
	if a == b {
		t.Fatal("sibling socket reused the same handle")
	}
	short, cancel := context.WithTimeout(ctx, 60*time.Millisecond)
	defer cancel()
	if err := a.WaitSocketClosed(short); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("live socket observed as closed: %v", err)
	}
	if err := first.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if err := a.WaitSocketClosed(ctx); err != nil {
		t.Fatal(err)
	}
	receive(t, stopping)
	if err := receive(t, call); err == nil {
		t.Fatal("closed socket returned a successful call")
	}
	short2, cancel2 := context.WithTimeout(ctx, 60*time.Millisecond)
	defer cancel2()
	if err := b.WaitSocketClosed(short2); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("closure leaked to sibling: %v", err)
	}
	join, cancelJoin := context.WithTimeout(ctx, 60*time.Millisecond)
	defer cancelJoin()
	if report, err := s.CloseGenerationReport(join, fixtureGeneration); !errors.Is(err, context.DeadlineExceeded) || report != (syntra.GatewayCloseReport{}) {
		t.Fatalf("socket closure acknowledged running handler: %+v, %v", report, err)
	}
	unblock()
	if err := s.CloseGeneration(ctx, fixtureGeneration); err != nil {
		t.Fatal(err)
	}
	if err := a.WaitSocketClosed(ctx); err != nil {
		t.Fatalf("retired handle lost its closed state: %v", err)
	}
}

func TestProviderPerIPLimitRunsBeforeHandshake(t *testing.T) {
	var authorizations atomic.Int32
	s, cfg := providerServer(t, syntra.ProviderGatewayConfig{
		MaxConnections: 3, MaxConnectionsPerIP: 1,
		ReturningHandlers: map[string]syntra.Handler{echo: func(_ context.Context, p []byte) ([]byte, error) { return p, nil }},
		Provider: syntra.GatewayProvider{
			Lookup: func(context.Context, syntra.ReturningSelector) ([32]byte, error) { return fixtureKey, nil },
			Authorize: func(context.Context, syntra.VerifiedChannel, []byte) (string, error) {
				authorizations.Add(1)
				return "fixture", nil
			},
			Permit: func(context.Context, syntra.GatewayRequest, string) error { return nil },
		},
	})
	dial := func(ip string) net.Conn {
		t.Helper()
		d := net.Dialer{LocalAddr: &net.TCPAddr{IP: net.ParseIP(ip)}, Timeout: time.Second}
		c, err := d.Dial("tcp4", s.Addr().String())
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = c.Close() })
		return c
	}
	first := dial("127.0.0.1") // Occupies a slot without sending any handshake bytes.
	excess := dial("127.0.0.1")
	if err := excess.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	var one [1]byte
	if _, err := excess.Read(one[:]); !errors.Is(err, io.EOF) {
		t.Fatalf("same-IP excess socket was not promptly closed: %v", err)
	}
	sibling := dial("127.0.0.2")
	if err := sibling.SetReadDeadline(time.Now().Add(75 * time.Millisecond)); err != nil {
		t.Fatal(err)
	}
	_, err := sibling.Read(one[:])
	var ne net.Error
	if !errors.As(err, &ne) || !ne.Timeout() {
		t.Fatalf("different observed IP did not get its own slot: %v", err)
	}
	if authorizations.Load() != 0 {
		t.Fatal("raw TCP accepted application authority")
	}
	if err := first.Close(); err != nil {
		t.Fatal(err)
	}
	// The first socket's FIN is asynchronous. A fixture dial may be refused
	// before teardown publishes its freed slot; the ordinary SDK retries setup.
	ready(t, cfg)
	if authorizations.Load() != 1 {
		t.Fatal("released peer slot was not reused")
	}
}

func TestProviderPermitPreservesSafeStatuses(t *testing.T) {
	const ordinary = "/fixture.Service/Ordinary"
	statuses := []struct {
		err  error
		want syntra.RPCError
	}{
		{context.Canceled, syntra.RPCCancelled}, {context.DeadlineExceeded, syntra.RPCDeadlineExceeded},
		{syntra.RPCUnavailable, syntra.RPCUnavailable}, {syntra.RPCResourceExhausted, syntra.RPCResourceExhausted},
		{syntra.RPCUnimplemented, syntra.RPCPermissionDenied},
		{errors.New("fixture diagnostic"), syntra.RPCPermissionDenied},
	}
	var current, effects atomic.Int32
	f := &receiptFixture{evidence: syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}}
	method := syntra.TerminalMethod{ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
		effects.Add(1)
		return 7, nil
	}}
	cfg := terminalFixtureConfig(syntra.TerminalReceiptConfig{
		ReadTimeout: 250 * time.Millisecond,
		Methods:     map[string]syntra.TerminalMethod{retirePath: method},
		Wrappers: map[string]syntra.TerminalWrapper{wrapperPath: {
			Methods:  map[string]syntra.TerminalMethod{scopedRetire: method},
			Classify: func(context.Context, syntra.GatewayRequest, []byte) (string, error) { return scopedRetire, nil },
		}},
		Authority: syntra.TerminalAuthority{
			Observe: f.observe,
			Commit:  func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) { effects.Add(1) },
		},
	})
	cfg.PermitOnRouteMiss = true
	cfg.ReturningHandlers = map[string]syntra.Handler{ordinary: func(context.Context, []byte) ([]byte, error) {
		effects.Add(1)
		return nil, nil
	}}
	cfg.Provider.Permit = func(_ context.Context, _ syntra.GatewayRequest, method string) error {
		if method == wrapperPath {
			return nil
		} // exercise inner Permit separately
		return fmt.Errorf("local detail: %w", statuses[current.Load()].err)
	}
	_, clientCfg := providerServer(t, cfg)
	c := ready(t, clientCfg)
	for i, status := range statuses {
		current.Store(int32(i))
		for _, method := range []string{ordinary, retirePath, wrapperPath} {
			if result, err := c.Call(bounded(t), method, nil); len(result) != 0 || !errors.Is(err, status.want) {
				t.Fatalf("%s: got %q / %v, want %v", method, result, err, status.want)
			}
		}
	}
	if effects.Load() != 0 {
		t.Fatal("denied Permit reached handler, revision lookup or commit")
	}
}
