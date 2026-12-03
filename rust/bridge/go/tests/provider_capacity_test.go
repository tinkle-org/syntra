//go:build linux && cgo && (amd64 || arm64)

// Run in disposable Linux scratch with the matching native archive staged:
// SYNTRA_PROVIDER_CAPACITY=1 go test -mod=readonly -count=1 -v -timeout=4m provider_capacity_test.go
// For independent RSS peaks, select one test per process with -run.
package syntra_test

import (
	"bufio"
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"runtime"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/tinkle-org/syntra/go"
)

const (
	capacitySockets    = 4096
	capacityExecutions = 1024
	capacityPerSocket  = 16
	capacityListeners  = 2
	capacityWorkers    = 64
	capacityOpeners    = 8 // At most eight outstanding ordinary authority jobs on either listener.
	capacityEcho       = "/fixture.Capacity/Echo"
	capacityWork       = "/fixture.Capacity/Work"
)

// capacityOptIn keeps this fixture out of ordinary consumer and short runs.
func capacityOptIn(t *testing.T) {
	t.Helper()
	if testing.Short() || os.Getenv("SYNTRA_PROVIDER_CAPACITY") != "1" {
		t.Skip("set SYNTRA_PROVIDER_CAPACITY=1 on an isolated Linux runner")
	}
	var fds syscall.Rlimit
	if err := syscall.Getrlimit(syscall.RLIMIT_NOFILE, &fds); err != nil {
		t.Fatal(err)
	}
	t.Logf("%s/%s %s; GOMAXPROCS=%d; nofile=%d/%d", runtime.GOOS, runtime.GOARCH, runtime.Version(), runtime.GOMAXPROCS(0), fds.Cur, fds.Max)
}

// capacityFixture owns the two ephemeral loopback listeners and all opened clients.
type capacityFixture struct {
	servers    [capacityListeners]*syntra.Server
	config     [capacityListeners]syntra.BootstrapConfig
	authorized [capacityListeners]atomic.Int64
	clients    []*syntra.Client
}

func newCapacityFixture(t *testing.T, clients int, work func(int) syntra.Handler) *capacityFixture {
	t.Helper()
	f := &capacityFixture{clients: make([]*syntra.Client, clients)}
	budget, err := syntra.NewProviderGatewayBudget(syntra.ProviderGatewayBudgetConfig{
		MaxConnections: capacitySockets, MaxExecutions: capacityExecutions,
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		start := time.Now()
		ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
		defer cancel()
		if err := capacityEach(ctx, len(f.clients), capacityWorkers, func(i int) error {
			if c := f.clients[i]; c != nil {
				return c.Shutdown(ctx)
			}
			return nil
		}); err != nil {
			t.Errorf("client shutdown: %v", err)
		}
		clientDrain := time.Since(start)
		start = time.Now()
		// Use a fresh context even if a client failed to join.
		serverCtx, stop := context.WithTimeout(context.Background(), 20*time.Second)
		defer stop()
		if err := capacityEach(serverCtx, len(f.servers), capacityWorkers, func(i int) error {
			if s := f.servers[i]; s != nil {
				return s.Shutdown(serverCtx)
			}
			return nil
		}); err != nil {
			t.Errorf("listener shutdown: %v", err)
		}
		if err := budget.Close(); err != nil {
			t.Errorf("budget close: %v", err)
		}
		t.Logf("shutdown/join: clients=%s, listeners after clients=%s", clientDrain, time.Since(start))
		capacitySample(t, "after shutdown")
	})
	const scope, credential = "capacity-fixture", "local-capacity-fixture-credential"
	for i := range f.servers {
		key, err := ecdh.X25519().GenerateKey(rand.Reader)
		if err != nil {
			t.Fatal(err)
		}
		routes := map[string]syntra.Handler{capacityEcho: func(_ context.Context, p []byte) ([]byte, error) { return p, nil }}
		if work != nil {
			routes[capacityWork] = work(i)
		}
		s, err := syntra.ListenProviderGateway(syntra.ProviderGatewayConfig{
			Address: "127.0.0.1:0", Scope: scope, ServerKeyID: uint32(i + 1), PrivateKey: [32]byte(key.Bytes()),
			// Either bind could consume all shared credits without hitting a local cap.
			SharedBudget: budget, MaxConnections: capacitySockets, MaxConnectionsPerIP: capacitySockets,
			MaxRPCsPerSocket: capacityPerSocket, BootstrapHandlers: routes,
			Provider: syntra.GatewayProvider{
				Authorize: func(_ context.Context, ch syntra.VerifiedChannel, presented []byte) (string, error) {
					if ch.Returning || ch.Scope != scope || ch.ServerKeyID != uint32(i+1) || !ch.PeerIP.IsLoopback() || string(presented) != credential {
						return "", syntra.RPCUnauthenticated
					}
					f.authorized[i].Add(1)
					return "local fixture", nil
				},
				Permit: func(context.Context, syntra.GatewayRequest, string) error { return nil },
			},
		})
		if err != nil {
			t.Fatalf("listener %d: %v", i, err)
		}
		f.servers[i] = s
		f.config[i] = syntra.BootstrapConfig{
			Address: s.Addr().String(), Scope: scope, ServerKeyID: uint32(i + 1),
			ServerPin: [32]byte(key.PublicKey().Bytes()), Credential: []byte(credential),
		}
	}
	return f
}

