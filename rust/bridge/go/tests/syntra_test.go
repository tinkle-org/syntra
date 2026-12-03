//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"errors"
	"fmt"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const echo = "/test.Service/Echo"

func TestConfigFormattingRedactsProvisioning(t *testing.T) {
	e := syntra.Enrollment{Credential: []byte("test credential"), AuthorizationKey: [32]byte{42}, Handle: [8]byte{9}}
	s := syntra.ServerConfig{Enrollment: e, PrivateKey: [32]byte{31}}
	c := syntra.ClientConfig{Enrollment: e, ServerPin: [32]byte{17}}
	for _, tc := range []struct {
		value, pointer any
		want           string
	}{
		{e, &e, "syntra.Enrollment{redacted}"},
		{s, &s, "syntra.ServerConfig{redacted}"},
		{c, &c, "syntra.ClientConfig{redacted}"},
	} {
		for _, verb := range []string{"%v", "%+v", "%#v"} {
			if fmt.Sprintf(verb, tc.value) != tc.want || fmt.Sprintf(verb, tc.pointer) != tc.want {
				t.Errorf("%T: %s did not redact config", tc.value, verb)
			}
		}
	}
}

func bounded(t *testing.T) context.Context {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(cancel)
	return ctx
}

func cleanup(t *testing.T, stop func(context.Context) error) {
	t.Helper()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if err := stop(ctx); err != nil {
			t.Errorf("shutdown: %v", err)
		}
	})
}

func listen(t *testing.T, handlers map[string]syntra.Handler) (*syntra.Server, syntra.ClientConfig) {
	t.Helper()
	k, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	e := syntra.Enrollment{Scope: "go-test", Handle: [8]byte{42}, Epoch: 3, ServerKeyID: 17, AuthorizationKey: [32]byte{91}, Credential: []byte("test\x00credential")}
	s, err := syntra.Listen(syntra.ServerConfig{Enrollment: e, Address: "127.0.0.1:0", PrivateKey: [32]byte(k.Bytes()), Handlers: handlers})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, s.Shutdown)
	if s.Addr().Port() == 0 {
		t.Fatal("missing bound port")
	}
	return s, syntra.ClientConfig{Enrollment: e, Address: s.Addr().String(), ServerPin: [32]byte(k.PublicKey().Bytes())}
}

func open(t *testing.T, cfg syntra.ClientConfig) *syntra.Client {
	t.Helper()
	c, err := syntra.Open(cfg)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, c.Shutdown)
	return c
}

func ready(t *testing.T, cfg syntra.ClientConfig) *syntra.Client {
	t.Helper()
	c := open(t, cfg)
	if err := c.WaitReady(bounded(t)); err != nil {
		t.Fatal(err)
	}
	if s, err := c.Status(); err != nil || s.State != syntra.Ready || s.Generation == 0 {
		t.Fatalf("interactive status: %+v, %v", s, err)
	}
	return c
}

func receive[T any](t *testing.T, ch <-chan T) T {
	t.Helper()
	select {
	case v := <-ch:
		return v
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for test event")
		var zero T
		return zero
	}
}

func TestReturningRPC(t *testing.T) {
	handlers := map[string]syntra.Handler{
		echo: func(_ context.Context, b []byte) ([]byte, error) { return b, nil },
		"/test.Service/Panic": func(context.Context, []byte) ([]byte, error) {
			panic("private diagnostic")
		},
		"/test.Service/Failure": func(context.Context, []byte) ([]byte, error) {
			return []byte("private detail"), fmt.Errorf("private: %w", syntra.RPCNotFound)
		},
		"/test.Service/Large": func(context.Context, []byte) ([]byte, error) {
			return make([]byte, (1<<20)-127), nil
		},
	}
	_, cfg := listen(t, handlers)
	clear(handlers) // neither dispatch nor authorization may reference the caller's map
	c := ready(t, cfg)
	ctx := bounded(t)
	for method, want := range map[string]syntra.RPCError{
		"/test.Service/echo":    syntra.RPCPermissionDenied,
		"/test.Service/Panic":   syntra.RPCInternal,
		"/test.Service/Failure": syntra.RPCNotFound,
		"/test.Service/Large":   syntra.RPCResourceExhausted,
	} {
		if data, err := c.Call(ctx, method, nil); err != want || len(data) != 0 {
			t.Errorf("%s: got %d bytes, %v; want %v and no bytes", method, len(data), err, want)
		}
	}
	for _, b := range [][]byte{nil, {0, 1, 0xff, 0}} {
		got, err := c.Call(ctx, echo, b)
		if err != nil || !bytes.Equal(b, got) {
			t.Fatalf("echo: %x, %v", got, err)
		}
	}
}

