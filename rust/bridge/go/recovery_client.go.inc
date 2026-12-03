
// RecoveryScope names one local durable record within an application-provisioned
// principal namespace. Never reuse it across unrelated authorities or accounts.
type RecoveryScope struct {
    PrincipalScope, StableStream []byte
}

// RecoveryPosition is a provider generation and opaque checkpoint; it is not
// a connection generation or a credential.
type RecoveryPosition struct {
    Generation uint64
    Checkpoint []byte
}

// RecoveryRecord is a position and the full opaque application state.
type RecoveryRecord struct {
    RecoveryPosition
    State []byte
}

// RecoveryBatch offers a delta from Predecessor to Checkpoint in Generation.
type RecoveryBatch struct {
    RecoveryPosition
    Predecessor, Data []byte
}

// RecoveryStore must load and atomically commit full records by scope. Load
// returns (nil, nil) for absence. Commit accepts an exact full-record duplicate
// as a no-op; otherwise it requires the previous position to match (nil expects
// absence). Return nil only after durability. Return RecoveryCommitUnknown when
// a write may have taken effect; unclassified commit errors also mean unknown.
// Other classified errors may be used only when the write definitely did not
// take effect. The SDK supplies no storage, encryption, or transaction itself.
type RecoveryStore interface {
    Load(RecoveryScope) (*RecoveryRecord, error)
    Commit(RecoveryScope, *RecoveryPosition, RecoveryRecord) error
}

// RecoveryApplication restores the durable record and computes full replacement
// state from each delta. Do not publish irreversible effects in either callback.
// A replacement is not committed until the store durably accepts it. Restore
// may be called again with the authoritative record after a lost connection.
// Callback inputs are Go-owned. The first argument is the connection generation.
type RecoveryApplication interface {
    Restore(uint64, RecoveryRecord) error
    Apply(uint64, RecoveryBatch) ([]byte, error)
}

// RecoveryConfig provisions one durable stream on a Returning client. The scope
// components and selector each allow 1..1024 bytes. A checkpoint allows
// 1..4096 bytes and full state up to 1 MiB. All callbacks are serialized per
// client. Bound application I/O and never join client shutdown from a callback;
// successful shutdown waits until its callbacks have actually returned.
type RecoveryConfig struct {
    RecoveryScope
    Selector []byte
    Store RecoveryStore
    Application RecoveryApplication
}

// RecoveryState tracks managed durable restoration, separately from Status.
type RecoveryState uint32

const (
    RecoveryDisabled RecoveryState = iota
    RecoveryWaiting
    RecoveryRestoring
    RecoveryRestored
    RecoveryFailed
)

// RecoveryFailure categorizes recovery failures and can be returned by a store.
type RecoveryFailure uint32

const (
    RecoveryCommitUnknown RecoveryFailure = 1 + iota
    RecoveryStorageUnavailable
    RecoveryStorageCorrupt
    RecoveryStorageConflict
    RecoveryLimitExceeded
    RecoveryReconciliationRequired
    RecoveryOtherFailure
)

func (e RecoveryFailure) Error() string {
    switch e {
    case RecoveryCommitUnknown: return "syntra: recovery commit outcome unknown; reload durable state on a fresh connection"
    case RecoveryStorageUnavailable: return "syntra: recovery storage unavailable"
    case RecoveryStorageCorrupt: return "syntra: recovery storage corrupt"
    case RecoveryStorageConflict: return "syntra: recovery storage position conflict"
    case RecoveryLimitExceeded: return "syntra: recovery limit exceeded"
    case RecoveryReconciliationRequired: return "syntra: recovery reconciliation required"
    default: return "syntra: recovery failed"
    }
}

// RecoveryError preserves the local failure kind and canonical RPC code.
type RecoveryError struct {
    Kind RecoveryFailure
    Code RPCError
}

func (e RecoveryError) Error() string { return e.Kind.Error() }
func (e RecoveryError) Unwrap() error { return e.Kind }

// RecoveryStatus is a connection-generation snapshot, not a durability receipt.
type RecoveryStatus struct {
    State RecoveryState
    Generation uint64
    Failure error
}

type recoveryCallbacks struct {
    mu sync.Mutex // Publish Go writes between callbacks on different native threads.
    RecoveryStore
    RecoveryApplication
}

const maxRecoveryScope = 1024
const maxRecoveryCheckpoint = 4096

