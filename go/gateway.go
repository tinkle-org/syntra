//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import (
	"context"
	"io"
	"net/netip"
	"runtime/cgo"
	"unsafe"
)

// GatewayConfig separates bootstrap access from authenticated returning peers.
type GatewayConfig struct {
	Address, Scope                       string
	PrivateKey                           [32]byte
	ServerKeyID                          uint32
	BootstrapCredential                  []byte
	BootstrapHandlers, ReturningHandlers map[string]Handler
}

// BootstrapConfig requires an independently provisioned server pin and scope.
type BootstrapConfig struct {
	Address, Scope string
	ServerKeyID    uint32
	ServerPin      [32]byte
	Credential     []byte
}

type dispatchTables struct{ ordinary, bootstrap, returning handlerTable }
type returningPeerKey struct{}

// ReturningPeer identifies the authenticated peer only in a returning gateway handler context.
func ReturningPeer(ctx context.Context) ([8]byte, bool) {
	if ctx == nil {
		return [8]byte{}, false
	}
	handle, ok := ctx.Value(returningPeerKey{}).([8]byte)
	return handle, ok
}

// ListenGateway snapshots two disjoint, nonempty method tables. The bootstrap
// bearer (32..8192 bytes) grants no enrolled identity or enrollment authority.
func ListenGateway(cfg GatewayConfig) (*Server, error) {
	addr, err := endpoint(cfg.Scope, cfg.BootstrapCredential, cfg.Address, true)
	if err != nil || len(cfg.BootstrapCredential) < 32 {
		return nil, ErrInvalid
	}
	b, bm, err := registrations(cfg.BootstrapHandlers)
	if err != nil {
		return nil, err
	}
	r, rm, err := registrations(cfg.ReturningHandlers)
	if err != nil {
		return nil, err
	}
	for path := range b {
		if _, ok := r[path]; ok {
			return nil, ErrInvalid
		}
	}
	var p buffers
	defer p.release()
	config := C.syntra_gateway_config_t{
		address: p.view([]byte(cfg.Address)), scope: p.view([]byte(cfg.Scope)),
		private_key: p.view(cfg.PrivateKey[:]), bootstrap_credential: p.view(cfg.BootstrapCredential),
		bootstrap_methods: p.view([]byte(bm)), returning_methods: p.view([]byte(rm)), server_key_id: C.uint32_t(cfg.ServerKeyID),
	}
	handlers := cgo.NewHandle(dispatchTables{bootstrap: b, returning: r})
	var id C.uint64_t
	var port C.uint16_t
	rc := C.syntra_sdk_gateway(&config, C.uintptr_t(handlers), C.syntra_sdk_start_fn(C.syntraGoStart), C.syntra_sdk_drop_fn(C.syntraGoFinishCookie), C.syntra_sdk_drop_fn(C.syntraGoDropOwner), &id, &port)
	if err := sdkError(rc); err != nil {
		handlers.Delete()
		return nil, err
	}
	return &Server{id: id, addr: netip.AddrPortFrom(addr.Addr(), uint16(port))}, nil
}

// OpenBootstrap starts a pinned bootstrap connection without waiting for readiness.
// Neither Open nor OpenBootstrap falls back to another trust mode on failure.
func OpenBootstrap(cfg BootstrapConfig) (*Client, error) {
	if _, err := endpoint(cfg.Scope, cfg.Credential, cfg.Address, false); err != nil || len(cfg.Credential) < 32 {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	config := cfg.marshal(&p)
	var id C.uint64_t
	if err := sdkError(C.syntra_sdk_open_bootstrap(&config, &id)); err != nil {
		return nil, err
	}
	return &Client{id: id}, nil
}

func (cfg *BootstrapConfig) marshal(p *buffers) C.syntra_managed_config_t {
	return C.syntra_managed_config_t{
		mode: 1, address: p.view([]byte(cfg.Address)), scope: p.view([]byte(cfg.Scope)),
		server_pin: p.view(cfg.ServerPin[:]), server_key_id: C.uint32_t(cfg.ServerKeyID), credential: p.view(cfg.Credential),
	} // No returning handle, epoch, or authorization key.
}

// AddPeer installs an independently authorized enrollment. A gateway admits at most
// 32 distinct handles over its lifetime; revocation does not free or revive one.
func (s Server) AddPeer(e Enrollment) error {
	if s.id == 0 {
		return ErrClosed
	}
	if len(e.Scope) == 0 || len(e.Scope) > 255 || len(e.Credential) == 0 || len(e.Credential) > 8192 {
		return ErrInvalid
	}
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_add_peer(s.id, p.view([]byte(e.Scope)), C.uint32_t(e.ServerKeyID), p.view(e.Handle[:]), C.uint64_t(e.Epoch), p.view(e.AuthorizationKey[:]), p.view(e.Credential)))
}

