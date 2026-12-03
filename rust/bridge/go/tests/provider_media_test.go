//go:build linux && cgo && (amd64 || arm64)

package syntra_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"errors"
	"os"
	"path/filepath"
	"testing"

	"github.com/tinkle-org/syntra/go"
)

const mediaDescribe = "/syntra.media.v1.Media/Describe"

func mediaDirectory(t *testing.T) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "host")
	if err := os.Mkdir(dir, 0700); err != nil {
		t.Fatal(err)
	}
	return dir
}

// Each fixture principal is authorized for its own exact generation and hello.
// The bootstrap grant intentionally returns the same subject as the reader.
func mediaGatewayConfig(dir string, grants []syntra.MediaGrant) syntra.ProviderGatewayConfig {
	type peer struct {
		generation syntra.ReturningGeneration
		key        [32]byte
		credential string
		principal  string
	}
	peers := []peer{
		{fixtureGeneration, fixtureKey, "test login", "media-owner"},
		{syntra.ReturningGeneration{Handle: [8]byte{2}, Epoch: 3}, [32]byte{88}, "reader login", "media-reader"},
		{syntra.ReturningGeneration{Handle: [8]byte{3}, Epoch: 4}, [32]byte{89}, "other login", "media-owner-other"},
	}
	return syntra.ProviderGatewayConfig{
		Address: "127.0.0.1:0", Scope: providerScope, ServerKeyID: 19,
		PrivateKey: [32]byte{41},
		Media:      &syntra.MediaHostConfig{Directory: dir, Grants: grants},
		Provider: syntra.GatewayProvider{
			Lookup: func(_ context.Context, sel syntra.ReturningSelector) ([32]byte, error) {
				for _, p := range peers {
					if sel.Scope == providerScope && sel.ServerKeyID == 19 && sel.Generation == p.generation {
						return p.key, nil
					}
				}
				return [32]byte{}, syntra.RPCUnauthenticated
			},
			Authorize: func(_ context.Context, ch syntra.VerifiedChannel, hello []byte) (string, error) {
				if ch.Scope != providerScope || ch.ServerKeyID != 19 || ch.HandshakeHash == ([32]byte{}) {
					return "", syntra.RPCUnauthenticated
				}
				if !ch.Returning && bytes.Equal(hello, bytes.Repeat([]byte{5}, 32)) {
					return peers[1].principal, nil
				}
				for _, p := range peers {
					if ch.Returning && ch.Generation == p.generation && string(hello) == p.credential {
						return p.principal, nil
					}
				}
				return "", syntra.RPCUnauthenticated
			},
		},
	}
}