// OpenWithRecovery requires negotiation and an existing durable record on the
// protected interactive lane. No live-only/snapshot fallback is performed. Use
// WaitReady for connection readiness and RecoveryStatus for durable catch-up.
func OpenWithRecovery(cfg ClientConfig, recovery RecoveryConfig) (*Client, error) {
    if _, err := endpoint(cfg.Scope, cfg.Credential, cfg.Address, false); err != nil { return nil, err }
    var p buffers
    defer p.release()
    config := cfg.marshal(&p)
    return openRecovery(&p, &config, nil, recovery, false)
}

func openRecovery(p *buffers, config *C.syntra_managed_config_t, routes *C.syntra_tcp_route_policy_t, recovery RecoveryConfig, emptyHello bool) (*Client, error) {
    valid := func(b []byte) bool { return len(b) > 0 && len(b) <= maxRecoveryScope }
    if !valid(recovery.PrincipalScope) || !valid(recovery.StableStream) || !valid(recovery.Selector) || recovery.Store == nil || recovery.Application == nil { return nil, ErrInvalid }
    stream := C.syntra_sdk_recovery_config_t{
        principal_scope: p.view(recovery.PrincipalScope), stable_stream: p.view(recovery.StableStream), selector: p.view(recovery.Selector),
    }
    owner := cgo.NewHandle(&recoveryCallbacks{RecoveryStore: recovery.Store, RecoveryApplication: recovery.Application})
    var id C.uint64_t
    work, drop := C.syntra_sdk_recovery_work_fn(C.syntraGoRecoveryWork), C.syntra_sdk_drop_fn(C.syntraGoRecoveryDrop)
    var rc C.int32_t
    if emptyHello {
        rc = C.syntra_sdk_open_tcp_recovery_empty_hello(config, routes, &stream, C.uintptr_t(owner), work, drop, &id)
    } else if routes == nil {
        rc = C.syntra_sdk_open_recovery(config, &stream, C.uintptr_t(owner), work, drop, &id)
    } else {
        rc = C.syntra_sdk_open_tcp_routes_recovery(config, routes, &stream, C.uintptr_t(owner), work, drop, &id)
    }
    if err := sdkError(rc); err != nil {
        owner.Delete()
        return nil, err
    }
    return &Client{id: id}, nil
}

// RecoveryStatus reports the latest durable-restore state of the interactive
// lane. A failed generation reports a RecoveryError in Failure. See Status or
// WaitReady for a connection that fails before recovery can start.
func (o Client) RecoveryStatus() (RecoveryStatus, error) {
    if o.id == 0 { return RecoveryStatus{}, ErrClosed }
    var status C.syntra_sdk_recovery_status_t
    if err := sdkError(C.syntra_sdk_recovery_status(o.id, &status)); err != nil { return RecoveryStatus{}, err }
    out := RecoveryStatus{State: RecoveryState(status.state), Generation: uint64(status.generation)}
    if out.State == RecoveryFailed {
        out.Failure = RecoveryError{Kind: RecoveryFailure(status.failure), Code: RPCError(status.rpc_code)}
    }
    return out, nil
}

func recoveryCopy(v C.syntra_view_t, max C.uintptr_t) []byte {
    if v.len > max || (v.len != 0 && v.data == nil) { panic(ErrInvalid) }
    return C.GoBytes(unsafe.Pointer(v.data), C.int(v.len))
}

func recoveryStoreError(err error, fallback C.int32_t) C.int32_t {
    switch {
    case errors.Is(err, RecoveryCommitUnknown): return C.SYNTRA_GO_RECOVERY_COMMIT_UNKNOWN
    case errors.Is(err, RecoveryStorageUnavailable): return C.SYNTRA_GO_RECOVERY_UNAVAILABLE
    case errors.Is(err, RecoveryStorageCorrupt): return C.SYNTRA_GO_RECOVERY_CORRUPT
    case errors.Is(err, RecoveryStorageConflict): return C.SYNTRA_GO_RECOVERY_CONFLICT
    case errors.Is(err, RecoveryLimitExceeded): return C.SYNTRA_GO_RECOVERY_OVER_LIMIT
    default: return fallback
    }
}

