
// RecoveryCaller is the verified Returning channel and its authenticated
// principal. ConnectionID identifies only this socket on this listener.
type RecoveryCaller struct {
    Channel VerifiedChannel
    Principal string
    ConnectionID uint64
}

// RecoveryHook identifies the operation whose current authority is checked.
type RecoveryHook uint32

const (
    RecoverySubscribe RecoveryHook = 1 + iota
    RecoveryReplay
    RecoveryCatchUp
    RecoveryConfirm
    RecoverySnapshotOffer
    RecoverySnapshotFetch
    RecoverySnapshotConfirm
    RecoveryUnsubscribe
    RecoveryEmit
)

// RecoveryStream is the captured stable identity, provider generation, and
// fixed catch-up boundary for one authenticated principal.
type RecoveryStream struct {
    Identity []byte
    Generation uint64
    Boundary []byte
}

// RecoveryPageBudget includes encoded entry overhead, not only payload bytes.
type RecoveryPageBudget struct {
    MaxBatches, MaxEntryTotalBytes, MaxEntryBytes uint32
}

// RecoveryPage is one contiguous bounded replay page. An empty Marker means
// Result equals the captured boundary. Any continuation marker is opaque.
type RecoveryPage struct {
    Batches []RecoveryBatch
    Result, Marker []byte
}

// RecoverySource supplies application-owned evidence; the SDK has no history
// database. Capture resolves a selector to a stable stream and fixes its
// boundary. Coordinate capture with live publication or recoverably retry it.
// ValidateIssued must prove the checkpoint was issued for the exact principal,
// stable stream and generation independently of Confirm, including after
// restart. Replay returns RecoverySourceRetentionMiss for pruned history, not
// as a substitute for validating issued bindings.
//
// Callbacks run concurrently, have a short receipt deadline, and receive Go-
// owned inputs. Use the context to bound I/O, return only when all callback
// work stops, and never call a blocking operation on this listener from a
// source callback. An expired callback still occupies a lease until it returns.
type RecoverySource interface {
    Authorize(context.Context, RecoveryCaller, []byte, RecoveryHook) error
    Capture(context.Context, RecoveryCaller, []byte) (RecoveryStream, error)
    CurrentGeneration(context.Context, RecoveryCaller, []byte) (uint64, error)
    ValidateIssued(context.Context, RecoveryCaller, RecoveryStream, []byte) error
    Replay(context.Context, RecoveryCaller, RecoveryStream, []byte, []byte, RecoveryPageBudget) (RecoveryPage, error)
}

// RecoverySnapshot describes one immutable snapshot. Key is application-local,
// never a wire subscription handle, and is bound to the same provider epoch.
type RecoverySnapshot struct {
    Key, Boundary []byte
    Pages, PageBytesMax uint32
}

// RecoverySnapshotSource is optional. Before returning a snapshot, establish
// a recoverable binding of principal, stable stream, generation, boundary and
// immutable contents. Fetch must return exactly the requested page.
type RecoverySnapshotSource interface {
    Snapshot(context.Context, RecoveryCaller, RecoveryStream) (RecoverySnapshot, error)
    SnapshotPage(context.Context, RecoveryCaller, RecoveryStream, RecoverySnapshot, uint32) ([]byte, error)
}

// RecoverySourceError is a typed source decision, distinct from RPCError and
// the client store's RecoveryFailure. Unclassified callback errors fail closed.
type RecoverySourceError int32

const (
    RecoverySourceUnimplemented RecoverySourceError = 1 + iota
    RecoverySourceInvalidArgument
    RecoverySourceFailedPrecondition
    RecoverySourcePermissionDenied
    RecoverySourceUnauthenticated
    RecoverySourceResourceExhausted
    RecoverySourceRetentionMiss
    RecoverySourceDeadlineExceeded
    RecoverySourceUnavailable
    RecoverySourceInternal
)

func (e RecoverySourceError) Error() string {
    switch e {
    case RecoverySourceRetentionMiss: return "syntra: recovery history no longer retained"
    case RecoverySourceResourceExhausted: return "syntra: recovery source resource bound reached"
    case RecoverySourceDeadlineExceeded: return "syntra: recovery source deadline expired"
    default: return fmt.Sprintf("syntra: recovery source status %d", int32(e))
    }
}

