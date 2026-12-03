//go:build linux && cgo && (amd64 || arm64)

// Linked Go peer for rust/bridge/ffi/tests/go_interop.rs. Both peers use Syntra's Rust implementation.
package main

import (
	"context"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"sync/atomic"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const (
	method   = "/interop.Service/Exchange"
	request  = "request\x00\xff"
	response = "reply\xff\x00"
	tlsName  = "localhost"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

// Rust supplies fresh, length-prefixed TLS fixture material separately from Noise.
func readDER() []byte {
	var n uint32
	check(binary.Read(os.Stdin, binary.BigEndian, &n))
	if n == 0 || n > 64*1024 {
		panic("invalid TLS fixture length")
	}
	der := make([]byte, n)
	_, err := io.ReadFull(os.Stdin, der)
	check(err)
	return der
}

func main() {
	// Public test enrollment. Rust provisions the fresh server key or public pin over stdin.
	e := syntra.Enrollment{Scope: "go-interop", ServerKeyID: 17, Epoch: 3, Handle: [8]byte{42},
		AuthorizationKey: [32]byte{91}, Credential: []byte("fixture\x00caller")}
	var key [32]byte
	_, err := io.ReadFull(os.Stdin, key[:])
	check(err)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	switch os.Args[1] {
	case "public-status":
		runPublicStatus(ctx, key, e)
	case "recovery-host":
		runRecoveryHost(ctx, key, os.Args[2])
	case "recovery":
		runRecovery(ctx, syntra.ClientConfig{Enrollment: e, Address: os.Args[2], ServerPin: key}, os.Args[3], os.Args[4])
	case "media":
		runMedia(ctx, syntra.ClientConfig{Enrollment: e, Address: os.Args[2], ServerPin: key}, os.Args[3], os.Args[4])
	case "client", "ws-client", "wss-client":
		cfg := syntra.ClientConfig{Enrollment: e, Address: os.Args[2], ServerPin: key}
		var c *syntra.Client
		switch os.Args[1] {
		case "ws-client":
			c, err = syntra.OpenWS(cfg)
		case "wss-client":
			c, err = syntra.OpenWSS(cfg, syntra.WSSClientTLS{ServerName: tlsName, RootsDER: [][]byte{readDER()}})
		default:
			c, err = syntra.Open(cfg)
		}
		check(err)
		defer func() { check(c.Shutdown(ctx)) }()
		check(c.WaitReady(ctx))
		got, err := c.Call(ctx, method, []byte(request))
		check(err)
		if string(got) != response {
			panic(fmt.Sprintf("Go client received %x, want %x", got, response))
		}
	case "server", "ws-server", "wss-server":
		var received atomic.Bool
		cfg := syntra.ServerConfig{Enrollment: e, Address: "127.0.0.1:0", PrivateKey: key,
			Handlers: map[string]syntra.Handler{method: func(_ context.Context, got []byte) ([]byte, error) {
				if string(got) != request {
					return nil, fmt.Errorf("Go handler received %x, want %x", got, request)
				}
				received.Store(true)
				return []byte(response), nil
			}},
		}
		var s *syntra.Server
		switch os.Args[1] {
		case "ws-server":
			s, err = syntra.ListenWS(cfg)
		case "wss-server":
			cert, tlsKey := readDER(), readDER()
			s, err = syntra.ListenWSS(cfg, syntra.WSSServerTLS{ServerName: tlsName, CertificateChainDER: [][]byte{cert}, PrivateKeyDER: tlsKey})
			clear(tlsKey)
		default:
			s, err = syntra.Listen(cfg)
		}
		check(err)
		defer func() { check(s.Shutdown(ctx)) }()
		_, err = fmt.Println(s.Addr().Port())
		check(err)
		// Handler return isn't delivery. Rust closes stdin after observing the response.
		_, err = io.Copy(io.Discard, os.Stdin)
		check(err)
		if !received.Load() {
			panic("no Rust request")
		}
	default:
		panic("expected client, server, ws-client, ws-server, wss-client, wss-server, media, recovery, recovery-host, or public-status")
	}
}
