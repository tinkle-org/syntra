//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// retryMediaAdmission retries only statuses that mean no RPC or transfer started.
func retryMediaAdmission[T any](t *testing.T, ctx context.Context, start func() (T, error)) T {
	t.Helper()
	for {
		v, err := start()
		switch err {
		case nil:
			return v
		case syntra.ErrPending, syntra.ErrBusy:
		default:
			t.Fatal(err)
		}
		select {
		case <-ctx.Done():
			t.Fatalf("media admission: %v", ctx.Err())
		case <-time.After(5 * time.Millisecond):
		}
	}
}

func TestClientLifecycleAndBulk(t *testing.T) {
	var calls atomic.Int32
	_, cfg := listen(t, map[string]syntra.Handler{echo: func(_ context.Context, b []byte) ([]byte, error) {
		calls.Add(1)
		return b, nil
	}})
	c := ready(t, cfg)
	ctx := bounded(t)
	initial, err := c.LaneStatus(syntra.InteractiveLane)
	if err != nil || initial.State != syntra.Ready || initial.Generation == 0 {
		t.Fatalf("interactive: %+v, %v", initial, err)
	}
	if s, err := c.LaneStatus(syntra.MediaLane); err != nil || s.State == syntra.Ready {
		t.Fatalf("undemanded media: %+v, %v", s, err)
	}
	if _, err := c.LaneStatus(syntra.Lane(99)); err != syntra.ErrInvalid {
		t.Fatalf("unknown lane: %v", err)
	}
	wait := func(lane syntra.Lane, state syntra.State) syntra.Status {
		t.Helper()
		for {
			s, err := c.LaneStatus(lane)
			if err != nil {
				t.Fatal(err)
			}
			if s.State == state {
				return s
			}
			select {
			case <-ctx.Done():
				t.Fatalf("lane %d never reached %d: %+v", lane, state, s)
			case <-time.After(5 * time.Millisecond):
			}
		}
	}
	if err := c.Pause(); err != nil {
		t.Fatal(err)
	}
	wait(syntra.InteractiveLane, syntra.Paused)
	if _, err := c.CallBulk(ctx, echo, nil); err != syntra.ErrPending {
		t.Fatalf("paused bulk admission: %v", err)
	}
	if err := c.SetNetworkAvailable(false); err != nil {
		t.Fatal(err)
	}
	if err := c.Resume(); err != nil {
		t.Fatal(err)
	}
	wait(syntra.InteractiveLane, syntra.Offline)
	for _, control := range []func() error{c.Wake, c.Retry, func() error { return c.SetNetworkAvailable(true) }} {
		if err := control(); err != nil {
			t.Fatal(err)
		}
	}
	if s := wait(syntra.InteractiveLane, syntra.Ready); s.Generation == initial.Generation {
		t.Fatalf("generation reused after pause: %+v", s)
	}
	msg := []byte{0, 0xff, 1}
	got := retryMediaAdmission(t, ctx, func() ([]byte, error) { return c.CallBulk(ctx, echo, msg) })
	if !bytes.Equal(got, msg) || calls.Load() != 1 {
		t.Fatalf("bulk response %x; dispatches %d", got, calls.Load())
	}
	wait(syntra.MediaLane, syntra.Ready)
	if err := c.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if err := c.Retry(); err != syntra.ErrClosed {
		t.Fatalf("control after shutdown: %v", err)
	}
}

func TestClientTransferCancellationAndRetention(t *testing.T) {
	dir := t.TempDir()
	// Hold the native MediaClient's first Query without implementing the media
	// wire protocol in Go. A separate attempt will contact the peer only on an
	// explicit start. The test never sends a Put or touches a source file.
	queries := make(chan struct{}, 3)
	reply := make(chan struct{})
	var describes atomic.Int32
	_, cfg := listen(t, map[string]syntra.Handler{
		"/syntra.media.v1.Media/Query": func(ctx context.Context, _ []byte) ([]byte, error) {
			select {
			case queries <- struct{}{}:
			case <-ctx.Done():
				return nil, ctx.Err()
			}
			select {
			case <-reply:
				return nil, syntra.RPCPermissionDenied
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		},
		"/syntra.media.v1.Media/Describe": func(context.Context, []byte) ([]byte, error) {
			describes.Add(1)
			return nil, syntra.RPCPermissionDenied
		},
	})
	c := ready(t, cfg)
	ctx := bounded(t)
	path := filepath.Join(dir, "source")
	spec := syntra.MediaManifest{Object: [16]byte{1}, TransferID: [16]byte{2}, SHA256: sha256.Sum256(nil), Version: 1}
	start := func() (syntra.Transfer, error) { return c.StartUpload(spec, path) }
	if _, err := c.StartUpload(syntra.MediaManifest{}, path); err != syntra.ErrInvalid {
		t.Fatalf("invalid manifest: %v", err)
	}
	first := retryMediaAdmission(t, ctx, start)
	receive(t, queries)
	if err := first.Release(); err != syntra.ErrPending {
		t.Fatalf("release while running: %v", err)
	}
	if p, err := first.Progress(); err != nil || p.CompletedRPCs != 0 {
		t.Fatalf("progress before reply: %+v, %v", p, err)
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := first.Wait(cancelled); !errors.Is(err, context.Canceled) {
		t.Fatalf("wait cancellation: %v", err)
	}
	if _, err := first.Poll(); err != syntra.ErrPending {
		t.Fatalf("cancelled wait stopped the transfer: %v", err)
	}
	if err := first.Cancel(); err != nil {
		t.Fatal(err)
	}
	result, err := first.Wait(ctx)
	if err != nil || result.Code != syntra.RPCCancelled {
		t.Fatalf("transfer cancellation: %+v, %v", result, err)
	}
	close(reply)
	second := retryMediaAdmission(t, ctx, start)
	receive(t, queries)
	if r, err := second.Wait(ctx); err != nil || r.Code != syntra.RPCPermissionDenied {
		t.Fatalf("typed peer refusal: %+v, %v", r, err)
	}
	if r, err := first.Poll(); err != nil || r != result {
		t.Fatalf("retained result: %+v, %v", r, err)
	}
	if _, err := start(); err != syntra.ErrBusy {
		t.Fatalf("retained slot limit: %v", err)
	}
	if err := first.Release(); err != nil {
		t.Fatal(err)
	}
	if _, err := first.Poll(); err != syntra.ErrStale {
		t.Fatalf("released result: %v", err)
	}
	destination := filepath.Join(dir, "staging")
	download := retryMediaAdmission(t, ctx, func() (syntra.Transfer, error) {
		return c.StartDownload(spec, filepath.Join(dir, "cache.db"), "test-authority/account", destination)
	})
	if r, err := download.Wait(ctx); err != nil || r.Code != syntra.RPCPermissionDenied {
		t.Fatalf("download refusal: %+v, %v", r, err)
	}
	if n := describes.Load(); n != 1 {
		t.Fatalf("Describe application callbacks: got %d, want 1", n)
	}
	if _, err := os.Stat(destination); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("refused download created output: %v", err)
	}
	if err := c.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := second.Poll(); err != syntra.ErrClosed {
		t.Fatalf("shutdown result: %v", err)
	}
}