// capacityEach bounds setup/teardown concurrency and joins workers even on failure.
func capacityEach(ctx context.Context, n, workers int, run func(int) error) error {
	var wg sync.WaitGroup
	var next atomic.Int64
	var first sync.Once
	var failure error
	for range min(n, workers) {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for ctx.Err() == nil {
				i := int(next.Add(1)) - 1
				if i >= n {
					return
				}
				if err := run(i); err != nil {
					first.Do(func() { failure = fmt.Errorf("item %d: %w", i, err) })
				}
			}
		}()
	}
	wg.Wait()
	if failure != nil {
		return failure
	}
	return ctx.Err()
}

// openReady measures Open through protected readiness, not TCP Dial alone.
func (f *capacityFixture) openReady(t *testing.T, ctx context.Context) {
	t.Helper()
	start := time.Now()
	latency := make([]time.Duration, len(f.clients))
	var ready [capacityListeners]atomic.Int64
	err := capacityEach(ctx, len(f.clients), capacityOpeners, func(i int) error {
		bind := i % capacityListeners
		start := time.Now()
		c, err := syntra.OpenBootstrap(f.config[bind])
		if err != nil {
			return fmt.Errorf("OpenBootstrap: %w", err)
		}
		f.clients[i] = c
		attempt, cancel := context.WithTimeout(ctx, 10*time.Second)
		defer cancel()
		if err := c.WaitReady(attempt); err != nil {
			status, statusErr := c.Status()
			return fmt.Errorf("WaitReady: %w (state=%v, attempt=%d, status error=%v)", err, status.State, status.Attempt, statusErr)
		}
		latency[i] = time.Since(start)
		ready[bind].Add(1)
		return nil
	})
	t.Logf("protected ready A/B=%d/%d of %d in %s", ready[0].Load(), ready[1].Load(), len(f.clients), time.Since(start))
	if err != nil {
		capacitySample(t, "at readiness failure")
		t.Logf("established A/B=%v; authorization callbacks A/B=%d/%d (including reconnects)",
			f.established(t), f.authorized[0].Load(), f.authorized[1].Load())
		t.Fatal(err)
	}
	capacityLatency(t, "open to ready", latency)
}

