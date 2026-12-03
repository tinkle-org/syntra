//go:build linux && cgo && (amd64 || arm64)

package main

import (
	"context"
	"crypto/ed25519"
	"encoding/binary"
	"errors"
	"io"
	"log"
	"os"

	"github.com/tinkle-org/syntra/go"
)

func mixedPeer(ctx context.Context, s *syntra.Server, local syntra.ClientConfig, cfg syntra.BootstrapConfig, issuer ed25519.PrivateKey) (err error) {
	for _, f := range []*os.File{os.Stdin, os.Stdout} {
		st, err := f.Stat()
		if err != nil {
			return err
		}
		if st.Mode()&os.ModeNamedPipe == 0 {
			return errors.New("mixed-pipe requires inherited pipes")
		}
	}
	// Inherited blocking stdio need not support Go poll deadlines. Bound the
	// whole fixture process even when its parent stops reading or writing.
	stop := context.AfterFunc(ctx, func() { log.Fatal("mixed-pipe deadline") })
	defer stop()
	if err := firstSession(ctx, local); err != nil {
		return err
	}
	c, err := syntra.Open(local)
	if err != nil {
		return err
	}
	defer shutdown(c.Shutdown, &err)
	if err := c.WaitReady(ctx); err != nil {
		return err
	}
	if err := identify(ctx, c, local.Handle); err != nil {
		return err
	}
	ticket, err := issue(issuer, scope)
	if err != nil {
		return err
	}
	// Trusted provisioning pipe, not TCP: port, pin, shared credential, Rust device ticket.
	b := binary.BigEndian.AppendUint16(nil, s.Addr().Port())
	b = append(b, cfg.ServerPin[:]...)
	b = append(b, cfg.Credential...)
	if _, err := os.Stdout.Write(append(b, ticket...)); err != nil {
		return err
	}
	var remote [8]byte
	if _, err := io.ReadFull(os.Stdin, remote[:]); err != nil {
		return err
	}
	if remote == local.Handle {
		return errors.New("expected distinct returning peers")
	}
	for seq, handle := range [][8]byte{local.Handle, remote, local.Handle} {
		if err := s.NotifyPeer(handle, []byte{byte(seq)}); err != nil {
			return err
		}
		if handle == local.Handle {
			n, err := c.NextNotification(ctx)
			if err != nil {
				return err
			}
			if len(n.Payload) != 1 || n.Payload[0] != byte(seq) || n.DroppedCount != 0 {
				return errors.New("lost or misdirected Go notification")
			}
		}
	}
	if err := s.RevokePeer(local.Handle); err != nil {
		return err
	}
	if _, err := c.Call(ctx, who, nil); err == nil {
		return errors.New("revoked Go peer could still call")
	}
	if err := s.NotifyPeer(remote, []byte{3}); err != nil {
		return err
	}
	var done [1]byte
	if _, err := io.ReadFull(os.Stdin, done[:]); err != nil {
		return err
	}
	if done[0] != 1 {
		return errors.New("expected Rust completion")
	}
	return ctx.Err()
}