// RevokePeer fences new work. It does not join handlers or undo admitted effects.
func (s Server) RevokePeer(handle [8]byte) error {
	if s.id == 0 {
		return ErrClosed
	}
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_revoke_peer(s.id, p.view(handle[:])))
}

// NotifyPeer enqueues on one eligible live binding. Success is not a delivery receipt.
func (s Server) NotifyPeer(handle [8]byte, payload []byte) error {
	if s.id == 0 {
		return ErrClosed
	}
	if len(payload) > maxFrame {
		return ErrInvalid
	}
	var p buffers
	defer p.release()
	return sdkError(C.syntra_sdk_notify_peer(s.id, p.view(handle[:]), p.view(payload)))
}

// NotificationKind identifies why a read completed on its connection generation.
type NotificationKind uint32

const (
	NotificationPayload NotificationKind = C.SYNTRA_SDK_NOTIFICATION_PAYLOAD
	NotificationLoss    NotificationKind = C.SYNTRA_SDK_NOTIFICATION_LOSS
	NotificationClosed  NotificationKind = C.SYNTRA_SDK_NOTIFICATION_CLOSED
)

// Notification carries the read outcome and the generation's cumulative inbox loss counters.
type Notification struct {
	Kind                                   NotificationKind
	Payload                                []byte
	Generation, DroppedCount, DroppedBytes uint64
}

// NextNotification returns NotificationPayload (possibly empty) or NotificationLoss
// with no error. Only NotificationClosed returns io.EOF. A cancelled pending read
// does not consume the next notice.
func (c Client) NextNotification(ctx context.Context) (Notification, error) {
	if c.id == 0 {
		return Notification{}, ErrClosed
	}
	if ctx == nil {
		return Notification{}, ErrInvalid
	}
	probe := cgo.NewHandle(probeContext{ctx})
	defer probe.Delete()
	var result C.syntra_managed_result_t
	var kind C.uint32_t
	rc := C.syntra_sdk_observe_notification(c.id, C.uintptr_t(probe), C.syntra_sdk_probe_fn(C.syntraGoProbe), &result, &kind)
	if err := sdkError(rc); err != nil {
		return Notification{}, err
	}
	defer C.syntra_free(result.data.data, result.data.len)
	return decodeNotification(NotificationKind(kind), result)
}

type nativeNotificationResult = C.syntra_managed_result_t

// decodeNotification copies any payload while the caller still owns the native result.
func decodeNotification(kind NotificationKind, result nativeNotificationResult) (Notification, error) {
	n := Notification{Generation: uint64(result.generation), DroppedCount: uint64(result.dropped_count), DroppedBytes: uint64(result.dropped_bytes)}
	if result.grpc_code != 0 {
		return n, RPCError(result.grpc_code)
	}
	n.Kind = kind
	switch n.Kind {
	case NotificationPayload:
		if result.has_data != 1 || result.data.len > maxFrame || (result.data.len != 0 && result.data.data == nil) {
			return n, ErrInternal
		}
		n.Payload = C.GoBytes(unsafe.Pointer(result.data.data), C.int(result.data.len))
		return n, nil
	case NotificationLoss, NotificationClosed:
		if result.has_data != 0 || result.data.len != 0 {
			return n, ErrInternal
		}
		if n.Kind == NotificationClosed {
			return n, io.EOF
		}
		return n, nil
	default:
		return n, ErrInternal
	}
}
