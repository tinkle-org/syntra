//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import (
	"bytes"
	"context"
	"encoding/binary"
	"fmt"
	"math"
	"sort"
	"strings"
	"time"
)

const maxTerminalMethods = 16

// TerminalReceiptConfig enables receipts for exact returning RPC paths. The
// typed Authority covers the whole returning connection, including ordinary RPCs.
// Direct paths and wrapper outer paths must not also be in ReturningHandlers.
// The SDK attempts only one correlated protected write. It does not wait for
// remote observation; transport loss does not authorize retrying the mutation.
type TerminalReceiptConfig struct {
	Methods   map[string]TerminalMethod
	Wrappers  map[string]TerminalWrapper
	Authority TerminalAuthority
	// ReadTimeout must be a whole number of milliseconds within [100,250].
	ReadTimeout time.Duration
}

// TerminalWrapper classifies one registered outer RPC after its current Permit
// check. Only an explicitly configured scoped method can reserve a receipt.
type TerminalWrapper struct {
	// BudgetMethodField is the top-level Protobuf string field number containing
	// the exact scoped method name (for example, 2 for InitConnect). Set it iff
	// at least one scoped method sets RequestBudget. Rust uses it only for timing;
	// Classify must still independently validate the authorized request.
	BudgetMethodField uint32
	// Classify inspects the exact opaque outer payload, under its original
	// deadline and request lease. It must not perform effects. Return a key
	// from Methods, or "", nil to select the optional Ordinary handler. An
	// error or unknown key never falls back. Do not retain the payload slice.
	Classify func(context.Context, GatewayRequest, []byte) (string, error)
	Methods  map[string]TerminalMethod
	// Ordinary cannot be used to perform a configured terminal operation.
	Ordinary Handler
}

// TerminalMethod describes a direct or scoped operation, with one fixed payload (possibly
// empty), or 1–8 payloads chosen by the immutable outcome ID from authority.
// Every candidate must be non-sensitive and fit a 1,024-byte result frame.
type TerminalMethod struct {
	Fixed    []byte
	Outcomes [][]byte
	// RequestBudget optionally shortens the entire request from complete frame
	// receipt, including Permit, classification and terminal work. Zero preserves
	// the existing deadline; otherwise use whole milliseconds from 1 ms to 120 s.
	RequestBudget time.Duration
	// ExpectedRevision validates this call and reads the expected active revision
	// from trusted authority, not a peer assertion. It runs after Permit with
	// the original request cutoff. It must not perform the mutation.
	ExpectedRevision func(context.Context, GatewayRequest, []byte) (uint64, error)
}

// TerminalBinding is the verified returning channel and authenticated principal.
type TerminalBinding struct {
	Channel   VerifiedChannel
	Principal string
}

// TerminalTransition is the private operation identity issued by Rust. Persist
// Owner atomically with the transition. Never send or log it.
type TerminalTransition struct {
	Owner            [32]byte
	ExpectedRevision uint64
	Method           string
	// OuterMethod is nonempty only for a scoped transition. Method then
	// names the configured inner operation, not a callable wire path.
	OuterMethod string
	// OuterPayload is the original outer request, only supplied to Commit
	// for scoped operations. Do not retain, send or log these bytes.
	OuterPayload []byte
}

func (TerminalTransition) Format(w fmt.State, _ rune) {
	fmt.Fprint(w, "syntra.TerminalTransition{redacted}")
}

// TerminalEvidenceKind describes a fresh read, not a claim or caller result.
type TerminalEvidenceKind uint8

const (
	TerminalUnknown        TerminalEvidenceKind = iota // Missing or uncertain authority.
	TerminalActive                                     // Binding is active at Revision.
	TerminalOwnedCommitted                             // Fixed method: exact owned withdrawal and all receipt conditions committed.
	TerminalOwnedPending                               // Selected method: exact owned withdrawal but no durable result.
	TerminalOwnedOutcome                               // Selected method: exact owned withdrawal and durable OutcomeID.
	TerminalHardDenied                                 // Expired, revoked, or superseded; old commit records do not override this.
)

