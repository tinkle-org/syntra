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
pub(super) const METHOD: &[u8] = b"/fixture.Echo/Echo";

pub(super) fn view(b: &[u8]) -> syntra_view_t {
    syntra_view_t {
        data: b.as_ptr(),
        len: b.len(),
    }
}

pub(super) fn config(address: &str, pin: &[u8; 32]) -> syntra_managed_config_t {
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

pub(super) fn bootstrap(address: &str, pin: &[u8; 32]) -> syntra_managed_config_t {
    syntra_managed_config_t {
        mode: 1,
        handle: view(&[]),
        authorization_key: view(&[]),
        epoch: 0,
        credential: view(&[3; 32]),
        ..config(address, pin)
    }
}

#[test]
fn bootstrap_rejects_mixed_modes_and_invalid_provisioning() {
    let valid = || bootstrap("127.0.0.1:1", &[1; 32]);
    let mut id = 99;
    assert_eq!(unsafe { syntra_sdk_open(&valid(), &mut id) }, INVALID);
    let mut handle = ptr::null_mut();
    assert_eq!(
        unsafe { syntra_managed_open(SYNTRA_ABI_VERSION, &valid(), &mut handle, &mut id) },
        INVALID
    );
    for config in [
        syntra_managed_config_t { mode: 2, ..valid() },
        syntra_managed_config_t {
            handle: view(&[0; 8]),
            ..valid()
        },
        syntra_managed_config_t {
            authorization_key: view(&[0; 32]),
            ..valid()
        },
        syntra_managed_config_t {
            epoch: 1,
            ..valid()
        },
        syntra_managed_config_t {
            credential: view(&[0; 31]),
            ..valid()
        },
        syntra_managed_config_t {
            credential: view(&[0; MAX_CREDENTIAL_BYTES + 1]),
            ..valid()
        },
        syntra_managed_config_t {
            scope: view(&[255]),
            ..valid()
        },
        syntra_managed_config_t {
            server_pin: view(&[0; 32]),
            ..valid()
        },
        bootstrap("localhost:1", &[1; 32]),
        bootstrap("127.0.0.1:0", &[1; 32]),
    ] {
        id = 99;
        assert_eq!(
            unsafe { syntra_sdk_open_bootstrap(&config, &mut id) },
            INVALID
        );
        assert_eq!(id, 0);
    }
}

pub(super) struct Ctx {
    end: Instant,
    rc: AtomicI32,
}
impl Ctx {
    pub(super) fn new() -> Self {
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

pub(super) fn ready(id: u64, c: &Ctx) -> (i32, syntra_lane_status_t) {
    let mut s = Default::default();
    let rc = unsafe { syntra_sdk_ready(id, c.cookie(), Some(probe), &mut s) };
    (rc, s)
}

pub(super) fn call(id: u64, method: &[u8], payload: &[u8], ctx: &Ctx) -> (i32, i32, Vec<u8>) {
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

pub(super) fn close(id: u64, c: &Ctx) -> i32 {
    unsafe { syntra_sdk_client_close(id, c.cookie(), Some(probe)) }
}

#[test]
fn bootstrap_notification_cancel_then_receive_on_encrypted_connection() {
    notification_round_trip(Mode::Bootstrap);
}

#[test]
fn returning_notification_cancel_then_receive_on_encrypted_connection() {
    notification_round_trip(Mode::Returning);
}

#[test]
fn sdk_notification_outcome_is_independent_of_loss_totals_and_length() {
    for (event, expected_kind, has_data) in [
        (NotificationEvent::Loss, NOTIFICATION_LOSS, 0),
        (NotificationEvent::Payload(vec![]), NOTIFICATION_PAYLOAD, 1),
        (NotificationEvent::Closed, NOTIFICATION_CLOSED, 0),
    ] {
        let (kind, reply) = notification_reply(GenerationValue {
            generation: 7,
            value: (event, (2, 9)),
        });
        let out = reply.export().unwrap();
        assert_eq!(
            (kind, out.grpc_code, out.has_data),
            (expected_kind, 0, has_data)
        );
        assert_eq!(
            (out.generation, out.dropped_count, out.dropped_bytes),
            (7, 2, 9)
        );
        assert_eq!(out.data.len, 0);
        unsafe { crate::production::syntra_free(out.data.data, out.data.len) };
    }
}

fn notification_round_trip(mode: Mode) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (private_key, pin) = generate_server_key().unwrap();
    let (id, credential) = match mode {
        Mode::Returning => (open(&addr, &pin), b"explicit".to_vec()),
        Mode::Bootstrap => {
            let mut id = 0;
            assert_eq!(
                unsafe { syntra_sdk_open_bootstrap(&bootstrap(&addr, &pin), &mut id) },
                OK
            );
            (id, vec![3; 32])
        }
    };
    let host = rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let (stream, _) = listener.accept().await.unwrap();
            syntra_net::tcp::accept_stream(
                stream,
                &ServerConfig {
                    mode,
                    carrier: Carrier::Tcp,
                    scope: b"sdk".to_vec(),
                    server_key_id: 1,
                    private_key,
                    store: (mode == Mode::Returning).then(|| Arc::new(Key) as Arc<dyn KeyStore>),
                },
                Arc::new(
                    move |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                        Ok(Arc::new(StaticToken::new(credential.clone(), "fixture")))
                    },
                ),
                echo_fixture(),
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap()
        })
        .await
        .unwrap()
    });
    let (rc, status) = ready(id, &Ctx::new());
    assert_eq!(rc, OK);
    let owner = lookup(id).unwrap();
    let read = |ctx: &Ctx, result: &mut syntra_managed_result_t| unsafe {
        syntra_sdk_next_notification(id, ctx.cookie(), Some(probe), result)
    };
    let mut result = Default::default();
    let waiting = Ctx::new();
    thread::scope(|s| {
        let pending = s.spawn(|| read(&waiting, &mut Default::default()));
        until(|| owner.reader.available_permits() == 0);
        assert_eq!(read(&Ctx::new(), &mut result), BUSY);
        waiting.rc.store(CANCELLED, SeqCst);
        assert_eq!(pending.join().unwrap(), CANCELLED);
    });
    rt.block_on(host.host.notify(vec![0, 255])).unwrap();
    assert_eq!(read(&Ctx::new(), &mut result), OK);
    assert_eq!(
        (
            result.grpc_code,
            result.generation,
            result.has_data,
            result.dropped_count,
            result.dropped_bytes
        ),
        (0, status.generation, 1, 0, 0)
    );
    assert_eq!(result.data.len, 2);
    assert!(!result.data.data.is_null());
    assert_eq!(
        unsafe { std::slice::from_raw_parts(result.data.data, 2) },
        &[0, 255]
    );
    unsafe { crate::production::syntra_free(result.data.data, result.data.len) };
    rt.block_on(host.host.notify(vec![])).unwrap();
    let ctx = Ctx::new();
    let mut kind = 0;
    assert_eq!(
        unsafe {
            syntra_sdk_observe_notification(id, ctx.cookie(), Some(probe), &mut result, &mut kind)
        },
        OK
    );
    assert_eq!(
        (kind, result.has_data, result.generation, result.data.len),
        (NOTIFICATION_PAYLOAD, 1, status.generation, 0)
    );
    unsafe { crate::production::syntra_free(result.data.data, result.data.len) };
    assert_eq!(close(id, &Ctx::new()), OK);
    assert_eq!(read(&Ctx::new(), &mut result), CLOSED);
    assert!(result.data.data.is_null());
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
pub(super) fn echo_fixture() -> Arc<dyn Handler> {
    Arc::new(Echo {
        held: 0.into(),
        release: Arc::new(Semaphore::new(0)),
    })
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
    let echo = Arc::new(Echo {
        held: AtomicUsize::new(0),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let (network, id) = connected_handler(echo.clone());
    (network, echo, id)
}

fn connected_handler(handler: Arc<dyn Handler>) -> (Network, u64) {
    let (private_key, pin) = generate_server_key().unwrap();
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
            handler,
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
    (network, id)
}

#[test]
#[cfg(unix)]
fn media_sdk_retains_native_checkpoints_across_explicit_attempts() {
    use controls::*;
    use std::{fs, os::unix::fs::DirBuilderExt};
    use syntra_net::media::SqliteMediaHost;
    use transfer::{syntra_manifest_t, syntra_progress_t};

    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "syntra-sdk-media-{:032x}",
        u128::from_ne_bytes(nonce)
    ));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let host = SqliteMediaHost::open(
        dir.join("host.db"),
        "sdk",
        Arc::new(|_, p, _, _| {
            if p.subject == "fixture" {
                Ok(())
            } else {
                Err(AuthError::denied())
            }
        }),
    )
    .unwrap();
    let (mut network, id) = connected_handler(host.handler());
    let source = dir.join("source");
    fs::write(&source, b"abc").unwrap();
    let spec = syntra_manifest_t {
        object: [1; 16],
        transfer_id: [2; 16],
        sha256: [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ],
        version: 1,
        length: 3,
    };
    let run = |start: &dyn Fn(&mut u64) -> i32| {
        let mut token = 0;
        until(|| match start(&mut token) {
            OK => true,
            EMPTY | BUSY => false,
            e => panic!("transfer admission: {e}"),
        });
        assert_ne!(token, 0);
        let mut code = 0;
        let mut progress = syntra_progress_t::default();
        until(|| {
            match unsafe { syntra_sdk_transfer_status(id, token, &mut progress, &mut code) } {
                OK => true,
                EMPTY => false,
                e => panic!("transfer status: {e}"),
            }
        });
        assert_eq!(syntra_sdk_transfer_release(id, token), OK);
        (code, progress.completed_rpcs)
    };
    let upload = |token: &mut u64| unsafe {
        syntra_sdk_upload(id, &spec, view(source.to_str().unwrap().as_bytes()), token)
    };
    assert_eq!(run(&upload), (0, 4)); // Query, Begin, Put, Finalize
    fs::remove_file(&source).unwrap();
    assert_eq!(run(&upload), (0, 1)); // authoritative committed Query, no local source

    let db = dir.join("download.db");
    let download = |out: &std::path::Path| {
        run(&|token| unsafe {
            syntra_sdk_download(
                id,
                &spec,
                view(db.to_str().unwrap().as_bytes()),
                view(b"sdk/fixture"),
                view(out.to_str().unwrap().as_bytes()),
                token,
            )
        })
    };
    let staging = dir.join("staging");
    fs::write(&staging, b"existing").unwrap();
    assert_eq!(download(&staging), (13, 3)); // Describe, chunk Read, EOF Read; export refused
    assert_eq!(fs::read(&staging).unwrap(), b"existing");
    let staging = dir.join("staging-new");
    assert_eq!(download(&staging), (0, 2)); // reused cache, still requires current EOF Read
    assert_eq!(fs::read(&staging).unwrap(), b"abc");
    assert_eq!(close(id, &Ctx::new()), OK);
    assert!(network.shutdown(WAIT).complete);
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
