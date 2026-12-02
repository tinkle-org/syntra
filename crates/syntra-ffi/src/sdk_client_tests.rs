use super::*;
use std::{
    sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::SeqCst},
    time::Instant,
};
use syntra_core::secure_channel::{
    generate_server_key, Error, KeyStore, ServerConfig, VerifiedIdentity,
};
use syntra_net::network::{Admission, Network, TcpServerConfig};
use syntra_runtime::{
    AuthError, Authenticator, CancelToken, Handler, HandlerFut, HandlerOutcome, Principal,
    StaticToken,
};

const WAIT: Duration = Duration::from_secs(10);
const METHOD: &[u8] = b"/fixture.Echo/Echo";

fn view(b: &[u8]) -> syntra_view_t {
    syntra_view_t {
        data: b.as_ptr(),
        len: b.len(),
    }
}

fn config(address: &str, pin: &[u8; 32]) -> syntra_managed_config_t {
    syntra_managed_config_t {
        address: view(address.as_bytes()),
        scope: view(b"sdk"),
        server_pin: view(pin),
        credential: view(b"explicit"),
        mode: 2,
        server_key_id: 1,
        epoch: 1,
        handle: view(&[1; 8]),
        authorization_key: view(&[2; 32]),
    }
}

fn open(address: &str, pin: &[u8; 32]) -> u64 {
    let mut id = 0;
    assert_eq!(
        unsafe { syntra_sdk_open(&config(address, pin), &mut id) },
        OK
    );
    assert_ne!(id, 0);
    id
}

struct Ctx {
    end: Instant,
    rc: AtomicI32,
}
impl Ctx {
    fn new() -> Self {
        Self {
            end: Instant::now() + WAIT,
            rc: AtomicI32::new(OK),
        }
    }
    fn cookie(&self) -> usize {
        ptr::from_ref(self) as usize
    }
}
unsafe extern "C" fn probe(ctx: usize) -> i32 {
    let c = unsafe { &*(ctx as *const Ctx) };
    if Instant::now() >= c.end {
        DEADLINE
    } else {
        c.rc.load(SeqCst)
    }
}

fn ready(id: u64, c: &Ctx) -> (i32, syntra_lane_status_t) {
    let mut s = Default::default();
    let rc = unsafe { syntra_sdk_ready(id, c.cookie(), Some(probe), &mut s) };
    (rc, s)
}

fn call(id: u64, method: &[u8], payload: &[u8], ctx: &Ctx) -> (i32, i32, Vec<u8>) {
    let mut code = -1;
    let mut out = syntra_bytes_t::default();
    let rc = unsafe {
        syntra_sdk_call(
            id,
            view(method),
            view(payload),
            8000,
            ctx.cookie(),
            Some(probe),
            &mut code,
            &mut out,
        )
    };
    let data = if out.data.is_null() {
        assert_eq!(out.len, 0);
        Vec::new()
    } else {
        let v = unsafe { std::slice::from_raw_parts(out.data, out.len).to_vec() };
        unsafe { crate::production::syntra_free(out.data, out.len) };
        v
    };
    (rc, code, data)
}

fn close(id: u64, c: &Ctx) -> i32 {
    unsafe { syntra_sdk_client_close(id, c.cookie(), Some(probe)) }
}

fn until(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for SDK state");
        thread::sleep(POLL);
    }
}

