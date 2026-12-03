//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"net/netip"
	"runtime/cgo"
	"sort"
	"strings"
	"sync"
	"time"
	"unsafe"
)

// MaxProviderRoutes is the total number of registered mode/method pairs.
const MaxProviderRoutes = 256

// MaxProviderConnections is the largest provider listener limit without a shared budget.
const MaxProviderConnections = 256

const maxSharedProviderConnections = 4096
const maxSharedProviderExecutions = 1024

// ReturningGeneration is the exact returning enrollment generation within a listener's scope and server key ID.
type ReturningGeneration struct {
	Handle [8]byte
	Epoch  uint64
}

// ReturningSelector is an unproved lookup key, not a principal or a grant.
type ReturningSelector struct {
	Scope       string
	ServerKeyID uint32
	Generation  ReturningGeneration
	// PeerIP is the observed TCP peer, not proof of the selector.
	PeerIP netip.Addr
}

// VerifiedChannel describes the protected channel that delivered the encrypted
// hello. Bootstrap proves no enrolled client identity. A false Returning value
// always has a zero Generation.
type VerifiedChannel struct {
	Scope       string
	ServerKeyID uint32
	Returning   bool
	Generation  ReturningGeneration
	// PeerIP is the numeric TCP peer, without forwarding or client headers.
	// If an intermediary terminates TCP, this is its address, not the original client.
	PeerIP netip.Addr
	// HandshakeHash is the SHA-256 Noise transcript hash from the verified channel.
	// It does not make Bootstrap an enrolled client identity.
	HandshakeHash [32]byte
}

// GatewayRequest is the verified connection binding for an RPC.
type GatewayRequest struct {
	Channel    VerifiedChannel
	Principal  string
	Connection GatewayConnection
	// Method is the exact wire RPC path, even during Permit for a scoped operation.
	Method string
}

// GatewayConnection identifies one socket, not a principal, selector, or
// successor. Its zero value cannot send notifications.
type GatewayConnection struct{ server, connection C.uint64_t }

