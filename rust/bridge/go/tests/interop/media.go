//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// runMedia reopens the same fixture inputs in a new process for each phase.
func runMedia(ctx context.Context, cfg syntra.ClientConfig, dir, phase string) {
	want := make([]byte, 300*1024+17) // two native media chunks, one short
	for i := range want {
		want[i] = byte(i*31 + i/251)
	}
	spec := syntra.MediaManifest{
		Object: [16]byte{13}, TransferID: [16]byte{19}, Version: 7,
		Length: uint64(len(want)), SHA256: sha256.Sum256(want),
	}
	source := filepath.Join(dir, "source")
	db := filepath.Join(dir, "download.db")
	output := filepath.Join(dir, "staging")
	const scope = "go-interop/fixture"
	c, err := syntra.Open(cfg)
	check(err)
	defer func() { check(c.Shutdown(ctx)) }()
	check(c.WaitReady(ctx))

	upload := func() (syntra.Transfer, error) { return c.StartUpload(spec, source) }
	download := func() (syntra.Transfer, error) { return c.StartDownload(spec, db, scope, output) }
	switch phase {
	case "upload-partial":
		check(os.WriteFile(source, want, 0600))
		waitMedia(ctx, upload, syntra.RPCPermissionDenied, 3, spec.Length) // Query, Begin, first Put
	case "download-partial":
		// Query, remaining Put, Finalize; no first Put replay.
		waitMedia(ctx, upload, 0, 3, spec.Length)
		waitMedia(ctx, download, syntra.RPCPermissionDenied, 2, spec.Length) // Describe, first Read
		if _, err := os.Stat(output); !errors.Is(err, os.ErrNotExist) {
			panic(fmt.Sprintf("incomplete download must not produce a staging file: %v", err))
		}
	case "download-resume":
		waitMedia(ctx, download, 0, 3, spec.Length) // Describe, remaining Read, EOF Read
		got, err := os.ReadFile(output)
		check(err)
		if uint64(len(got)) != spec.Length || sha256.Sum256(got) != spec.SHA256 || !bytes.Equal(got, want) {
			panic(fmt.Sprintf("export does not match the pinned object: got %d bytes, want %d", len(got), spec.Length))
		}
	default:
		panic("unknown media fixture phase")
	}
}

// waitMedia retries only non-admission and checks the single admitted attempt.
func waitMedia(ctx context.Context, start func() (syntra.Transfer, error), code syntra.RPCError, rpcs, length uint64) {
	for {
		check(ctx.Err())
		transfer, err := start()
		if err == syntra.ErrPending || err == syntra.ErrBusy {
			select {
			case <-ctx.Done():
				check(ctx.Err())
			case <-time.After(5 * time.Millisecond):
			}
			continue
		}
		check(err)
		got, err := transfer.Wait(ctx)
		check(err)
		if got.Code != code || got.Progress.CompletedRPCs != rpcs || got.Progress.ObjectBytes != length {
			panic(fmt.Sprintf("transfer result %+v; want code %d, %d successful RPCs and length %d", got, code, rpcs, length))
		}
		check(transfer.Release())
		return
	}
}
