//! The listener queue is the sole owner of each execution lease. The dispatch
//! thread tracks cookies separately: signalling one does not acknowledge work.
//! Terminal close means all handlers acknowledged, the managed runtime drained,
//! and the final drop_owner callback returned. It need not observe the OS thread
//! exiting after its last callback. A drained failure leaves only its code until
//! observed by close; after retirement, closing the same ID is a no-op.
use super::*;
use crate::production::{fresh, EMPTY};
use std::{
    collections::BTreeMap,
    sync::MutexGuard,
    thread::{self, JoinHandle},
};
use syntra_core::ErrorCode;
use syntra_runtime::HandlerOutcome;

const MAX_HANDLERS: usize = 16;
const POLL: Duration = Duration::from_millis(5);
type Start = unsafe extern "C" fn(usize, u64, u64, syntra_view_t, syntra_view_t) -> usize;
type Release = unsafe extern "C" fn(usize);
type Probe = unsafe extern "C" fn(usize) -> i32;

type ServerOwner = Arc<Mutex<Server>>;
static SERVERS: Mutex<BTreeMap<u64, AbiResult<ServerOwner>>> = Mutex::new(BTreeMap::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Server {
    listener: Option<syntra_listener_t>,
    worker: Option<JoinHandle<()>>,
    closing: bool,
    error: i32,
}

enum Action {
    Start(u64, String, Vec<u8>),
    Finish(usize),
    Wait,
    Drained,
}

fn internal_reply() -> HandlerOutcome {
    HandlerOutcome::error(ErrorCode::Internal, "application request failed")
}

impl Server {
    fn close_once(&mut self) {
        self.closing = true;
        if let Some(listener) = &mut self.listener {
            match listener.poll_close() {
                Ok(OK) => self.listener = None,
                Ok(INCOMPLETE) => (),
                Err(rc) | Ok(rc) => self.error = rc,
            }
        }
    }

    fn complete(&self, token: u64, reply: HandlerOutcome) -> AbiResult<i32> {
        self.listener
            .as_ref()
            .ok_or(STALE)?
            .cleanup_queue()
            .complete(token, reply)
    }

    fn next(&mut self, active: &mut Vec<(u64, usize)>) -> Action {
        let queue = self.listener.as_ref().map(|l| l.cleanup_queue());
        for i in (0..active.len()).rev() {
            let (token, cookie) = active[i];
            match queue.as_ref().and_then(|q| q.slots.get(&token)) {
                None => {
                    active.swap_remove(i); // stopped and acknowledged
                }
                Some(d) if cookie != 0 && (self.closing || d.cancelled()) => active[i].1 = 0,
                Some(_) => continue,
            }
            if cookie != 0 {
                return Action::Finish(cookie);
            }
        }
        if active.len() == MAX_HANDLERS {
            // No room to take another job, but untaken cancelled work must
            // still release its execution lease even if no new requests arrive.
            if let Some(mut q) = queue {
                q.reap_undelivered();
            }
            return Action::Wait;
        }
        drop(queue);

        let Some(listener) = self.listener.as_ref() else {
            return Action::Drained;
        };
        if self.closing {
            if active.is_empty() {
                self.close_once();
            }
        } else {
            // take reaps known-cancelled undelivered requests before selection.
            match listener.take() {
                Ok((token, method, payload)) => {
                    // Cancellation can also race take's scan. If it is already
                    // observable here, no foreign work needs to start or stop.
                    let mut q = listener.cleanup_queue();
                    if !q.closed && q.slots.get(&token).is_some_and(|d| !d.cancelled()) {
                        return Action::Start(token, method, payload);
                    }
                    let _ = q.complete(
                        token,
                        HandlerOutcome::error(ErrorCode::Cancelled, "cancelled"),
                    );
                }
                Err(EMPTY) => (),
                Err(rc) => {
                    self.error = rc;
                    self.close_once();
                }
            }
        }
        Action::Wait
    }
}

fn view(bytes: &[u8]) -> syntra_view_t {
    syntra_view_t {
        data: if bytes.is_empty() {
            ptr::null()
        } else {
            bytes.as_ptr()
        },
        len: bytes.len(),
    }
}

fn serve(
    id: u64,
    server: Arc<Mutex<Server>>,
    handlers: usize,
    start: Start,
    finish: Release,
    drop_owner: Release,
) {
    let mut active = Vec::with_capacity(MAX_HANDLERS);
    loop {
        let action = lock(&server).next(&mut active);
        match action {
            Action::Start(token, method, payload) => {
                // SAFETY: listen transferred the context. Both views live through
                // start. No guard crosses a callback, including a reentrant ack.
                let cookie =
                    unsafe { start(handlers, id, token, view(method.as_bytes()), view(&payload)) };
                if cookie == 0 {
                    // Rejected before any handler started. No cookie to finish.
                    let _ = lock(&server).complete(token, internal_reply());
                } else {
                    active.push((token, cookie));
                }
            }
            // SAFETY: next removed or cleared this nonzero cookie first.
            Action::Finish(cookie) => unsafe { finish(cookie) },
            Action::Wait => thread::park_timeout(POLL),
            Action::Drained => break,
        }
    }
    // SAFETY: all starts returned, all cookies finished, and listener close
    // observed every taken lease acknowledged and the managed runtime drained.
    unsafe { drop_owner(handlers) };
    let mut state = lock(&server);
    state.worker = None; // no more foreign calls or listener operations
    let rc = state.error;
    let mut registry = lock(&SERVERS);
    if rc == OK {
        registry.remove(&id);
    } else {
        registry.insert(id, Err(rc));
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_listen(
    config: *const syntra_listener_config_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    boundary(|| {
        // SAFETY: independent writable outputs; do not publish a partial bind.
        unsafe {
            write(id, 0)?;
            write(port, 0)?;
        }
        let (start, finish, release) = (
            start.ok_or(INVALID)?,
            finish_cookie.ok_or(INVALID)?,
            drop_owner.ok_or(INVALID)?,
        );
        let key = fresh()?;
        // SAFETY: same borrowed config contract as listener_open. A failed
        // worker spawn must leave a closed queue even during network teardown.
        let (listener, bound) = unsafe { syntra_listener_t::bind_fenced(config)? };
        let dispatches = listener.dispatches.clone();
        let server = Arc::new(Mutex::new(Server {
            listener: Some(listener),
            worker: None,
            closing: false,
            error: OK,
        }));
        let mut state = lock(&server); // gate starts until registration is complete
        let mut gate = dispatches.lock().map_err(|_| INTERNAL)?;
        let owner = Arc::clone(&server);
        state.worker = Some(
            thread::Builder::new()
                .name("syntra-sdk-server".into())
                .spawn(move || serve(key, owner, handlers, start, finish, release))
                .map_err(|_| INTERNAL)?,
        );
        lock(&SERVERS).insert(key, Ok(server.clone()));
        // SAFETY: checked outputs; no fallible work after ownership transfer.
        unsafe {
            id.write(key);
            port.write(bound);
        }
        gate.closed = false;
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_complete(
    id: u64,
    token: u64,
    rpc_code: i32,
    result: syntra_view_t,
) -> i32 {
    boundary(|| {
        let server = lock(&SERVERS)
            .get(&id)
            .and_then(|s| s.as_ref().ok())
            .cloned()
            .ok_or(STALE)?;
        // SAFETY: the handler has stopped. Copy the borrowed candidate before
        // consuming its lease. On INVALID, the typed empty INTERNAL fallback
        // needs no foreign view validation and cannot itself be rejected as INVALID.
        let reply = match unsafe { completion(rpc_code, result.data, result.len) } {
            Err(INVALID) => internal_reply(),
            other => other?,
        };
        let state = lock(&server);
        let rc = state.complete(token, reply)?;
        if let Some(worker) = &state.worker {
            worker.thread().unpark();
        }
        Ok(rc)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_server_close(id: u64, ctx: usize, probe: Option<Probe>) -> i32 {
    boundary(|| {
        let server = {
            let mut registry = lock(&SERVERS);
            match registry.get(&id).cloned() {
                None => return Ok(OK),
                Some(Err(rc)) => {
                    registry.remove(&id);
                    return Err(rc);
                }
                Some(Ok(server)) => server,
            }
        };
        {
            let mut state = lock(&server);
            if !state.closing {
                state.close_once(); // even if the caller will not wait
            }
            if let Some(worker) = &state.worker {
                if worker.thread().id() == thread::current().id() {
                    return Ok(INCOMPLETE); // let start/finish/drop_owner return
                }
                worker.thread().unpark();
            }
        }
        let probe = probe.ok_or(INVALID)?;
        loop {
            // SAFETY: borrowed only by this call; no lock held on reentry.
            match unsafe { probe(ctx) } {
                OK => (),
                rc @ (-20 | -21) => return Err(rc),
                _ => return Err(INVALID),
            }
            {
                let state = lock(&server);
                if let Some(worker) = &state.worker {
                    if worker.is_finished() {
                        return Err(INTERNAL); // unexpected exit, no proof of drain
                    }
                } else {
                    // Waiters already holding the owner see its terminal status.
                    if state.error != OK {
                        lock(&SERVERS).remove(&id);
                    }
                    return Ok(state.error);
                }
            }
            thread::sleep(POLL);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::production::tests::until;
    use syntra_core::secure_channel::{generate_server_key, ClientConfig};

    const METHOD: &str = "/test.Service/Echo";

    fn config(key: &[u8; 32]) -> syntra_listener_config_t {
        syntra_listener_config_t {
            address: view(b"127.0.0.1:0"),
            scope: view(b"sdk"),
            private_key: view(key),
            credential: view(b"test"),
            handle: view(&[1; 8]),
            authorization_key: view(&[2; 32]),
            server_key_id: 1,
            epoch: 1,
            methods: view(METHOD.as_bytes()),
        }
    }

    #[test]
    fn fenced_startup_and_saturated_reaping() {
        let (key, pin) = generate_server_key().unwrap();
        let cfg = config(key.expose());
        // SAFETY: all config views stay live through bind/copy.
        let (listener, port) = unsafe { syntra_listener_t::bind_fenced(&cfg) }.unwrap();
        let queue = listener.dispatches.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let security = ClientConfig {
            context: unsafe {
                returning_context(cfg.scope, cfg.handle, cfg.epoch, cfg.server_key_id)
            }
            .unwrap(),
            authorization_key: Some(Secret32::new([2; 32])),
            server_public_key: pin,
        };
        let client = rt
            .block_on(syntra_net::tcp::connect(
                (std::net::Ipv4Addr::LOCALHOST, port),
                security,
                b"test".to_vec(),
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        // Bind may already have peers, but no worker/registry yet. Dropping
        // this owner on spawn failure would have no undelivered lease to strand.
        let error = rt
            .block_on(client.conn.call(METHOD, vec![], 5000))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::ResourceExhausted);
        assert!(lock(&queue).slots.is_empty());
        lock(&queue).closed = false;
        let mut server = Server {
            listener: Some(listener),
            worker: None,
            closing: false,
            error: OK,
        };
        let jobs: Vec<_> = (0..=MAX_HANDLERS)
            .map(|_| {
                let conn = client.conn.clone();
                rt.spawn(async move { conn.call(METHOD, vec![], 10000).await })
            })
            .collect();
        until(|| (lock(&queue).slots.len() == jobs.len()).then_some(()));
        let mut active = Vec::new();
        for _ in 0..MAX_HANDLERS {
            let Action::Start(t, _, _) = server.next(&mut active) else {
                panic!("not dispatched")
            };
            active.push((t, 1));
        }
        // Cancel just the queued request. No arrivals and no acknowledgements
        // can trigger a reap: it must happen in the saturated worker's next poll.
        lock(&queue)
            .slots
            .values()
            .find(|d| d.method.is_some())
            .unwrap()
            .cancel
            .cancel();
        assert!(matches!(server.next(&mut active), Action::Wait));
        assert_eq!(lock(&queue).slots.len(), MAX_HANDLERS);
        for (token, _) in active {
            assert_eq!(
                server.complete(token, HandlerOutcome::Payload(vec![])),
                Ok(OK)
            );
        }
        rt.block_on(async {
            let mut successes = 0;
            for job in jobs {
                successes += usize::from(job.await.unwrap().is_ok());
            }
            assert_eq!(successes, MAX_HANDLERS);
            client.close().await;
        });
        until(|| {
            server.close_once();
            server.listener.is_none().then_some(())
        });
    }

    #[test]
    fn drained_failure_releases_owner_before_observation() {
        extern "C" fn reject(
            _: usize,
            _: u64,
            _: u64,
            _: syntra_view_t,
            _: syntra_view_t,
        ) -> usize {
            0
        }
        extern "C" fn release(_: usize) {}
        extern "C" fn wait(_: usize) -> i32 {
            OK
        }
        let (mut id, mut port) = (0, 0);
        // SAFETY: callback functions and input bytes are static; outputs disjoint.
        let rc = unsafe {
            syntra_sdk_listen(
                &config(&[1; 32]),
                0,
                Some(reject),
                Some(release),
                Some(release),
                &mut id,
                &mut port,
            )
        };
        assert_eq!(rc, OK);
        let owner = lock(&SERVERS)[&id].clone().unwrap();
        let weak = Arc::downgrade(&owner);
        let queue = lock(&owner).listener.as_ref().unwrap().dispatches.clone();
        drop(owner);
        assert_eq!(
            boundary(|| {
                let _guard = lock(&queue);
                panic!("test queue failure");
            }),
            INTERNAL
        );
        until(|| weak.upgrade().is_none().then_some(()));
        assert!(matches!(lock(&SERVERS).get(&id), Some(Err(INTERNAL))));
        assert_eq!(
            unsafe { syntra_sdk_server_close(id, 0, Some(wait)) },
            INTERNAL
        );
        assert!(!lock(&SERVERS).contains_key(&id));
        assert_eq!(unsafe { syntra_sdk_server_close(id, 0, Some(wait)) }, OK);
    }
}
