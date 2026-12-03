//go:build linux && cgo && (amd64 || arm64)

// Command twopeer is a test fixture for a protected loopback TCP gateway and two clients.
package main

import (
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/binary"
	"errors"
	"fmt"
	"log"
	"os"
	"sync/atomic"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const (
	scope  = "twopeer"
	enroll = "/example.Gateway/Enroll"
	who    = "/example.Gateway/WhoAmI"
)

func listen(authority ed25519.PublicKey) (*syntra.Server, syntra.BootstrapConfig, error) {
	var cfg syntra.BootstrapConfig
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		return nil, cfg, err
	}
	cfg.Scope, cfg.ServerKeyID = scope, 1
	cfg.ServerPin = [32]byte(key.PublicKey().Bytes())
	cfg.Credential = make([]byte, 32)
	if _, err := rand.Read(cfg.Credential); err != nil {
		return nil, cfg, err
	}
	policy := tickets{key: authority, scope: scope, spent: make(map[[32]byte]bool)}
	var owner atomic.Pointer[syntra.Server]
	s, err := syntra.ListenGateway(syntra.GatewayConfig{
		Address: "127.0.0.1:0", Scope: scope, ServerKeyID: 1, PrivateKey: [32]byte(key.Bytes()), BootstrapCredential: cfg.Credential,
		BootstrapHandlers: map[string]syntra.Handler{enroll: func(ctx context.Context, proof []byte) ([]byte, error) {
			s := owner.Load()
			if s == nil || !policy.redeem(proof) {
				return nil, syntra.RPCPermissionDenied
			}
			e := syntra.Enrollment{Scope: scope, ServerKeyID: 1, Epoch: 1, Credential: make([]byte, 32)}
			for _, field := range [][]byte{e.Handle[:], e.AuthorizationKey[:], e.Credential} {
				if _, err := rand.Read(field); err != nil {
					return nil, err
				}
			}
			if err := s.AddPeer(e); err != nil {
				return nil, err
			}
			// Application payload: epoch (u64 BE), handle, AK, credential.
			b := binary.BigEndian.AppendUint64(nil, e.Epoch)
			b = append(b, e.Handle[:]...)
			b = append(b, e.AuthorizationKey[:]...)
			return append(b, e.Credential...), nil
		}},
		ReturningHandlers: map[string]syntra.Handler{who: func(ctx context.Context, _ []byte) ([]byte, error) {
			h, ok := syntra.ReturningPeer(ctx)
			if !ok {
				return nil, syntra.RPCPermissionDenied
			}
			return h[:], nil
		}},
	})
	if err != nil {
		return nil, cfg, err
	}
	owner.Store(s)
	cfg.Address = s.Addr().String()
	return s, cfg, nil
}

func shutdown(stop func(context.Context) error, result *error) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	*result = errors.Join(*result, stop(ctx))
}

func bootstrap(ctx context.Context, cfg syntra.BootstrapConfig, proof []byte) (e syntra.Enrollment, err error) {
	c, err := syntra.OpenBootstrap(cfg)
	if err != nil {
		return e, err
	}
	defer shutdown(c.Shutdown, &err)
	if err := c.WaitReady(ctx); err != nil {
		return e, err
	}
	b, err := c.Call(ctx, enroll, proof)
	if err != nil {
		return e, err
	}
	if len(b) != 80 {
		return e, errors.New("invalid enrollment length")
	}
	e = syntra.Enrollment{Scope: cfg.Scope, ServerKeyID: cfg.ServerKeyID, Epoch: binary.BigEndian.Uint64(b), Handle: [8]byte(b[8:16]), AuthorizationKey: [32]byte(b[16:48]), Credential: b[48:]}
	if e.Epoch == 0 || e.Handle == [8]byte{} || e.AuthorizationKey == [32]byte{} {
		err = errors.New("invalid enrollment reply")
	}
	return e, err
}