// WaitSocketClosed observes this exact TCP socket, never a replacement.
// It does not stop the socket or join callbacks, handlers, or external effects.
func (c GatewayConnection) WaitSocketClosed(ctx context.Context) error {
	if ctx == nil {
		return ErrInvalid
	}
	if c.server == 0 || c.connection == 0 {
		return ErrClosed
	}
	var ticker *time.Ticker
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		rc := C.syntra_sdk_provider_socket_closed(c.server, c.connection)
		if rc != C.SYNTRA_SHUTDOWN_INCOMPLETE {
			return sdkError(rc)
		}
		if ticker == nil {
			ticker = time.NewTicker(25 * time.Millisecond)
			defer ticker.Stop()
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

// Notify queues a notification on this socket only, after Ready publication.
// Success does not prove delivery. There is no queue before publication or
// after disconnect.
func (c GatewayConnection) Notify(payload []byte) error {
	if c.server == 0 || c.connection == 0 {
		return ErrClosed
	}
	if len(payload) > maxReply {
		return ErrInvalid
	}
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_provider_notify(c.server, c.connection, p.view(payload)))
}

// GatewayAuthorization describes the proved channel and exact socket before
// Ready. It carries no application principal or permission to dispatch RPCs.
type GatewayAuthorization struct {
	Channel    VerifiedChannel
	Connection GatewayConnection
	cleanup    *gatewayCleanupRegistration
}

type gatewayCleanupRegistration struct {
	mu            sync.Mutex
	registered    bool
	authorizeDone chan struct{}
	slots         chan struct{}
	connection    GatewayConnection
	token         C.uint64_t
}

// AuthorizationScope is application-owned lifecycle metadata, not a principal,
// credential, enrollment generation, or wire value. Group is 1..64 opaque
// bytes (a Go string need not be UTF-8); Epoch must be nonzero.
type AuthorizationScope struct {
	Group string
	Epoch uint64
}

func (s AuthorizationScope) valid() bool {
	return len(s.Group) >= 1 && len(s.Group) <= 64 && s.Epoch != 0
}

// SetAuthorizationScope classifies this exact verified Returning socket once,
// during AuthorizeWithConnection and before Ready. Call it after checking
// current application authority, not with an unverified claim. If the socket
// was selected by concurrent closure, this returns ErrStale; authorization
// must not continue. Setting a scope does not by itself authorize the socket.
func (a GatewayAuthorization) SetAuthorizationScope(scope AuthorizationScope) error {
	r := a.cleanup
	if r == nil || !scope.valid() {
		return ErrInvalid
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	select {
	case <-r.authorizeDone:
		return ErrStale
	default:
	}
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_provider_set_scope(r.connection.server, r.token, p.view([]byte(scope.Group)), C.uint64_t(scope.Epoch)))
}

// RegisterCleanup arranges one callback after both AuthorizeWithConnection
// exits and the exact local socket closes, including when authorization fails
// or Ready never arrives. Register before creating external state and capture
// only its exact owned key; do not capture the hello credential. Use a fresh,
// bounded context inside fn for any external work.
//
// This can only be called during AuthorizeWithConnection. There is one
// registration per socket and at most MaxConnections pending cleanups per
// listener (including callbacks that have started). If the limit is reached,
// this returns ErrBusy without registering. Fail authorization if cleanup was
// required and registration failed.
func (a GatewayAuthorization) RegisterCleanup(fn func() error) (*GatewayCleanup, error) {
	r := a.cleanup
	if r == nil || fn == nil {
		return nil, ErrInvalid
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	select {
	case <-r.authorizeDone:
		return nil, ErrStale
	default:
	}
	if r.registered {
		return nil, ErrInvalid
	}
	select {
	case r.slots <- struct{}{}:
	default:
		return nil, ErrBusy
	}
	r.registered = true
	result := &gatewayCleanupResult{done: make(chan struct{})}
	go func() {
		defer close(result.done)
		defer func() { <-r.slots }()
		<-r.authorizeDone
		if result.err = r.connection.WaitSocketClosed(context.Background()); result.err != nil {
			return
		}
		result.err = ErrInternal // Panic or Goexit is not successful cleanup.
		defer func() { recover() }()
		result.err = fn()
	}()
	return &GatewayCleanup{result}, nil
}

// GatewayCleanup is the separately joinable result of RegisterCleanup. Neither
// Server.Shutdown nor the scope/generation close methods wait for this callback.
type GatewayCleanup struct{ result *gatewayCleanupResult }

type gatewayCleanupResult struct {
	done chan struct{}
	err  error
}

// Wait returns the callback result (ErrInternal on panic or Goexit), or an
// error observing socket closure if the callback could not be started. Canceling
// ctx stops only this wait. Do not wait from the associated authorization or
// cleanup callback. A nil result does not join unrelated RPC work or attest
// remote effects beyond what the application's callback verified.
func (j *GatewayCleanup) Wait(ctx context.Context) error {
	if j == nil || j.result == nil || ctx == nil {
		return ErrInvalid
	}
	select {
	case <-j.result.done:
		return j.result.err
	case <-ctx.Done():
		return ctx.Err()
	}
}

// GatewayProvider supplies application-owned authority. Functions can run
// concurrently. Observe cancellation and return only when associated work has
// stopped; an ignored cancellation continues to occupy its native lease.
type GatewayProvider struct {
	// Lookup returns the current key for an unproved selector. It must not
	// perform enrollment, bind a principal, or execute application effects.
	Lookup func(context.Context, ReturningSelector) ([32]byte, error)
	// Authorize validates the verified binding and encrypted hello against
	// current policy. The returned principal must be nonempty UTF-8, at most
	// 256 bytes. The SDK clears its credential slice on return; do not retain it.
	Authorize func(context.Context, VerifiedChannel, []byte) (string, error)
	// AuthorizeWithConnection opts into the exact pre-Ready socket handle and
	// optional cleanup registration. Set exactly one of this and Authorize.
	// The proof, hello, principal, and cancellation rules are the same.
	AuthorizeWithConnection func(context.Context, GatewayAuthorization, []byte) (string, error)
	// Permit checks current authority for each Go-dispatched call before its
	// handler runs, and for admitted route misses if PermitOnRouteMiss is set.
	// Built-in media instead checks MediaHostConfig.Grants in the native
	// transaction. Permit must not execute handler effects.
	// Application effects still need their own commit-time fencing.
	// Explicit cancellation, deadline, unavailable and resource-exhausted
	// statuses are preserved. Unknown errors become PermissionDenied.
	Permit func(context.Context, GatewayRequest, string) error
}

// ProviderGatewayConfig is copied at bind. Empty method tables disable that
// mode unless a built-in returning service is configured. Empty hello is
// independently denied by default for each enabled mode.
type ProviderGatewayConfig struct {
	Address, Scope                           string
	PrivateKey                               [32]byte
	ServerKeyID                              uint32
	AllowEmptyBootstrap, AllowEmptyReturning bool
	BootstrapHandlers, ReturningHandlers     map[string]Handler
	Provider                                 GatewayProvider
	// PermitOnRouteMiss runs Permit for valid, unregistered methods after RPC
	// admission, without exposing the payload. A nil result still returns
	// PermissionDenied; returning RPCUnimplemented reports an unsupported route.
	// No handler runs. The default is false. This does not enable a disabled
	// mode or change built-in route handling.
	PermitOnRouteMiss bool
	Terminal          *TerminalReceiptConfig
	// Media opts into the native Returning media service. It cannot be used
	// with terminal receipts, recovery, or AllowEmptyReturning.
	Media *MediaHostConfig
	// MaxConnections bounds accepted handshakes, live connections and teardown.
	// Zero selects 32. Work queues have independent limits.
	MaxConnections int
	// MaxConnectionsPerIP bounds concurrent sockets per observed numeric TCP
	// peer before handshake reads. Zero selects the lesser of 16 and the
	// effective MaxConnections. This is not a connection-attempt rate limit.
	MaxConnectionsPerIP int
	// SharedBudget scopes socket, optional attempt, and RPC execution admission
	// to the listeners bound with the same budget. It does not replace local caps.
	SharedBudget *ProviderGatewayBudget
	// MaxRPCsPerSocket overrides the runtime's per-socket RPC limit (16..1024).
	// Zero keeps the default. Either capacity opt-in replaces the legacy Go
	// dispatcher caps with the per-socket and aggregate execution limits.
	MaxRPCsPerSocket int
	// MaxRequestBudget clamps the budget from complete RPC frame receipt,
	// before Permit or classification. Zero preserves the default. Explicit
	// values must be whole milliseconds from 1 ms through 120 s.
	MaxRequestBudget time.Duration
	// AttemptLimits enables listener-local TCP admission buckets before handshake reads.
	// Nil preserves the existing concurrency-only admission.
	AttemptLimits *ProviderAttemptLimits
	// AllowWildcardBind permits 0.0.0.0 or :: only with an explicit MaxConnections.
	// Addr reports a wildcard as a bind address, not a dial destination.
	AllowWildcardBind bool
}

// ProviderGatewayBudgetConfig sets aggregate capacity for one group of listeners.
// Connections must be 1..4096 and executions 1..1024. AttemptIdleTTL must
// be 1 ms through 24 h in whole milliseconds when either attempt policy is set.
type ProviderGatewayBudgetConfig struct {
	MaxConnections, MaxExecutions int
	AttemptLimits                 *ProviderAttemptLimits
	// FractionalAttemptLimits is an alternative to AttemptLimits. Its zero value disables it.
	FractionalAttemptLimits FractionalTCPAttemptLimits
	AttemptIdleTTL          time.Duration
}

// ProviderGatewayBudget is a process-local group, not a per-listener policy.
// The zero value cannot be bound. Call Close when no more binds are needed.
type ProviderGatewayBudget struct{ id C.uint64_t }

// NewProviderGatewayBudget constructs an initially unused shared pool.
func NewProviderGatewayBudget(cfg ProviderGatewayBudgetConfig) (*ProviderGatewayBudget, error) {
	if cfg.MaxConnections < 1 || cfg.MaxConnections > maxSharedProviderConnections || cfg.MaxExecutions < 1 || cfg.MaxExecutions > maxSharedProviderExecutions {
		return nil, ErrInvalid
	}
	f := cfg.FractionalAttemptLimits
	hasFractional := f != (FractionalTCPAttemptLimits{})
	if hasFractional && cfg.AttemptLimits != nil {
		return nil, ErrInvalid
	}
	if (cfg.AttemptLimits == nil && !hasFractional) != (cfg.AttemptIdleTTL == 0) || cfg.AttemptIdleTTL < 0 || cfg.AttemptIdleTTL > 24*time.Hour || cfg.AttemptIdleTTL%time.Millisecond != 0 {
		return nil, ErrInvalid
	}
	attempts, err := cfg.AttemptLimits.marshal()
	if err != nil {
		return nil, err
	}
	native := C.syntra_provider_gateway_budget_config_t{
		max_connections: C.uint32_t(cfg.MaxConnections), max_executions: C.uint32_t(cfg.MaxExecutions),
		attempt_limits: attempts, attempt_idle_ttl_ms: C.uint32_t(cfg.AttemptIdleTTL / time.Millisecond),
	}
	var id C.uint64_t
	var rc C.int32_t
	if hasFractional {
		limits := C.syntra_tcp_fractional_attempt_limits_t{
			global_micros_per_second: C.uint64_t(f.GlobalRateMicros), per_ip_micros_per_second: C.uint64_t(f.PerIPRateMicros),
			global_burst: C.uint32_t(f.GlobalBurst), per_ip_burst: C.uint32_t(f.PerIPBurst), max_tracked_ips: C.uint32_t(f.MaxTrackedIPs),
		}
		rc = C.syntra_sdk_provider_budget_open_fractional(&native, &limits, &id)
	} else {
		rc = C.syntra_sdk_provider_budget_open(&native, &id)
	}
	if err := sdkError(rc); err != nil {
		return nil, err
	}
	return &ProviderGatewayBudget{id: id}, nil
}

// Close idempotently prevents new binds. Existing listeners retain the same
// pool and must be shut down separately. A racing bind may already own it.
func (b *ProviderGatewayBudget) Close() error {
	if b == nil || b.id == 0 {
		return nil
	}
	return sdkError(C.syntra_sdk_provider_budget_close(b.id))
}

// ProviderAttemptLimits sets both buckets' refill rates (attempts/second),
// burst sizes, and the maximum number of tracked numeric peer IPs. Global rates
// and bursts are 1..100,000; per-IP values are 1 through their global values;
// MaxTrackedIPs is 1..16,384. Both buckets start full.
type ProviderAttemptLimits struct {
	GlobalPerSecond, GlobalBurst uint32
	PerIPPerSecond, PerIPBurst   uint32
	MaxTrackedIPs                uint32
}

// FractionalTCPAttemptLimits sets shared rates in millionths of an attempt per
// second (0.01 attempts/second is 10,000). The global rate and burst must be
// positive and at most 100,000 attempts/second and 100,000 attempts respectively.
// The per-IP rate and burst cannot exceed their global counterparts; MaxTrackedIPs
// is 1..16,384. Both buckets start full. Rates are never rounded.
type FractionalTCPAttemptLimits struct {
	GlobalRateMicros, PerIPRateMicros      uint64
	GlobalBurst, PerIPBurst, MaxTrackedIPs uint32
}

func (a *ProviderAttemptLimits) marshal() (C.syntra_tcp_attempt_limits_t, error) {
	if a == nil {
		return C.syntra_tcp_attempt_limits_t{}, nil
	}
	if a.GlobalPerSecond == 0 || a.GlobalBurst == 0 || a.PerIPPerSecond == 0 || a.PerIPBurst == 0 || a.MaxTrackedIPs == 0 {
		return C.syntra_tcp_attempt_limits_t{}, ErrInvalid
	}
	return C.syntra_tcp_attempt_limits_t{
		global_per_second: C.uint32_t(a.GlobalPerSecond), global_burst: C.uint32_t(a.GlobalBurst),
		per_ip_per_second: C.uint32_t(a.PerIPPerSecond), per_ip_burst: C.uint32_t(a.PerIPBurst),
		max_tracked_ips: C.uint32_t(a.MaxTrackedIPs),
	}, nil
}

func (ProviderGatewayConfig) Format(w fmt.State, _ rune) {
	fmt.Fprint(w, "syntra.ProviderGatewayConfig{redacted}")
}

type providerDispatch struct {
	provider             GatewayProvider
	bootstrap, returning handlerTable
	terminal             terminalDispatch
	recovery             RecoverySource
	cleanupSlots         chan struct{}
}

func providerRoutes(src map[string]Handler) (handlerTable, string, error) {
	table := make(handlerTable, len(src))
	keys := make([]string, 0, len(src))
	for path, handler := range src {
		if handler == nil || len(path) == 0 || len(path) > maxMethod || strings.ContainsAny(path, "\r\n") {
			return nil, "", ErrInvalid
		}
		table[path] = handler
		keys = append(keys, path)
	}
	sort.Strings(keys)
	return table, strings.Join(keys, "\n"), nil
}

func nativeBool(b bool) C.uint32_t {
	if b {
		return 1
	}
	return 0
}

// ListenProviderGateway binds one Rust-owned protected TCP listener. Both
// modes share the provisioned scope and key; failed proofs never switch mode.
func ListenProviderGateway(cfg ProviderGatewayConfig) (*Server, error) {
	return listenProviderGateway(cfg, nil)
}

func listenProviderGateway(cfg ProviderGatewayConfig, recovery RecoverySource) (*Server, error) {
	if len(cfg.Address) > 64 || len(cfg.Scope) == 0 || len(cfg.Scope) > 255 {
		return nil, ErrInvalid
	}
	addr, err := netip.ParseAddrPort(cfg.Address)
	ip := addr.Addr()
	maxConnections := MaxProviderConnections
	if cfg.SharedBudget != nil {
		if cfg.SharedBudget.id == 0 || cfg.AttemptLimits != nil {
			return nil, ErrInvalid
		}
		maxConnections = maxSharedProviderConnections
	}
	if cfg.MaxRPCsPerSocket != 0 && (cfg.MaxRPCsPerSocket < 16 || cfg.MaxRPCsPerSocket > maxSharedProviderExecutions) {
		return nil, ErrInvalid
	}
	if err != nil || ip.Zone() != "" || ip.Unmap().IsMulticast() || cfg.MaxConnections < 0 || cfg.MaxConnections > maxConnections {
		return nil, ErrInvalid
	}
	if ip.Unmap().IsUnspecified() && (!ip.IsUnspecified() || !cfg.AllowWildcardBind || cfg.MaxConnections == 0) {
		return nil, ErrInvalid
	}
	maximum := cfg.MaxConnections
	if maximum == 0 {
		maximum = 32
	}
	if cfg.MaxConnectionsPerIP < 0 || cfg.MaxConnectionsPerIP > maximum {
		return nil, ErrInvalid
	}
	if cfg.MaxRequestBudget < 0 || cfg.MaxRequestBudget > 120*time.Second || cfg.MaxRequestBudget%time.Millisecond != 0 {
		return nil, ErrInvalid
	}
	attempts, err := cfg.AttemptLimits.marshal()
	if err != nil {
		return nil, err
	}
	nb, nr := len(cfg.BootstrapHandlers), len(cfg.ReturningHandlers)
	if cfg.Terminal != nil {
		if len(cfg.Terminal.Methods) > maxTerminalMethods || len(cfg.Terminal.Wrappers) > maxTerminalMethods {
			return nil, ErrInvalid
		}
		nr += len(cfg.Terminal.Methods) + len(cfg.Terminal.Wrappers)
	}
	builtIn := 0
	if cfg.Media != nil {
		if cfg.Terminal != nil || recovery != nil || cfg.AllowEmptyReturning {
			return nil, ErrInvalid
		}
		builtIn = mediaHostRouteCount
	}
	if (cfg.Provider.Authorize == nil) == (cfg.Provider.AuthorizeWithConnection == nil) {
		return nil, ErrInvalid
	}
	if nb > MaxProviderRoutes || nr+builtIn > MaxProviderRoutes-nb || (nb+nr+builtIn == 0 && recovery == nil) || ((nb+nr != 0 || cfg.PermitOnRouteMiss) && cfg.Provider.Permit == nil) || ((nr+builtIn != 0 || recovery != nil) && cfg.Provider.Lookup == nil) {
		return nil, ErrInvalid
	}
	b, bm, err := providerRoutes(cfg.BootstrapHandlers)
	if err != nil {
		return nil, err
	}
	r, rm, err := providerRoutes(cfg.ReturningHandlers)
	if err != nil {
		return nil, err
	}
	terminal, terminalNames, specs, readMS, err := snapshotTerminal(cfg.Terminal, r)
	if err != nil {
		return nil, err
	}
	if rm == "" {
		rm = terminalNames
	} else if terminalNames != "" {
		rm += "\n" + terminalNames
	}
	var grants []byte
	if cfg.Media != nil {
		grants, err = cfg.Media.encodeGrants()
		if err != nil {
			return nil, err
		}
	}
	var p buffers
	defer p.release()
	config := C.syntra_provider_gateway_config_t{
		address: p.view([]byte(cfg.Address)), scope: p.view([]byte(cfg.Scope)), private_key: p.view(cfg.PrivateKey[:]),
		bootstrap_methods: p.view([]byte(bm)), returning_methods: p.view([]byte(rm)), server_key_id: C.uint32_t(cfg.ServerKeyID),
		allow_empty_bootstrap: nativeBool(cfg.AllowEmptyBootstrap), allow_empty_returning: nativeBool(cfg.AllowEmptyReturning),
		terminal_methods: p.view(specs), terminal_read_ms: readMS,
		max_connections: C.uint32_t(cfg.MaxConnections), allow_wildcard_bind: nativeBool(cfg.AllowWildcardBind),
		max_connections_per_ip: C.uint32_t(cfg.MaxConnectionsPerIP),
		max_request_budget_ms:  C.uint32_t(cfg.MaxRequestBudget / time.Millisecond),
		attempt_limits:         attempts,
	}
	var cleanupSlots chan struct{}
	if cfg.Provider.AuthorizeWithConnection != nil {
		cleanupSlots = make(chan struct{}, maximum)
	}
	handlers := cgo.NewHandle(providerDispatch{cfg.Provider, b, r, terminal, recovery, cleanupSlots})
	var id C.uint64_t
	var port C.uint16_t
	var rc C.int32_t
	if cfg.SharedBudget != nil || cfg.MaxRPCsPerSocket != 0 || cfg.PermitOnRouteMiss {
		options := C.syntra_provider_gateway_options_t{max_rpcs_per_socket: C.uint32_t(cfg.MaxRPCsPerSocket)}
		if cfg.PermitOnRouteMiss {
			options.max_rpcs_per_socket |= C.SYNTRA_PROVIDER_PERMIT_ON_ROUTE_MISS
		}
		if cfg.SharedBudget != nil {
			options.budget = cfg.SharedBudget.id
		}
		if cfg.Media != nil {
			options.media_directory = p.view([]byte(cfg.Media.Directory))
			options.media_grants = p.view(grants)
		}
		var work C.syntra_sdk_host_recovery_work_fn
		if recovery != nil {
			work = C.syntra_sdk_host_recovery_work_fn(C.syntraGoRecoverySource)
		}
		rc = C.syntra_sdk_provider_gateway_with_options(&config, &options, C.uintptr_t(handlers), C.syntra_sdk_start_fn(C.syntraGoStart), C.syntra_sdk_drop_fn(C.syntraGoFinishCookie), C.syntra_sdk_drop_fn(C.syntraGoDropOwner), work, &id, &port)
	} else if cfg.Media != nil {
		rc = C.syntra_sdk_provider_gateway_media(&config, p.view([]byte(cfg.Media.Directory)), p.view(grants), C.uintptr_t(handlers), C.syntra_sdk_start_fn(C.syntraGoStart), C.syntra_sdk_drop_fn(C.syntraGoFinishCookie), C.syntra_sdk_drop_fn(C.syntraGoDropOwner), &id, &port)
	} else if recovery == nil {
		rc = C.syntra_sdk_provider_gateway(&config, C.uintptr_t(handlers), C.syntra_sdk_start_fn(C.syntraGoStart), C.syntra_sdk_drop_fn(C.syntraGoFinishCookie), C.syntra_sdk_drop_fn(C.syntraGoDropOwner), &id, &port)
	} else {
		rc = C.syntra_sdk_provider_gateway_recovery(&config, C.uintptr_t(handlers), C.syntra_sdk_start_fn(C.syntraGoStart), C.syntra_sdk_drop_fn(C.syntraGoFinishCookie), C.syntra_sdk_drop_fn(C.syntraGoDropOwner), C.syntra_sdk_host_recovery_work_fn(C.syntraGoRecoverySource), &id, &port)
	}
	if err := sdkError(rc); err != nil {
		handlers.Delete()
		return nil, err
	}
	return &Server{id: id, addr: netip.AddrPortFrom(addr.Addr(), uint16(port))}, nil
}

// CloseGeneration fences and joins this listener's exact returning generation,
// including matching handshakes that have entered lookup. Withdraw durable
// provider authority first. This is not a persistent tombstone. On timeout,
// matching owners stay fenced until stopped and can be joined by another call.
// It does not wait for callbacks registered with RegisterCleanup.
// Do not wait for your own generation from its policy or handler callback.
func (s Server) CloseGeneration(ctx context.Context, generation ReturningGeneration) error {
	if s.id == 0 {
		return ErrClosed
	}
	if ctx == nil {
		return ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	return sdkError(C.syntra_sdk_provider_close_generation(s.id, C.uint64_t(binary.BigEndian.Uint64(generation.Handle[:])), C.uint64_t(generation.Epoch), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe)))
}

// AuthorizationCloseOptions selects which not-yet-authorized sockets to fence.
type AuthorizationCloseOptions struct {
	// AbortUnclassified also aborts accepted but unclassified sockets, including
	// pre-lookup sockets and Bootstrap still in authorization. It does not abort
	// classified Bootstrap, other groups, or current/newer group epochs.
	AbortUnclassified bool
}

// CloseAuthorizationBefore aborts and joins this listener's snapshot of the
// exact group at epochs strictly below cutoff.Epoch. It also joins SDK-owned
// policy/dispatch work for those sockets. It never retains a terminal origin.
// Join separately registered Go cleanup with GatewayCleanup.Wait.
//
// Commit durable denial first. This is not a persistent epoch floor or a
// cross-listener closure receipt. Use AbortUnclassified when authorization
// already in flight may still have stale authority; without it, unclassified
// sockets at selection are outside the snapshot. New accepts are left to
// application authority. On timeout the selected sockets stay fenced; another
// call takes a fresh snapshot. Concurrent group closes return ErrBusy without
// fencing. Do not wait from work this call must join.
func (s Server) CloseAuthorizationBefore(ctx context.Context, cutoff AuthorizationScope, options AuthorizationCloseOptions) error {
	if s.id == 0 {
		return ErrClosed
	}
	if ctx == nil || !cutoff.valid() {
		return ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_provider_close_group_before(s.id, p.view([]byte(cutoff.Group)), C.uint64_t(cutoff.Epoch), nativeBool(options.AbortUnclassified), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe)))
}

// TerminalCloseReport describes the scope joined by CloseGenerationWithTerminalOwner.
type TerminalCloseReport struct {
	// TerminalRetained means one socket and its work were excluded from the
	// join to finish or abort under the original terminal cutoff. This does
	// not report commit, a receipt write, or client observation.
	TerminalRetained bool
}

// CloseGenerationWithTerminalOwner fences and joins this listener's exact
// returning generation, except for at most one live SDK reservation matching
// the private owner stored with the trusted durable withdrawal. The caller
// must verify that withdrawal first; the owner is not authorization evidence.
// Absent, stale, or mismatched owners take the ordinary abortive path. A later
// ordinary CloseGeneration or superseding authority denial still aborts.
// This does not join callbacks registered with RegisterCleanup.
// Do not log the owner or use peer-supplied bytes. On timeout no join is attested.
func (s Server) CloseGenerationWithTerminalOwner(ctx context.Context, generation ReturningGeneration, owner [32]byte) (TerminalCloseReport, error) {
	if s.id == 0 {
		return TerminalCloseReport{}, ErrClosed
	}
	if ctx == nil {
		return TerminalCloseReport{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	defer clear(owner[:])
	var retained C.uint32_t
	rc := C.syntra_sdk_provider_close_generation_owned(s.id, C.uint64_t(binary.BigEndian.Uint64(generation.Handle[:])), C.uint64_t(generation.Epoch), p.view(owner[:]), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &retained)
	if err := sdkError(rc); err != nil {
		return TerminalCloseReport{}, err
	}
	if retained > 1 {
		return TerminalCloseReport{}, ErrInternal
	}
	return TerminalCloseReport{TerminalRetained: retained == 1}, nil
}

// GatewayCloseReport describes a successful listener-local SDK join. An error
// returns a zero report and attests no join. Each call, including a retry,
// takes a fresh Rust snapshot, not a cumulative count or a replayed receipt.
// Join application cleanup separately with GatewayCleanup.Wait.
type GatewayCloseReport struct {
	// JoinedCount counts distinct selected connections whose native socket and
	// SDK-owned work joined, including selected work retained after socket drop.
	JoinedCount uint64
	// TerminalRetained means a matching terminal socket and its work were
	// excluded from the join and count, not that it is still live or sent a receipt.
	TerminalRetained bool
}

// CloseGenerationReport has the same selection as CloseGeneration and reports
// the completed SDK join for this call's snapshot.
func (s Server) CloseGenerationReport(ctx context.Context, generation ReturningGeneration) (GatewayCloseReport, error) {
	return s.closeGenerationReport(ctx, generation, nil)
}

// CloseGenerationWithTerminalOwnerReport has the same selection and trusted-owner
// requirements as CloseGenerationWithTerminalOwner, and reports both the joined
// count and whether the terminal socket was excluded.
func (s Server) CloseGenerationWithTerminalOwnerReport(ctx context.Context, generation ReturningGeneration, owner [32]byte) (GatewayCloseReport, error) {
	defer clear(owner[:])
	return s.closeGenerationReport(ctx, generation, owner[:])
}

func (s Server) closeGenerationReport(ctx context.Context, generation ReturningGeneration, owner []byte) (GatewayCloseReport, error) {
	if s.id == 0 {
		return GatewayCloseReport{}, ErrClosed
	}
	if ctx == nil {
		return GatewayCloseReport{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	var joined C.uint64_t
	var retained C.uint32_t
	rc := C.syntra_sdk_provider_close_generation_report(s.id, C.uint64_t(binary.BigEndian.Uint64(generation.Handle[:])), C.uint64_t(generation.Epoch), p.view(owner), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &joined, &retained)
	if err := sdkError(rc); err != nil {
		return GatewayCloseReport{}, err
	}
	if retained > 1 {
		return GatewayCloseReport{}, ErrInternal
	}
	return GatewayCloseReport{JoinedCount: uint64(joined), TerminalRetained: retained == 1}, nil
}

// CloseAuthorizationBeforeReport has the same selection as CloseAuthorizationBefore,
// including AbortUnclassified, and reports the completed SDK join for this snapshot.
func (s Server) CloseAuthorizationBeforeReport(ctx context.Context, cutoff AuthorizationScope, options AuthorizationCloseOptions) (GatewayCloseReport, error) {
	if s.id == 0 {
		return GatewayCloseReport{}, ErrClosed
	}
	if ctx == nil || !cutoff.valid() {
		return GatewayCloseReport{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	var joined C.uint64_t
	rc := C.syntra_sdk_provider_close_group_before_report(s.id, p.view([]byte(cutoff.Group)), C.uint64_t(cutoff.Epoch), nativeBool(options.AbortUnclassified), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &joined)
	if err := sdkError(rc); err != nil {
		return GatewayCloseReport{}, err
	}
	return GatewayCloseReport{JoinedCount: uint64(joined)}, nil
}

// GatewayCloseConnectionsReport adds socket identities to a successful SDK join.
// An error returns a zero report. Retrying selects a fresh Rust snapshot.
type GatewayCloseConnectionsReport struct {
	GatewayCloseReport
	// JoinedConnections contains JoinedCount distinct connections, in unspecified
	// order, excluding any retained terminal socket. Compare these with Connection
	// from GatewayAuthorization or GatewayRequest to deduplicate separately joined
	// Go cleanup. The report does not wait for that cleanup.
	JoinedConnections []GatewayConnection
}

// CloseGenerationConnectionsReport is CloseGenerationReport with socket identities.
func (s Server) CloseGenerationConnectionsReport(ctx context.Context, generation ReturningGeneration) (GatewayCloseConnectionsReport, error) {
	return s.closeGenerationConnectionsReport(ctx, generation, nil)
}

// CloseGenerationWithTerminalOwnerConnectionsReport is CloseGenerationWithTerminalOwnerReport
// with socket identities and the same trusted-owner requirements.
func (s Server) CloseGenerationWithTerminalOwnerConnectionsReport(ctx context.Context, generation ReturningGeneration, owner [32]byte) (GatewayCloseConnectionsReport, error) {
	defer clear(owner[:])
	return s.closeGenerationConnectionsReport(ctx, generation, owner[:])
}

func (s Server) closeGenerationConnectionsReport(ctx context.Context, generation ReturningGeneration, owner []byte) (GatewayCloseConnectionsReport, error) {
	if s.id == 0 {
		return GatewayCloseConnectionsReport{}, ErrClosed
	}
	if ctx == nil {
		return GatewayCloseConnectionsReport{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	var joined C.syntra_bytes_t
	var retained C.uint32_t
	rc := C.syntra_sdk_provider_close_generation_connections(s.id, C.uint64_t(binary.BigEndian.Uint64(generation.Handle[:])), C.uint64_t(generation.Epoch), p.view(owner), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &joined, &retained)
	return s.joinedConnectionsReport(rc, joined, retained)
}

// CloseAuthorizationBeforeConnectionsReport is CloseAuthorizationBeforeReport
// with socket identities, including selected accepts not yet visible to Go.
func (s Server) CloseAuthorizationBeforeConnectionsReport(ctx context.Context, cutoff AuthorizationScope, options AuthorizationCloseOptions) (GatewayCloseConnectionsReport, error) {
	if s.id == 0 {
		return GatewayCloseConnectionsReport{}, ErrClosed
	}
	if ctx == nil || !cutoff.valid() {
		return GatewayCloseConnectionsReport{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var p buffers
	defer p.release()
	var joined C.syntra_bytes_t
	rc := C.syntra_sdk_provider_close_group_before_connections(s.id, p.view([]byte(cutoff.Group)), C.uint64_t(cutoff.Epoch), nativeBool(options.AbortUnclassified), C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &joined)
	return s.joinedConnectionsReport(rc, joined, 0)
}

// joinedConnectionsReport consumes the native byte buffer and returns only Go-owned values.
func (s Server) joinedConnectionsReport(rc C.int32_t, joined C.syntra_bytes_t, retained C.uint32_t) (GatewayCloseConnectionsReport, error) {
	if err := sdkError(rc); err != nil {
		return GatewayCloseConnectionsReport{}, err
	}
	defer C.syntra_free(joined.data, joined.len)
	const idBytes = 8
	// maxFrame is a defensive decoding ceiling, well above the native snapshot bound.
	if retained > 1 || joined.len > maxFrame || joined.len%idBytes != 0 || (joined.len == 0) != (joined.data == nil) {
		return GatewayCloseConnectionsReport{}, ErrInternal
	}
	report := GatewayCloseConnectionsReport{GatewayCloseReport: GatewayCloseReport{JoinedCount: uint64(joined.len / idBytes), TerminalRetained: retained == 1}}
	if joined.len == 0 {
		return report, nil
	}
	data := unsafe.Slice((*byte)(unsafe.Pointer(joined.data)), int(joined.len))
	report.JoinedConnections = make([]GatewayConnection, report.JoinedCount)
	for i := range report.JoinedConnections {
		id := binary.LittleEndian.Uint64(data[i*idBytes:])
		if id == 0 {
			return GatewayCloseConnectionsReport{}, ErrInternal
		}
		report.JoinedConnections[i] = GatewayConnection{s.id, C.uint64_t(id)}
	}
	return report, nil
}

type gatewayRequestKey struct{}

// GatewayRequestFromContext returns the server-verified metadata in a provider
// gateway handler context. The wire RPC payload cannot supply this value.
func GatewayRequestFromContext(ctx context.Context) (GatewayRequest, bool) {
	if ctx == nil {
		return GatewayRequest{}, false
	}
	v, ok := ctx.Value(gatewayRequestKey{}).(GatewayRequest)
	return v, ok
}

func providerPeerIP(peer C.syntra_provider_peer_t) netip.Addr {
	var raw [16]byte
	for i, b := range peer.ip {
		raw[i] = byte(b)
	}
	ip := netip.AddrFrom16(raw).Unmap()
	if ip.IsUnspecified() || ip.IsMulticast() {
		return netip.Addr{}
	}
	return ip
}

func providerHandshakeHash(peer C.syntra_provider_peer_t) (hash [32]byte) {
	for i, b := range peer.handshake_hash {
		hash[i] = byte(b)
	}
	return
}

func providerPermitCode(err error, routeMiss bool) RPCError {
	switch {
	case errors.Is(err, context.Canceled):
		return RPCCancelled
	case errors.Is(err, context.DeadlineExceeded):
		return RPCDeadlineExceeded
	}
	var code RPCError
	if errors.As(err, &code) {
		switch code {
		case RPCPermissionDenied, RPCUnauthenticated, RPCUnavailable, RPCResourceExhausted:
			return code
		case RPCUnimplemented:
			if routeMiss {
				return code
			}
		}
	}
	return RPCPermissionDenied
}

func startProvider(p providerDispatch, id, token C.uint64_t, method, input C.syntra_view_t) C.uintptr_t {
	stage := C.GoStringN((*C.char)(unsafe.Pointer(method.data)), C.int(method.len))
	var info C.syntra_provider_info_t
	if C.syntra_sdk_provider_info(id, token, &info) != C.SYNTRA_OK {
		return 0
	}
	defer C.syntra_free(info.scope.data, info.scope.len)
	defer C.syntra_free(info.principal.data, info.principal.len)
	if info.scope.len == 0 || info.scope.len > 255 || info.scope.data == nil || info.principal.len > 256 || (info.principal.len != 0 && info.principal.data == nil) || info.connection == 0 || ((info.handle == 0) != (info.epoch == 0)) {
		return 0
	}
	ip := providerPeerIP(info.peer)
	if !ip.IsValid() || info.peer.verified != nativeBool(stage != "lookup") {
		return 0
	}
	channel := VerifiedChannel{
		Scope:       C.GoStringN((*C.char)(unsafe.Pointer(info.scope.data)), C.int(info.scope.len)),
		ServerKeyID: uint32(info.server_key_id), Returning: info.handle != 0,
		Generation: ReturningGeneration{Epoch: uint64(info.epoch)},
		PeerIP:     ip, HandshakeHash: providerHandshakeHash(info.peer),
	}
	binary.BigEndian.PutUint64(channel.Generation.Handle[:], uint64(info.handle))
	principal := C.GoStringN((*C.char)(unsafe.Pointer(info.principal.data)), C.int(info.principal.len))
	if stage == "terminal_observe" || stage == "terminal_outcome" || stage == "terminal_commit" {
		if !channel.Returning || principal == "" || input.len > maxFrame+2*maxMethod+44 || p.terminal.authority.Observe == nil {
			return 0
		}
		ctx, stop := context.WithCancel(context.Background())
		cookie := cgo.NewHandle(cancelCookie{stop})
		go runTerminalAuthority(ctx, p.terminal.authority, id, token, stage, TerminalBinding{channel, principal}, C.GoBytes(unsafe.Pointer(input.data), C.int(input.len)))
		return C.uintptr_t(cookie)
	}
	parent := context.Background()
	var handler Handler
	miss := stage == "permit_route_miss"
	if stage != "lookup" && stage != "authorize" {
		if info.principal.len == 0 {
			return 0
		}
		if miss {
			if input.len == 0 || input.len > maxMethod || input.data == nil || p.provider.Permit == nil {
				return 0
			}
			stage = C.GoStringN((*C.char)(unsafe.Pointer(input.data)), C.int(input.len))
		}
		table := p.bootstrap
		if channel.Returning {
			table = p.returning
		}
		fn := table[stage]
		req := GatewayRequest{channel, principal, GatewayConnection{id, info.connection}, stage}
		parent = context.WithValue(parent, gatewayRequestKey{}, req)
		if channel.Returning {
			parent = context.WithValue(parent, returningPeerKey{}, channel.Generation.Handle)
		}
		wrapper := p.terminal.wrappers[stage]
		if revision := p.terminal.revisions[stage]; !miss && channel.Returning && (revision != nil || wrapper.classify != nil) {
			ctx, stop := context.WithCancel(parent)
			cookie := cgo.NewHandle(cancelCookie{stop})
			go runTerminalRevision(ctx, p.provider.Permit, revision, wrapper, id, token, req, stage, C.GoBytes(unsafe.Pointer(input.data), C.int(input.len)))
			return C.uintptr_t(cookie)
		}
		if fn == nil && !miss {
			return 0
		}
		handler = func(ctx context.Context, payload []byte) ([]byte, error) {
			ctx, cancel, err := providerContext(ctx, id, token)
			if err != nil {
				return nil, err
			}
			defer cancel()
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			if err := p.provider.Permit(ctx, req, stage); err != nil {
				code := providerPermitCode(err, miss)
				if publicRPCText(err, code) != "" {
					return nil, err
				}
				return nil, code
			}
			if ctx.Err() != nil || C.syntra_sdk_provider_info(id, token, nil) != C.SYNTRA_OK {
				return nil, RPCCancelled
			}
			if miss {
				return nil, RPCPermissionDenied
			}
			return fn(ctx, payload)
		}
	} else if info.principal.len != 0 || input.len > 8192 || (stage == "lookup" && (!channel.Returning || input.len != 0 || p.provider.Lookup == nil)) {
		return 0
	}
	ctx, stop := context.WithCancel(parent)
	cookie := cgo.NewHandle(cancelCookie{stop})
	var data []byte
	if !miss {
		data = C.GoBytes(unsafe.Pointer(input.data), C.int(input.len))
	}
	if handler != nil {
		go serveOne(Server{id: id}, token, ctx, handler, data)
	} else {
		go runProviderPolicy(p, id, token, ctx, channel, info.connection, stage, data)
	}
	return C.uintptr_t(cookie)
}

func runProviderPolicy(p providerDispatch, id, token C.uint64_t, parent context.Context, channel VerifiedChannel, connection C.uint64_t, stage string, input []byte) {
	var result []byte
	var key [32]byte
	defer func() {
		recover() // acknowledgment also covers provider panic or Goexit
		clear(input)
		var p buffers
		defer p.release()
		defer clear(key[:])
		var code C.int32_t = C.SYNTRA_OK
		if len(result) == 0 || parent.Err() != nil {
			code = C.SYNTRA_INTERNAL
		}
		C.syntra_sdk_provider_complete(id, token, code, p.view(result))
	}()
	ctx, stop, err := providerContext(parent, id, token)
	if err != nil {
		return
	}
	defer stop()
	if ctx.Err() != nil {
		return
	}
	switch stage {
	case "lookup":
		var err error
		key, err = p.provider.Lookup(ctx, ReturningSelector{channel.Scope, channel.ServerKeyID, channel.Generation, channel.PeerIP})
		if err == nil && ctx.Err() == nil && key != ([32]byte{}) {
			result = key[:]
		}
	case "authorize":
		var principal string
		var err error
		if authorize := p.provider.AuthorizeWithConnection; authorize != nil {
			conn := GatewayConnection{id, connection}
			r := &gatewayCleanupRegistration{authorizeDone: make(chan struct{}), slots: p.cleanupSlots, connection: conn, token: token}
			defer func() {
				r.mu.Lock()
				close(r.authorizeDone)
				r.mu.Unlock()
			}()
			principal, err = authorize(ctx, GatewayAuthorization{channel, conn, r}, input)
		} else {
			principal, err = p.provider.Authorize(ctx, channel, input)
		}
		if err == nil && ctx.Err() == nil && len(principal) <= 256 {
			result = []byte(principal)
		}
	}
}
