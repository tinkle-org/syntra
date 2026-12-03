//! Bounded Go source reads for the existing protected recovery service.
use super::*;
use crate::production::{BUSY, CLOSED};
use std::sync::mpsc;
use syntra_runtime::elapsed::{ElapsedClock, ElapsedFailure};
use syntra_runtime::recovery::wire::{
    AuthorizationHook, PageBudget, ProviderError, ProviderPage, ProviderSnapshot, ProviderStream,
    RecoveryLimits, RecoveryService, RecoverySource, StoredBatch,
};
use tokio::sync::Semaphore;

const JOBS: usize = 4;
const WAIT_MS: u32 = 200;
const MAX_PAGE: usize = 262_144;
const MAX_POSITION: usize = 4096;
const MAX_OUTPUT: usize = MAX_PAGE + 2 * MAX_POSITION + 64 * 20 + 16;

#[repr(C)]
pub struct syntra_sdk_host_recovery_request_t {
    operation: u32,
    hook: u32,
    wait_ms: u32,
    server_key_id: u32,
    max_batches: u32,
    max_entry_total_bytes: u32,
    max_entry_bytes: u32,
    index: u32,
    snapshot_pages: u32,
    snapshot_page_bytes: u32,
    connection: u64,
    handle: u64,
    epoch: u64,
    generation: u64,
    scope: syntra_view_t,
    principal: syntra_view_t,
    identity: syntra_view_t,
    boundary: syntra_view_t,
    checkpoint: syntra_view_t,
    marker: syntra_view_t,
    snapshot_key: syntra_view_t,
    snapshot_boundary: syntra_view_t,
    peer: provider::syntra_provider_peer_t,
}

#[repr(C)]
pub struct syntra_sdk_host_recovery_result_t {
    generation: u64,
    pages: u32,
    page_bytes: u32,
    data: *mut u8,
    capacity: usize,
    used: usize,
}

pub(in crate::production::managed::listener) type Callback = unsafe extern "C" fn(
    usize,
    syntra_sdk_host_recovery_request_t,
    *mut syntra_sdk_host_recovery_result_t,
) -> i32;

pub(in crate::production::managed::listener) struct Bridge {
    handlers: usize,
    callback: Callback,
    slots: Arc<Semaphore>,
    publication: Arc<Semaphore>,
    clock: ElapsedClock,
}

impl Bridge {
    pub(in crate::production::managed::listener) fn new(
        handlers: usize,
        callback: Callback,
    ) -> AbiResult<Arc<Self>> {
        if handlers == 0 {
            return Err(INVALID);
        }
        Ok(Arc::new(Self {
            handlers,
            callback,
            slots: Arc::new(Semaphore::new(JOBS)),
            publication: Arc::new(Semaphore::new(1)),
            clock: ElapsedClock::new(),
        }))
    }

    pub(in crate::production::managed::listener) fn service(
        self: &Arc<Self>,
    ) -> Result<Arc<RecoveryService>, ProviderError> {
        RecoveryService::new(
            Arc::new(Source {
                bridge: self.clone(),
                binding: None,
            }),
            RecoveryLimits {
                max_connections: LIMIT,
                max_connections_per_principal: 4,
                ..crate::production::recovery::limits()
            },
        )
    }

    pub(in crate::production::managed::listener) fn close(&self) -> bool {
        self.slots.close();
        self.publication.close();
        self.slots.available_permits() != JOBS || self.publication.available_permits() != 1
    }
}

pub(in crate::production::managed::listener) struct Source {
    bridge: Arc<Bridge>,
    binding: Option<Arc<provider::Binding>>,
}

struct Input<'a> {
    op: u32,
    hook: u32,
    identity: &'a [u8],
    generation: u64,
    boundary: &'a [u8],
    checkpoint: &'a [u8],
    marker: &'a [u8],
    snapshot: Option<&'a ProviderSnapshot>,
    index: u32,
    budget: Option<PageBudget>,
    capacity: usize,
}

impl<'a> Input<'a> {
    fn new(op: u32, identity: &'a [u8], capacity: usize) -> Self {
        Self {
            op,
            hook: 0,
            identity,
            generation: 0,
            boundary: &[],
            checkpoint: &[],
            marker: &[],
            snapshot: None,
            index: 0,
            budget: None,
            capacity,
        }
    }
    fn stream(op: u32, s: &'a ProviderStream, capacity: usize) -> Self {
        Self {
            generation: s.generation(),
            boundary: s.boundary(),
            ..Self::new(op, s.identity(), capacity)
        }
    }
}