func identify(ctx context.Context, c *syntra.Client, want [8]byte) error {
	b, err := c.Call(ctx, who, nil)
	if err != nil {
		return err
	}
	if !bytes.Equal(b, want[:]) {
		return errors.New("wrong returning peer")
	}
	return nil
}

func firstSession(ctx context.Context, cfg syntra.ClientConfig) (err error) {
	c, err := syntra.Open(cfg)
	if err != nil {
		return err
	}
	defer shutdown(c.Shutdown, &err)
	if err := c.WaitReady(ctx); err != nil {
		return err
	}
	return identify(ctx, c, cfg.Handle)
}

func run(ctx context.Context) error { return demo(ctx, false) }

func demo(ctx context.Context, mixed bool) (err error) {
	// Stand in for trusted provisioning. Neither device supplies the authority
	// key or learns the other's bearer; the signing key changes every run.
	pub, issuer, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return err
	}
	s, cfg, err := listen(pub)
	if err != nil {
		return err
	}
	defer shutdown(s.Shutdown, &err)
	var peers [2]syntra.ClientConfig
	var clients [2]*syntra.Client
	for i := range peers {
		proof, err := issue(issuer, scope)
		if err != nil {
			return err
		}
		e, err := bootstrap(ctx, cfg, proof) // closes before opening a new returning client
		if err != nil {
			return fmt.Errorf("enroll peer %d: %w", i, err)
		}
		peers[i] = syntra.ClientConfig{Enrollment: e, Address: cfg.Address, ServerPin: cfg.ServerPin}
		if mixed {
			return mixedPeer(ctx, s, peers[i], cfg, issuer)
		}
	}
	if peers[0].Handle == peers[1].Handle || peers[0].AuthorizationKey == peers[1].AuthorizationKey || bytes.Equal(peers[0].Credential, peers[1].Credential) {
		return errors.New("duplicate peer material")
	}
	for i, peer := range peers {
		if err := firstSession(ctx, peer); err != nil {
			return fmt.Errorf("peer %d first session: %w", i, err)
		}
		c, openErr := syntra.Open(peer)
		if openErr != nil {
			return openErr
		}
		defer shutdown(c.Shutdown, &err)
		clients[i] = c
		if err := c.WaitReady(ctx); err != nil {
			return err
		}
		if err := identify(ctx, c, peer.Handle); err != nil {
			return err
		}
	}
	// Each peer's next message must be its own, even if the other was sent first.
	for seq, i := range []int{0, 1, 0} {
		if err := s.NotifyPeer(peers[i].Handle, []byte{byte(seq)}); err != nil {
			return err
		}
		n, err := clients[i].NextNotification(ctx)
		if err != nil {
			return err
		}
		if !bytes.Equal(n.Payload, []byte{byte(seq)}) || n.DroppedCount != 0 || n.DroppedBytes != 0 {
			return errors.New("lost or misdirected notification")
		}
	}
	if err := s.RevokePeer(peers[0].Handle); err != nil {
		return err
	}
	if _, err := clients[0].Call(ctx, who, nil); err == nil {
		return errors.New("revoked peer could still call")
	}
	if err := s.NotifyPeer(peers[0].Handle, []byte("revoked")); err == nil {
		return errors.New("revoked notification accepted")
	}
	c, err := syntra.Open(peers[0])
	if err != nil {
		return err
	}
	defer shutdown(c.Shutdown, &err)
	probe, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	if c.WaitReady(probe) == nil {
		return errors.New("revoked enrollment reconnected")
	}
	return identify(ctx, clients[1], peers[1].Handle)
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	if len(os.Args) != 1 {
		if len(os.Args) != 2 || os.Args[1] != "mixed-pipe" {
			log.Fatal("usage: twopeer [mixed-pipe]")
		}
		if err := demo(ctx, true); err != nil {
			log.Fatal(err)
		}
		return
	}
	if err := run(ctx); err != nil {
		log.Fatal(err)
	}
	fmt.Println("Two peers enrolled and reconnected; notifications isolated; surviving peer still authorized.")
}