func TestProviderMediaTransferAndAuthority(t *testing.T) {
	ctx := bounded(t)
	files := t.TempDir()
	data := bytes.Repeat([]byte{0, 1, 2, 255}, 65539) // one full chunk plus a short tail
	spec := syntra.MediaManifest{Object: [16]byte{31}, TransferID: [16]byte{52}, Version: 7, Length: uint64(len(data)), SHA256: sha256.Sum256(data)}
	source := filepath.Join(files, "source")
	if err := os.WriteFile(source, data, 0600); err != nil {
		t.Fatal(err)
	}
	grants := []syntra.MediaGrant{
		{Principal: "media-owner", Object: spec.Object, Version: spec.Version, Upload: true},
		{Principal: "media-reader", Object: spec.Object, Version: spec.Version, Read: true},
	}
	cfg := mediaGatewayConfig(mediaDirectory(t), grants)
	// Ordinary RPCs coexist and still go through the application Permit. Do not
	// give Bootstrap a media route, even for a hello yielding the same subject.
	echoHandler := func(_ context.Context, b []byte) ([]byte, error) { return b, nil }
	cfg.BootstrapHandlers = map[string]syntra.Handler{echo: echoHandler}
	cfg.ReturningHandlers = map[string]syntra.Handler{echo: echoHandler}
	cfg.Provider.Permit = func(_ context.Context, req syntra.GatewayRequest, method string) error {
		if method == echo && req.Method == echo && (req.Principal == "media-owner" || !req.Channel.Returning && req.Principal == "media-reader") {
			return nil
		}
		return syntra.RPCPermissionDenied
	}
	s, ownerCfg := providerServer(t, cfg)
	if second, err := syntra.ListenProviderGateway(cfg); !errors.Is(err, syntra.ErrBusy) {
		if second != nil {
			cleanup(t, second.Shutdown)
		}
		t.Fatalf("second owner of the same directory: %v", err)
	}
	grants[0].Upload = false // mutation after bind cannot change the native policy
	owner := ready(t, ownerCfg)
	readerCfg := ownerCfg
	readerCfg.Handle, readerCfg.Epoch, readerCfg.AuthorizationKey, readerCfg.Credential = [8]byte{2}, 3, [32]byte{88}, []byte("reader login")
	reader := ready(t, readerCfg)
	otherCfg := ownerCfg
	otherCfg.Handle, otherCfg.Epoch, otherCfg.AuthorizationKey, otherCfg.Credential = [8]byte{3}, 4, [32]byte{89}, []byte("other login")
	other := ready(t, otherCfg)

	wait := func(start func() (syntra.Transfer, error), want syntra.RPCError, minRPCs uint64) {
		t.Helper()
		job := retryMediaAdmission(t, ctx, start)
		result, err := job.Wait(ctx)
		if err != nil || result.Code != want || result.Progress.CompletedRPCs < minRPCs {
			t.Fatalf("transfer: %+v, %v; want code %d and at least %d RPCs", result, err, want, minRPCs)
		}
		if err := job.Release(); err != nil {
			t.Fatal(err)
		}
	}
	upload := func(c *syntra.Client, spec syntra.MediaManifest, want syntra.RPCError, minRPCs uint64) {
		t.Helper()
		wait(func() (syntra.Transfer, error) { return c.StartUpload(spec, source) }, want, minRPCs)
	}
	describe := func(c *syntra.Client, spec syntra.MediaManifest, want error) {
		t.Helper()
		key := binary.BigEndian.AppendUint64(spec.Object[:], spec.Version)
		_, err := c.Call(ctx, mediaDescribe, key)
		if !errors.Is(err, want) {
			t.Fatalf("Describe: %v, want %v", err, want)
		}
	}
	boot, err := syntra.OpenBootstrap(syntra.BootstrapConfig{Address: ownerCfg.Address, Scope: ownerCfg.Scope, ServerKeyID: ownerCfg.ServerKeyID, ServerPin: ownerCfg.ServerPin, Credential: bytes.Repeat([]byte{5}, 32)})
	if err != nil {
		t.Fatal(err)
	}
	cleanup(t, boot.Shutdown)
	if err := boot.WaitReady(ctx); err != nil {
		t.Fatal(err)
	}
	for _, c := range []*syntra.Client{boot, owner} {
		if b, err := c.Call(ctx, echo, []byte("ordinary")); string(b) != "ordinary" || err != nil {
			t.Fatalf("ordinary RPC: %q, %v", b, err)
		}
	}
	if _, err := reader.Call(ctx, echo, nil); !errors.Is(err, syntra.RPCPermissionDenied) {
		t.Fatalf("ordinary Permit was not enforced: %v", err)
	}
	for _, c := range []*syntra.Client{reader, other} {
		upload(c, spec, syntra.RPCPermissionDenied, 0)
	}
	wrong := spec
	wrong.Version++
	upload(owner, wrong, syntra.RPCPermissionDenied, 0)
	wrong = spec
	wrong.Object[0]++
	upload(owner, wrong, syntra.RPCPermissionDenied, 0)
	upload(owner, spec, 0, 5)                         // Query, Begin, 2 x Put, Finalize
	describe(owner, spec, syntra.RPCPermissionDenied) // upload does not grant read
	describe(other, spec, syntra.RPCPermissionDenied) // exact principal, not prefix
	describe(reader, spec, nil)
	describe(boot, spec, syntra.RPCPermissionDenied) // same principal as reader, wrong mode
	download := func(c *syntra.Client, dest string) {
		t.Helper()
		wait(func() (syntra.Transfer, error) {
			return c.StartDownload(spec, filepath.Join(files, "checkpoint.sqlite3"), "fixture/reader", dest)
		}, 0, 2) // at least Describe and authorized EOF, including a cache hit
		got, err := os.ReadFile(dest)
		if err != nil || !bytes.Equal(got, data) {
			t.Fatalf("export: %d bytes, %v", len(got), err)
		}
	}
	download(reader, filepath.Join(files, "export"))
	if err := s.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	// Reopen with new grants and no ordinary routes. Data and the recorded
	// transfer owner survive; the previous owner's upload grant does not.
	reopened := append(grants[1:2:2], syntra.MediaGrant{Principal: "media-owner-other", Object: spec.Object, Version: spec.Version, Upload: true})
	_, reopenedCfg := providerServer(t, mediaGatewayConfig(cfg.Media.Directory, reopened))
	readerCfg.Address, readerCfg.ServerPin = reopenedCfg.Address, reopenedCfg.ServerPin
	otherCfg.Address, otherCfg.ServerPin = reopenedCfg.Address, reopenedCfg.ServerPin
	download(ready(t, readerCfg), filepath.Join(files, "reopened-export"))
	upload(ready(t, reopenedCfg), spec, syntra.RPCPermissionDenied, 0)
	upload(ready(t, otherCfg), spec, syntra.RPCPermissionDenied, 0) // granted upload, not the persisted owner
}