struct Output {
    generation: u64,
    pages: u32,
    page_bytes: u32,
    data: Vec<u8>,
}

impl Source {
    pub(in crate::production::managed::listener) fn new(
        bridge: Arc<Bridge>,
        binding: Arc<provider::Binding>,
    ) -> Self {
        Self {
            bridge,
            binding: Some(binding),
        }
    }

    fn call(&self, principal: &Principal, job: Input<'_>) -> Result<Output, ProviderError> {
        let bridge = &self.bridge;
        let binding = self.binding.as_ref().ok_or(ProviderError::Unavailable)?;
        if binding.stopped() || bridge.slots.is_closed() {
            return Err(ProviderError::Unavailable);
        }
        if binding.recovery_caller().2 != Some(principal) {
            return Err(ProviderError::Unauthenticated);
        }
        let slot = bridge
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ProviderError::ResourceExhausted)?;
        let worker_binding = binding.clone(); // held beyond timeout, including generation close
        let worker_bridge = bridge.clone();
        let deadline = bridge
            .clock
            .deadline_after(Duration::from_millis(WAIT_MS.into()))
            .map_err(expiry)?;
        let worker_deadline = deadline.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let (op, hook, index, generation, capacity, budget) = (
            job.op,
            job.hook,
            job.index,
            job.generation,
            job.capacity,
            job.budget,
        );
        let (identity, boundary, checkpoint, marker) = (
            job.identity.to_vec(),
            job.boundary.to_vec(),
            job.checkpoint.to_vec(),
            job.marker.to_vec(),
        );
        let snapshot = job.snapshot.cloned();
        let (callback, handlers) = (bridge.callback, bridge.handlers);
        // No Go function runs on a Tokio worker. Detached work remains charged
        // until its actual return, not merely until the bounded receipt wait ends.
        thread::Builder::new()
            .name("syntra-recovery-source".into())
            .spawn(move || {
                let _slot = slot;
                let (selector, connection, Some(bound)) = worker_binding.recovery_caller() else {
                    return;
                };
                let Ok(left) = worker_deadline.remaining() else {
                    return;
                };
                if worker_binding.stopped() || worker_bridge.slots.is_closed() {
                    return;
                }
                let request = syntra_sdk_host_recovery_request_t {
                    operation: op,
                    hook,
                    wait_ms: left.as_millis().max(1) as u32,
                    server_key_id: selector.server_key_id,
                    max_batches: budget.map_or(0, |b| b.max_batches as u32),
                    max_entry_total_bytes: budget.map_or(0, |b| b.max_entry_total_bytes as u32),
                    max_entry_bytes: budget.map_or(0, |b| b.max_entry_bytes as u32),
                    index,
                    snapshot_pages: snapshot.as_ref().map_or(0, ProviderSnapshot::total_pages),
                    snapshot_page_bytes: snapshot.as_ref().map_or(0, |s| s.page_bytes_max() as u32),
                    connection,
                    handle: u64::from_be_bytes(selector.handle),
                    epoch: selector.epoch,
                    generation,
                    scope: view(&selector.scope),
                    principal: view(bound.subject.as_bytes()),
                    identity: view(&identity),
                    boundary: view(&boundary),
                    checkpoint: view(&checkpoint),
                    marker: view(&marker),
                    snapshot_key: view(snapshot.as_ref().map_or(&[], ProviderSnapshot::key)),
                    snapshot_boundary: view(
                        snapshot.as_ref().map_or(&[], ProviderSnapshot::boundary),
                    ),
                    peer: worker_binding.peer_info(),
                };
                let mut data = vec![0; capacity];
                let mut output = syntra_sdk_host_recovery_result_t {
                    generation: 0,
                    pages: 0,
                    page_bytes: 0,
                    data: if data.is_empty() {
                        ptr::null_mut()
                    } else {
                        data.as_mut_ptr()
                    },
                    capacity,
                    used: 0,
                };
                // SAFETY: valid adopted Go cookie while the charged slot exists.
                // Typed input and exclusive bounded output are live until return.
                let code = unsafe { callback(handlers, request, &mut output) };
                let result = if code != 0 {
                    Err(from_code(code))
                } else if output.used > capacity {
                    Err(ProviderError::Internal)
                } else {
                    data.truncate(output.used);
                    Ok(Output {
                        generation: output.generation,
                        pages: output.pages,
                        page_bytes: output.page_bytes,
                        data,
                    })
                };
                let _ = tx.send(result);
            })
            .map_err(|_| ProviderError::ResourceExhausted)?;

