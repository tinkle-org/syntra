//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import "fmt"

// TCPRouteKind identifies the explicitly permitted dial and tunnel protocol.
type TCPRouteKind uint32

const (
	TCPDirect      TCPRouteKind = C.SYNTRA_GO_TCP_DIRECT
	TCPSOCKS5      TCPRouteKind = C.SYNTRA_GO_TCP_SOCKS5
	TCPHTTPConnect TCPRouteKind = C.SYNTRA_GO_TCP_HTTP_CONNECT
)

// MaxTCPRoutes bounds the route list and the allowlist independently.
const MaxTCPRoutes = 256

// TCPEndpoint is a credential-free route identity. Address is the numeric
// socket to dial. For a proxy, TargetHost is an unbracketed IP literal or an
// ASCII DNS name sent to the proxy without local resolution. Direct routes
// leave TargetHost and TargetPort zero.
type TCPEndpoint struct {
	Kind       TCPRouteKind
	Address    string
	TargetHost string
	TargetPort uint16
}

// TCPRoute combines an endpoint with optional proxy-only credentials. Omit both
// or supply both (1..255 bytes each); CONNECT Basic additionally requires
// printable ASCII and no colon in the username. They travel in cleartext on
// the proxy hop. Never reuse a Syntra secret as a proxy credential.
type TCPRoute struct {
	Endpoint                     TCPEndpoint
	ProxyUsername, ProxyPassword []byte
}

func (TCPRoute) Format(w fmt.State, _ rune) { fmt.Fprint(w, "syntra.TCPRoute{redacted}") }

// TCPRoutePolicy snapshots ordered routes and an independently provisioned
// allowlist. Every route must serve the same pinned Syntra identity. A direct
// path is attempted only if it is explicitly included in both lists.
type TCPRoutePolicy struct {
	Routes    []TCPRoute
	Allowlist []TCPEndpoint
}

func (TCPRoutePolicy) Format(w fmt.State, _ rune) { fmt.Fprint(w, "syntra.TCPRoutePolicy{redacted}") }

func (e TCPEndpoint) marshal(p *buffers) (C.syntra_tcp_endpoint_t, error) {
	if len(e.Address) > 64 || len(e.TargetHost) > 253 {
		return C.syntra_tcp_endpoint_t{}, ErrInvalid
	}
	return C.syntra_tcp_endpoint_t{kind: C.uint32_t(e.Kind), address: p.view([]byte(e.Address)), target_host: p.view([]byte(e.TargetHost)), target_port: C.uint16_t(e.TargetPort)}, nil
}

func (policy TCPRoutePolicy) marshal(p *buffers) (C.syntra_tcp_route_policy_t, error) {
	if len(policy.Routes) == 0 || len(policy.Routes) > MaxTCPRoutes || len(policy.Allowlist) == 0 || len(policy.Allowlist) > MaxTCPRoutes {
		return C.syntra_tcp_route_policy_t{}, ErrInvalid
	}
	routes := make([]C.syntra_tcp_route_t, len(policy.Routes))
	allowed := make([]C.syntra_tcp_endpoint_t, len(policy.Allowlist))
	for i, e := range policy.Allowlist {
		v, err := e.marshal(p)
		if err != nil {
			return C.syntra_tcp_route_policy_t{}, err
		}
		allowed[i] = v
	}
	for i, r := range policy.Routes {
		e, err := r.Endpoint.marshal(p)
		if err != nil || len(r.ProxyUsername) > 255 || len(r.ProxyPassword) > 255 {
			return C.syntra_tcp_route_policy_t{}, ErrInvalid
		}
		routes[i] = C.syntra_tcp_route_t{endpoint: e, proxy_username: p.view(r.ProxyUsername), proxy_password: p.view(r.ProxyPassword)}
	}
	p.pins.Pin(&routes[0])
	p.pins.Pin(&allowed[0])
	return C.syntra_tcp_route_policy_t{routes: &routes[0], route_count: C.uintptr_t(len(routes)), allowlist: &allowed[0], allowlist_count: C.uintptr_t(len(allowed))}, nil
}

func routedConfigOK(address, scope string, credential []byte, minimum int) bool {
	return address == "" && len(scope) > 0 && len(scope) <= 255 && len(credential) >= minimum && len(credential) <= 8192
}

