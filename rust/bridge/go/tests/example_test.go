//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"fmt"
	"time"

	"github.com/tinkle-org/syntra/go"
)

func Example() {
	check := func(err error) {
		if err != nil {
			panic(err)
		}
	}
	shutdown := func(stop func(context.Context) error) {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		check(stop(ctx))
	}

	// Provision both peers locally for this example. Only the server gets key.Bytes().
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	check(err)
	e := syntra.Enrollment{Scope: "example", ServerKeyID: 1, Epoch: 1, Credential: make([]byte, 32)}
	for _, field := range [][]byte{e.Handle[:], e.AuthorizationKey[:], e.Credential} {
		_, err := rand.Read(field)
		check(err)
	}
	const method = "/example.Service/Echo"
	s, err := syntra.Listen(syntra.ServerConfig{
		Enrollment: e, Address: "127.0.0.1:0", PrivateKey: [32]byte(key.Bytes()),
		Handlers: map[string]syntra.Handler{
			method: func(ctx context.Context, b []byte) ([]byte, error) { return b, ctx.Err() },
		},
	})
	check(err)
	defer shutdown(s.Shutdown)

	c, err := syntra.Open(syntra.ClientConfig{
		Enrollment: e, Address: s.Addr().String(), ServerPin: [32]byte(key.PublicKey().Bytes()),
	})
	check(err)
	defer shutdown(c.Shutdown)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	check(c.WaitReady(ctx))
	reply, err := c.Call(ctx, method, []byte("hello"))
	check(err)
	fmt.Println(string(reply))
	// Output: hello
}