        // RecoverySource is synchronous, including the final egress fence.
        // Yield the managed multi-thread runtime's executor during this bounded
        // wait. Outside Tokio (application-driven publication) wait directly.
        let wait = || loop {
            if binding.stopped() || bridge.slots.is_closed() {
                return Err(ProviderError::Unavailable);
            }
            let left = deadline.remaining().map_err(expiry)?;
            match rx.recv_timeout(left.min(POLL)) {
                Ok(_) if binding.stopped() || bridge.slots.is_closed() => {
                    return Err(ProviderError::Unavailable)
                }
                Ok(r) => {
                    deadline.check().map_err(expiry)?;
                    return r;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ProviderError::Unavailable)
                }
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(wait)
        } else {
            wait()
        }
    }
}

fn expiry(e: ElapsedFailure) -> ProviderError {
    match e {
        ElapsedFailure::Deadline => ProviderError::DeadlineExceeded,
        ElapsedFailure::ContinuityLost => ProviderError::Unavailable,
    }
}

const fn code(e: ProviderError) -> i32 {
    match e {
        ProviderError::Unimplemented => 1,
        ProviderError::InvalidArgument => 2,
        ProviderError::FailedPrecondition => 3,
        ProviderError::PermissionDenied => 4,
        ProviderError::Unauthenticated => 5,
        ProviderError::ResourceExhausted => 6,
        ProviderError::ProviderRetentionMiss => 7,
        ProviderError::DeadlineExceeded => 8,
        ProviderError::Unavailable => 9,
        ProviderError::Internal => 10,
    }
}

fn from_code(n: i32) -> ProviderError {
    match n {
        1 => ProviderError::Unimplemented,
        2 => ProviderError::InvalidArgument,
        3 => ProviderError::FailedPrecondition,
        4 => ProviderError::PermissionDenied,
        5 => ProviderError::Unauthenticated,
        6 => ProviderError::ResourceExhausted,
        7 => ProviderError::ProviderRetentionMiss,
        8 => ProviderError::DeadlineExceeded,
        9 => ProviderError::Unavailable,
        _ => ProviderError::Internal,
    }
}

fn field(input: &mut &[u8], max: usize) -> Result<Vec<u8>, ProviderError> {
    let n = number::<4>(input).map(u32::from_be_bytes)? as usize;
    if n > max {
        return Err(ProviderError::Internal);
    }
    let (field, rest) = input.split_at_checked(n).ok_or(ProviderError::Internal)?;
    *input = rest;
    Ok(field.to_vec())
}

fn number<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], ProviderError> {
    let (number, rest) = input.split_first_chunk().ok_or(ProviderError::Internal)?;
    *input = rest;
    Ok(*number)
}

fn consumed(input: &[u8]) -> Result<(), ProviderError> {
    if input.is_empty() {
        Ok(())
    } else {
        Err(ProviderError::Internal)
    }
}

