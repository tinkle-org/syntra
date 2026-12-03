//go:build linux && cgo && (amd64 || arm64)

package syntra

// #include "internal/ffi/syntra_go_callbacks.h"
import "C"

import "fmt"

const maxTLSDER = 64 * 1024

// WSSClientTLS is the explicitly provisioned TLS identity and trust store.
// ServerName is an ASCII DNS name; RootsDER contains 1–16 DER trust anchors.
// ServerName never replaces ClientConfig.Address as the dial target.
type WSSClientTLS struct {
	ServerName string
	RootsDER   [][]byte
}

// WSSServerTLS provisions one TLS identity. ServerName is the expected DNS SNI.
// CertificateChainDER contains 1–16 DER certificates (leaf first). PrivateKeyDER
// is the matching PKCS#8 DER TLS key, not the Syntra X25519 private key.
type WSSServerTLS struct {
	ServerName          string
	CertificateChainDER [][]byte
	PrivateKeyDER       []byte
}

func (WSSClientTLS) Format(w fmt.State, _ rune) { fmt.Fprint(w, "syntra.WSSClientTLS{redacted}") }
func (WSSServerTLS) Format(w fmt.State, _ rune) { fmt.Fprint(w, "syntra.WSSServerTLS{redacted}") }

func (p *buffers) wssCertificates(name string, der [][]byte) ([]C.syntra_view_t, error) {
	if len(name) == 0 || len(name) > 253 || len(der) == 0 || len(der) > 16 {
		return nil, ErrInvalid
	}
	for _, cert := range der {
		if len(cert) == 0 || len(cert) > maxTLSDER {
			return nil, ErrInvalid
		}
	}
	views := make([]C.syntra_view_t, len(der))
	for i, cert := range der {
		views[i] = p.view(cert)
	}
	return views, nil
}