func TestProviderMediaRejectsUnsafeConfig(t *testing.T) {
	grant := syntra.MediaGrant{Principal: "media-reader", Version: 1, Read: true}
	for name, change := range map[string]func(*syntra.ProviderGatewayConfig){
		"no grants":         func(c *syntra.ProviderGatewayConfig) { c.Media.Grants = nil },
		"anonymous":         func(c *syntra.ProviderGatewayConfig) { c.Media.Grants[0].Principal = "anonymous" },
		"non-UTF8":          func(c *syntra.ProviderGatewayConfig) { c.Media.Grants[0].Principal = "\xff" },
		"duplicate grant":   func(c *syntra.ProviderGatewayConfig) { c.Media.Grants = append(c.Media.Grants, grant) },
		"relative path":     func(c *syntra.ProviderGatewayConfig) { c.Media.Directory = "relative" },
		"empty hello":       func(c *syntra.ProviderGatewayConfig) { c.AllowEmptyReturning = true },
		"terminal receipt":  func(c *syntra.ProviderGatewayConfig) { c.Terminal = &syntra.TerminalReceiptConfig{} },
		"missing lookup":    func(c *syntra.ProviderGatewayConfig) { c.Provider.Lookup = nil },
		"missing authorize": func(c *syntra.ProviderGatewayConfig) { c.Provider.Authorize = nil },
		"overlapping route": func(c *syntra.ProviderGatewayConfig) {
			c.ReturningHandlers = map[string]syntra.Handler{mediaDescribe: func(context.Context, []byte) ([]byte, error) { return nil, nil }}
			c.Provider.Permit = func(context.Context, syntra.GatewayRequest, string) error { return syntra.RPCPermissionDenied }
		},
		"shared directory": func(c *syntra.ProviderGatewayConfig) {
			if err := os.Chmod(c.Media.Directory, 0755); err != nil {
				t.Fatal(err)
			}
		},
		"symlink database": func(c *syntra.ProviderGatewayConfig) {
			if err := os.Symlink(filepath.Join(t.TempDir(), "outside"), filepath.Join(c.Media.Directory, "syntra-media.sqlite3")); err != nil {
				t.Fatal(err)
			}
		},
	} {
		t.Run(name, func(t *testing.T) {
			cfg := mediaGatewayConfig(mediaDirectory(t), []syntra.MediaGrant{grant})
			change(&cfg)
			if s, err := syntra.ListenProviderGateway(cfg); !errors.Is(err, syntra.ErrInvalid) {
				if s != nil {
					cleanup(t, s.Shutdown)
				}
				t.Fatalf("bind: %v", err)
			}
		})
	}
}
