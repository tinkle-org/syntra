//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"
)

func TestServerWaitDoesNotStopOrJoin(t *testing.T) {
	const hold = "/fixture.Service/Hold"
	entered, release := make(chan struct{}), make(chan struct{})
	var once sync.Once
	unblock := func() { once.Do(func() { close(release) }) }
	cfg := budgetFixture(nil)
	cfg.ReturningHandlers[hold] = func(ctx context.Context, _ []byte) ([]byte, error) {
		close(entered)
		<-release
		return nil, ctx.Err()
	}
	s, clientCfg := providerServer(t, cfg)
	defer unblock()
	ctx := bounded(t)
	short, cancel := context.WithTimeout(ctx, 20*time.Millisecond)
	defer cancel()
	if err := s.Wait(short); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("live listener wait: %v", err)
	}
	c := ready(t, clientCfg)
	go func() { _, _ = c.Call(ctx, hold, nil) }()
	receive(t, entered)

	joined := make(chan error, 1)
	go func() { joined <- s.Shutdown(ctx) }()
	if err := s.Wait(ctx); err != nil {
		t.Fatalf("orderly listener stop: %v", err)
	}
	select {
	case err := <-joined:
		t.Fatalf("shutdown joined before handler returned: %v", err)
	default:
	}
	unblock()
	if err := receive(t, joined); err != nil {
		t.Fatal(err)
	}
}