// TerminalEvidence must come from fresh authority. Populate Owner and
// ExpectedRevision from the stored transaction, not from the observation input.
// Active uses only Revision; owned states additionally require a strictly
// newer revision than ExpectedRevision. OwnedOutcome uses a one-based OutcomeID.
type TerminalEvidence struct {
	Kind                       TerminalEvidenceKind
	Owner                      [32]byte
	ExpectedRevision, Revision uint64
	OutcomeID                  uint8
}

func (TerminalEvidence) Format(w fmt.State, _ rune) {
	fmt.Fprint(w, "syntra.TerminalEvidence{redacted}")
}

// TerminalAuthority owns durability and current policy. Observe and Commit may
// overlap. Honor the supplied deadlines and return only when callback work has
// stopped; cancellation does not release a still-running callback's lease.
type TerminalAuthority struct {
	// Observe starts a fresh authoritative read (nil transition for ordinary
	// binding validity). A stale cache or independent revoke cannot prove a receipt.
	Observe func(context.Context, TerminalBinding, *TerminalTransition) (TerminalEvidence, error)
	// Commit conditionally compares the expected active revision and records the
	// exact private owner with the state transition. For selected outcomes, also
	// persist the effect and immutable result ID under that owner. Callback return
	// is not proof: Rust demands fresh evidence after it returns.
	Commit func(context.Context, TerminalBinding, TerminalTransition)
}

type revisionFunc = func(context.Context, GatewayRequest, []byte) (uint64, error)

type wrapperDispatch struct {
	classify    func(context.Context, GatewayRequest, []byte) (string, error)
	ordinary    Handler
	revisions   map[string]revisionFunc
	checkBudget bool
}

type terminalDispatch struct {
	authority TerminalAuthority
	revisions map[string]revisionFunc
	wrappers  map[string]wrapperDispatch
}

func snapshotTerminal(c *TerminalReceiptConfig, ordinary handlerTable) (d terminalDispatch, names string, specs []byte, readMS C.uint32_t, err error) {
	if c == nil {
		return
	}
	if len(c.Methods)+len(c.Wrappers) == 0 || len(c.Methods) > maxTerminalMethods || len(c.Wrappers) > maxTerminalMethods || c.Authority.Observe == nil || c.Authority.Commit == nil || c.ReadTimeout < 100*time.Millisecond || c.ReadTimeout > 250*time.Millisecond || c.ReadTimeout%time.Millisecond != 0 {
		err = ErrInvalid
		return
	}
	keys := make([]string, 0, len(c.Methods)+len(c.Wrappers))
	d = terminalDispatch{c.Authority, make(map[string]revisionFunc, len(c.Methods)), make(map[string]wrapperDispatch, len(c.Wrappers))}
	validPath := func(path string) bool {
		return len(path) > 0 && len(path) <= maxMethod && !strings.ContainsAny(path, "\r\n")
	}
	for path, method := range c.Methods {
		if !validPath(path) || ordinary[path] != nil || method.ExpectedRevision == nil {
			err = ErrInvalid
			return
		}
		keys = append(keys, path)
		d.revisions[path] = method.ExpectedRevision
	}
	countMethods := len(c.Methods)
	for path, wrapper := range c.Wrappers {
		if !validPath(path) || ordinary[path] != nil || d.revisions[path] != nil || wrapper.Classify == nil || len(wrapper.Methods) == 0 || len(wrapper.Methods) > maxTerminalMethods-countMethods {
			err = ErrInvalid
			return
		}
		countMethods += len(wrapper.Methods)
		w := wrapperDispatch{wrapper.Classify, wrapper.Ordinary, make(map[string]revisionFunc, len(wrapper.Methods)), wrapper.BudgetMethodField != 0}
		budgeted := false
		for operation, method := range wrapper.Methods {
			if !validPath(operation) || method.ExpectedRevision == nil {
				err = ErrInvalid
				return
			}
			w.revisions[operation] = method.ExpectedRevision
			budgeted = budgeted || method.RequestBudget != 0
		}
		if budgeted != w.checkBudget || wrapper.BudgetMethodField >= 1<<29 {
			err = ErrInvalid
			return
		}
		d.wrappers[path] = w
		keys = append(keys, path)
	}
	sort.Strings(keys)
	for _, path := range keys {
		if wrapper, ok := c.Wrappers[path]; ok {
			ops := make([]string, 0, len(wrapper.Methods))
			for op := range wrapper.Methods {
				ops = append(ops, op)
			}
			sort.Strings(ops)
			for _, op := range ops {
				specs = append(specs, 0, 0)
				specs = append(binary.BigEndian.AppendUint16(specs, uint16(len(path))), path...)
				specs = append(specs, byte(nativeBool(wrapper.Ordinary != nil)))
				specs, err = appendTerminalMethod(specs, op, wrapper.Methods[op], wrapper.BudgetMethodField)
				if err != nil {
					return
				}
			}
			continue
		}
		specs, err = appendTerminalMethod(specs, path, c.Methods[path], 0)
		if err != nil {
			return
		}
	}
	return d, strings.Join(keys, "\n"), specs, C.uint32_t(c.ReadTimeout / time.Millisecond), nil
}