// TestProviderProductionTCPSocketPool fills the shared pool before Noise starts.
// It does not qualify protected Ready capacity.
func TestProviderProductionTCPSocketPool(t *testing.T) {
	capacityOptIn(t)
	capacitySample(t, "baseline")
	f := newCapacityFixture(t, 0, nil)
	var sockets [capacitySockets]net.Conn
	defer func() {
		for _, c := range sockets {
			if c != nil {
				_ = c.Close()
			}
		}
	}()
	// Finish while incomplete handshakes still hold admission (default Noise limit: 5s).
	start := time.Now()
	ctx, cancel := context.WithDeadline(context.Background(), start.Add(4*time.Second))
	defer cancel()
	dial := func(bind int) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp4", f.servers[bind].Addr().String())
	}
	// Uneven fill distinguishes a shared cap from two fixed half-size caps.
	full := [capacityListeners]int{capacitySockets/2 + 1, capacitySockets/2 - 1}
	// Alternate binds and pace dials independently of the TCP listen backlog.
	if err := capacityEach(ctx, len(sockets), capacityListeners, func(i int) error {
		bind := i % capacityListeners
		if i == len(sockets)-1 {
			bind = 0
		}
		c, err := dial(bind)
		sockets[i] = c
		return err
	}); err != nil {
		t.Fatal(err)
	}
	tick := time.NewTicker(5 * time.Millisecond)
	defer tick.Stop()
	for {
		got := f.established(t)
		if got == full && ctx.Err() == nil {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatalf("accepted TCP sockets A/B=%v; want %v before handshake expiry: %v", got, full, ctx.Err())
		case <-tick.C:
		}
	}
	f.refuseOverflow(t, ctx)
	if got := f.established(t); got != full || ctx.Err() != nil {
		t.Fatalf("after overflow: accepted TCP sockets A/B=%v; want %v before handshake expiry: %v", got, full, ctx.Err())
	}
	for i := range f.authorized {
		if n := f.authorized[i].Load(); n != 0 {
			t.Fatalf("TCP-only bind %d unexpectedly ran %d authorization callbacks", i, n)
		}
	}
	t.Logf("socket pool full before Noise: accepted A/B=%v in %s", full, time.Since(start))
	capacitySample(t, "TCP socket pool")
}

// TestProviderProductionSocketCapacity separately holds 4096 protected Ready
// sockets across both binds, using the normal Go client and provider authority.
func TestProviderProductionSocketCapacity(t *testing.T) {
	capacityOptIn(t)
	capacitySample(t, "baseline")
	f := newCapacityFixture(t, capacitySockets, nil)
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	f.openReady(t, ctx)

	f.refuseOverflow(t, ctx)
	// The readiness barrier and exact authorize counts exclude reconnects.
	established := f.established(t)
	for i, n := range established {
		if n != capacitySockets/capacityListeners || f.authorized[i].Load() != int64(n) {
			t.Fatalf("bind %d: established=%d authorized=%d; want both %d", i, n, f.authorized[i].Load(), capacitySockets/capacityListeners)
		}
	}
	t.Logf("simultaneous established/authorized sockets A/B=%v total=%d", established, established[0]+established[1])
	capacitySample(t, "protected socket capacity")
}

// refuseOverflow checks that either bind closes an excess socket before handshake.
func (f *capacityFixture) refuseOverflow(t *testing.T, ctx context.Context) {
	t.Helper()
	for _, s := range f.servers {
		start := time.Now()
		probe, err := (&net.Dialer{Timeout: time.Second}).DialContext(ctx, "tcp4", s.Addr().String())
		if err != nil {
			t.Fatal(err)
		}
		deadline := time.Now().Add(2 * time.Second)
		if until, ok := ctx.Deadline(); ok && until.Before(deadline) {
			deadline = until
		}
		deadlineErr := probe.SetReadDeadline(deadline)
		var b [1]byte
		var readErr error
		if deadlineErr == nil {
			_, readErr = probe.Read(b[:]) // No protocol data is sent on the excess socket.
		}
		if err := probe.Close(); err != nil {
			t.Error(err)
		}
		if deadlineErr != nil || !errors.Is(readErr, io.EOF) {
			t.Fatalf("shared-full TCP admission on %s: deadline=%v read=%v; want EOF", s.Addr(), deadlineErr, readErr)
		}
		t.Logf("overflow TCP dial through EOF on %s: %s", s.Addr(), time.Since(start))
	}
}

