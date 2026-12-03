//! Blocking SDK calls over managed lanes. Only the calling
//! thread touches foreign memory or invokes the borrowed context probe.
use super::*;
use std::{
    cell::Cell,
    collections::BTreeMap,
    sync::{Condvar, LazyLock, TryLockError},
    thread,
};
use syntra_runtime::elapsed::ElapsedClock;
use syntra_runtime::initiator::NotificationEvent;
use tokio::sync::Semaphore;
#[path = "sdk_client_controls.rs"]
mod controls;

const POLL: Duration = Duration::from_millis(5);
const CANCELLED: i32 = -20;
const DEADLINE: i32 = -21;
const NOT_READY: i32 = -22;
type Probe = Option<unsafe extern "C" fn(usize) -> i32>;
thread_local! { static IN_PROBE: Cell<bool> = const { Cell::new(false) }; }
static CONFIG: LazyLock<LaneConfig> = LazyLock::new(LaneConfig::default);

#[path = "sdk_recovery_client.rs"]
mod recovery_client;
use recovery_client::RecoverySetup;
#[path = "sdk_routes.rs"]
mod routes;
use routes::{open_tcp, Hello, TcpPath, TcpTarget};

fn budget(timeout_ms: u32) -> Duration {
    if timeout_ms == 0 {
        CONFIG.runtime.default_timeout
    } else {
        Duration::from_millis(timeout_ms.into())
    }
    .min(CONFIG.runtime.max_rpc_timeout)
}

unsafe fn check(ctx: usize, probe: Probe) -> AbiResult<()> {
    // SAFETY: caller supplies a live, non-unwinding callback and cookie for
    // this invocation. Never call foreign code with an admission lock held.
    let probe = probe.ok_or(INVALID)?;
    let code = IN_PROBE.with(|flag| {
        let was = flag.replace(true);
        let code = unsafe { probe(ctx) };
        flag.set(was);
        code
    });
    match code {
        OK => Ok(()),
        code @ (CANCELLED | DEADLINE) => Err(code),
        _ => Err(INVALID),
    }
}

static CLIENTS: Mutex<BTreeMap<u64, Arc<Owner>>> = Mutex::new(BTreeMap::new());

fn lookup(id: u64) -> AbiResult<Arc<Owner>> {
    CLIENTS
        .lock()
        .map_err(|_| INTERNAL)?
        .get(&id)
        .cloned()
        .ok_or(CLOSED)
}

struct Owner {
    state: Mutex<ClientState>,
    wake: Condvar,
    // Bound copied inputs while the final foreign probe runs outside our locks.
    preparing: Semaphore,
    reader: Semaphore,
}

#[derive(Default)]
struct ClientState {
    lane: Option<AbiResult<Arc<LaneClient>>>,
    recovery_configured: bool,
    closing: bool,
    active: usize,
    drains: Vec<Job>,
    transfers: BTreeMap<u64, transfer::Worker>,
    failed: bool,
    worker: Option<thread::JoinHandle<i32>>,
    terminal: Option<i32>,
}

impl ClientState {
    fn live(&self) -> AbiResult<Option<&Arc<LaneClient>>> {
        if self.closing {
            return Err(CLOSED);
        }
        if self.failed {
            return Err(INTERNAL);
        }
        self.lane
            .as_ref()
            .map(Result::as_ref)
            .transpose()
            .map_err(|e| *e)
    }
}