impl RecoverySource for Source {
    fn authorize(
        &self,
        p: &Principal,
        selector: &[u8],
        hook: AuthorizationHook,
    ) -> Result<(), ProviderError> {
        let hook = match hook {
            AuthorizationHook::Subscribe => 1,
            AuthorizationHook::Replay => 2,
            AuthorizationHook::CatchUp => 3,
            AuthorizationHook::Confirm => 4,
            AuthorizationHook::SnapshotOffer => 5,
            AuthorizationHook::SnapshotFetch => 6,
            AuthorizationHook::SnapshotConfirm => 7,
            AuthorizationHook::Unsubscribe => 8,
            AuthorizationHook::Emit => 9,
        };
        self.call(
            p,
            Input {
                hook,
                ..Input::new(1, selector, 0)
            },
        )
        .map(|_| ())
    }
    fn capture(&self, p: &Principal, selector: &[u8]) -> Result<ProviderStream, ProviderError> {
        let out = self.call(p, Input::new(2, selector, 1024 + MAX_POSITION + 8))?;
        let mut data = out.data.as_slice();
        let stream = ProviderStream::new(
            field(&mut data, 1024)?,
            out.generation,
            field(&mut data, MAX_POSITION)?,
        )?;
        consumed(data)?;
        Ok(stream)
    }
    fn current_generation(&self, p: &Principal, identity: &[u8]) -> Result<u64, ProviderError> {
        let out = self.call(p, Input::new(3, identity, 0))?;
        if out.generation == 0 {
            return Err(ProviderError::Internal);
        }
        Ok(out.generation)
    }
    fn validate_issued(
        &self,
        p: &Principal,
        s: &ProviderStream,
        checkpoint: &[u8],
    ) -> Result<(), ProviderError> {
        self.call(
            p,
            Input {
                checkpoint,
                ..Input::stream(4, s, 0)
            },
        )
        .map(|_| ())
    }
    fn replay(
        &self,
        p: &Principal,
        s: &ProviderStream,
        checkpoint: &[u8],
        marker: &[u8],
        budget: PageBudget,
    ) -> Result<ProviderPage, ProviderError> {
        let out = self.call(
            p,
            Input {
                checkpoint,
                marker,
                budget: Some(budget),
                ..Input::stream(5, s, MAX_OUTPUT)
            },
        )?;
        let mut data = out.data.as_slice();
        let result = field(&mut data, MAX_POSITION)?;
        let marker = field(&mut data, MAX_POSITION)?;
        let count = number::<4>(&mut data).map(u32::from_be_bytes)? as usize;
        if count > budget.max_batches || count > 64 {
            return Err(ProviderError::Internal);
        }
        let mut batches = Vec::with_capacity(count);
        for _ in 0..count {
            batches.push(StoredBatch {
                generation: number::<8>(&mut data).map(u64::from_be_bytes)?,
                predecessor: field(&mut data, MAX_POSITION)?,
                result: field(&mut data, MAX_POSITION)?,
                payload: field(&mut data, MAX_PAGE)?,
            });
        }
        consumed(data)?;
        ProviderPage::new(batches, result, marker)
    }
    fn snapshot(
        &self,
        p: &Principal,
        s: &ProviderStream,
    ) -> Result<ProviderSnapshot, ProviderError> {
        let out = self.call(p, Input::stream(6, s, 256 + MAX_POSITION + 8))?;
        let mut data = out.data.as_slice();
        let snapshot = ProviderSnapshot::new(
            field(&mut data, 256)?,
            field(&mut data, MAX_POSITION)?,
            out.pages,
            out.page_bytes as usize,
        )?;
        consumed(data)?;
        Ok(snapshot)
    }
    fn snapshot_page(
        &self,
        p: &Principal,
        s: &ProviderStream,
        snapshot: &ProviderSnapshot,
        index: u32,
    ) -> Result<Vec<u8>, ProviderError> {
        self.call(
            p,
            Input {
                snapshot: Some(snapshot),
                index,
                ..Input::stream(7, s, snapshot.page_bytes_max())
            },
        )
        .map(|r| r.data)
    }
}

/// # Safety
/// Same views, handler cookie transfer, and writable outputs as provider_gateway.
/// `work` borrows only for each invocation; it may run on several native threads.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn syntra_sdk_provider_gateway_recovery(
    config: *const provider::syntra_provider_gateway_config_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    work: Option<Callback>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    // SAFETY: configuration borrowed through register, callbacks through joined shutdown.
    unsafe {
        register(
            || {
                let bridge = Bridge::new(handlers, work.ok_or(INVALID)?)?;
                provider::Control::bind_with_recovery(config, Some(bridge))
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
/// All counted views are valid immutable memory for the call. `out` is an
/// exclusive writable typed provider status, distinct from local ABI status.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn syntra_sdk_host_recovery_publish(
    id: u64,
    principal: syntra_view_t,
    identity: syntra_view_t,
    generation: u64,
    predecessor: syntra_view_t,
    checkpoint: syntra_view_t,
    data: syntra_view_t,
    out: *mut i32,
) -> i32 {
    boundary(|| {
        // SAFETY: explicit call-scoped input and output contract.
        unsafe { write(out, 0)? };
        let (service, _slot) = with_provider(id, |p, _, state| {
            if state.closing {
                return Err(CLOSED);
            }
            let bridge = p.recovery_bridge()?;
            Ok((
                p.recovery.clone().ok_or(INVALID)?,
                bridge
                    .publication
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| BUSY)?,
            ))
        })?;
        // No listener/registry lock held while the service invokes the source.
        let (principal, identity, predecessor, result, payload) = unsafe {
            (
                String::from_utf8(principal.copy(256)?).map_err(|_| INVALID)?,
                identity.copy(1024)?,
                predecessor.copy(MAX_POSITION)?,
                checkpoint.copy(MAX_POSITION)?,
                data.copy(MAX_PAGE)?,
            )
        };
        if principal.is_empty() || identity.is_empty() || generation == 0 || result.is_empty() {
            return Err(INVALID);
        }
        let result = service.publish(
            &Principal::new(principal),
            &identity,
            StoredBatch {
                generation,
                predecessor,
                result,
                payload,
            },
        );
        unsafe { out.write(result.err().map_or(0, code)) };
        Ok(OK)
    })
}