// established counts accepted server-side IPv4 sockets, not the accept backlog.
func (f *capacityFixture) established(t *testing.T) (count [capacityListeners]int) {
	t.Helper()
	file, err := os.Open("/proc/self/net/tcp")
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	var addr [capacityListeners]string
	for i, s := range f.servers {
		addr[i] = fmt.Sprintf("0100007F:%04X", s.Addr().Port())
	}
	s := bufio.NewScanner(file)
	for s.Scan() {
		row := strings.Fields(s.Text())
		if len(row) < 10 || row[3] != "01" || row[9] == "0" { // TCP_ESTABLISHED with a socket inode
			continue
		}
		for i, a := range addr {
			if row[1] == a {
				count[i]++
			}
		}
	}
	if err := s.Err(); err != nil {
		t.Fatal(err)
	}
	return count
}

// TestProviderProductionExecutionCapacity proves 16 per socket before filling
// the shared pool with 1024 simultaneous counted handlers split over both binds.
func TestProviderProductionExecutionCapacity(t *testing.T) {
	capacityOptIn(t)
	capacitySample(t, "baseline")
	const producers = capacityExecutions / capacityPerSocket
	type entry struct {
		id, bind int
		at       time.Time
		socket   syntra.GatewayConnection
	}
	type result struct {
		id  int
		at  time.Time
		err error
	}
	entered := make(chan entry, capacityExecutions)
	completed := make(chan result, capacityExecutions)
	release := make(chan struct{})
	var active [capacityListeners]atomic.Int64
	f := newCapacityFixture(t, producers+capacityListeners, func(bind int) syntra.Handler {
		return func(ctx context.Context, p []byte) ([]byte, error) {
			req, ok := syntra.GatewayRequestFromContext(ctx)
			if !ok || len(p) != 2 {
				return nil, syntra.RPCInternal
			}
			active[bind].Add(1)
			defer active[bind].Add(-1)
			select {
			case entered <- entry{int(binary.BigEndian.Uint16(p)), bind, time.Now(), req.Connection}:
			default:
				return nil, syntra.RPCInternal
			}
			select {
			case <-release:
				return p, nil
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		}
	})
	setup, stopSetup := context.WithTimeout(context.Background(), 20*time.Second)
	defer stopSetup()
	f.openReady(t, setup)
	capacitySample(t, "before RPCs")
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	var calls sync.WaitGroup
	defer func() {
		cancel()
		calls.Wait()
	}()
	var started [capacityExecutions]time.Time
	launch := func(id int) {
		started[id] = time.Now()
		calls.Add(1)
		go func() {
			defer calls.Done()
			p := binary.BigEndian.AppendUint16(nil, uint16(id))
			got, err := f.clients[id/capacityPerSocket].Call(ctx, capacityWork, p)
			if err == nil && !bytes.Equal(got, p) {
				err = errors.New("unexpected fixture reply")
			}
			completed <- result{id, time.Now(), err}
		}()
	}
	var admission [capacityExecutions]time.Duration
	var seen [capacityExecutions]bool
	var sockets [producers]syntra.GatewayConnection
	waitEntries := func(count int) {
		t.Helper()
		for range count {
			select {
			case e := <-entered:
				if e.id >= capacityExecutions || started[e.id].IsZero() || seen[e.id] {
					t.Fatalf("unexpected handler entry %d", e.id)
				}
				producer := e.id / capacityPerSocket
				if e.bind != producer%capacityListeners || (sockets[producer] != (syntra.GatewayConnection{}) && sockets[producer] != e.socket) {
					t.Fatalf("RPC %d changed listener or socket", e.id)
				}
				sockets[producer] = e.socket
				admission[e.id], seen[e.id] = e.at.Sub(started[e.id]), true
			case r := <-completed:
				capacitySample(t, "at RPC admission failure")
				status, statusErr := f.clients[r.id/capacityPerSocket].Status()
				t.Logf("client status after early reply: %+v (error %v); established A/B=%v", status, statusErr, f.established(t))
				t.Fatalf("RPC %d completed before release (active A/B=%d/%d): %v", r.id, active[0].Load(), active[1].Load(), r.err)
			case <-ctx.Done():
				capacitySample(t, "at RPC admission timeout")
				t.Fatalf("timed out waiting for handler entries (active A/B=%d/%d): %v", active[0].Load(), active[1].Load(), ctx.Err())
			}
		}
	}
	probe := func(client int, want error) {
		t.Helper()
		start := time.Now()
		p := []byte("fixture probe")
		got, err := f.clients[client].Call(ctx, capacityEcho, p)
		if !errors.Is(err, want) || (want == nil && !bytes.Equal(got, p)) {
			t.Fatalf("echo on client %d: got %v, want %v", client, err, want)
		}
		t.Logf("echo on client %d (status %v): %s", client, want, time.Since(start))
	}
	for id := range capacityPerSocket {
		launch(id)
		waitEntries(1)
	}
	if got := active[0].Load(); got != capacityPerSocket || active[1].Load() != 0 {
		t.Fatalf("per-socket barrier: active A/B=%d/%d", got, active[1].Load())
	}
	probe(0, syntra.RPCResourceExhausted)
	probe(producers, nil) // Same bind, idle socket, with 1008 shared credits free.

	start := time.Now()
	// Pace each socket at the handler-entry barrier so the measurement is
	// of held execution credits, not of transient client/writer queue bursts.
	for slot := range capacityPerSocket {
		for producer := 1; producer < producers; producer++ {
			launch(producer*capacityPerSocket + slot)
		}
		waitEntries(producers - 1)
	}
	unique := make(map[syntra.GatewayConnection]bool, producers)
	for _, s := range sockets {
		if s == (syntra.GatewayConnection{}) || unique[s] {
			t.Fatal("execution fixture did not use distinct live sockets")
		}
		unique[s] = true
	}
	for i := range active {
		probe(producers+i, syntra.RPCResourceExhausted) // Different, otherwise idle sockets.
	}
	for i := range active {
		if n := active[i].Load(); n != capacityExecutions/capacityListeners {
			t.Fatalf("bind %d: %d active handlers; want %d", i, n, capacityExecutions/capacityListeners)
		}
	}
	t.Logf("simultaneous counted RPCs A/B=%d/%d on %d sockets (16 each); last %d entered in %s",
		active[0].Load(), active[1].Load(), len(unique), capacityExecutions-capacityPerSocket, time.Since(start))
	capacitySample(t, "execution capacity")
	releasedAt := time.Now()
	close(release)
	drain := make([]time.Duration, 0, capacityExecutions)
	for range capacityExecutions {
		select {
		case r := <-completed:
			if r.err != nil {
				t.Fatalf("RPC %d after release: %v", r.id, r.err)
			}
			drain = append(drain, r.at.Sub(releasedAt))
		case <-ctx.Done():
			t.Fatalf("only %d replies after release: %v", len(drain), ctx.Err())
		}
	}
	for i := range active {
		if n := active[i].Load(); n != 0 {
			t.Errorf("bind %d: %d handlers after drain", i, n)
		}
		probe(producers+i, nil)
	}
	capacityLatency(t, "RPC submission to handler entry", admission[:])
	capacityLatency(t, "barrier release to reply (drain)", drain)
}

// capacitySample reports whole-process client + listener costs, not server-only RSS.
func capacitySample(t *testing.T, stage string) {
	t.Helper()
	fds, fdErr := os.ReadDir("/proc/self/fd")
	status, rssErr := os.ReadFile("/proc/self/status")
	if fdErr != nil || rssErr != nil {
		t.Logf("%s: proc metrics unavailable: FDs=%v status=%v", stage, fdErr, rssErr)
		return
	}
	var metrics []string
	for _, line := range strings.Split(string(status), "\n") {
		if strings.HasPrefix(line, "VmRSS:") || strings.HasPrefix(line, "VmHWM:") || strings.HasPrefix(line, "Threads:") {
			metrics = append(metrics, strings.Join(strings.Fields(line), " "))
		}
	}
	t.Logf("%s: FDs=%d; %s", stage, len(fds)-1, strings.Join(metrics, "; ")) // Exclude the directory scan itself.
}

// capacityLatency reports nearest-rank percentiles without pass/fail thresholds.
func capacityLatency(t *testing.T, stage string, samples []time.Duration) {
	t.Helper()
	slices.Sort(samples)
	n := len(samples)
	t.Logf("%s: n=%d p50=%s p95=%s p99=%s max=%s", stage, n, samples[(50*n+99)/100-1], samples[(95*n+99)/100-1], samples[(99*n+99)/100-1], samples[n-1])
}
