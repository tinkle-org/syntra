//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"sync/atomic"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// Fixed synthetic history and issued bindings; not a durability fixture.
type hostRecoveryFixture struct {
	mode             string
	live             atomic.Bool
	blocked, release chan struct{}
}

func (h *hostRecoveryFixture) checkCaller(c syntra.RecoveryCaller) error {
	if !c.Channel.Returning || c.Channel.Generation.Handle != [8]byte{42} || c.Channel.Generation.Epoch != 3 || c.Channel.Scope != "go-interop" || c.Channel.ServerKeyID != 17 || c.ConnectionID == 0 {
		return syntra.RecoverySourceUnauthenticated
	}
	if c.Principal != "source-caller" {
		return syntra.RecoverySourcePermissionDenied
	}
	return nil
}

func (h *hostRecoveryFixture) Authorize(_ context.Context, c syntra.RecoveryCaller, selector []byte, _ syntra.RecoveryHook) error {
	if err := h.checkCaller(c); err != nil {
		return err
	}
	if string(selector) != "selector" {
		return syntra.RecoverySourcePermissionDenied
	}
	return nil
}

func (h *hostRecoveryFixture) Capture(ctx context.Context, c syntra.RecoveryCaller, selector []byte) (syntra.RecoveryStream, error) {
	if err := h.Authorize(nil, c, selector, syntra.RecoverySubscribe); err != nil {
		return syntra.RecoveryStream{}, err
	}
	if h.mode == "join" {
		<-ctx.Done()
		close(h.blocked)
		<-h.release
	}
	boundary := "b"
	if h.live.Load() {
		boundary = "c"
	}
	return syntra.RecoveryStream{Identity: []byte("stable"), Generation: 7, Boundary: []byte(boundary)}, nil
}

func (h *hostRecoveryFixture) CurrentGeneration(_ context.Context, c syntra.RecoveryCaller, identity []byte) (uint64, error) {
	if err := h.checkCaller(c); err != nil {
		return 0, err
	}
	if string(identity) != "stable" {
		return 0, syntra.RecoverySourceFailedPrecondition
	}
	return 7, nil
}

func (h *hostRecoveryFixture) ValidateIssued(ctx context.Context, c syntra.RecoveryCaller, s syntra.RecoveryStream, checkpoint []byte) error {
	if g, err := h.CurrentGeneration(ctx, c, s.Identity); err != nil || s.Generation != g {
		return syntra.RecoverySourceFailedPrecondition
	}
	switch string(checkpoint) {
	case "a", "b":
		return nil
	case "c":
		if h.live.Load() {
			return nil
		}
	}
	return syntra.RecoverySourceFailedPrecondition
}

func providerBatch(from, to, data string) syntra.RecoveryBatch {
	return syntra.RecoveryBatch{RecoveryPosition: syntra.RecoveryPosition{Generation: 7, Checkpoint: []byte(to)}, Predecessor: []byte(from), Data: []byte(data)}
}

func (h *hostRecoveryFixture) Replay(ctx context.Context, c syntra.RecoveryCaller, s syntra.RecoveryStream, from, marker []byte, budget syntra.RecoveryPageBudget) (syntra.RecoveryPage, error) {
	if err := h.ValidateIssued(ctx, c, s, from); err != nil {
		return syntra.RecoveryPage{}, err
	}
	if len(marker) != 0 || budget.MaxBatches == 0 || budget.MaxEntryTotalBytes < 128 || budget.MaxEntryBytes < 128 {
		return syntra.RecoveryPage{}, syntra.RecoverySourceFailedPrecondition
	}
	if h.mode == "snapshot" {
		return syntra.RecoveryPage{}, fmt.Errorf("fixture pruned: %w", syntra.RecoverySourceRetentionMiss)
	}
	p := syntra.RecoveryPage{Result: s.Boundary}
	if string(from) == "a" && string(s.Boundary) == "b" {
		p.Batches = []syntra.RecoveryBatch{providerBatch("a", "b", "replay\x00")}
	}
	return p, nil
}