func appendTerminalMethod(specs []byte, path string, method TerminalMethod, methodField uint32) ([]byte, error) {
	payloads := [][]byte{method.Fixed}
	var count byte
	if method.Outcomes != nil {
		if method.Fixed != nil || len(method.Outcomes) == 0 || len(method.Outcomes) > 8 {
			return nil, ErrInvalid
		}
		payloads, count = method.Outcomes, byte(len(method.Outcomes))
	}
	specs = binary.BigEndian.AppendUint16(specs, uint16(len(path)))
	budget := method.RequestBudget
	if budget < 0 || budget > 120*time.Second || budget%time.Millisecond != 0 {
		return nil, ErrInvalid
	}
	if budget != 0 {
		count |= 0x80
	}
	specs = append(append(specs, path...), count)
	if budget != 0 {
		specs = binary.BigEndian.AppendUint32(specs, uint32(budget/time.Millisecond))
		if methodField != 0 {
			specs = binary.BigEndian.AppendUint32(specs, methodField)
		}
	}
	for _, payload := range payloads {
		if len(payload) > 1024 {
			return nil, ErrInvalid
		}
		specs = append(binary.BigEndian.AppendUint16(specs, uint16(len(payload))), payload...)
	}
	return specs, nil
}

func providerContext(parent context.Context, id, token C.uint64_t) (context.Context, context.CancelFunc, error) {
	// The sample is from the original Rust cutoff. Anchor it before the call
	// so that cgo/lock/scheduling delay cannot extend it on Go's clock.
	start := time.Now()
	var ns C.uint64_t
	if C.syntra_sdk_provider_budget(id, token, &ns) != C.SYNTRA_OK || ns == 0 || uint64(ns) > math.MaxInt64 {
		return nil, nil, context.Canceled
	}
	ctx, cancel := context.WithDeadline(parent, start.Add(time.Duration(ns)))
	return ctx, cancel, nil
}