// OpenTCPRoutes starts a Returning client over explicit protected TCP routes.
// Leave cfg.Address empty. WaitReady observes peer authentication; both lanes
// use the route policy, with independent attempts and the same provisioning.
func OpenTCPRoutes(cfg ClientConfig, policy TCPRoutePolicy) (*Client, error) {
	if !routedConfigOK(cfg.Address, cfg.Scope, cfg.Credential, 1) {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	return openTCPRoutes(&p, cfg.marshal(&p), policy)
}

// OpenBootstrapTCPRoutes is the interactive-only Bootstrap counterpart to
// OpenTCPRoutes. Leave cfg.Address empty. No Returning or implicit direct fallback.
func OpenBootstrapTCPRoutes(cfg BootstrapConfig, policy TCPRoutePolicy) (*Client, error) {
	if !routedConfigOK(cfg.Address, cfg.Scope, cfg.Credential, 32) {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	return openTCPRoutes(&p, cfg.marshal(&p), policy)
}

func openTCPRoutes(p *buffers, config C.syntra_managed_config_t, policy TCPRoutePolicy) (*Client, error) {
	routes, err := policy.marshal(p)
	if err != nil {
		return nil, err
	}
	var id C.uint64_t
	if err := sdkError(C.syntra_sdk_open_tcp_routes(&config, &routes, &id)); err != nil {
		return nil, err
	}
	return &Client{id: id}, nil
}

// TCPEmptyHelloOptions selects an optional route policy and required recovery.
// The zero value dials cfg.Address directly, without recovery. If Routes is
// provided, leave cfg.Address empty. Recovery is supported only for Returning.
type TCPEmptyHelloOptions struct {
	Routes   *TCPRoutePolicy
	Recovery *RecoveryConfig
}

// OpenTCPEmptyHello starts a pinned Returning client that sends an empty
// ClientHello credential on every attempt. cfg.Credential must be empty.
// The Returning authorization key is still required; there is no fallback.
func OpenTCPEmptyHello(cfg ClientConfig, options TCPEmptyHelloOptions) (*Client, error) {
	if !emptyHelloConfigOK(cfg.Address, cfg.Scope, cfg.Credential) {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	return openTCPEmptyHello(&p, cfg.marshal(&p), options)
}

// OpenBootstrapTCPEmptyHello starts an interactive-only pinned Bootstrap
// client that sends an empty ClientHello credential on every attempt.
// cfg.Credential must be empty and options.Recovery must be nil. Bootstrap does
// not authenticate an enrolled client; the listener still decides admission.
func OpenBootstrapTCPEmptyHello(cfg BootstrapConfig, options TCPEmptyHelloOptions) (*Client, error) {
	if !emptyHelloConfigOK(cfg.Address, cfg.Scope, cfg.Credential) || options.Recovery != nil {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	return openTCPEmptyHello(&p, cfg.marshal(&p), options)
}

func emptyHelloConfigOK(address, scope string, credential []byte) bool {
	return len(address) <= 64 && len(scope) > 0 && len(scope) <= 255 && len(credential) == 0
}

func openTCPEmptyHello(p *buffers, config C.syntra_managed_config_t, options TCPEmptyHelloOptions) (*Client, error) {
	var routes *C.syntra_tcp_route_policy_t
	if options.Routes != nil {
		policy, err := options.Routes.marshal(p)
		if err != nil {
			return nil, err
		}
		routes = &policy
	}
	if options.Recovery != nil {
		return openRecovery(p, &config, routes, *options.Recovery, true)
	}
	var id C.uint64_t
	if err := sdkError(C.syntra_sdk_open_tcp_empty_hello(&config, routes, &id)); err != nil {
		return nil, err
	}
	return &Client{id: id}, nil
}

// OpenTCPRoutesWithRecovery is OpenTCPRoutes with required negotiated recovery
// on every interactive generation. Leave cfg.Address empty. Check RecoveryStatus
// for durable restore and catch-up, independently of WaitReady.
func OpenTCPRoutesWithRecovery(cfg ClientConfig, policy TCPRoutePolicy, recovery RecoveryConfig) (*Client, error) {
	if !routedConfigOK(cfg.Address, cfg.Scope, cfg.Credential, 1) {
		return nil, ErrInvalid
	}
	var p buffers
	defer p.release()
	routes, err := policy.marshal(&p)
	if err != nil {
		return nil, err
	}
	config := cfg.marshal(&p)
	return openRecovery(&p, &config, &routes, recovery, false)
}