func (h *hostRecoveryFixture) Snapshot(ctx context.Context, c syntra.RecoveryCaller, s syntra.RecoveryStream) (syntra.RecoverySnapshot, error) {
	if err := h.ValidateIssued(ctx, c, s, []byte("b")); err != nil {
		return syntra.RecoverySnapshot{}, err
	}
	return syntra.RecoverySnapshot{Key: []byte("immutable-key"), Boundary: []byte("b"), Pages: 2, PageBytesMax: 16}, nil
}

func (h *hostRecoveryFixture) SnapshotPage(ctx context.Context, c syntra.RecoveryCaller, s syntra.RecoveryStream, snapshot syntra.RecoverySnapshot, index uint32) ([]byte, error) {
	if err := h.ValidateIssued(ctx, c, s, snapshot.Boundary); err != nil {
		return nil, err
	}
	if string(snapshot.Key) != "immutable-key" || snapshot.Pages != 2 || snapshot.PageBytesMax != 16 || index >= 2 {
		return nil, syntra.RecoverySourceFailedPrecondition
	}
	return [][]byte{[]byte("snapshot-"), []byte("state\x00")}[index], nil
}

func runRecoveryHost(ctx context.Context, key [32]byte, mode string) {
	h := &hostRecoveryFixture{mode: mode, blocked: make(chan struct{}), release: make(chan struct{})}
	generation := syntra.ReturningGeneration{Handle: [8]byte{42}, Epoch: 3}
	s, err := syntra.ListenProviderGatewayWithRecovery(syntra.ProviderGatewayConfig{
		Address: "127.0.0.1:0", Scope: "go-interop", PrivateKey: key, ServerKeyID: 17,
		BootstrapHandlers: map[string]syntra.Handler{method: func(context.Context, []byte) ([]byte, error) { return nil, nil }},
		Provider: syntra.GatewayProvider{
			Lookup: func(_ context.Context, sel syntra.ReturningSelector) ([32]byte, error) {
				if sel.Generation != generation || sel.Scope != "go-interop" || sel.ServerKeyID != 17 {
					return [32]byte{}, syntra.RPCUnauthenticated
				}
				return [32]byte{91}, nil
			},
			Authorize: func(_ context.Context, c syntra.VerifiedChannel, cred []byte) (string, error) {
				switch {
				case c.Returning && string(cred) == "fixture\x00caller":
					return "source-caller", nil
				case c.Returning && string(cred) == "denied recovery":
					return "other-caller", nil
				case !c.Returning && string(cred) == strings.Repeat("B", 32):
					return "bootstrap", nil
				default:
					return "", syntra.RPCUnauthenticated
				}
			},
			Permit: func(context.Context, syntra.GatewayRequest, string) error { return nil },
		},
	}, h)
	check(err)
	_, err = fmt.Println(s.Addr().Port())
	check(err)
	if mode == "join" {
		select {
		case <-h.blocked:
		case <-ctx.Done():
			panic(ctx.Err())
		}
		short, cancel := context.WithTimeout(ctx, 40*time.Millisecond)
		if err := s.CloseGeneration(short, generation); !errors.Is(err, context.DeadlineExceeded) {
			panic("generation dropped a live source lease")
		}
		cancel()
		short, cancel = context.WithTimeout(ctx, 40*time.Millisecond)
		if err := s.Shutdown(short); !errors.Is(err, context.DeadlineExceeded) {
			panic("shutdown dropped a live source lease")
		}
		cancel()
		close(h.release)
		check(s.Shutdown(ctx))
		return
	}
	if mode == "live" {
		line, err := bufio.NewReader(os.Stdin).ReadString('\n')
		check(err)
		if line != "publish\n" {
			panic("missing live publication signal")
		}
		h.live.Store(true)
		for {
			err := s.PublishRecovery("source-caller", []byte("stable"), providerBatch("b", "c", "live\xff"))
			if err == nil {
				break
			}
			if !errors.Is(err, syntra.RecoverySourceResourceExhausted) && !errors.Is(err, syntra.ErrBusy) {
				panic(err)
			}
			select {
			case <-ctx.Done():
				panic(ctx.Err())
			case <-time.After(2 * time.Millisecond):
			}
		}
	}
	_, err = io.Copy(io.Discard, os.Stdin)
	check(err)
	check(s.Shutdown(ctx))
}
