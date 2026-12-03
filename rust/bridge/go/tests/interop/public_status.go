//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func runPublicStatus(ctx context.Context, key [32]byte, e syntra.Enrollment) {
	const scoped = "/interop.Service/Scoped"
	status := syntra.NewPublicRPCError(syntra.RPCNotFound, "Not available here.")
	if !errors.Is(status, syntra.RPCNotFound) || status.Error() != syntra.RPCNotFound.Error() {
		panic("public error changed numeric Go behavior")
	}
	unexpected := func(context.Context, []byte) ([]byte, error) { panic("denied handler ran") }
	s, err := syntra.ListenProviderGateway(syntra.ProviderGatewayConfig{
		Address: "127.0.0.1:0", Scope: e.Scope, PrivateKey: key, ServerKeyID: e.ServerKeyID,
		ReturningHandlers: map[string]syntra.Handler{
			"/interop.Service/Permit":        unexpected,
			"/interop.Service/PermitBadCode": unexpected,
			method: func(_ context.Context, payload []byte) ([]byte, error) {
				const limit = 2048 // copies of U+00E9, two bytes each
				switch string(payload) {
				case "ok":
					return payload, nil
				case "public":
					return []byte("private payload"), status
				case "wrapped":
					return nil, fmt.Errorf("private wrapper: %w", status)
				case "private":
					return nil, errors.New("private diagnostic")
				case "panic":
					panic("private panic")
				case "limit":
					return nil, syntra.NewPublicRPCError(syntra.RPCNotFound, strings.Repeat("é", limit))
				case "too-long":
					return nil, syntra.NewPublicRPCError(syntra.RPCNotFound, strings.Repeat("é", limit)+"x")
				case "bad-utf8":
					return nil, syntra.NewPublicRPCError(syntra.RPCNotFound, "bad\xff")
				case "control":
					return nil, syntra.NewPublicRPCError(syntra.RPCNotFound, "bad\x00\n")
				default:
					return nil, syntra.NewPublicRPCError(syntra.RPCNotFound, "")
				}
			},
		},
		Provider: syntra.GatewayProvider{
			Lookup: func(_ context.Context, s syntra.ReturningSelector) ([32]byte, error) {
				if s.Generation != (syntra.ReturningGeneration{Handle: e.Handle, Epoch: e.Epoch}) {
					return [32]byte{}, syntra.RPCUnauthenticated
				}
				return e.AuthorizationKey, nil
			},
			Authorize: func(_ context.Context, ch syntra.VerifiedChannel, credential []byte) (string, error) {
				if !ch.Returning || string(credential) != string(e.Credential) {
					return "", syntra.RPCUnauthenticated
				}
				return "fixture", nil
			},
			Permit: func(_ context.Context, _ syntra.GatewayRequest, path string) error {
				switch path {
				case "/interop.Service/Permit":
					return syntra.NewPublicRPCError(syntra.RPCPermissionDenied, "Access denied.")
				case "/interop.Service/PermitBadCode":
					return status
				case scoped:
					return syntra.NewPublicRPCError(syntra.RPCUnavailable, "Temporarily unavailable.")
				default:
					return nil
				}
			},
		},
		Terminal: &syntra.TerminalReceiptConfig{
			ReadTimeout: 250 * time.Millisecond,
			Authority: syntra.TerminalAuthority{
				Observe: func(context.Context, syntra.TerminalBinding, *syntra.TerminalTransition) (syntra.TerminalEvidence, error) {
					return syntra.TerminalEvidence{Kind: syntra.TerminalActive, Revision: 7}, nil
				},
				Commit: func(context.Context, syntra.TerminalBinding, syntra.TerminalTransition) {
					panic("refused operation reached Commit")
				},
			},
			Methods: map[string]syntra.TerminalMethod{
				"/interop.Service/Direct": {ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
					return 0, syntra.NewPublicRPCError(syntra.RPCFailedPrecondition, "No active revision.")
				}},
			},
			Wrappers: map[string]syntra.TerminalWrapper{
				"/interop.Service/Wrapper": {
					Classify: func(_ context.Context, _ syntra.GatewayRequest, b []byte) (string, error) {
						switch string(b) {
						case "classify":
							return "", syntra.NewPublicRPCError(syntra.RPCInvalidArgument, "Invalid request.")
						case "scoped":
							return scoped, nil
						default:
							return "", nil
						}
					},
					Methods: map[string]syntra.TerminalMethod{
						scoped: {ExpectedRevision: func(context.Context, syntra.GatewayRequest, []byte) (uint64, error) {
							panic("denied scoped operation reached ExpectedRevision")
						}},
					},
					Ordinary: func(context.Context, []byte) ([]byte, error) { return nil, status },
				},
			},
		},
	})
	check(err)
	defer func() { check(s.Shutdown(ctx)) }()
	_, err = fmt.Println(s.Addr().Port())
	check(err)
	_, err = io.Copy(io.Discard, os.Stdin)
	check(err)
}
