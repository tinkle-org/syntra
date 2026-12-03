//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import (
	"context"
	"time"
)

// Lane identifies a managed client connection lane.
type Lane uint32

const (
	// InteractiveLane serves ordinary RPCs and notifications.
	InteractiveLane Lane = C.SYNTRA_MANAGED_INTERACTIVE
	// MediaLane serves Returning bulk RPCs and transfers. It dials on demand.
	MediaLane Lane = C.SYNTRA_MANAGED_BULK
)

// LaneStatus snapshots a lane without starting it. Status is shorthand for the interactive lane.
func (c Client) LaneStatus(lane Lane) (Status, error) {
	var status C.syntra_lane_status_t
	err := sdkError(C.syntra_sdk_lane_status(c.id, C.uint32_t(lane), &status))
	return snapshot(status), err
}

// Pause pauses both lanes. Like the other controls, it may return ErrPending
// before the native owner is registered. A successful signal is not a join.
func (c Client) Pause() error {
	return sdkError(C.syntra_sdk_client_control(c.id, C.SYNTRA_MANAGED_PAUSE))
}

// Resume clears the pause signal. It does not retry a call or resume a transfer.
func (c Client) Resume() error {
	return sdkError(C.syntra_sdk_client_control(c.id, C.SYNTRA_MANAGED_RESUME))
}

// SetNetworkAvailable signals the platform's current connectivity to both lanes.
func (c Client) SetNetworkAvailable(available bool) error {
	action := C.uint32_t(C.SYNTRA_MANAGED_NETWORK_DOWN)
	if available {
		action = C.SYNTRA_MANAGED_NETWORK_UP
	}
	return sdkError(C.syntra_sdk_client_control(c.id, action))
}

// Wake notifies the native connection manager that the platform woke.
func (c Client) Wake() error {
	return sdkError(C.syntra_sdk_client_control(c.id, C.SYNTRA_MANAGED_WAKE))
}

// Retry requests a connection retry, not a resend of an RPC or transfer.
func (c Client) Retry() error {
	return sdkError(C.syntra_sdk_client_control(c.id, C.SYNTRA_MANAGED_RETRY))
}

// MediaManifest pins the immutable object and transfer identity. On an explicit
// resume, reuse the exact manifest, including TransferID and SHA256.
type MediaManifest struct {
	Object     [16]byte
	TransferID [16]byte
	SHA256     [32]byte
	Version    uint64
	Length     uint64
}

func (m MediaManifest) marshal() C.syntra_manifest_t {
	var v C.syntra_manifest_t
	for i := range m.Object {
		v.object[i] = C.uint8_t(m.Object[i])
	}
	for i := range m.TransferID {
		v.transfer_id[i] = C.uint8_t(m.TransferID[i])
	}
	for i := range m.SHA256 {
		v.sha256[i] = C.uint8_t(m.SHA256[i])
	}
	v.version, v.length = C.uint64_t(m.Version), C.uint64_t(m.Length)
	return v
}

// Transfer is a copyable handle to one Rust worker. Release it after completion
// to free a slot. Shutdown cancels and joins workers, and discards their results.
type Transfer struct{ id, token C.uint64_t }

// TransferProgress is observational: wire payload bytes include protocol fields
// and are not a durable checkpoint. ObjectBytes is the pinned total length.
type TransferProgress struct {
	CompletedRPCs, RequestBytes, ResponseBytes, ObjectBytes uint64
}

// TransferResult is a joined worker's retained outcome. Code is zero on success.
type TransferResult struct {
	Progress TransferProgress
	Code     RPCError
}

// StartUpload starts or explicitly resumes an upload from an immutable private
// source file. ErrPending means the lane is not ready and no worker was started.
func (c Client) StartUpload(manifest MediaManifest, sourcePath string) (Transfer, error) {
	if len(sourcePath) == 0 || len(sourcePath) > 4096 {
		return Transfer{}, ErrInvalid
	}
	var p buffers
	defer p.release()
	spec := manifest.marshal()
	var token C.uint64_t
	err := sdkError(C.syntra_sdk_upload(c.id, &spec, p.view([]byte(sourcePath)), &token))
	if err != nil {
		return Transfer{}, err
	}
	return Transfer{c.id, token}, nil
}

// StartDownload starts or explicitly resumes a download into a private SQLite
// checkpoint. storeScope must stably name the trusted authority and account.
// On success Rust exports verified bytes to a new file at destinationPath. Use
// a private staging path and publish it only after a successful result. A failed
// or cancelled export may leave a partial file; it never overwrites an existing
// file. Keep databasePath and use a fresh staging path to resume. ErrPending
// means the lane is not ready and no worker was started.
func (c Client) StartDownload(manifest MediaManifest, databasePath, storeScope, destinationPath string) (Transfer, error) {
	if len(databasePath) == 0 || len(databasePath) > 4096 || len(storeScope) == 0 || len(storeScope) > 1024 || len(destinationPath) == 0 || len(destinationPath) > 4096 {
		return Transfer{}, ErrInvalid
	}
	var p buffers
	defer p.release()
	spec := manifest.marshal()
	var token C.uint64_t
	err := sdkError(C.syntra_sdk_download(c.id, &spec, p.view([]byte(databasePath)), p.view([]byte(storeScope)), p.view([]byte(destinationPath)), &token))
	if err != nil {
		return Transfer{}, err
	}
	return Transfer{c.id, token}, nil
}

// Poll reads a terminal result without consuming it. ErrPending includes the
// current progress; check result.Code separately from the local SDK error.
func (t Transfer) Poll() (TransferResult, error) {
	var p C.syntra_progress_t
	var code C.int32_t
	err := sdkError(C.syntra_sdk_transfer_status(t.id, t.token, &p, &code))
	return TransferResult{TransferProgress{uint64(p.completed_rpcs), uint64(p.request_bytes), uint64(p.response_bytes), uint64(p.object_bytes)}, RPCError(code)}, err
}

// Progress snapshots the current counters, including after the worker joins.
func (t Transfer) Progress() (TransferProgress, error) {
	r, err := t.Poll()
	if err == ErrPending {
		err = nil
	}
	return r.Progress, err
}

// Wait reads the retained terminal result. Cancelling ctx only stops this wait;
// use Cancel to request that the native worker stop as well.
func (t Transfer) Wait(ctx context.Context) (TransferResult, error) {
	if ctx == nil {
		return TransferResult{}, ErrInvalid
	}
	tick := time.NewTicker(5 * time.Millisecond)
	defer tick.Stop()
	for {
		if err := ctx.Err(); err != nil {
			return TransferResult{}, err
		}
		r, err := t.Poll()
		if err != ErrPending {
			return r, err
		}
		select {
		case <-ctx.Done():
			return TransferResult{}, ctx.Err()
		case <-tick.C:
		}
	}
}

// Cancel requests graceful local cancellation. It cannot roll back an admitted
// remote write or change a terminal result. Wait or Poll to observe the outcome.
func (t Transfer) Cancel() error { return sdkError(C.syntra_sdk_transfer_cancel(t.id, t.token)) }

// Release discards a terminal result and frees its slot; it never erases the
// transfer checkpoint. ErrPending means the worker has not yet joined.
func (t Transfer) Release() error { return sdkError(C.syntra_sdk_transfer_release(t.id, t.token)) }