impl Owner {
    fn enter(&self) -> AbiResult<Active<'_>> {
        let mut s = self.state.lock().map_err(|_| INTERNAL)?;
        s.live()?;
        s.active = s.active.checked_add(1).ok_or(BUSY)?;
        Ok(Active {
            owner: self,
            op: None,
        })
    }

    fn status(&self, lane: Lane) -> AbiResult<LifecycleStatus> {
        let s = self.state.lock().map_err(|_| INTERNAL)?;
        Ok(s.live()?
            .map(|c| c.status(lane))
            .unwrap_or(LifecycleStatus::Starting))
    }

    fn close(&self) {
        // Poison fences new admission, but cannot prevent shutdown or Drop
        // from retiring a lease. No foreign code runs under this lock.
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.closing {
            s.closing = true;
            self.wake.notify_one();
            for worker in s.transfers.values() {
                worker.cancel();
            }
            if let Some(Ok(c)) = &s.lane {
                c.stop();
            }
        }
    }

    fn joined(&self) -> Option<i32> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(code) = s.terminal {
            return Some(code);
        }
        if !s.worker.as_ref()?.is_finished() {
            return None;
        }
        let code = s.worker.take()?.join().unwrap_or(INTERNAL);
        s.terminal = Some(code);
        Some(code)
    }

    // One worker is reserved *before* publishing the ID. Cancellation/close
    // cannot require another OS thread or fail for lack of a worker slot.
    fn run(&self, open: impl FnOnce() -> Result<LaneClient, LaneError>) -> AbiResult<i32> {
        let lane = open().map(Arc::new).map_err(admission);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closing {
            if let Ok(c) = &lane {
                c.stop();
            }
        }
        s.lane = Some(lane);
        loop {
            let mut failed = false;
            s.drains.retain_mut(|op| match op.take() {
                None => true,
                Some(result) => {
                    failed |= result.is_err();
                    false
                }
            });
            if s.closing {
                s.transfers.retain(|_, worker| match worker.joined() {
                    None => true,
                    Some(result) => {
                        failed |= result.is_err();
                        false
                    }
                });
            }
            s.failed |= failed;
            let pending = !s.drains.is_empty() || (s.closing && !s.transfers.is_empty());
            if s.closing && s.active == 0 && !pending {
                break;
            }
            s = if !pending {
                self.wake.wait(s).unwrap_or_else(|e| e.into_inner())
            } else {
                self.wake
                    .wait_timeout(s, POLL)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            };
        }
        let failed = s.failed || self.state.is_poisoned();
        let client = s.lane.take().ok_or(INTERNAL)?.map_err(|_| INTERNAL)?;
        drop(s);
        loop {
            let report = client.shutdown(Duration::from_secs(1));
            if report.complete {
                return if failed || report.failed_supervisors != 0 || report.pending_operations != 0
                {
                    Err(INTERNAL)
                } else {
                    Ok(OK)
                };
            }
        }
    }
}