func TestUntrustedPeerNeverDispatches(t *testing.T) {
	var effects atomic.Int32
	_, cfg := listen(t, map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) {
		effects.Add(1)
		return nil, nil
	}})
	ready(t, cfg) // positive control: the provisioned listener is reachable
	for _, change := range []string{"pin", "credential"} {
		t.Run(change, func(t *testing.T) {
			bad := cfg
			if change == "pin" {
				bad.ServerPin[0] ^= 1
			} else {
				bad.Credential = []byte("test\x00wrong")
			}
			c := open(t, bad)
			ctx := bounded(t)
			// Observe a failed connection attempt, not merely a local wait timeout.
			for {
				s, err := c.Status()
				if err != nil || s.State == syntra.Ready || s.Generation != 0 {
					t.Fatalf("unexpected status: %+v, %v", s, err)
				}
				if s.State == syntra.Blocked || s.State == syntra.Backoff || s.State == syntra.Exhausted {
					break
				}
				if ctx.Err() != nil {
					t.Fatalf("no failed attempt: %+v", s)
				}
				time.Sleep(time.Millisecond)
			}
			if _, err := c.Call(ctx, echo, nil); err == nil || effects.Load() != 0 {
				t.Fatalf("rejected identity: call=%v, dispatched=%d", err, effects.Load())
			}
		})
	}
}