// ListenProviderGatewayWithRecovery enables protected negotiated recovery for
// Returning connections, independent of ordinary method tables. Bootstrap
// connections never acquire a recovery source.
func ListenProviderGatewayWithRecovery(cfg ProviderGatewayConfig, source RecoverySource) (*Server, error) {
    if source == nil { return nil, ErrInvalid }
    return listenProviderGateway(cfg, source)
}

const maxRecoveryPage = 262144
const maxRecoverySourceOutput = maxRecoveryPage + 2 * maxRecoveryCheckpoint + 64 * 20 + 16

// PublishRecovery enqueues an already recoverably issued batch for matching
// live subscriptions to the given principal and stable stream. Nil does not
// establish delivery or even the existence of a subscriber. Retrying a
// resource-exhausted publication can duplicate delivery; use the identical
// issued batch and a bounded retry budget. No offline storage is provided.
func (s Server) PublishRecovery(principal string, identity []byte, batch RecoveryBatch) error {
    if s.id == 0 { return ErrClosed }
    if len(principal) == 0 || len(principal) > 256 || len(identity) == 0 || len(identity) > maxRecoveryScope || batch.Generation == 0 || len(batch.Predecessor) > maxRecoveryCheckpoint || len(batch.Checkpoint) == 0 || len(batch.Checkpoint) > maxRecoveryCheckpoint || len(batch.Data) > maxRecoveryPage { return ErrInvalid }
    var p buffers
    defer p.release()
    var source C.int32_t
    rc := C.syntra_sdk_host_recovery_publish(s.id, p.view([]byte(principal)), p.view(identity), C.uint64_t(batch.Generation), p.view(batch.Predecessor), p.view(batch.Checkpoint), p.view(batch.Data), &source)
    if err := sdkError(rc); err != nil { return err }
    if source != 0 { return RecoverySourceError(source) }
    return nil
}

// The output format is private to the C adapter, not a second wire protocol.
func recoverySourceField(out []byte, b []byte, max int) []byte {
    if len(b) > max || cap(out)-len(out) < 4+len(b) { panic(ErrInvalid) }
    return append(binary.BigEndian.AppendUint32(out, uint32(len(b))), b...)
}

func recoverySourceStatus(op C.uint32_t, err error) C.int32_t {
    if err == nil { return C.SYNTRA_OK }
    var code RecoverySourceError
    if errors.As(err, &code) && code >= RecoverySourceUnimplemented && code <= RecoverySourceInternal && (code != RecoverySourceRetentionMiss || op == 5) { return C.int32_t(code) }
    if errors.Is(err, context.DeadlineExceeded) { return C.int32_t(RecoverySourceDeadlineExceeded) }
    if errors.Is(err, context.Canceled) { return C.int32_t(RecoverySourceUnavailable) }
    return C.int32_t(RecoverySourceInternal)
}

