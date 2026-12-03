//! The listener queue is the sole owner of each execution lease. The dispatch
//! thread tracks cookies separately: signalling one does not acknowledge work.
//! Terminal close means all handlers acknowledged, the managed runtime drained,
//! and the final drop_owner callback returned. It need not observe the OS thread
//! exiting after its last callback. A drained failure leaves only status codes until
//! observed by close; after retirement, closing the same ID is a no-op.
use super::provider_gateway as provider;
use super::*;
use crate::production::{fresh, CLOSED, EMPTY};
use std::{
    collections::{BTreeMap, HashSet},
    sync::MutexGuard,
    thread::{self, JoinHandle},
};
use syntra_core::ErrorCode;
use syntra_runtime::HandlerOutcome;

#[path = "sdk_recovery_host.rs"]
pub(super) mod recovery_host;

const MAX_HANDLERS: usize = 16;
// A full bootstrap group and one busy returning peer use at most half the handler slots.
pub(super) const GATEWAY_PEER_LIMIT: usize = MAX_HANDLERS / 4;
const POLL: Duration = Duration::from_millis(5);
pub(super) type Start =
    unsafe extern "C" fn(usize, u64, u64, syntra_view_t, syntra_view_t) -> usize;
pub(super) type Release = unsafe extern "C" fn(usize);
type Probe = unsafe extern "C" fn(usize) -> i32;

static SERVERS: Mutex<BTreeMap<u64, Result<Arc<ServerOwner>, RetiredServer>>> =
    Mutex::new(BTreeMap::new());

struct ServerOwner {
    // Wait must reach its context probe even while shutdown holds state.
    listener_exit: ListenerExit,
    state: Mutex<Server>,
}

#[derive(Clone, Copy, Debug)]
struct RetiredServer {
    close_error: i32,
    listener_result: i32,
}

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
    Policy(u64, &'static str, zeroize::Zeroizing<Vec<u8>>),
    Finish(usize),
    Wait,
    Drained,
}

fn internal_reply() -> HandlerOutcome {
    HandlerOutcome::error(ErrorCode::Internal, "application request failed")
}

fn listener_result(exit: &ListenerExit) -> Option<i32> {
    exit.result()
        .map(|result| if result.is_ok() { OK } else { INTERNAL })
}

