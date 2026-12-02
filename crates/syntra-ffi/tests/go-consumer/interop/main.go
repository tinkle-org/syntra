//go:build linux && cgo && (amd64 || arm64)

// Linked Go peer for crates/syntra-ffi/tests/go_interop.rs. Both peers use Syntra's Rust implementation.
package main

import (
	"context"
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
)

func check(err error) {
	if err != nil {
		panic(err)
	}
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
	case "client":
		c, err := syntra.Open(syntra.ClientConfig{Enrollment: e, Address: os.Args[2], ServerPin: key})
		check(err)
		defer func() { check(c.Shutdown(ctx)) }()
		check(c.WaitReady(ctx))
		got, err := c.Call(ctx, method, []byte(request))
		check(err)
		if string(got) != response {
			panic(fmt.Sprintf("Go client received %x, want %x", got, response))
		}
	case "server":
		var received atomic.Bool
		s, err := syntra.Listen(syntra.ServerConfig{Enrollment: e, Address: "127.0.0.1:0", PrivateKey: key,
			Handlers: map[string]syntra.Handler{method: func(_ context.Context, got []byte) ([]byte, error) {
				if string(got) != request {
					return nil, fmt.Errorf("Go handler received %x, want %x", got, request)
				}
				received.Store(true)
				return []byte(response), nil
			}},
		})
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
		panic("expected client ADDRESS or server")
	}
}