func TestConcurrentCallsThroughCopies(t *testing.T) {
	entered, release := make(chan struct{}, 8), make(chan struct{})
	_, cfg := listen(t, map[string]syntra.Handler{echo: func(ctx context.Context, b []byte) ([]byte, error) {
		entered <- struct{}{}
		select {
		case <-release:
			return b, nil
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}})
	c := ready(t, cfg)
	ctx := bounded(t)
	results := make(chan error, cap(entered))
	for i := range cap(entered) {
		go func(copy syntra.Client) {
			want := []byte{byte(i), 0, 0xff}
			got, err := copy.Call(ctx, echo, want)
			if err == nil && !bytes.Equal(want, got) {
				err = fmt.Errorf("call %d returned %x", i, got)
			}
			results <- err
		}(*c)
	}
	for range cap(entered) {
		receive(t, entered)
	}
	close(release)
	for range cap(entered) {
		if err := receive(t, results); err != nil {
			t.Fatal(err)
		}
	}
}

func TestCancelledCallsReleaseAdmissionWithoutReplay(t *testing.T) {
	const calls = 40
	var effects atomic.Int32
	entered := make(chan string, 1)
	release := make(chan struct{})
	_, cfg := listen(t, map[string]syntra.Handler{echo: func(ctx context.Context, b []byte) ([]byte, error) {
		effects.Add(1)
		select {
		case entered <- string(b):
		case <-ctx.Done():
			return nil, ctx.Err()
		}
		select {
		case <-ctx.Done():
		case <-release:
		}
		return nil, nil
	}})
	c := ready(t, cfg)
	outer := bounded(t)
	// Count admitted cancellations, not attempts, to exceed the native slot count.
	for admitted, attempt := int32(0), 1; admitted < calls; attempt++ {
		id := fmt.Sprint(attempt)
		ctx, cancel := context.WithCancel(outer)
		result := make(chan error, 1)
		go func() { _, err := c.Call(ctx, echo, []byte(id)); result <- err }()
		select {
		case got := <-entered:
			if got != id {
				cancel()
				t.Fatalf("attempt %s: handler entered for attempt %s", id, got)
			}
		case err := <-result:
			cancel()
			// Releasing the handler doesn't drain the native result. Retry only
			// a rejected admission; effects also catches entry if both cases are ready.
			if !errors.Is(err, syntra.ErrBusy) || effects.Load() != admitted {
				t.Fatalf("attempt %s after %d admissions: unexpected result before cancellation: %v", id, admitted, err)
			}
			select {
			case <-outer.Done():
				t.Fatalf("admission still busy after %d/%d cancellations: %v", admitted, calls, outer.Err())
			case <-time.After(time.Millisecond):
			}
			continue
		case <-outer.Done():
			cancel()
			t.Fatalf("waiting for handler after %d/%d cancellations: %v", admitted, calls, outer.Err())
		}
		cancel()
		if err := receive(t, result); !errors.Is(err, context.Canceled) {
			t.Fatalf("cancelled admitted call: %v", err)
		}
		select {
		case release <- struct{}{}:
		case <-outer.Done():
			t.Fatal(outer.Err())
		}
		admitted++
	}
	if got := effects.Load(); got != calls {
		t.Fatalf("dispatched %d calls, want exactly %d", got, calls)
	}
}

func TestAdmissionBound(t *testing.T) {
	const calls = 48
	var active, peak atomic.Int32
	release := make(chan struct{})
	entered := make(chan struct{}, calls)
	_, cfg := listen(t, map[string]syntra.Handler{echo: func(ctx context.Context, _ []byte) ([]byte, error) {
		n := active.Add(1)
		defer active.Add(-1)
		for p := peak.Load(); n > p && !peak.CompareAndSwap(p, n); p = peak.Load() {
		}
		entered <- struct{}{}
		select {
		case <-release:
			return nil, nil
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}})
	c := ready(t, cfg)
	ctx := bounded(t)
	results := make(chan error, calls)
	for range calls {
		go func() { _, err := c.Call(ctx, echo, nil); results <- err }()
	}
	for range 16 {
		receive(t, entered)
	}
	// No admitted request can finish until release. Excess submissions must
	// report native BUSY rather than queueing unbounded work or retrying.
	if err := receive(t, results); !errors.Is(err, syntra.ErrBusy) {
		t.Fatalf("expected native BUSY at saturation, got %v", err)
	}
	close(release)
	for range calls - 1 {
		if err := receive(t, results); err != nil && !errors.Is(err, syntra.ErrBusy) {
			t.Fatal(err)
		}
	}
	if peak.Load() > 16 {
		t.Fatalf("%d concurrent handlers, limit is 16", peak.Load())
	}
}

func TestRejectsImplicitTrustAndMethodListInjection(t *testing.T) {
	e := syntra.Enrollment{Scope: "test", Handle: [8]byte{1}, Epoch: 1, AuthorizationKey: [32]byte{2}, Credential: []byte("test")}
	h := func(context.Context, []byte) ([]byte, error) { return nil, nil }
	for _, m := range []string{"", "invalid", echo + "\n/test.Service/Other"} {
		s, err := syntra.Listen(syntra.ServerConfig{Enrollment: e, Address: "127.0.0.1:0", PrivateKey: [32]byte{3}, Handlers: map[string]syntra.Handler{m: h}})
		if s != nil || !errors.Is(err, syntra.ErrInvalid) {
			t.Fatalf("invalid registration: %v", err)
		}
	}
	for _, address := range []string{"localhost:1234", "0.0.0.0:1234", "127.0.0.1:0"} {
		c, err := syntra.Open(syntra.ClientConfig{Enrollment: e, Address: address, ServerPin: [32]byte{3}})
		if c != nil || !errors.Is(err, syntra.ErrInvalid) {
			t.Fatalf("invalid endpoint %q: %v", address, err)
		}
	}
	e.Credential = nil
	if _, err := syntra.Open(syntra.ClientConfig{Enrollment: e, Address: "127.0.0.1:1", ServerPin: [32]byte{3}}); !errors.Is(err, syntra.ErrInvalid) {
		t.Fatalf("missing credential: %v", err)
	}
}

func TestDeadlineAndJoinedShutdown(t *testing.T) {
	entered, retired := make(chan struct{}, 1), make(chan struct{}, 1)
	allowReturn := make(chan struct{})
	s, cfg := listen(t, map[string]syntra.Handler{echo: func(ctx context.Context, b []byte) ([]byte, error) {
		entered <- struct{}{}
		<-ctx.Done()
		retired <- struct{}{}
		if len(b) != 0 {
			<-allowReturn
		}
		return nil, ctx.Err()
	}})
	c := ready(t, cfg)
	cc, ss := *c, *s
	defer close(allowReturn) // release a held handler even on test failure
	expired, cancel := context.WithDeadline(context.Background(), time.Now().Add(-time.Second))
	defer cancel()
	if _, err := c.Call(expired, echo, nil); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("pre-expired: %v", err)
	}
	deadline, stop := context.WithTimeout(context.Background(), 250*time.Millisecond)
	defer stop()
	if _, err := cc.Call(deadline, echo, nil); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("active deadline: %v", err)
	}
	receive(t, entered)
	receive(t, retired) // native timeout propagated to Go, without shutting down
	result := make(chan error, 1)
	go func() { _, err := c.Call(context.Background(), echo, []byte{1}); result <- err }()
	receive(t, entered)
	if err := ss.Shutdown(expired); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("shutdown while handler running: %v", err)
	}
	receive(t, retired)
	ctx := bounded(t)
	joined := make(chan error, 2)
	go func() { joined <- cc.Shutdown(ctx) }()
	go func() { joined <- c.Shutdown(ctx) }()
	for range 2 {
		if err := receive(t, joined); err != nil {
			t.Fatal(err)
		}
	}
	if err := receive(t, result); err == nil {
		t.Fatal("uncompleted call succeeded at shutdown")
	}
	if _, err := cc.Call(ctx, echo, nil); !errors.Is(err, syntra.ErrClosed) {
		t.Fatalf("call after shutdown: %v", err)
	}
	if _, err := c.Status(); !errors.Is(err, syntra.ErrClosed) {
		t.Fatalf("status after shutdown: %v", err)
	}
	// Deferred release followed by the server cleanup joins the original owner.
}
