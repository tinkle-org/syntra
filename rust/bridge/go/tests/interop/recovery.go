//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync/atomic"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// The fixture has one preprovisioned scope and one writer process at a time.
// It is not a production store or a power-loss qualification test.
type fixtureRecovery struct {
	file, mode                        string
	state                             []byte
	loads, restores, applies, commits atomic.Int32
	entered, unblock                  chan struct{}
}

func fixtureScope(scope syntra.RecoveryScope) {
	if string(scope.PrincipalScope) != "update-caller" || string(scope.StableStream) != "fixture-stream" {
		panic("wrong durable scope")
	}
}

func (a *fixtureRecovery) readRecord() (*syntra.RecoveryRecord, error) {
	b, err := os.ReadFile(a.file)
	if err != nil {
		return nil, err
	}
	var r syntra.RecoveryRecord
	return &r, json.Unmarshal(b, &r)
}

func (a *fixtureRecovery) Load(scope syntra.RecoveryScope) (*syntra.RecoveryRecord, error) {
	fixtureScope(scope)
	a.loads.Add(1)
	if a.mode == "join" {
		close(a.entered)
		<-a.unblock
	}
	r, err := a.readRecord()
	if a.mode == "oversize" {
		r.State = make([]byte, (1<<20)+1)
	}
	return r, err
}

func (a *fixtureRecovery) writeRecord(record syntra.RecoveryRecord) error {
	b, err := json.Marshal(record)
	if err != nil {
		return err
	}
	f, err := os.CreateTemp(filepath.Dir(a.file), ".record-")
	if err != nil {
		return err
	}
	defer os.Remove(f.Name())
	defer f.Close()
	if _, err := f.Write(b); err != nil {
		return err
	}
	if err := f.Sync(); err != nil {
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if err := os.Rename(f.Name(), a.file); err != nil {
		return err
	}
	dir, err := os.Open(filepath.Dir(a.file))
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}

func samePosition(a, b syntra.RecoveryPosition) bool {
	return a.Generation == b.Generation && bytes.Equal(a.Checkpoint, b.Checkpoint)
}

func (a *fixtureRecovery) Commit(scope syntra.RecoveryScope, expected *syntra.RecoveryPosition, record syntra.RecoveryRecord) error {
	fixtureScope(scope)
	a.commits.Add(1)
	if a.mode == "join-commit" {
		close(a.entered)
		<-a.unblock
	}
	current, err := a.readRecord()
	if err != nil {
		return syntra.RecoveryStorageUnavailable
	}
	if samePosition(current.RecoveryPosition, record.RecoveryPosition) && bytes.Equal(current.State, record.State) {
		return nil
	}
	if expected == nil || !samePosition(*expected, current.RecoveryPosition) {
		return syntra.RecoveryStorageConflict
	}
	if err := a.writeRecord(record); err != nil {
		return err
	}
	if a.mode == "uncertain" {
		return errors.New("synthetic missing write receipt")
	}
	return nil
}

func (a *fixtureRecovery) Restore(connection uint64, record syntra.RecoveryRecord) error {
	a.restores.Add(1)
	want, checkpoint := "base", "a"
	if a.mode == "restart" {
		want, checkpoint = "base+1", "b"
	}
	if connection == 0 || record.Generation != 3 || string(record.State) != want || string(record.Checkpoint) != checkpoint {
		return errors.New("wrong record")
	}
	a.state = record.State
	return nil
}

func (a *fixtureRecovery) Apply(connection uint64, batch syntra.RecoveryBatch) ([]byte, error) {
	a.applies.Add(1)
	if connection == 0 || batch.Generation != 3 || string(batch.Predecessor) != "a" || string(batch.Checkpoint) != "b" || string(batch.Data) != "+1" {
		return nil, errors.New("wrong batch")
	}
	return append(bytes.Clone(a.state), batch.Data...), nil
}

func runRecovery(ctx context.Context, cfg syntra.ClientConfig, file, mode string) {
	a := &fixtureRecovery{file: file, mode: mode, entered: make(chan struct{}), unblock: make(chan struct{})}
	if mode != "restart" {
		check(a.writeRecord(syntra.RecoveryRecord{
			RecoveryPosition: syntra.RecoveryPosition{Generation: 3, Checkpoint: []byte("a")}, State: []byte("base"),
		}))
	}
	recovery := syntra.RecoveryConfig{
		RecoveryScope: syntra.RecoveryScope{PrincipalScope: []byte("update-caller"), StableStream: []byte("fixture-stream")},
		Selector:      []byte("feed"), Store: a, Application: a,
	}
	var c *syntra.Client
	var err error
	switch mode {
	case "empty-direct", "empty-routed":
		cfg.Credential = nil
		options := syntra.TCPEmptyHelloOptions{Recovery: &recovery}
		if mode == "empty-routed" {
			endpoint := syntra.TCPEndpoint{Kind: syntra.TCPDirect, Address: cfg.Address}
			cfg.Address = ""
			options.Routes = &syntra.TCPRoutePolicy{
				Routes: []syntra.TCPRoute{{Endpoint: endpoint}}, Allowlist: []syntra.TCPEndpoint{endpoint},
			}
		}
		c, err = syntra.OpenTCPEmptyHello(cfg, options)
	case "restart":
		endpoint := syntra.TCPEndpoint{Kind: syntra.TCPDirect, Address: cfg.Address}
		cfg.Address = ""
		c, err = syntra.OpenTCPRoutesWithRecovery(cfg, syntra.TCPRoutePolicy{
			Routes: []syntra.TCPRoute{{Endpoint: endpoint}}, Allowlist: []syntra.TCPEndpoint{endpoint},
		}, recovery)
	default:
		c, err = syntra.OpenWithRecovery(cfg, recovery)
	}
	check(err)
	check(c.WaitReady(ctx))
	if mode == "join" || mode == "join-commit" {
		select {
		case <-a.entered:
		case <-ctx.Done():
			panic(ctx.Err())
		}
		short, cancel := context.WithTimeout(ctx, 30*time.Millisecond)
		if err := c.Shutdown(short); !errors.Is(err, context.DeadlineExceeded) {
			panic("shutdown did not retain callback")
		}
		cancel()
		close(a.unblock)
		check(c.Shutdown(ctx))
		return
	}
	for {
		s, err := c.RecoveryStatus()
		check(err)
		if s.State == syntra.RecoveryRestored || s.State == syntra.RecoveryFailed {
			if s.Generation == 0 {
				panic("untagged recovery status")
			}
			var want error
			switch mode {
			case "uncertain":
				want = syntra.RecoveryCommitUnknown
			case "oversize":
				want = syntra.RecoveryLimitExceeded
			}
			if !errors.Is(s.Failure, want) || (s.State == syntra.RecoveryRestored) != (want == nil) {
				panic("wrong typed recovery result")
			}
			break
		}
		select {
		case <-ctx.Done():
			panic(ctx.Err())
		case <-time.After(5 * time.Millisecond):
		}
	}
	check(c.Shutdown(ctx))
	expected := int32(1)
	if mode == "restart" || mode == "oversize" {
		expected = 0
	}
	if a.loads.Load() != 1 || a.applies.Load() != expected || a.commits.Load() != expected {
		panic("wrong number of recovery callbacks")
	}
	if (a.restores.Load() == 0) != (mode == "oversize") {
		panic("wrong restore callback count")
	}
	r, err := a.readRecord()
	check(err)
	if mode != "oversize" && (string(r.Checkpoint) != "b" || string(r.State) != "base+1") {
		panic("replacement was not durable")
	}
}