func runTerminalRevision(parent context.Context, permit func(context.Context, GatewayRequest, string) error, expected revisionFunc, wrapper wrapperDispatch, id, token C.uint64_t, binding GatewayRequest, path string, input []byte) {
	code := RPCInternal
	var text string
	var revision uint64
	var operation string
	var result []byte
	defer func() {
		recover()
		if revision != 0 && code == 0 {
			if operation == "" {
				C.syntra_sdk_provider_retire(id, token, C.uint64_t(revision))
				return
			}
			var p buffers
			defer p.release()
			C.syntra_sdk_provider_retire_scoped(id, token, C.uint64_t(revision), p.view([]byte(operation)))
		} else {
			Server{id: id}.completeRPC(token, code, result, text)
		}
	}()
	ctx, cancel, err := providerContext(parent, id, token)
	if err != nil {
		code = RPCCancelled
		return
	}
	defer cancel()
	if ctx.Err() != nil {
		code = RPCDeadlineExceeded
		return
	}
	if err := permit(ctx, binding, path); err != nil {
		code = providerPermitCode(err, false)
		text = publicRPCText(err, code)
		return
	}
	if ctx.Err() != nil || C.syntra_sdk_provider_info(id, token, nil) != C.SYNTRA_OK {
		code = RPCCancelled
		return
	}
	if wrapper.classify != nil {
		// Neither the ordinary handler nor commit may inherit changes to the classifier's copy.
		classified := bytes.Clone(input)
		defer clear(classified)
		operation, err = wrapper.classify(ctx, binding, classified)
		if ctx.Err() != nil || C.syntra_sdk_provider_info(id, token, nil) != C.SYNTRA_OK {
			code = RPCCancelled
			return
		}
		if err != nil {
			code, text = handlerRPCStatus(err, RPCInvalidArgument)
			return
		}
		if operation == "" {
			if wrapper.ordinary == nil {
				code = RPCPermissionDenied
				return
			}
			data, err := wrapper.ordinary(ctx, input)
			if err != nil {
				code, text = handlerRPCStatus(err, RPCInternal)
				return
			}
			if len(data) > maxReply {
				code = RPCResourceExhausted
				return
			}
			code, result = 0, data
			return
		}
		expected = wrapper.revisions[operation]
		if expected == nil {
			code = RPCPermissionDenied
			return
		}
		if wrapper.checkBudget {
			var p buffers
			rc := C.syntra_sdk_provider_check_scoped_budget(id, token, p.view([]byte(operation)))
			p.release()
			if rc != C.SYNTRA_OK {
				code = RPCPermissionDenied
				if rc == C.SYNTRA_STALE {
					code = RPCCancelled
				}
				return
			}
		}
		if ctx.Err() != nil {
			code = RPCCancelled
			return
		}
		if err := permit(ctx, binding, operation); err != nil {
			code = providerPermitCode(err, false)
			text = publicRPCText(err, code)
			return
		}
		if ctx.Err() != nil || C.syntra_sdk_provider_info(id, token, nil) != C.SYNTRA_OK {
			code = RPCCancelled
			return
		}
	}
	rev, err := expected(ctx, binding, input)
	if ctx.Err() != nil {
		code = RPCDeadlineExceeded
		return
	}
	if err != nil || rev == 0 || rev == math.MaxUint64 {
		code, text = handlerRPCStatus(err, RPCFailedPrecondition)
		return
	}
	revision, code = rev, 0
}

func runTerminalAuthority(parent context.Context, a TerminalAuthority, id, token C.uint64_t, stage string, binding TerminalBinding, input []byte) {
	code := C.int32_t(C.SYNTRA_INTERNAL)
	var result []byte
	defer func() {
		recover()
		clear(input)
		defer clear(result)
		var p buffers
		defer p.release()
		C.syntra_sdk_provider_complete(id, token, code, p.view(result))
	}()
	var claim *TerminalTransition
	if len(input) != 0 {
		if len(input) < 44 {
			return
		}
		claim = &TerminalTransition{ExpectedRevision: binary.BigEndian.Uint64(input[32:40])}
		copy(claim.Owner[:], input[:32])
		rest := input[40:]
		for _, dst := range []*string{&claim.Method, &claim.OuterMethod} {
			if len(rest) < 2 {
				return
			}
			n := int(binary.BigEndian.Uint16(rest))
			rest = rest[2:]
			if n > maxMethod || n > len(rest) {
				return
			}
			*dst, rest = string(rest[:n]), rest[n:]
		}
		if claim.Method == "" {
			return
		}
		if stage == "terminal_commit" && claim.OuterMethod != "" {
			claim.OuterPayload = rest
		} else if len(rest) != 0 {
			return
		}
	} else if stage != "terminal_observe" {
		return
	}
	ctx, cancel, err := providerContext(parent, id, token)
	if err != nil {
		return
	}
	defer cancel()
	if ctx.Err() != nil {
		return
	}
	if stage == "terminal_commit" {
		a.Commit(ctx, binding, *claim)
		code = C.SYNTRA_OK // Only stop acknowledgement; never used as evidence.
		return
	}
	evidence, err := a.Observe(ctx, binding, claim)
	if err != nil || ctx.Err() != nil {
		return
	}
	result = make([]byte, 50)
	result[0], result[1] = byte(evidence.Kind), evidence.OutcomeID
	binary.BigEndian.PutUint64(result[2:10], evidence.Revision)
	binary.BigEndian.PutUint64(result[10:18], evidence.ExpectedRevision)
	copy(result[18:], evidence.Owner[:])
	code = C.SYNTRA_OK
}