#[test]
fn sdk_requires_explicit_provision_and_valid_probe() {
    let mut c = config("127.0.0.1:1", &[1; 32]);
    let mut id = 123;
    c.credential = view(&[]);
    assert_eq!(unsafe { syntra_sdk_open(&c, &mut id) }, INVALID);
    assert_eq!(id, 0);
    let id = open("127.0.0.1:1", &[1; 32]);
    let ctx = Ctx::new();
    ctx.rc.store(42, SeqCst);
    assert_eq!(ready(id, &ctx).0, INVALID);
    assert_eq!(call(id, METHOD, b"", &ctx), (INVALID, 0, vec![]));
    ctx.rc.store(CANCELLED, SeqCst);
    assert_eq!(ready(id, &ctx).0, CANCELLED);
    assert_eq!(close(id, &ctx), CANCELLED);
    // Cleanup continues without a second close driving it.
    until(|| lookup(id).is_err());
    let next = open("127.0.0.1:1", &[1; 32]);
    assert_ne!(id, next);
    assert_eq!(ready(id, &ctx).0, CLOSED);
    assert_eq!(close(id, &Ctx::new()), OK);
    assert_eq!(close(next, &Ctx::new()), OK);
}

#[test]
fn poisoned_admission_reports_failure_to_joiner_without_a_registry_tombstone() {
    let id = open("127.0.0.1:1", &[1; 32]);
    let owner = lookup(id).unwrap();
    let weak = Arc::downgrade(&owner);
    assert_eq!(
        boundary(|| {
            let _guard = owner.state.lock().unwrap();
            panic!("test admission panic");
        }),
        INTERNAL
    );
    drop(owner);
    assert_eq!(ready(id, &Ctx::new()).0, INTERNAL);
    assert_eq!(close(id, &Ctx::new()), INTERNAL);
    until(|| weak.upgrade().is_none());
    assert!(!CLIENTS.lock().unwrap().contains_key(&id));
    assert_eq!(close(id, &Ctx::new()), OK);
}

#[test]
fn close_from_own_probe_signals_stop_without_self_join() {
    struct Reentrant {
        id: u64,
        close_rc: AtomicI32,
    }
    unsafe extern "C" fn reenter(cookie: usize) -> i32 {
        let r = unsafe { &*(cookie as *const Reentrant) };
        // Even without the guard this test is bounded by the nested ctx.
        r.close_rc.store(close(r.id, &Ctx::new()), SeqCst);
        OK
    }
    let id = open("127.0.0.1:1", &[1; 32]);
    let r = Reentrant {
        id,
        close_rc: 0.into(),
    };
    let rc = unsafe {
        syntra_sdk_ready(
            id,
            ptr::from_ref(&r) as usize,
            Some(reenter),
            &mut Default::default(),
        )
    };
    assert_eq!(r.close_rc.load(SeqCst), INCOMPLETE);
    assert_eq!(rc, CLOSED);
    assert_eq!(close(id, &Ctx::new()), OK);
}

struct Key;
impl KeyStore for Key {
    fn lookup(&self, c: &Context) -> Result<Secret32, Error> {
        if c.handle == [1; 8] && c.epoch == 1 {
            Ok(Secret32::new([2; 32]))
        } else {
            Err(Error::Authentication)
        }
    }
}

struct Echo {
    held: AtomicUsize,
    release: Arc<tokio::sync::Semaphore>,
}
impl Handler for Echo {
    fn authorize(&self, p: &Principal, m: &str) -> Result<(), AuthError> {
        if p.subject == "fixture" && m.as_bytes() == METHOD {
            Ok(())
        } else {
            Err(AuthError::denied())
        }
    }
    fn handle(&self, _: String, payload: Vec<u8>, _: CancelToken) -> HandlerFut {
        let hold = payload == b"hold";
        let release = self.release.clone();
        if hold {
            self.held.fetch_add(1, SeqCst);
        }
        Box::pin(async move {
            if hold {
                release.acquire().await.unwrap().forget();
            }
            HandlerOutcome::Payload(payload)
        })
    }
}