impl Server {
    fn next_policy(&self, active: &mut Vec<(u64, usize)>) -> Action {
        let Some(provider) = self.listener.as_ref().and_then(|l| l.provider.as_ref()) else {
            while let Some((_, cookie)) = active.pop() {
                if cookie != 0 {
                    return Action::Finish(cookie);
                }
            }
            return Action::Wait;
        };
        let mut queue = provider.policy();
        for i in (0..active.len()).rev() {
            let (token, cookie) = active[i];
            match queue.jobs.get(&token) {
                None => {
                    active.swap_remove(i);
                }
                Some(j) if cookie != 0 && (self.closing || j.cancelled()) => active[i].1 = 0,
                Some(_) => continue,
            }
            if cookie != 0 {
                return Action::Finish(cookie);
            }
        }
        if self.closing || active.len() == provider::MAX_ACTIVE_POLICY {
            queue.reap();
            return Action::Wait;
        }
        match queue.take() {
            Some((token, stage, input)) => Action::Policy(token, stage, input),
            None => Action::Wait,
        }
    }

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
        if active.len()
            >= queue
                .as_ref()
                .and_then(|q| q.capacity)
                .unwrap_or(MAX_HANDLERS)
        {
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
    server: Arc<ServerOwner>,
    handlers: usize,
    start: Start,
    finish: Release,
    drop_owner: Release,
) {
    let mut active = Vec::with_capacity(MAX_HANDLERS);
    let mut policy = Vec::with_capacity(provider::MAX_ACTIVE_POLICY);
    let mut prefer_policy = true;
    loop {
        let action = {
            let mut state = lock(&server.state);
            if !state.closing && listener_result(&server.listener_exit) == Some(INTERNAL) {
                state.error = INTERNAL;
                state.close_once();
            }
            if prefer_policy || state.closing {
                match state.next_policy(&mut policy) {
                    Action::Wait => state.next(&mut active),
                    other => other,
                }
            } else {
                match state.next(&mut active) {
                    Action::Wait => state.next_policy(&mut policy),
                    other => other,
                }
            }
        };
        prefer_policy = !prefer_policy;
        match action {
            Action::Start(token, method, payload) => {
                // SAFETY: listen transferred the context. Both views live through
                // start. No guard crosses a callback, including a reentrant ack.
                let cookie =
                    unsafe { start(handlers, id, token, view(method.as_bytes()), view(&payload)) };
                if cookie == 0 {
                    // Rejected before any handler started. No cookie to finish.
                    let _ = lock(&server.state).complete(token, internal_reply());
                } else {
                    active.push((token, cookie));
                }
            }
            Action::Policy(token, stage, input) => {
                // SAFETY: the same ownership/borrow contract as a request start.
                let cookie =
                    unsafe { start(handlers, id, token, view(stage.as_bytes()), view(&input)) };
                if cookie == 0 {
                    if let Some(p) = lock(&server.state)
                        .listener
                        .as_ref()
                        .and_then(|l| l.provider.as_ref())
                    {
                        // SAFETY: an empty input is valid; rejected start never awaits an acknowledgment.
                        let _ = unsafe { p.policy().complete(token, INTERNAL, view(&[])) };
                    }
                } else {
                    policy.push((token, cookie));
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
    let mut state = lock(&server.state);
    state.worker = None; // no more foreign calls or listener operations
    let rc = state.error;
    let mut registry = lock(&SERVERS);
    if rc == OK {
        registry.remove(&id);
    } else {
        registry.insert(
            id,
            Err(RetiredServer {
                close_error: rc,
                listener_result: listener_result(&server.listener_exit).unwrap_or(INTERNAL),
            }),
        );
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
    // SAFETY: same bounded views and disjoint writable outputs as listener_open.
    unsafe {
        register(
            || syntra_listener_t::bind_fenced(config),
            handlers,
            start,
            finish_cookie,
            drop_owner,
            id,
            port,
        )
    }
}

#[cfg(feature = "go-wss")]
fn websocket_server(
    c: syntra_net::network::TcpServerConfig,
    tls: syntra_net::network::WebSocketTls,
) -> syntra_net::network::WebSocketServerConfig {
    syntra_net::network::WebSocketServerConfig {
        address: c.address,
        admission: c.admission,
        security: c.security,
        authenticator: c.authenticator,
        handler: c.handler,
        runtime: c.runtime,
        limits: c.limits,
        tls,
    }
}

/// Bind a Returning listener over development-only loopback WS.
///
/// # Safety
/// Config and its counted views remain live and immutable for this call.
/// Outputs are aligned, disjoint and writable. Callback ownership is identical
/// to `syntra_sdk_listen`.
#[cfg(feature = "go-wss")]
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_listen_ws(
    config: *const syntra_listener_config_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    use syntra_net::network::WebSocketTls;

    // SAFETY: register owns the callback/output contract and the config is borrowed only here.
    unsafe {
        register(
            || {
                let address = config.as_ref().ok_or(INVALID)?.address.address()?;
                if !address.ip().is_loopback() {
                    return Err(INVALID);
                }
                syntra_listener_t::bind_fenced_on(config, Carrier::WebSocket, |network, c| {
                    network.listen_ws(websocket_server(c, WebSocketTls::Loopback))
                })
            },
            handlers,
            start,
            finish_cookie,
            drop_owner,
            id,
            port,
        )
    }
}

/// # Safety
/// Config, server name, chain array and key views remain live and immutable for
/// this call. Outputs are disjoint and writable. Callback ownership is identical
/// to `syntra_sdk_listen`.
#[cfg(feature = "go-wss")]
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn syntra_sdk_listen_wss(
    config: *const syntra_listener_config_t,
    server_name: syntra_view_t,
    chain: *const syntra_view_t,
    chain_count: usize,
    tls_private_key: syntra_view_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    use super::super::wss;
    use syntra_net::network::WebSocketTls;

    // SAFETY: register owns the output/cookie contract; all TLS input is copied
    // before listener publication and only the Rust provider enters the network.
    unsafe {
        register(
            || {
                let address = config.as_ref().ok_or(INVALID)?.address.address()?;
                // Port zero is only a bind instruction; the TLS name is fixed.
                let authority = wss::authority(
                    server_name,
                    if address.port() == 0 {
                        443
                    } else {
                        address.port()
                    },
                )?;
                let provider = wss::server(chain, chain_count, tls_private_key)?;
                syntra_listener_t::bind_fenced_on(config, Carrier::SecureWebSocket, |network, c| {
                    network.listen_wss(websocket_server(
                        c,
                        WebSocketTls::Provider {
                            provider,
                            authority,
                        },
                    ))
                })
            },
            handlers,
            start,
            finish_cookie,
            drop_owner,
            id,
            port,
        )
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_gateway(
    config: *const gateway::syntra_gateway_config_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    // SAFETY: same callback transfer and output rules as listen. Inputs are
    // copied during this call; no foreign pointer enters the gateway registry.
    unsafe {
        register(
            || gateway::Control::bind_fenced(config),
            handlers,
            start,
            finish_cookie,
            drop_owner,
            id,
            port,
        )
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_gateway(
    config: *const provider::syntra_provider_gateway_config_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    // SAFETY: same callback transfer, bounded input and output rules as listen.
    unsafe {
        register(
            || provider::Control::bind_fenced(config),
            handlers,
            start,
            finish_cookie,
            drop_owner,
            id,
            port,
        )
    }
}

pub(super) unsafe fn register(
    bind: impl FnOnce() -> AbiResult<(syntra_listener_t, u16)>,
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
        // Failed worker spawn leaves a closed queue even during network teardown.
        let (listener, bound) = bind()?;
        let listener_exit = listener.listener_exit()?;
        let dispatches = listener.dispatches.clone();
        let server = Arc::new(ServerOwner {
            listener_exit,
            state: Mutex::new(Server {
                listener: Some(listener),
                worker: None,
                closing: false,
                error: OK,
            }),
        });
        let mut state = lock(&server.state); // gate starts until registration is complete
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

// Hold the server state through a prompt local management operation. Never
// invoke foreign callbacks here. This serializes changes with shutdown and
// prevents unbounded parallel pre-allocation of notification payloads.
fn with_gateway(
    id: u64,
    f: impl FnOnce(&gateway::Control, &syntra_listener_t) -> AbiResult<i32>,
) -> AbiResult<i32> {
    let owner = lock(&SERVERS)
        .get(&id)
        .and_then(|s| s.as_ref().ok())
        .cloned()
        .ok_or(crate::production::CLOSED)?;
    let state = owner.state.lock().map_err(|_| INTERNAL)?;
    if state.closing {
        return Err(crate::production::CLOSED);
    }
    let listener = state.listener.as_ref().ok_or(crate::production::CLOSED)?;
    f(listener.gateway.as_ref().ok_or(INVALID)?, listener)
}

fn with_provider<T>(
    id: u64,
    f: impl FnOnce(&provider::Control, &syntra_listener_t, &Server) -> AbiResult<T>,
) -> AbiResult<T> {
    let owner = lock(&SERVERS)
        .get(&id)
        .and_then(|s| s.as_ref().ok())
        .cloned()
        .ok_or(crate::production::CLOSED)?;
    let state = lock(&owner.state);
    let listener = state.listener.as_ref().ok_or(crate::production::CLOSED)?;
    f(listener.provider.as_ref().ok_or(INVALID)?, listener, &state)
}

#[no_mangle]
pub extern "C" fn syntra_sdk_provider_socket_closed(id: u64, connection: u64) -> i32 {
    boundary(|| {
        if id == 0 || connection == 0 {
            return Err(INVALID);
        }
        // Provider owners remain queryable while shutdown or a join is pending.
        match with_provider(id, |p, _, _| p.socket_closed(connection)) {
            Err(crate::production::CLOSED) => Ok(OK),
            other => other,
        }
    })
}

/// # Safety
/// `group` is an immutable counted byte view for this call only.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_set_scope(
    id: u64,
    token: u64,
    group: syntra_view_t,
    epoch: u64,
) -> i32 {
    boundary(|| {
        // SAFETY: bounded borrowed input is copied before entering the registry.
        let group = unsafe { group.copy(provider::MAX_AUTHORIZATION_GROUP)? };
        with_provider(id, |p, _, state| {
            if state.closing {
                return Err(STALE);
            }
            p.set_authorization_scope(token, group, epoch)
        })
    })
}

/// # Safety
/// `group` is an immutable counted byte view; `probe` and its cookie remain
/// valid for the call. No foreign callback runs under a Rust registry lock.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_group_before(
    id: u64,
    group: syntra_view_t,
    epoch: u64,
    unclassified: u32,
    ctx: usize,
    probe: Option<Probe>,
) -> i32 {
    // SAFETY: forwards the borrowed group and probe contract.
    boundary(|| unsafe {
        close_group_before(id, group, epoch, unclassified, ctx, probe).map(|_| OK)
    })
}

/// Report the number of distinct connection IDs in the completed group join.
///
/// # Safety
/// Same borrowed group and probe contract as `syntra_sdk_provider_close_group_before`.
/// `joined` must point to one aligned, writable u64, exclusive for this call and
/// disjoint from the group bytes. The callback must not unwind or access the output.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_group_before_report(
    id: u64,
    group: syntra_view_t,
    epoch: u64,
    unclassified: u32,
    ctx: usize,
    probe: Option<Probe>,
    joined: *mut u64,
) -> i32 {
    boundary(|| {
        // SAFETY: caller supplies an exclusive output and borrowed inputs.
        unsafe {
            write(joined, 0)?;
            let selected = close_group_before(id, group, epoch, unclassified, ctx, probe)?;
            joined.write(selected.len() as u64);
        }
        Ok(OK)
    })
}

/// Return the exact connection IDs from the completed group join.
///
/// # Safety
/// Same group and probe contract as `syntra_sdk_provider_close_group_before_report`.
/// `joined` is an aligned, writable, exclusive output slot disjoint from inputs
/// and inaccessible to the probe. Free the returned bytes once with `syntra_free`.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_group_before_connections(
    id: u64,
    group: syntra_view_t,
    epoch: u64,
    unclassified: u32,
    ctx: usize,
    probe: Option<Probe>,
    joined: *mut syntra_bytes_t,
) -> i32 {
    boundary(|| {
        // SAFETY: caller supplies an exclusive output and borrowed inputs.
        unsafe {
            write(joined, syntra_bytes_t::default())?;
            let selected = close_group_before(id, group, epoch, unclassified, ctx, probe)?;
            write_joined_connections(selected, joined)?;
        }
        Ok(OK)
    })
}

unsafe fn close_group_before(
    id: u64,
    group: syntra_view_t,
    epoch: u64,
    unclassified: u32,
    ctx: usize,
    probe: Option<Probe>,
) -> AbiResult<HashSet<u64>> {
    let probe = probe.ok_or(INVALID)?;
    // SAFETY: bounded view is borrowed only for the copy.
    let group = unsafe { group.copy(provider::MAX_AUTHORIZATION_GROUP)? };
    if group.is_empty() || epoch == 0 || unclassified > 1 {
        return Err(INVALID);
    }
    let mut join = with_provider(id, |p, _, state| {
        let join = p.close_group_before(&group, epoch, unclassified == 1)?;
        wake_close_worker(state, &join.sockets)?;
        Ok(join)
    })?;
    // SAFETY: the probe and its cookie are borrowed for the call; no locks held.
    unsafe { wait_close(&join.sockets, ctx, probe)? };
    Ok(std::mem::take(&mut join.sockets.selected))
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_info(
    id: u64,
    token: u64,
    info: *mut provider::syntra_provider_info_t,
) -> i32 {
    boundary(|| {
        if !info.is_null() {
            // SAFETY: caller provides one independent writable record, or NULL for only a liveness check.
            unsafe {
                write(info, Default::default())?;
            }
        }
        with_provider(id, |p, l, state| {
            if state.closing {
                return Err(STALE);
            }
            if !info.is_null() {
                match p.policy_info(token) {
                    Ok(metadata) => {
                        // SAFETY: validated output, ownership of both buffers transfers together.
                        unsafe { info.write(metadata) };
                        return Ok(OK);
                    }
                    Err(EMPTY) => (),
                    Err(e) => return Err(e),
                }
            }
            let q = l.cleanup_queue();
            let binding = q
                .slots
                .get(&token)
                .filter(|d| d.method.is_none() && !d.cancelled())
                .and_then(|d| d.binding.as_ref())
                .ok_or(STALE)?;
            if !info.is_null() {
                // SAFETY: same transfer contract as the policy path above.
                unsafe { info.write(binding.info()?) };
            }
            Ok(OK)
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_complete(
    id: u64,
    token: u64,
    code: i32,
    result: syntra_view_t,
) -> i32 {
    boundary(|| {
        with_provider(id, |p, _, state| {
            // SAFETY: borrowed result stays live for the call; no pointer is retained.
            let status = unsafe { p.policy().complete(token, code, result) };
            if let Some(worker) = &state.worker {
                worker.thread().unpark();
            }
            status
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_budget(
    id: u64,
    token: u64,
    remaining_ns: *mut u64,
) -> i32 {
    boundary(|| {
        // SAFETY: caller supplies an independent, writable duration slot.
        unsafe {
            write(remaining_ns, 0)?;
        }
        with_provider(id, |p, l, state| {
            if state.closing {
                return Err(STALE);
            }
            let remaining = p
                .policy()
                .budget(token)
                .or_else(|| {
                    let q = l.cleanup_queue();
                    let dispatch = q
                        .slots
                        .get(&token)
                        .filter(|d| d.method.is_none() && !d.cancelled())?;
                    dispatch.budget.as_ref()?.remaining().ok()
                })
                .ok_or(STALE)?;
            let ns = u64::try_from(remaining.as_nanos()).map_err(|_| INTERNAL)?;
            // SAFETY: previously validated independent duration slot.
            unsafe { remaining_ns.write(ns) };
            Ok(OK)
        })
    })
}

#[no_mangle]
pub extern "C" fn syntra_sdk_provider_retire(id: u64, token: u64, revision: u64) -> i32 {
    submit_retirement(id, token, revision, Ok(None))
}

/// Check that a live wrapper's timing hint agrees with a capped operation.
/// This is not authorization and does not complete the dispatch.
///
/// # Safety
/// `operation` is a valid immutable counted view for this call only.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_check_scoped_budget(
    id: u64,
    token: u64,
    operation: syntra_view_t,
) -> i32 {
    boundary(|| {
        // SAFETY: bounded immutable input, copied before locking the server.
        let operation = unsafe { operation.copy(512)? };
        let operation = std::str::from_utf8(&operation).map_err(|_| INVALID)?;
        syntra_core::validate_method(operation).map_err(|_| INVALID)?;
        with_provider(id, |_, listener, state| {
            if state.closing {
                return Err(STALE);
            }
            let queue = listener.cleanup_queue();
            let dispatch = queue
                .slots
                .get(&token)
                .filter(|d| d.method.is_none() && !d.cancelled())
                .ok_or(STALE)?;
            Ok(if dispatch.allows_scoped_budget(operation) {
                OK
            } else {
                INVALID
            })
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_retire_scoped(
    id: u64,
    token: u64,
    revision: u64,
    operation: syntra_view_t,
) -> i32 {
    boundary(|| {
        // SAFETY: bounded immutable operation is copied only during this call.
        let operation = unsafe { operation.copy(512) }.and_then(|name| {
            let name = String::from_utf8(name).map_err(|_| INVALID)?;
            syntra_core::validate_method(&name).map_err(|_| INVALID)?;
            Ok(Some(name))
        });
        Ok(submit_retirement(id, token, revision, operation))
    })
}

fn submit_retirement(
    id: u64,
    token: u64,
    revision: u64,
    operation: AbiResult<Option<String>>,
) -> i32 {
    boundary(|| {
        with_provider(id, |_, listener, state| {
            let mut queue = listener.cleanup_queue();
            let rc = match operation {
                Ok(operation) => queue.resolve(
                    token,
                    crate::production::DispatchReply::Retire {
                        revision,
                        operation,
                    },
                ),
                Err(_) => queue.complete(token, internal_reply()), // Always acknowledge stopped work.
            };
            if let Some(worker) = &state.worker {
                worker.thread().unpark();
            }
            rc
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_notify(
    id: u64,
    connection: u64,
    payload: syntra_view_t,
) -> i32 {
    boundary(|| {
        with_provider(id, |p, _, state| {
            if state.closing {
                return Err(crate::production::CLOSED);
            }
            // SAFETY: copy bounded borrowed bytes before enqueue.
            p.notify(connection, unsafe {
                payload.copy(syntra_core::MAX_FRAME_BYTES - 128)?
            })
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_generation(
    id: u64,
    handle: u64,
    epoch: u64,
    ctx: usize,
    probe: Option<Probe>,
) -> i32 {
    boundary(|| unsafe { close_generation(id, handle, epoch, None, ctx, probe).map(|_| OK) })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_generation_owned(
    id: u64,
    handle: u64,
    epoch: u64,
    owner: syntra_view_t,
    ctx: usize,
    probe: Option<Probe>,
    retained: *mut u32,
) -> i32 {
    boundary(|| {
        // SAFETY: exact owner view and independent output slot borrowed only during this call.
        let owner = unsafe {
            write(retained, 0)?;
            zeroize::Zeroizing::new(*owner.array::<32>()?)
        };
        let (_, keep) = unsafe { close_generation(id, handle, epoch, Some(&owner), ctx, probe)? };
        // SAFETY: validated writable output lives through the call.
        unsafe { retained.write(u32::from(keep)) };
        Ok(OK)
    })
}

/// Report the number of distinct connection IDs joined and whether the exact
/// terminal origin was excluded. An empty owner view requests an abortive close.
///
/// # Safety
/// A nonempty `owner` is an immutable 32-byte view. `probe` and its cookie must
/// remain valid through this call. `joined` and `retained` must be aligned,
/// writable, exclusive output slots disjoint from each other and the owner bytes.
/// The callback runs without registry locks and must not unwind or access outputs.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_generation_report(
    id: u64,
    handle: u64,
    epoch: u64,
    owner: syntra_view_t,
    ctx: usize,
    probe: Option<Probe>,
    joined: *mut u64,
    retained: *mut u32,
) -> i32 {
    boundary(|| {
        // SAFETY: caller supplies disjoint outputs and a borrowed owner view.
        unsafe {
            write(joined, 0)?;
            write(retained, 0)?;
            let owner = close_report_owner(owner)?;
            let (selected, keep) =
                close_generation(id, handle, epoch, owner.as_deref(), ctx, probe)?;
            joined.write(selected.len() as u64);
            retained.write(u32::from(keep));
        }
        Ok(OK)
    })
}

/// Return the exact connection IDs from the completed generation join, excluding
/// any retained terminal origin.
///
/// # Safety
/// Same owner, probe and exclusive/disjoint output contract as
/// `syntra_sdk_provider_close_generation_report`. Free the returned bytes once
/// with `syntra_free`.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_close_generation_connections(
    id: u64,
    handle: u64,
    epoch: u64,
    owner: syntra_view_t,
    ctx: usize,
    probe: Option<Probe>,
    joined: *mut syntra_bytes_t,
    retained: *mut u32,
) -> i32 {
    boundary(|| {
        // SAFETY: caller supplies disjoint outputs and a borrowed owner view.
        unsafe {
            write(joined, syntra_bytes_t::default())?;
            write(retained, 0)?;
            let owner = close_report_owner(owner)?;
            let (selected, keep) =
                close_generation(id, handle, epoch, owner.as_deref(), ctx, probe)?;
            write_joined_connections(selected, joined)?;
            retained.write(u32::from(keep));
        }
        Ok(OK)
    })
}

// SAFETY: any nonempty view must be readable and immutable for the copy.
unsafe fn close_report_owner(
    owner: syntra_view_t,
) -> AbiResult<Option<zeroize::Zeroizing<[u8; 32]>>> {
    if owner.len == 0 {
        return Ok(None);
    }
    // SAFETY: array validates the exact length; caller provides the live bytes.
    Ok(Some(zeroize::Zeroizing::new(*unsafe { owner.array()? })))
}

/// Transfer a single Rust-owned byte allocation, using the existing byte ABI
/// and deallocator rather than exporting a Rust collection or native u64 array.
/// SAFETY: `out` has already been initialized and is exclusive to the caller.
unsafe fn write_joined_connections(
    selected: HashSet<u64>,
    out: *mut syntra_bytes_t,
) -> AbiResult<()> {
    // The snapshot is bounded by the listener's binding and transport registries.
    let mut bytes = Vec::with_capacity(selected.len() * size_of::<u64>());
    for id in selected {
        bytes.extend_from_slice(&id.to_le_bytes());
    }
    // SAFETY: both fields are aligned writable slots in the validated output.
    unsafe { buffer(bytes, &raw mut (*out).data, &raw mut (*out).len) }
}

unsafe fn close_generation(
    id: u64,
    handle: u64,
    epoch: u64,
    owner: Option<&[u8; 32]>,
    ctx: usize,
    probe: Option<Probe>,
) -> AbiResult<(HashSet<u64>, bool)> {
    if handle == 0 || epoch == 0 {
        return Err(INVALID);
    }
    let probe = probe.ok_or(INVALID)?;
    let (join, retained) = with_provider(id, |p, _, state| {
        let (join, retained) = p.close_generation_owned(handle, epoch, owner)?;
        wake_close_worker(state, &join)?;
        Ok((join, retained))
    })?;
    // SAFETY: the probe and its cookie are borrowed for the call; no locks held.
    unsafe { wait_close(&join, ctx, probe)? };
    Ok((join.selected, retained))
}

fn wake_close_worker(state: &Server, join: &provider::SocketJoin) -> AbiResult<()> {
    if let Some(worker) = &state.worker {
        worker.thread().unpark();
        if worker.thread().id() == thread::current().id() && !join.done() {
            return Err(INCOMPLETE);
        }
    }
    Ok(())
}

/// Selection and fencing have already happened, even if the caller is canceled.
unsafe fn wait_close(join: &provider::SocketJoin, ctx: usize, probe: Probe) -> AbiResult<()> {
    loop {
        let done = join.done();
        // SAFETY: caller-provided probe and cookie, with no locks held.
        match unsafe { probe(ctx) } {
            OK if done => return Ok(()),
            OK => thread::sleep(POLL),
            rc @ (-20 | -21) => return Err(rc),
            _ => return Err(INVALID),
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_add_peer(
    id: u64,
    scope: syntra_view_t,
    server_key_id: u32,
    handle: syntra_view_t,
    epoch: u64,
    authorization_key: syntra_view_t,
    credential: syntra_view_t,
) -> i32 {
    boundary(|| {
        with_gateway(id, |g, _| {
            if credential.len == 0 {
                return Err(INVALID);
            }
            // SAFETY: borrowed immutable views copied and validated before use.
            unsafe {
                g.add(
                    returning_context(scope, handle, epoch, server_key_id)?,
                    authorization_key.nonzero_secret()?,
                    credential.copy(MAX_CREDENTIAL_BYTES)?,
                )
            }
        })
    })
}

unsafe fn handle_id(handle: syntra_view_t) -> AbiResult<u64> {
    // SAFETY: array checks the exact view length before the copy.
    let id = u64::from_be_bytes(*unsafe { handle.array()? });
    if id == 0 {
        return Err(INVALID);
    }
    Ok(id)
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_revoke_peer(id: u64, handle: syntra_view_t) -> i32 {
    boundary(|| {
        with_gateway(id, |g, l| {
            // SAFETY: caller keeps the handle view live throughout this call.
            g.revoke(unsafe { handle_id(handle)? }, &mut l.cleanup_queue())
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_notify_peer(
    id: u64,
    handle: syntra_view_t,
    payload: syntra_view_t,
) -> i32 {
    boundary(|| {
        with_gateway(id, |g, _| {
            // SAFETY: no borrowed input escapes this call. Reserve frame overhead.
            unsafe {
                g.notify(
                    handle_id(handle)?,
                    payload.copy(syntra_core::MAX_FRAME_BYTES - 128)?,
                )
            }
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_dispatch_peer(id: u64, token: u64, peer: *mut u64) -> i32 {
    boundary(|| {
        // SAFETY: independent writable output; no foreign callback under locks.
        unsafe {
            write(peer, 0)?;
        }
        with_gateway(id, |_, l| {
            let q = l.dispatches.lock().map_err(|_| INTERNAL)?;
            let taken = q
                .slots
                .get(&token)
                .filter(|d| d.method.is_none() && !d.cancelled())
                .ok_or(STALE)?;
            unsafe {
                peer.write(taken.peer);
            }
            Ok(OK)
        })
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_complete(
    id: u64,
    token: u64,
    rpc_code: i32,
    result: syntra_view_t,
) -> i32 {
    // SAFETY: forwards the existing borrowed result contract.
    unsafe { sdk_complete(id, token, rpc_code, result, None) }
}

/// Complete a stopped RPC callback with explicitly public failure text.
///
/// # Safety
/// A non-null `public_text.data` must reference `public_text.len` readable,
/// immutable bytes for this call. No pointer is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_complete_status(
    id: u64,
    token: u64,
    rpc_code: i32,
    public_text: syntra_view_t,
) -> i32 {
    // SAFETY: forwards the borrowed text contract, with no success payload.
    unsafe { sdk_complete(id, token, rpc_code, view(&[]), Some(public_text)) }
}

unsafe fn sdk_complete(
    id: u64,
    token: u64,
    rpc_code: i32,
    result: syntra_view_t,
    public_text: Option<syntra_view_t>,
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
        let reply = if rpc_code == 0 && public_text.is_some() {
            internal_reply()
        } else {
            match unsafe { completion(rpc_code, result.data, result.len) } {
                Ok(HandlerOutcome::Error { code, message }) => {
                    // SAFETY: the text view is live for this call; copy checks its
                    // length and nullness before reading. Bad text still completes.
                    let text = public_text
                        .and_then(|v| unsafe { v.copy(syntra_core::MAX_DIAGNOSTIC_BYTES) }.ok())
                        .and_then(|b| String::from_utf8(b).ok())
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control));
                    HandlerOutcome::Error {
                        code,
                        message: text.unwrap_or(message),
                    }
                }
                Err(INVALID) => internal_reply(),
                other => other?,
            }
        };
        let state = lock(&server.state);
        let rc = state.complete(token, reply)?;
        if let Some(worker) = &state.worker {
            worker.thread().unpark();
        }
        Ok(rc)
    })
}

/// Wait for the listener to stop accepting, without requesting stop or joining work.
///
/// # Safety
/// `probe` and `ctx` must be valid for the call. The probe must return promptly
/// and must not unwind across C. Neither value is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_server_wait(id: u64, ctx: usize, probe: Option<Probe>) -> i32 {
    boundary(|| {
        let probe = probe.ok_or(INVALID)?;
        let (exit, retired) = match lock(&SERVERS).get(&id).ok_or(CLOSED)? {
            Ok(server) => (Some(server.listener_exit.clone()), None),
            Err(server) => (None, Some(server.listener_result)),
        };
        loop {
            // SAFETY: borrowed for this call; no registry or owner lock is held.
            match unsafe { probe(ctx) } {
                OK => (),
                rc @ (-20 | -21) => return Err(rc),
                _ => return Err(INVALID),
            }
            if let Some(rc) = retired.or_else(|| exit.as_ref().and_then(listener_result)) {
                return Ok(rc);
            }
            thread::sleep(POLL);
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_server_close(id: u64, ctx: usize, probe: Option<Probe>) -> i32 {
    boundary(|| {
        let server = {
            let mut registry = lock(&SERVERS);
            match registry.get(&id).cloned() {
                None => return Ok(OK),
                Some(Err(server)) => {
                    registry.remove(&id);
                    return Err(server.close_error);
                }
                Some(Ok(server)) => server,
            }
        };
        {
            let mut state = lock(&server.state);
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
                let state = lock(&server.state);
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
    fn server_wait_observes_listener_exit_before_foreign_work_joins() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc::{sync_channel, SyncSender},
        };
        use std::time::Instant;
        use syntra_net::AuthenticatorFactory;
        use syntra_runtime::elapsed::ElapsedClock;

        // Fail from inside the managed accept loop, not from the dispatcher.
        struct Fault {
            inner: Arc<dyn AuthenticatorFactory>,
            armed: Arc<AtomicBool>,
        }
        impl AuthenticatorFactory for Fault {
            fn create(
                &self,
                identity: &VerifiedIdentity,
            ) -> Result<Arc<dyn Authenticator>, AuthError> {
                self.inner.create(identity)
            }
            fn elapsed_clock(&self) -> ElapsedClock {
                assert!(
                    !self.armed.load(Ordering::Acquire),
                    "injected accept loop panic"
                );
                self.inner.elapsed_clock()
            }
        }

        struct Callbacks {
            started: SyncSender<u64>,
            finished: AtomicUsize,
            dropped: AtomicUsize,
        }
        unsafe extern "C" fn start(
            h: usize,
            _: u64,
            token: u64,
            _: syntra_view_t,
            _: syntra_view_t,
        ) -> usize {
            // SAFETY: register transfers the Arc; drop_owner runs after all starts.
            let state = unsafe { &*(h as *const Callbacks) };
            if state.started.try_send(token).is_ok() {
                h
            } else {
                0
            }
        }
        unsafe extern "C" fn finish(h: usize) {
            // SAFETY: cookie points at the same Arc, live through the last finish.
            unsafe { &*(h as *const Callbacks) }
                .finished
                .fetch_add(1, Ordering::Relaxed);
        }
        unsafe extern "C" fn drop_owner(h: usize) {
            // SAFETY: consumes the single Arc count transferred on registration.
            unsafe { Arc::from_raw(h as *const Callbacks) }
                .dropped
                .fetch_add(1, Ordering::Relaxed);
        }
        extern "C" fn canceled(_: usize) -> i32 {
            -20
        }
        unsafe extern "C" fn bounded(ctx: usize) -> i32 {
            // SAFETY: the caller borrows the deadline for this call only.
            if Instant::now() < *unsafe { &*(ctx as *const Instant) } {
                OK
            } else {
                -21
            }
        }

        for failed in [false, true] {
            let (started, receive) = sync_channel(1);
            let events = Arc::new(Callbacks {
                started,
                finished: AtomicUsize::new(0),
                dropped: AtomicUsize::new(0),
            });
            let handle = Arc::into_raw(events.clone());
            let armed = Arc::new(AtomicBool::new(false));
            let (key, pin) = generate_server_key().unwrap();
            let cfg = config(key.expose());
            let (mut id, mut port) = (0, 0);
            // SAFETY: config views live through registration, output slots are
            // distinct, and the Arc count transfers to drop_owner on success.
            let rc = unsafe {
                register(
                    || {
                        syntra_listener_t::bind_fenced_on(
                            &cfg,
                            Carrier::Tcp,
                            |network, mut config| {
                                config.authenticator = Arc::new(Fault {
                                    inner: config.authenticator,
                                    armed: armed.clone(),
                                });
                                network.listen_tcp(config)
                            },
                        )
                    },
                    handle as usize,
                    Some(start),
                    Some(finish),
                    Some(drop_owner),
                    &mut id,
                    &mut port,
                )
            };
            if rc != OK {
                // SAFETY: unsuccessful registration never adopts the count.
                drop(unsafe { Arc::from_raw(handle) });
            }
            assert_eq!(rc, OK);
            let owner = lock(&SERVERS)[&id].clone().unwrap();
            let state = lock(&owner.state);
            let (send, result) = sync_channel(1);
            let waiter = thread::spawn(move || {
                // SAFETY: canceled ignores its context and is valid for the call.
                let rc = unsafe { syntra_sdk_server_wait(id, 0, Some(canceled)) };
                send.send(rc).unwrap();
            });
            let canceled_with_lock_held = result.recv_timeout(Duration::from_secs(3));
            drop(state);
            drop(owner);
            waiter.join().unwrap();
            assert_eq!(
                canceled_with_lock_held.expect("wait must observe cancellation with owner locked"),
                -20
            );

            let address = (std::net::Ipv4Addr::LOCALHOST, port);
            let security = ClientConfig {
                // SAFETY: views still belong to this test's live configuration.
                context: unsafe {
                    returning_context(cfg.scope, cfg.handle, cfg.epoch, cfg.server_key_id)
                }
                .unwrap(),
                authorization_key: Some(Secret32::new([2; 32])),
                server_public_key: pin,
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let client = rt
                .block_on(syntra_net::tcp::connect(
                    address,
                    security,
                    b"test".to_vec(),
                    Default::default(),
                    Default::default(),
                ))
                .unwrap();
            let conn = client.conn.clone();
            let _call = rt.spawn(async move { conn.call(METHOD, vec![], 5000).await });
            let token = receive.recv_timeout(Duration::from_secs(3)).unwrap();

            let expected = if failed {
                armed.store(true, Ordering::Release);
                let _accepted =
                    std::net::TcpStream::connect_timeout(&address.into(), Duration::from_secs(3))
                        .unwrap();
                INTERNAL
            } else {
                assert_eq!(
                    unsafe { syntra_sdk_server_close(id, 0, Some(canceled)) },
                    -20
                );
                OK
            };
            let wait = || {
                let deadline = Instant::now() + Duration::from_secs(3);
                // SAFETY: the probe borrows a live deadline until wait returns.
                unsafe {
                    syntra_sdk_server_wait(id, &deadline as *const Instant as usize, Some(bounded))
                }
            };
            assert_eq!(wait(), expected);
            assert_eq!(wait(), expected);
            assert_eq!(events.dropped.load(Ordering::Relaxed), 0);
            until(|| (events.finished.load(Ordering::Relaxed) == 1).then_some(()));

            // Acknowledge work only now; finish is a cancellation signal, not an ack.
            let rc =
                unsafe { syntra_sdk_complete(id, token, ErrorCode::Cancelled as i32, view(&[])) };
            assert!(matches!(rc, OK | STALE), "ack status {rc}");
            if failed {
                until(|| matches!(lock(&SERVERS).get(&id), Some(Err(_))).then_some(()));
                assert_eq!(wait(), INTERNAL);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            assert_eq!(
                unsafe {
                    syntra_sdk_server_close(id, &deadline as *const Instant as usize, Some(bounded))
                },
                expected
            );
            assert_eq!(events.finished.load(Ordering::Relaxed), 1);
            assert_eq!(events.dropped.load(Ordering::Relaxed), 1);
            assert_eq!(wait(), CLOSED);
            assert_eq!(
                unsafe { syntra_sdk_server_close(id, 0, Some(canceled)) },
                OK
            );
        }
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
        let queue = lock(&owner.state)
            .listener
            .as_ref()
            .unwrap()
            .dispatches
            .clone();
        drop(owner);
        assert_eq!(
            boundary(|| {
                let _guard = lock(&queue);
                panic!("test queue failure");
            }),
            INTERNAL
        );
        until(|| weak.upgrade().is_none().then_some(()));
        assert!(matches!(
            lock(&SERVERS).get(&id),
            Some(Err(RetiredServer {
                close_error: INTERNAL,
                ..
            }))
        ));
        // The dispatcher failed, but the native accept loop stopped normally.
        assert_eq!(unsafe { syntra_sdk_server_wait(id, 0, Some(wait)) }, OK);
        assert_eq!(
            unsafe { syntra_sdk_server_close(id, 0, Some(wait)) },
            INTERNAL
        );
        assert!(!lock(&SERVERS).contains_key(&id));
        assert_eq!(unsafe { syntra_sdk_server_close(id, 0, Some(wait)) }, OK);
    }
}