func runRecoverySource(src RecoverySource, ctx context.Context, r C.syntra_sdk_host_recovery_request_t, out *C.syntra_sdk_host_recovery_result_t) C.int32_t {
    scope, principal := recoveryCopy(r.scope, 255), recoveryCopy(r.principal, 256)
    if len(scope) == 0 || len(principal) == 0 || r.handle == 0 || r.epoch == 0 || r.connection == 0 || r.wait_ms == 0 || r.wait_ms > 200 || out.capacity > maxRecoverySourceOutput || (out.capacity != 0 && out.data == nil) { return C.int32_t(RecoverySourceInternal) }
    ip := providerPeerIP(r.peer)
    if !ip.IsValid() || r.peer.verified != 1 { return C.int32_t(RecoverySourceInternal) }
    caller := RecoveryCaller{
        Channel: VerifiedChannel{Scope: string(scope), ServerKeyID: uint32(r.server_key_id), Returning: true, Generation: ReturningGeneration{Epoch: uint64(r.epoch)}, PeerIP: ip, HandshakeHash: providerHandshakeHash(r.peer)},
        Principal: string(principal), ConnectionID: uint64(r.connection),
    }
    binary.BigEndian.PutUint64(caller.Channel.Generation.Handle[:], uint64(r.handle))
    stream := RecoveryStream{recoveryCopy(r.identity, maxRecoveryScope), uint64(r.generation), recoveryCopy(r.boundary, maxRecoveryCheckpoint)}
    buf := unsafe.Slice((*byte)(unsafe.Pointer(out.data)), int(out.capacity))[:0]
    var err error
    switch r.operation {
    case 1:
        if r.hook < 1 || r.hook > 9 { return C.int32_t(RecoverySourceInternal) }
        err = src.Authorize(ctx, caller, stream.Identity, RecoveryHook(r.hook))
    case 2:
        var captured RecoveryStream
        captured, err = src.Capture(ctx, caller, stream.Identity)
        if err == nil {
            buf = recoverySourceField(buf, captured.Identity, maxRecoveryScope)
            buf = recoverySourceField(buf, captured.Boundary, maxRecoveryCheckpoint)
            out.generation = C.uint64_t(captured.Generation)
        }
    case 3:
        var generation uint64
        generation, err = src.CurrentGeneration(ctx, caller, stream.Identity)
        out.generation = C.uint64_t(generation)
    case 4:
        err = src.ValidateIssued(ctx, caller, stream, recoveryCopy(r.checkpoint, maxRecoveryCheckpoint))
    case 5:
        budget := RecoveryPageBudget{uint32(r.max_batches), uint32(r.max_entry_total_bytes), uint32(r.max_entry_bytes)}
        var page RecoveryPage
        page, err = src.Replay(ctx, caller, stream, recoveryCopy(r.checkpoint, maxRecoveryCheckpoint), recoveryCopy(r.marker, maxRecoveryCheckpoint), budget)
        if err == nil {
            if len(page.Batches) > min(int(budget.MaxBatches), 64) { return C.int32_t(RecoverySourceInternal) }
            buf = recoverySourceField(buf, page.Result, maxRecoveryCheckpoint)
            buf = recoverySourceField(buf, page.Marker, maxRecoveryCheckpoint)
            buf = binary.BigEndian.AppendUint32(buf, uint32(len(page.Batches)))
            for _, b := range page.Batches {
                if cap(buf)-len(buf) < 8 { return C.int32_t(RecoverySourceInternal) }
                buf = binary.BigEndian.AppendUint64(buf, b.Generation)
                buf = recoverySourceField(buf, b.Predecessor, maxRecoveryCheckpoint)
                buf = recoverySourceField(buf, b.Checkpoint, maxRecoveryCheckpoint)
                buf = recoverySourceField(buf, b.Data, maxRecoveryPage)
            }
        }
    case 6, 7:
        snapshots, ok := src.(RecoverySnapshotSource)
        if !ok { return C.int32_t(RecoverySourceUnimplemented) }
        if r.operation == 6 {
            var snap RecoverySnapshot
            snap, err = snapshots.Snapshot(ctx, caller, stream)
            if err == nil {
                buf = recoverySourceField(buf, snap.Key, 256)
                buf = recoverySourceField(buf, snap.Boundary, maxRecoveryCheckpoint)
                out.pages, out.page_bytes = C.uint32_t(snap.Pages), C.uint32_t(snap.PageBytesMax)
            }
        } else {
            snap := RecoverySnapshot{recoveryCopy(r.snapshot_key, 256), recoveryCopy(r.snapshot_boundary, maxRecoveryCheckpoint), uint32(r.snapshot_pages), uint32(r.snapshot_page_bytes)}
            var page []byte
            page, err = snapshots.SnapshotPage(ctx, caller, stream, snap, uint32(r.index))
            if err == nil {
                if len(page) == 0 || len(page) > cap(buf) { return C.int32_t(RecoverySourceInternal) }
                buf = append(buf, page...)
            }
        }
    default: return C.int32_t(RecoverySourceInternal)
    }
    if ctx.Err() != nil { return recoverySourceStatus(r.operation, ctx.Err()) }
    out.used = C.uintptr_t(len(buf))
    return recoverySourceStatus(r.operation, err)
}

//export syntraGoRecoverySource
func syntraGoRecoverySource(cookie C.uintptr_t, r C.syntra_sdk_host_recovery_request_t, out *C.syntra_sdk_host_recovery_result_t) C.int32_t {
    p, ok := handleValue[providerDispatch](cookie)
    if !ok || p.recovery == nil || out == nil { return C.int32_t(RecoverySourceInternal) }
    ctx, cancel := context.WithTimeout(context.Background(), time.Duration(r.wait_ms)*time.Millisecond)
    defer cancel()
    // Wait for actual completion, including panic or Goexit. The Rust caller
    // independently bounds its wait and retains the live lease and buffers.
    done := make(chan C.int32_t, 1)
    go func() {
        status := C.int32_t(RecoverySourceInternal)
        defer func() { recover(); done <- status }()
        status = runRecoverySource(p.recovery, ctx, r, out)
    }()
    return <-done
}