func recoveryWork(h *recoveryCallbacks, r C.syntra_sdk_recovery_request_t, out *C.syntra_sdk_recovery_output_t) C.int32_t {
    position := RecoveryPosition{Generation: uint64(r.generation), Checkpoint: recoveryCopy(r.checkpoint, maxRecoveryCheckpoint)}
    data := recoveryCopy(r.data, maxFrame)
    scope := RecoveryScope{recoveryCopy(r.principal_scope, maxRecoveryScope), recoveryCopy(r.stable_stream, maxRecoveryScope)}
    switch r.operation {
    case C.SYNTRA_GO_RECOVERY_LOAD:
        record, err := h.Load(scope)
        if err != nil { return recoveryStoreError(err, C.SYNTRA_GO_RECOVERY_UNAVAILABLE) }
        if record == nil { return C.SYNTRA_GO_RECOVERY_ABSENT }
        if record.Generation == 0 || len(record.Checkpoint) == 0 { return C.SYNTRA_GO_RECOVERY_CORRUPT }
        if C.uintptr_t(len(record.Checkpoint)) > out.checkpoint_capacity || C.uintptr_t(len(record.State)) > out.state_capacity { return C.SYNTRA_GO_RECOVERY_OVER_LIMIT }
        copy(unsafe.Slice((*byte)(unsafe.Pointer(out.checkpoint)), len(record.Checkpoint)), record.Checkpoint)
        copy(unsafe.Slice((*byte)(unsafe.Pointer(out.state)), len(record.State)), record.State)
        out.generation = C.uint64_t(record.Generation)
        out.checkpoint_len, out.state_len = C.uintptr_t(len(record.Checkpoint)), C.uintptr_t(len(record.State))
    case C.SYNTRA_GO_RECOVERY_COMMIT:
        var expected *RecoveryPosition
        if r.expected_generation != 0 { expected = &RecoveryPosition{uint64(r.expected_generation), recoveryCopy(r.predecessor, maxRecoveryCheckpoint)} }
        if err := h.Commit(scope, expected, RecoveryRecord{position, data}); err != nil { return recoveryStoreError(err, C.SYNTRA_GO_RECOVERY_COMMIT_UNKNOWN) }
    case C.SYNTRA_GO_RECOVERY_RESTORE:
        if err := h.Restore(uint64(r.connection_generation), RecoveryRecord{position, data}); err != nil { return C.SYNTRA_GO_RECOVERY_UNAVAILABLE }
    case C.SYNTRA_GO_RECOVERY_APPLY:
        state, err := h.Apply(uint64(r.connection_generation), RecoveryBatch{position, recoveryCopy(r.predecessor, maxRecoveryCheckpoint), data})
        if err != nil { return C.SYNTRA_GO_RECOVERY_UNAVAILABLE }
        if C.uintptr_t(len(state)) > out.state_capacity { return C.SYNTRA_GO_RECOVERY_OVER_LIMIT }
        copy(unsafe.Slice((*byte)(unsafe.Pointer(out.state)), len(state)), state)
        out.state_len = C.uintptr_t(len(state))
    default:
        return C.SYNTRA_GO_RECOVERY_UNAVAILABLE
    }
    return C.SYNTRA_OK
}

//export syntraGoRecoveryWork
func syntraGoRecoveryWork(cookie C.uintptr_t, r C.syntra_sdk_recovery_request_t, out *C.syntra_sdk_recovery_output_t) C.int32_t {
    fallback := C.int32_t(C.SYNTRA_GO_RECOVERY_UNAVAILABLE)
    if r.operation == C.SYNTRA_GO_RECOVERY_COMMIT { fallback = C.SYNTRA_GO_RECOVERY_COMMIT_UNKNOWN }
    h, ok := handleValue[*recoveryCallbacks](cookie)
    if !ok || out == nil { return fallback }
    // Goexit must not unwind across cgo. Wait for actual callback termination
    // before returning so Rust's buffers and its shutdown proof stay valid.
    done := make(chan C.int32_t, 1)
    go func() {
        rc := fallback
        defer func() { recover(); done <- rc }()
        h.mu.Lock()
        defer h.mu.Unlock()
        rc = recoveryWork(h, r, out)
    }()
    return <-done
}

//export syntraGoRecoveryDrop
func syntraGoRecoveryDrop(cookie C.uintptr_t) {
    if _, ok := handleValue[*recoveryCallbacks](cookie); ok { deleteHandle(cookie) }
}
