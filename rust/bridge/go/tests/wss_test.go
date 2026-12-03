//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"math/big"
	"net"
	"sync/atomic"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

// Use a DNS name distinct from the numeric socket and not resolvable by the fixture.
const wssName = "syntra-wss.invalid"

func wssIdentity(t *testing.T, expired bool) (syntra.WSSServerTLS, []byte) {
	t.Helper()
	now := time.Now()
	caPub, caKey, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	ca := &x509.Certificate{SerialNumber: big.NewInt(1), NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour),
		BasicConstraintsValid: true, IsCA: true, KeyUsage: x509.KeyUsageCertSign}
	root, err := x509.CreateCertificate(rand.Reader, ca, ca, caPub, caKey)
	if err != nil {
		t.Fatal(err)
	}
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	leaf := &x509.Certificate{SerialNumber: big.NewInt(2), NotBefore: ca.NotBefore, NotAfter: ca.NotAfter,
		DNSNames: []string{wssName}, ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}, KeyUsage: x509.KeyUsageDigitalSignature}
	if expired {
		leaf.NotAfter = now.Add(-time.Minute)
	}
	cert, err := x509.CreateCertificate(rand.Reader, leaf, ca, pub, caKey)
	if err != nil {
		t.Fatal(err)
	}
	pkcs8, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	return syntra.WSSServerTLS{ServerName: wssName, CertificateChainDER: [][]byte{cert, root}, PrivateKeyDER: pkcs8}, root
}

func wssConfig(t *testing.T, handlers map[string]syntra.Handler) (syntra.ServerConfig, syntra.ClientConfig) {
	t.Helper()
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	e := syntra.Enrollment{Scope: "go-wss", Handle: [8]byte{42}, Epoch: 3, ServerKeyID: 17,
		AuthorizationKey: [32]byte{91}, Credential: []byte("fixture\x00credential")}
	return syntra.ServerConfig{Enrollment: e, Address: "127.0.0.1:0", PrivateKey: [32]byte(key.Bytes()), Handlers: handlers},
		syntra.ClientConfig{Enrollment: e, ServerPin: [32]byte(key.PublicKey().Bytes())}
}

func TestWSSProtectedRPCAndJoinedShutdown(t *testing.T) {
	var calls atomic.Int32
	serverCfg, clientCfg := wssConfig(t, map[string]syntra.Handler{echo: func(_ context.Context, payload []byte) ([]byte, error) {
		calls.Add(1)
		return payload, nil
	}})
	serverTLS, root := wssIdentity(t, false)
	s, err := syntra.ListenWSS(serverCfg, serverTLS)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, s.Shutdown)
	clear(serverTLS.PrivateKeyDER) // Rust owns the accepted TLS key now.
	clientCfg.Address = s.Addr().String()
	client, err := syntra.OpenWSS(clientCfg, syntra.WSSClientTLS{ServerName: wssName, RootsDER: [][]byte{root}})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, client.Shutdown)
	clear(root) // Rust owns the trust store even if the dial has not started yet.
	ctx := bounded(t)
	if err = client.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	payload := bytes.Repeat([]byte{0, 1, 0xff}, 24000) // traverses multiple protected records
	got, err := client.Call(ctx, echo, payload)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("WSS binary echo: got %d bytes, error %v", len(got), err)
	}
	if _, err := client.Call(ctx, "/test.Service/Other", nil); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("unregistered method: %v", err)
	}
	if _, err := client.CallBulk(ctx, echo, nil); !errors.Is(err, syntra.ErrInvalid) {
		t.Fatalf("bulk on WSS: %v", err)
	}
	if err := client.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if err := s.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if n := calls.Load(); n != 1 {
		t.Fatalf("dispatch count = %d", n)
	}
}

func TestWSSRejectsUntrustedPeers(t *testing.T) {
	for _, failure := range []string{"wrong root", "wrong certificate name", "expired certificate", "wrong Noise pin"} {
		t.Run(failure, func(t *testing.T) {
			serverCfg, clientCfg := wssConfig(t, map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) {
				t.Error("untrusted peer reached dispatch")
				return nil, nil
			}})
			serverTLS, root := wssIdentity(t, failure == "expired certificate")
			switch failure {
			case "wrong root":
				_, root = wssIdentity(t, false)
			case "wrong certificate name":
				// Listener SNI matches the client; only the certificate SAN is wrong.
				serverTLS.ServerName = "different.invalid"
			case "wrong Noise pin":
				other, err := ecdh.X25519().GenerateKey(rand.Reader)
				if err != nil {
					t.Fatal(err)
				}
				clientCfg.ServerPin = [32]byte(other.PublicKey().Bytes())
			}
			s, err := syntra.ListenWSS(serverCfg, serverTLS)
			if err != nil {
				t.Fatal(err)
			}
			cleanup(t, s.Shutdown)
			clientCfg.Address = s.Addr().String()
			c, err := syntra.OpenWSS(clientCfg, syntra.WSSClientTLS{ServerName: serverTLS.ServerName, RootsDER: [][]byte{root}})
			if err != nil {
				t.Fatal(err)
			}
			cleanup(t, c.Shutdown)
			want := syntra.Blocked
			if failure == "wrong Noise pin" {
				// The listener silently closes an invalid M1; the client sees a
				// disconnect, not a TLS policy error, and exhausts same-route retries.
				want = syntra.Exhausted
			}
			var readiness syntra.ReadinessError
			if err := c.WaitReady(bounded(t)); !errors.As(err, &readiness) || readiness.State != want {
				t.Fatalf("want readiness state %v, got %v", want, err)
			}
		})
	}
}

func TestWSSRejectsInvalidProvisioningAndTLS12(t *testing.T) {
	serverCfg, clientCfg := wssConfig(t, map[string]syntra.Handler{echo: func(context.Context, []byte) ([]byte, error) {
		t.Error("invalid peer reached dispatch")
		return nil, nil
	}})
	serverTLS, root := wssIdentity(t, false)
	badTLS, _ := wssIdentity(t, false)
	badTLS.CertificateChainDER = serverTLS.CertificateChainDER
	if _, err := syntra.ListenWSS(serverCfg, badTLS); !errors.Is(err, syntra.ErrInvalid) {
		t.Fatalf("mismatched TLS key: %v", err)
	}
	s, err := syntra.ListenWSS(serverCfg, serverTLS)
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, s.Shutdown)
	clientCfg.Address = s.Addr().String()
	for _, trust := range []syntra.WSSClientTLS{
		{ServerName: wssName},
		{ServerName: wssName, RootsDER: [][]byte{{1}}},
		{ServerName: "wss://" + wssName, RootsDER: [][]byte{root}},
	} {
		if _, err := syntra.OpenWSS(clientCfg, trust); !errors.Is(err, syntra.ErrInvalid) {
			t.Fatalf("untrusted configuration: %v", err)
		}
	}
	ca, err := x509.ParseCertificate(root)
	if err != nil {
		t.Fatal(err)
	}
	roots := x509.NewCertPool()
	roots.AddCert(ca)
	dialer := &net.Dialer{Timeout: 3 * time.Second}
	conn, err := tls.DialWithDialer(dialer, "tcp", clientCfg.Address, &tls.Config{
		ServerName: wssName, RootCAs: roots, MaxVersion: tls.VersionTLS12, NextProtos: []string{"http/1.1"},
	})
	if err == nil {
		conn.Close()
		t.Fatal("WSS listener accepted TLS 1.2")
	}
}