fn connected_echo() -> (Network, Arc<Echo>, u64) {
    let (private_key, pin) = generate_server_key().unwrap();
    let echo = Arc::new(Echo {
        held: AtomicUsize::new(0),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let network = Network::new(Default::default()).unwrap();
    let host = network
        .listen_tcp(TcpServerConfig {
            address: "127.0.0.1:0".parse().unwrap(),
            admission: Admission::new(4).unwrap(),
            security: Arc::new(ServerConfig {
                mode: Mode::Returning,
                carrier: Carrier::Tcp,
                server_key_id: 1,
                scope: b"sdk".to_vec(),
                private_key,
                store: Some(Arc::new(Key)),
            }),
            authenticator: Arc::new(
                |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                    Ok(Arc::new(StaticToken::new(b"explicit".to_vec(), "fixture")))
                },
            ),
            handler: echo.clone(),
            runtime: Default::default(),
            limits: Default::default(),
        })
        .unwrap()
        .wait(WAIT)
        .unwrap()
        .unwrap();
    let addr = host.local_addr().to_string();
    let id = open(&addr, &pin);
    let (rc, status) = ready(id, &Ctx::new());
    assert_eq!((rc, status.state), (OK, 2));
    assert_ne!(status.generation, 0);
    (network, echo, id)
}

#[test]
fn final_probe_cancellation_or_budget_overrun_does_not_submit() {
    let (mut network, echo, id) = connected_echo();
    assert_eq!(
        budget(0),
        CONFIG
            .runtime
            .default_timeout
            .min(CONFIG.runtime.max_rpc_timeout)
    );
    assert_eq!(budget(u32::MAX), CONFIG.runtime.max_rpc_timeout);
    // A slow final probe can still report "continue" when the numeric budget
    // has elapsed. Reject locally; don't give that mutation a new wire budget.
    unsafe extern "C" fn slow_second(cookie: usize) -> i32 {
        let count = unsafe { &*(cookie as *const AtomicUsize) };
        if count.fetch_add(1, SeqCst) == 1 {
            thread::sleep(Duration::from_millis(80));
        }
        OK
    }
    unsafe extern "C" fn cancel_second(cookie: usize) -> i32 {
        let count = unsafe { &*(cookie as *const AtomicUsize) };
        if count.fetch_add(1, SeqCst) == 0 {
            OK
        } else {
            CANCELLED
        }
    }
    let cases: [(Probe, u32, i32); 2] = [
        (Some(slow_second), 50, DEADLINE),
        (Some(cancel_second), 0, CANCELLED),
    ];
    for (probe, ms, expected) in cases {
        let probes = AtomicUsize::new(0);
        let mut code = -1;
        let mut out = Default::default();
        let rc = unsafe {
            syntra_sdk_call(
                id,
                view(METHOD),
                view(b"hold"),
                ms,
                ptr::from_ref(&probes) as usize,
                probe,
                &mut code,
                &mut out,
            )
        };
        assert_eq!((rc, code, out.len), (expected, 0, 0));
        assert!(out.data.is_null());
        assert!(lookup(id).unwrap().state.lock().unwrap().drains.is_empty());
    }
    assert_eq!(
        call(id, METHOD, b"next", &Ctx::new()),
        (OK, 0, b"next".to_vec())
    );
    assert_eq!(echo.held.load(SeqCst), 0);
    assert_eq!(close(id, &Ctx::new()), OK);
    assert!(network.shutdown(WAIT).complete);
}

#[test]
fn encrypted_rpc_cancellation_transfers_pending_work_without_replay() {
    let (mut network, echo, id) = connected_echo();
    let owner = lookup(id).unwrap();
    assert_eq!(call(id, b"bad", b"", &Ctx::new()), (INVALID, 0, vec![]));
    assert_eq!(
        call(id, b"/fixture.Echo/Denied", b"", &Ctx::new()),
        (OK, 7, vec![])
    );
    // The default byte budget holds 31 maximum result reservations plus the
    // tiny requests, but not a 32nd reservation. Do not release it on cancel.
    let capacity = LaneConfig::default().interactive_bytes / (MAX_FRAME_BYTES + METHOD.len() + 4);
    for index in 0..capacity {
        let why = if index % 2 == 0 { CANCELLED } else { DEADLINE };
        let ctx = Ctx::new();
        thread::scope(|scope| {
            let rpc = scope.spawn(|| call(id, METHOD, b"hold", &ctx));
            until(|| echo.held.load(SeqCst) == index + 1);
            ctx.rc.store(why, SeqCst);
            assert_eq!(rpc.join().unwrap(), (why, 0, vec![]));
        });
        assert_eq!(owner.state.lock().unwrap().drains.len(), index + 1);
    }
    assert_eq!(call(id, METHOD, b"", &Ctx::new()), (BUSY, 0, vec![]));
    echo.release.add_permits(capacity);
    until(|| owner.state.lock().unwrap().drains.is_empty());
    assert_eq!(
        call(id, METHOD, b"\0\xff", &Ctx::new()),
        (OK, 0, vec![0, 255])
    );
    assert_eq!(echo.held.load(SeqCst), capacity);
    assert_eq!(close(id, &Ctx::new()), OK);

    assert!(network.shutdown(WAIT).complete);
}

#[test]
fn blocked_ready_returns_snapshot() {
    use std::io::Write;
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let id = open(&socket.local_addr().unwrap().to_string(), &[1; 32]);
    let mut peer = None;
    until(|| {
        peer = socket.accept().ok();
        peer.is_some()
    });
    // Keep the socket alive: a malformed Noise response is a locally observed
    // protocol failure, whereas a remote rejection/EOF may look like I/O loss.
    peer.as_mut().unwrap().0.write_all(&[0, 1, 0]).unwrap();
    let (rc, status) = ready(id, &Ctx::new());
    assert_eq!((rc, status.state), (NOT_READY, 6));
    assert_eq!(close(id, &Ctx::new()), OK);
}

#[test]
fn exhausted_ready_returns_snapshot() {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    drop(socket);
    let id = open(&address, &[1; 32]);
    let (rc, status) = ready(id, &Ctx::new());
    assert_eq!((rc, status.state), (NOT_READY, 7));
    assert!(status.attempt > 0);
    assert_eq!(close(id, &Ctx::new()), OK);
}

#[test]
fn close_fences_admission_but_cannot_free_an_active_waiter() {
    struct Gate {
        entered: AtomicBool,
        release: AtomicBool,
        end: Instant,
    }
    unsafe extern "C" fn gated(cookie: usize) -> i32 {
        let g = unsafe { &*(cookie as *const Gate) };
        g.entered.store(true, SeqCst);
        while !g.release.load(SeqCst) && Instant::now() < g.end {
            thread::sleep(POLL);
        }
        OK
    }
    let gate = Gate {
        entered: false.into(),
        release: false.into(),
        end: Instant::now() + WAIT,
    };
    let id = open("127.0.0.1:1", &[1; 32]);
    thread::scope(|scope| {
        let waiting = scope.spawn(|| unsafe {
            syntra_sdk_ready(
                id,
                ptr::from_ref(&gate) as usize,
                Some(gated),
                &mut Default::default(),
            )
        });
        until(|| gate.entered.load(SeqCst));
        let expired = Ctx::new();
        expired.rc.store(DEADLINE, SeqCst);
        assert_eq!(close(id, &expired), DEADLINE);
        assert_eq!(
            unsafe { syntra_sdk_status(id, &mut Default::default()) },
            CLOSED
        );
        assert_eq!(call(id, METHOD, b"", &Ctx::new()).0, CLOSED);
        assert!(lookup(id).unwrap().state.lock().unwrap().terminal.is_none());
        let copies = (0..4)
            .map(|_| scope.spawn(move || close(id, &Ctx::new())))
            .collect::<Vec<_>>();
        gate.release.store(true, SeqCst);
        assert_eq!(waiting.join().unwrap(), CLOSED);
        for c in copies {
            assert_eq!(c.join().unwrap(), OK);
        }
    });
}
