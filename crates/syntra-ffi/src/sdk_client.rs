//! Blocking SDK calls over the managed interactive lane. Only the calling
//! thread touches foreign memory or invokes the borrowed context probe.
use super::*;
use std::{
    cell::Cell,
    collections::BTreeMap,
    sync::{Condvar, LazyLock, TryLockError},
    thread,
};
use syntra_runtime::elapsed::ElapsedClock;
use tokio::sync::Semaphore;

const POLL: Duration = Duration::from_millis(5);
const CANCELLED: i32 = -20;
const DEADLINE: i32 = -21;
const NOT_READY: i32 = -22;
type Probe = Option<unsafe extern "C" fn(usize) -> i32>;
thread_local! { static IN_PROBE: Cell<bool> = const { Cell::new(false) }; }
static CONFIG: LazyLock<LaneConfig> = LazyLock::new(LaneConfig::default);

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
}

#[derive(Default)]
struct ClientState {
    lane: Option<AbiResult<LaneClient>>,
    closing: bool,
    active: usize,
    drains: Vec<CallOperation>,
    failed: bool,
    worker: Option<thread::JoinHandle<i32>>,
    terminal: Option<i32>,
}

impl ClientState {
    fn live(&self) -> AbiResult<Option<&LaneClient>> {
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

    fn status(&self) -> AbiResult<LifecycleStatus> {
        let s = self.state.lock().map_err(|_| INTERNAL)?;
        Ok(s.live()?
            .map(|c| c.status(Lane::Interactive))
            .unwrap_or(LifecycleStatus::Starting))
    }

    fn close(&self) {
        // Poison fences new admission, but cannot prevent shutdown or Drop
        // from retiring a lease. No foreign code runs under this lock.
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.closing {
            s.closing = true;
            self.wake.notify_one();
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
    fn run(&self, p: Provision) -> AbiResult<i32> {
        let lane = LaneClient::tcp_zeroizing(p.address, CONFIG.clone(), move || Ok(p.inputs()))
            .map_err(admission);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closing {
            if let Ok(c) = &lane {
                c.stop();
            }
        }
        s.lane = Some(lane);
        loop {
            let mut failed = false;
            s.drains.retain_mut(|op| match op.try_take() {
                None => true,
                Some(result) => {
                    failed |= result.is_err();
                    false
                }
            });
            s.failed |= failed;
            if s.closing && s.active == 0 && s.drains.is_empty() {
                break;
            }
            s = if s.drains.is_empty() {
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
    op: Option<CallOperation>,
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
    boundary(|| {
        // SAFETY: disjoint writable output; provisioning views live until return.
        let p = unsafe {
            write(id, 0)?;
            Provision::copy(c.as_ref().ok_or(INVALID)?)?
        };
        let ip = p.address.ip().to_canonical();
        if p.credential.is_empty() || ip.is_multicast() || ip.is_unspecified() {
            return Err(INVALID);
        }
        let key = fresh()?;
        let owner = Arc::new(Owner {
            state: Mutex::default(),
            wake: Condvar::new(),
            preparing: Semaphore::new(LIMIT),
        });
        let worker = owner.clone();
        let mut registry = CLIENTS.lock().map_err(|_| INTERNAL)?;
        let handle = thread::Builder::new()
            .name("syntra-sdk-client".into())
            .spawn(move || {
                let rc = boundary(|| worker.run(p));
                if rc != OK {
                    worker
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .failed = true;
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
        owner.state.lock().unwrap_or_else(|e| e.into_inner()).worker = Some(handle);
        registry.insert(key, owner);
        // SAFETY: checked before starting the worker.
        unsafe { id.write(key) };
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_status(id: u64, out: *mut syntra_lane_status_t) -> i32 {
    boundary(|| unsafe {
        write(out, Default::default())?;
        out.write(lookup(id)?.status()?.into());
        Ok(OK)
    })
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
            let status = owner.status()?;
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
            let payload = payload.copy(MAX_FRAME_BYTES)?;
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
            active.op = Some(
                c.call_interactive_until(method, payload, deadline)
                    .map_err(|e| match e {
                        syntra_net::Error::Timeout => DEADLINE,
                        _ => admission(e.into()),
                    })?,
            );
        }
        loop {
            check(ctx, probe)?;
            if let Some(r) = active.op.as_mut().ok_or(INTERNAL)?.try_take() {
                active.op = None; // consumed even on a native worker failure
                let reply = r
                    .map_err(|_| {
                        owner.state.lock().unwrap_or_else(|e| e.into_inner()).failed = true;
                        INTERNAL
                    })?
                    .map(Reply::from)
                    .unwrap_or_else(Reply::from)
                    .export()?;
                code.write(reply.grpc_code);
                result.write(reply.data);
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