// The native operation itself holds the lane slot and byte credit until
// try_take succeeds. Moving it into drains cannot increase admitted work.
struct Active<'a> {
    owner: &'a Owner,
    op: Option<Job>,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut s = self.owner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(op) = self.op.take() {
            s.drains.push(op);
        }
        s.active -= 1;
        self.owner.wake.notify_one();
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open(c: *const syntra_managed_config_t, id: *mut u64) -> i32 {
    unsafe {
        open_tcp(
            c,
            TcpTarget::Direct,
            id,
            Some(Mode::Returning),
            Hello::Provided,
            || Ok(None),
        )
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_bootstrap(
    c: *const syntra_managed_config_t,
    id: *mut u64,
) -> i32 {
    unsafe {
        open_tcp(
            c,
            TcpTarget::Direct,
            id,
            Some(Mode::Bootstrap),
            Hello::Provided,
            || Ok(None),
        )
    }
}

/// Start a Returning client over development-only loopback WS.
///
/// # Safety
/// Config and its counted views remain live and immutable for the call. `id`
/// is aligned, independently writable, and neither pointer is retained.
#[cfg(feature = "go-wss")]
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_ws(
    config: *const syntra_managed_config_t,
    id: *mut u64,
) -> i32 {
    // SAFETY: all input views live through the call and the output is disjoint.
    unsafe {
        register_client(config, id, Mode::Returning, Carrier::WebSocket, |p| {
            if !p.address.ip().is_loopback() {
                return Err(INVALID);
            }
            Ok(|p: Provision| {
                LaneClient::ws_zeroizing(p.address, CONFIG.clone(), move || Ok(p.inputs()))
            })
        })
    }
}

/// # Safety
/// Config, server name and the `root_count` root views remain live and immutable
/// for the call. `id` is independently writable. No foreign memory is retained.
#[cfg(feature = "go-wss")]
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_wss(
    config: *const syntra_managed_config_t,
    server_name: syntra_view_t,
    roots: *const syntra_view_t,
    root_count: usize,
    id: *mut u64,
) -> i32 {
    // SAFETY: the caller supplies the counted views; only the Rust TLS config enters the worker.
    unsafe {
        register_client(config, id, Mode::Returning, Carrier::SecureWebSocket, |p| {
            let authority = wss::authority(server_name, p.address.port())?;
            let tls = wss::client(roots, root_count)?;
            Ok(move |p: Provision| {
                LaneClient::wss_zeroizing(p.address, authority, tls, CONFIG.clone(), move || {
                    Ok(p.inputs())
                })
            })
        })
    }
}

#[cfg(feature = "go-wss")]
unsafe fn register_client<F>(
    c: *const syntra_managed_config_t,
    id: *mut u64,
    mode: Mode,
    carrier: Carrier,
    prepare: impl FnOnce(&Provision) -> AbiResult<F>,
) -> i32
where
    F: FnOnce(Provision) -> Result<LaneClient, LaneError> + Send + 'static,
{
    // SAFETY: disjoint writable output; provisioning views live until return.
    unsafe {
        register(id, || {
            let p = Provision::copy_on(c.as_ref().ok_or(INVALID)?, mode, carrier)?;
            if p.trust.credential.is_empty() {
                return Err(INVALID);
            }
            let dial = prepare(&p)?;
            Ok((None, move |_| dial(p)))
        })
    }
}

/// Complete all foreign input copying before publishing an owner or adopting a callback.
unsafe fn register<F>(
    id: *mut u64,
    prepare: impl FnOnce() -> AbiResult<(Option<RecoverySetup>, F)>,
) -> i32
where
    F: FnOnce(Option<RecoverySetup>) -> Result<LaneClient, LaneError> + Send + 'static,
{
    boundary(|| {
        // SAFETY: caller supplies the exclusive output location.
        unsafe { write(id, 0)? };
        let (mut recovery, open) = prepare()?;
        let key = fresh()?;
        let owner = Arc::new(Owner {
            state: Mutex::new(ClientState {
                recovery_configured: recovery.is_some(),
                ..ClientState::default()
            }),
            wake: Condvar::new(),
            preparing: Semaphore::new(LIMIT),
            reader: Semaphore::new(1),
        });
        let worker = owner.clone();
        let mut registry = CLIENTS.lock().map_err(|_| INTERNAL)?;
        let recovery_owner = recovery.as_ref().map(RecoverySetup::owner);
        let recovery_joiner = recovery.as_mut().and_then(RecoverySetup::joiner);
        let handle = thread::Builder::new()
            .name("syntra-sdk-client".into())
            .spawn(move || {
                // Wait for successful publication before the bridge can invoke Go.
                // On a spawn failure it never takes ownership of the cookie.
                drop(CLIENTS.lock().unwrap_or_else(|e| e.into_inner()));
                let mut rc = boundary(|| worker.run(|| open(recovery)));
                if rc != OK {
                    let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.failed = true;
                    // A caught worker panic may leave the lane in state. Fence
                    // its callbacks before waiting for their release receipt.
                    if recovery_joiner.is_some() {
                        let lane = state.lane.take();
                        drop(state);
                        if let Some(Ok(lane)) = lane {
                            lane.stop();
                        }
                    }
                }
                if recovery_joiner.is_some_and(|j| j.recv().is_err()) {
                    rc = INTERNAL;
                }
                // Existing waiters join this result. A later close on an absent
                // ID means only "nothing left to close", not prior success.
                CLIENTS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                rc
            })
            .map_err(|_| INTERNAL)?;
        if let Some(recovery) = recovery_owner {
            recovery.adopt();
        }
        owner.state.lock().unwrap_or_else(|e| e.into_inner()).worker = Some(handle);
        registry.insert(key, owner);
        // SAFETY: checked before starting the worker.
        unsafe { id.write(key) };
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_status(id: u64, out: *mut syntra_lane_status_t) -> i32 {
    // SAFETY: same exclusive status output contract.
    unsafe { controls::syntra_sdk_lane_status(id, 1, out) }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_ready(
    id: u64,
    ctx: usize,
    probe: Probe,
    out: *mut syntra_lane_status_t,
) -> i32 {
    boundary(|| unsafe {
        write(out, Default::default())?;
        let owner = lookup(id)?;
        let _active = owner.enter()?;
        loop {
            check(ctx, probe)?;
            let status = owner.status(Lane::Interactive)?;
            use LifecycleStatus::*;
            let rc = match status {
                CoreReady(_) | RecoveryNegotiated(_) => OK,
                Blocked(_) | Exhausted { .. } => NOT_READY,
                Starting | Connecting { .. } | Backoff { .. } | Paused | Offline => {
                    thread::sleep(POLL);
                    continue;
                }
                Stopping | Stopped | ShutdownIncomplete | Retired(_) => CLOSED,
            };
            out.write(status.into());
            return Ok(rc);
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_call(
    id: u64,
    method: syntra_view_t,
    payload: syntra_view_t,
    timeout_ms: u32,
    ctx: usize,
    probe: Probe,
    code: *mut i32,
    result: *mut syntra_bytes_t,
) -> i32 {
    // SAFETY: forwards the same borrowed inputs and exclusive outputs.
    unsafe {
        sdk_call(
            Lane::Interactive,
            id,
            method,
            payload,
            timeout_ms,
            ctx,
            probe,
            code,
            result,
        )
    }
}

/// Same memory/probe contract as the two SDK call entry points.
#[allow(clippy::too_many_arguments)]
unsafe fn sdk_call(
    lane: Lane,
    id: u64,
    method: syntra_view_t,
    payload: syntra_view_t,
    timeout_ms: u32,
    ctx: usize,
    probe: Probe,
    code: *mut i32,
    result: *mut syntra_bytes_t,
) -> i32 {
    boundary(|| unsafe {
        // SAFETY: outputs are independently writable. No pointer or callback
        // enters a job; only owned, bounded inputs reach the encrypted lane.
        let deadline = ElapsedClock::new().deadline_after(budget(timeout_ms));
        write(code, 0)?;
        write(result, Default::default())?;
        let deadline = deadline.map_err(|_| DEADLINE)?;
        let owner = lookup(id)?;
        let mut active = owner.enter()?;
        check(ctx, probe)?;
        {
            deadline.check().map_err(|_| DEADLINE)?;
            let _staging = owner.preparing.try_acquire().map_err(|_| BUSY)?;
            let method = String::from_utf8(method.copy(512)?).map_err(|_| INVALID)?;
            syntra_core::validate_method(&method).map_err(|_| INVALID)?;
            if payload.len > MAX_FRAME_BYTES || (payload.len > 0 && payload.data.is_null()) {
                return Err(INVALID);
            }
            let interactive_payload = if lane == Lane::Interactive {
                Some(payload.copy(MAX_FRAME_BYTES)?)
            } else {
                None
            };
            // Recheck after copying; never wait for the admission lock with a
            // stale probe result. Cancellation racing submission is advisory.
            let s = loop {
                check(ctx, probe)?;
                deadline.check().map_err(|_| DEADLINE)?;
                match owner.state.try_lock() {
                    Ok(s) => break s,
                    Err(TryLockError::Poisoned(_)) => return Err(INTERNAL),
                    Err(TryLockError::WouldBlock) => thread::sleep(POLL),
                }
            };
            let c = s.live()?.ok_or(EMPTY)?;
            active.op = Some(if let Some(payload) = interactive_payload {
                let op = c
                    .call_interactive_until(method, payload, deadline)
                    .map_err(|e| match e {
                        syntra_net::Error::Timeout => DEADLINE,
                        _ => admission(e.into()),
                    })?;
                Job::Call(op, false)
            } else {
                bulk_call(c, &method, payload, || {
                    // Charge reservation and copying to the original budget.
                    // Round down; zero would select the native default.
                    let left = deadline.remaining().map_err(|_| DEADLINE)?.as_millis();
                    let ms = u32::try_from(left).unwrap_or(u32::MAX);
                    if ms == 0 {
                        return Err(DEADLINE);
                    }
                    Ok(ms)
                })?
            });
        }
        loop {
            check(ctx, probe)?;
            if let Some(r) = active.op.as_mut().ok_or(INTERNAL)?.take() {
                active.op = None; // consumed even on a native worker failure
                let reply = r
                    .map_err(|_| {
                        owner.state.lock().unwrap_or_else(|e| e.into_inner()).failed = true;
                        INTERNAL
                    })?
                    .export()?;
                code.write(reply.grpc_code);
                result.write(reply.data);
                return Ok(OK);
            }
            thread::sleep(POLL);
        }
    })
}

/// Compatibility entry point: `has_data` alone does not distinguish loss from closure.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_next_notification(
    id: u64,
    ctx: usize,
    probe: Probe,
    out: *mut syntra_managed_result_t,
) -> i32 {
    let mut kind = 0;
    // SAFETY: same caller contract; the extra output is local and disjoint.
    unsafe { syntra_sdk_observe_notification(id, ctx, probe, out, &mut kind) }
}

const NOTIFICATION_PAYLOAD: u32 = 1;
const NOTIFICATION_LOSS: u32 = 2;
const NOTIFICATION_CLOSED: u32 = 3;

fn notification_reply(
    read: GenerationValue<syntra_net::client::NotificationObservation>,
) -> (u32, Reply) {
    let kind = match read.value.0 {
        NotificationEvent::Payload(_) => NOTIFICATION_PAYLOAD,
        NotificationEvent::Loss => NOTIFICATION_LOSS,
        NotificationEvent::Closed => NOTIFICATION_CLOSED,
    };
    (
        kind,
        Reply::from(GenerationValue::<Notification>::from(read)),
    )
}

/// Read one generation-fenced event, retaining its wake reason even without payload bytes.
///
/// # Safety
/// `out` and `kind` must be disjoint, aligned, writable outputs. The callback
/// and cookie must remain valid until return; release exported bytes with `syntra_free`.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_observe_notification(
    id: u64,
    ctx: usize,
    probe: Probe,
    out: *mut syntra_managed_result_t,
    kind: *mut u32,
) -> i32 {
    boundary(|| unsafe {
        // SAFETY: outputs are exclusive; the probe and cookie are borrowed on this thread only.
        write(out, Default::default())?;
        write(kind, 0)?;
        let owner = lookup(id)?;
        let _active = owner.enter()?;
        let _reader = owner.reader.try_acquire().map_err(|_| BUSY)?;
        let mut job = loop {
            check(ctx, probe)?;
            match owner.state.try_lock() {
                Ok(s) => {
                    break s
                        .live()?
                        .ok_or(EMPTY)?
                        .next_notification()
                        .map_err(admission)?;
                }
                Err(TryLockError::Poisoned(_)) => return Err(INTERNAL),
                Err(TryLockError::WouldBlock) => thread::sleep(POLL),
            }
        };
        // A pending read has no background worker. Drop it on cancellation,
        // before releasing the reader slot, rather than consuming a later notice.
        loop {
            check(ctx, probe)?;
            if let Some(read) = job.try_take_observation() {
                let (event, reply) = match read.map_err(|_| INTERNAL)? {
                    Ok(read) => notification_reply(read),
                    Err(e) => (0, Reply::from(e)),
                };
                out.write(reply.export()?);
                kind.write(event);
                return Ok(OK);
            }
            thread::sleep(POLL);
        }
    })
}

#[no_mangle]
/// A close from any SDK client probe on this thread signals shutdown but
/// returns INCOMPLETE rather than joining (or recursively invoking a probe).
/// Join from outside the callback. An already-absent ID has nothing to close.
pub unsafe extern "C" fn syntra_sdk_client_close(id: u64, ctx: usize, probe: Probe) -> i32 {
    boundary(|| {
        let owner = match lookup(id) {
            Ok(owner) => owner,
            Err(CLOSED) => return Ok(OK),
            Err(e) => return Err(e),
        };
        owner.close();
        if IN_PROBE.get() {
            return Ok(INCOMPLETE);
        }
        loop {
            // SAFETY: borrow ends when this waiter leaves, not when cleanup ends.
            unsafe { check(ctx, probe)? };
            if let Some(rc) = owner.joined() {
                return Ok(rc);
            }
            thread::sleep(POLL);
        }
    })
}

#[cfg(test)]
#[path = "sdk_client_tests.rs"]
mod tests;
